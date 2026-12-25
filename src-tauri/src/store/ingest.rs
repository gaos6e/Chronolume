use std::cmp::min;
use std::sync::atomic::AtomicBool;

use chrono::{DateTime, Days, LocalResult, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use rusqlite::{OptionalExtension, Transaction, params};

use super::UsageStore;
use crate::error::{AppError, AppResult};
use crate::pricing::{
    PriceQuote, PriceableTokens, PricingCatalog, canonical_model_name,
    is_statistics_excluded_model, normalize_model_id,
};
use crate::source::user_wait::{TimeInterval, UserWaitTiming, merge_intervals, subtract_intervals};
use crate::source::{
    ChangeAction, CodexSource, FirstTokenLatency, ModelChanged, PARSER_VERSION, ParsedRecord,
    SessionMetadata, SourceChange, SourceCheckpoint, SourceCursor, SourceKind,
    StateSessionMetadata, StreamOutcome, ToolEvent, UsageEvent,
};

#[derive(Debug, Clone)]
pub struct FileApplyResult {
    pub source_key: String,
    pub session_id: Option<String>,
    pub displaced_session_id: Option<String>,
    pub bytes_read: u64,
    pub records_written: u64,
    pub parse_failures: u64,
    pub incomplete_tail: bool,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionResult {
    pub usage_events_deleted: u64,
    pub tool_events_deleted: u64,
    pub cutoff_utc_ms: i64,
}

impl UsageStore {
    pub fn source_checkpoints(&self) -> AppResult<Vec<SourceCheckpoint>> {
        self.sync_checkpoints(false)
    }

    /// Omit only unreliable checkpoints during repair. Discovery then replays
    /// those sources without deleting their previous snapshot in advance.
    pub(crate) fn sync_checkpoints(&self, repair: bool) -> AppResult<Vec<SourceCheckpoint>> {
        self.with_reader(|connection| {
            let needs_repair = if repair {
                "status IN ('pending', 'indexing', 'stale', 'error')
                 OR safe_offset > file_size OR complete_line_offset > safe_offset
                 OR (session_id IS NOT NULL AND NOT EXISTS (
                     SELECT 1 FROM sessions s WHERE s.id = source_files.session_id
                 ))
                 OR EXISTS (
                     SELECT 1 FROM sessions s WHERE s.id = source_files.session_id
                       AND (s.integrity_status IN ('warning', 'error')
                         OR s.total_tokens <> s.input_tokens + s.output_tokens
                         OR s.total_tokens <> COALESCE((
                             SELECT SUM(d.total_tokens) FROM session_daily_usage d
                             WHERE d.session_id = s.id
                         ), 0))
                 )"
            } else {
                "0"
            };
            let mut statement = connection.prepare(&format!(
                "SELECT source_key, relative_path, source_kind, session_id,
                        file_size, mtime_ns, prefix_hash, parser_version,
                        safe_offset, complete_line_offset,
                        current_model_raw, current_pricing_model_id, model_provider,
                        cumulative_input_tokens, cumulative_cached_input_tokens,
                        cumulative_output_tokens, cumulative_reasoning_tokens,
                        relevant_event_ordinal, open_task_turn_id, open_task_started_at_ms,
                        logs_rowid_watermark, contains_embedded_history, user_wait_timing_json, first_token_context_json,
                        {needs_repair}, codex_usage_json, status = 'missing'
                 FROM source_files
                 WHERE source_kind IN ('session', 'archived_session', 'state_db', 'logs_db')
                   AND source_key NOT LIKE 'recovery:%'",
            ))?;
            let rows = statement.query_map([], |row| {
                if repair && row.get::<_, bool>(24)? {
                    return Ok(None);
                }
                let checkpoint = (|| -> rusqlite::Result<SourceCheckpoint> {
                let kind: String = row.get(2)?;
                Ok(SourceCheckpoint {
                    source_key: row.get(0)?,
                    relative_path: row.get(1)?,
                    kind: source_kind_from_db(&kind),
                    session_id: row.get(3)?,
                    file_size: nonnegative_u64(row.get::<_, i64>(4)?),
                    mtime_ns: nonnegative_u128(row.get::<_, i64>(5)?),
                    prefix_hash: row.get(6)?,
                    parser_version: row.get(7)?,
                    cursor: SourceCursor {
                        previously_missing: row.get(26)?,
                        safe_offset: nonnegative_u64(row.get::<_, i64>(8)?),
                        complete_line_offset: nonnegative_u64(row.get::<_, i64>(9)?),
                        current_model_raw: row.get(10)?,
                        current_pricing_model_id: row.get(11)?,
                        model_provider: row.get(12)?,
                        cumulative_input_tokens: nonnegative_u64(row.get::<_, i64>(13)?),
                        cumulative_cached_input_tokens: nonnegative_u64(row.get::<_, i64>(14)?),
                        cumulative_output_tokens: nonnegative_u64(row.get::<_, i64>(15)?),
                        cumulative_reasoning_tokens: nonnegative_u64(row.get::<_, i64>(16)?),
                        relevant_event_ordinal: nonnegative_u64(row.get::<_, i64>(17)?),
                        open_task_turn_id: row.get(18)?,
                        open_task_started_at_ms: row.get(19)?,
                        logs_rowid_watermark: nonnegative_u64(row.get::<_, i64>(20)?),
                        contains_embedded_history: row.get::<_, i64>(21)? != 0,
                        user_wait_timing: serde_json::from_str(&row.get::<_, String>(22)?)
                            .map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    22,
                                    rusqlite::types::Type::Text,
                                    Box::new(error),
                                )
                            })?,
                        codex_usage: serde_json::from_str(&row.get::<_, String>(25)?)
                            .map_err(|error| rusqlite::Error::FromSqlConversionFailure(
                                25, rusqlite::types::Type::Text, Box::new(error),
                            ))?,
                        first_token_context: serde_json::from_str(&row.get::<_, String>(23)?)
                            .map_err(|error| rusqlite::Error::FromSqlConversionFailure(
                                23, rusqlite::types::Type::Text, Box::new(error),
                            ))?,
                    },
                })
                })();
                match checkpoint {
                    Ok(checkpoint) => Ok(Some(checkpoint)),
                    // Invalid serialized cursor fields must not prevent healthy
                    // sources from being loaded or be overwritten before replay.
                    Err(_) if repair => Ok(None),
                    Err(error) => Err(error),
                }
            })?;
            rows.filter_map(Result::transpose)
                .collect::<Result<Vec<_>, _>>()
                .map_err(AppError::from)
        })
    }

    pub(crate) fn ensure_repairable_source(&self, change: &SourceChange) -> AppResult<()> {
        if !matches!(
            change.kind,
            SourceKind::Session | SourceKind::ArchivedSession
        ) || matches!(
            change.action,
            ChangeAction::Missing | ChangeAction::MetadataOnly
        ) {
            return Ok(());
        }
        let shared_history_pruned = self.with_reader(|connection| {
            connection
                .query_row(
                    "SELECT EXISTS (
                    SELECT 1 FROM source_files f WHERE f.source_key = ?1
                      AND (SELECT COUNT(*) FROM source_files other
                           WHERE other.session_id = f.session_id
                             AND other.source_kind IN ('session', 'archived_session')) > 1
                      AND (
                        (SELECT COALESCE(SUM(total_tokens), 0) FROM session_daily_usage
                         WHERE session_id = f.session_id) >
                        (SELECT COALESCE(SUM(total_tokens), 0) FROM usage_events
                         WHERE session_id = f.session_id)
                        OR (SELECT COALESCE(SUM(call_count), 0) FROM session_daily_tool
                            WHERE session_id = f.session_id) >
                           (SELECT COUNT(*) FROM tool_events WHERE session_id = f.session_id)
                      )
                )",
                    [&change.source_key],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(AppError::from)
        })?;
        if shared_history_pruned {
            // Session summaries do not retain per-source attribution after
            // pruning. Replaying one file could erase another file's history.
            return Err(AppError::new(
                "repair_history_unavailable",
                "共享会话的历史明细已过期，无法安全局部修复，已保留此前记录",
            ));
        }
        Ok(())
    }

    /// 在单个 SQLite 事务中应用一个源文件。Replay 会先删除该文件旧派生记录；
    /// 只有完整换行对应的 cursor 会随事务提交，因此崩溃和取消都可安全续传。
    pub fn apply_source_change(
        &self,
        source: &dyn CodexSource,
        change: &SourceChange,
        pricing: &PricingCatalog,
        timezone: Tz,
        idle_gap_ms: u64,
        cancel: &AtomicBool,
    ) -> AppResult<FileApplyResult> {
        self.with_writer(|transaction| {
            if change.action == ChangeAction::Missing {
                transaction
                    .execute(
                        "UPDATE source_files
                     SET status = 'missing', last_seen_at_ms = ?2
                     WHERE source_key = ?1",
                        params![change.source_key, now_ms()],
                    )
                    .map_err(AppError::from)
                    .map_err(|error| ingest_stage("mark_missing", error))?;
                return Ok(empty_apply_result(change));
            }

            let previous_session: Option<String> = transaction
                .query_row(
                    "SELECT session_id FROM source_files WHERE source_key = ?1",
                    [&change.source_key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(AppError::from)
                .map_err(|error| ingest_stage("read_previous_session", error))?
                .flatten();
            if change.action == ChangeAction::Replay
                && let Some(session) = previous_session.as_deref()
                && let Some(result) =
                    backfill_responses(transaction, source, change, session, timezone, cancel)?
            {
                return Ok(result);
            }
            // Inspect only sanitized records before replacing an existing JSONL.
            // A restored transcript may have the same name and byte length but
            // no usage notifications, even after the old detail rows expired.
            let mut staged = None;
            let mut preserve = false;
            if change.action == ChangeAction::Replay
                && (change.source_key.starts_with("jsonl:")
                    || change.source_key.starts_with("claude:"))
                && let Some(session) = previous_session.as_deref()
            {
                let mut records = Vec::new();
                let mut outcome = source
                    .stream(
                        change,
                        &mut |record| {
                            records.push(record);
                            Ok(())
                        },
                        cancel,
                    )
                    .map_err(|error| ingest_stage("stream", error))?;
                if outcome.cancelled {
                    return Ok(FileApplyResult {
                        cancelled: true,
                        bytes_read: outcome.bytes_read,
                        ..empty_apply_result(change)
                    });
                }
                if let Some((through, ordinal)) =
                    protected_history(transaction, change, session, &records)?
                {
                    preserve = true;
                    outcome.cursor.codex_usage.protected_history = true;
                    outcome.cursor.relevant_event_ordinal =
                        outcome.cursor.relevant_event_ordinal.max(ordinal);
                    // Keep the original window intact. A genuinely new suffix is still useful.
                    records.retain(|record| match record {
                        ParsedRecord::Usage(e) => e.occurred_at_ms > through,
                        ParsedRecord::Tool(e) => e.occurred_at_ms > through,
                        ParsedRecord::FirstTokenLatency(e) => e.occurred_at_ms > through,
                        _ => false,
                    });
                    outcome.records_emitted = records.len() as u64;
                }
                staged = Some((outcome, records));
            }
            let source_file_id = upsert_source_file(transaction, change, "indexing")
                .map_err(|error| ingest_stage("upsert_source", error))?;

            if change.action == ChangeAction::MetadataOnly {
                if let Some(session_id) =
                    previous_session.as_deref().or(change.session_id.as_deref())
                {
                    transaction
                        .execute(
                            "UPDATE sessions SET archived = ?2, updated_at_ms = ?3 WHERE id = ?1",
                            params![
                                session_id,
                                i64::from(change.kind == SourceKind::ArchivedSession),
                                now_ms()
                            ],
                        )
                        .map_err(AppError::from)
                        .map_err(|error| ingest_stage("metadata_session", error))?;
                }
                mark_source_ready(transaction, source_file_id, change, &change.cursor, None)
                    .map_err(|error| ingest_stage("metadata_ready", error))?;
                return Ok(empty_apply_result(change));
            }

            if preserve
                && let Some((outcome, records)) = &staged
                && records.is_empty()
            {
                mark_source_ready(
                    transaction,
                    source_file_id,
                    change,
                    &outcome.cursor,
                    previous_session.as_deref(),
                )?;
                return Ok(FileApplyResult {
                    session_id: previous_session,
                    bytes_read: outcome.bytes_read,
                    parse_failures: outcome.parse_failures,
                    incomplete_tail: outcome.incomplete_tail,
                    ..empty_apply_result(change)
                });
            }
            let action = if preserve {
                ChangeAction::Append
            } else {
                change.action
            };
            let mut retained = if let Some(session) = previous_session
                .as_deref()
                .filter(|_| action == ChangeAction::Append)
            {
                retained_history(transaction, session)?
            } else {
                None
            };
            if action == ChangeAction::Replay
                && matches!(
                    change.kind,
                    SourceKind::Session | SourceKind::ArchivedSession
                )
            {
                clear_file_derivatives(transaction, source_file_id, previous_session.as_deref())
                    .map_err(|error| ingest_stage("clear_replay", error))?;
            }

            let mut context = load_context(
                transaction,
                source_file_id,
                change,
                previous_session
                    .clone()
                    .or_else(|| change.session_id.clone()),
            )
            .map_err(|error| ingest_stage("load_context", error))?;
            let mut check_new_segment = previous_session.is_none()
                && matches!(
                    change.kind,
                    SourceKind::Session | SourceKind::ArchivedSession
                );
            let mut write = |record| {
                // Edits can create a new file for an existing session. Its owner
                // first becomes known from the header, before any event is inserted.
                if check_new_segment && let ParsedRecord::SessionMetadata(metadata) = &record {
                    check_new_segment = false;
                    retained = retained_history(transaction, &metadata.session_id)?;
                }
                write_record(transaction, change, &mut context, record, pricing, timezone)
            };
            let mut outcome = if let Some((outcome, records)) = staged {
                for record in records {
                    write(record)?;
                }
                outcome
            } else {
                source
                    .stream(change, &mut write, cancel)
                    .map_err(|error| ingest_stage("stream", error))?
            };
            outcome.cursor.current_model_raw = outcome
                .cursor
                .current_model_raw
                .map(|name| canonical_model_name(&name));
            outcome.cursor.current_pricing_model_id = outcome
                .cursor
                .current_pricing_model_id
                .map(|name| canonical_model_name(&name));
            outcome.cursor.first_token_context.model_raw = outcome
                .cursor
                .first_token_context
                .model_raw
                .map(|name| canonical_model_name(&name));

            let session_id = if let Some(candidate) = context.session_id.clone() {
                let exists = transaction
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                        [&candidate],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(AppError::from)
                    .map_err(|error| ingest_stage("session_exists", error))?;
                exists.then_some(candidate)
            } else {
                None
            };
            // Publish the cursor inside this transaction before rebuilding timing:
            // every source, including this append, must use its latest open turn.
            mark_source_ready(
                transaction,
                source_file_id,
                change,
                &outcome.cursor,
                session_id.as_deref(),
            )
            .map_err(|error| ingest_stage("mark_ready", error))?;
            if let Some(session_id) = session_id.as_deref() {
                let action = if retained.is_some() {
                    ChangeAction::Append
                } else {
                    action
                };
                write_model_segments(transaction, session_id, retained.map(|r| r.usage))
                    .map_err(|error| ingest_stage("model_segments", error))?;
                let user_waits = stored_user_waits(transaction, session_id, None)?;
                rebuild_open_task_activity(transaction, session_id, timezone, &user_waits)
                    .map_err(|error| ingest_stage("open_task_activity", error))?;
                rebuild_fallback_activity(
                    transaction,
                    session_id,
                    action,
                    idle_gap_ms,
                    timezone,
                    &user_waits,
                )
                .map_err(|error| ingest_stage("fallback_activity", error))?;
                recompute_session_summary(transaction, session_id, &outcome)
                    .map_err(|error| ingest_stage("session_summary", error))?;
                write_session_daily(transaction, session_id, action, timezone, retained)
                    .map_err(|error| ingest_stage("session_daily", error))?;
            }
            let displaced_session_id = (change.action == ChangeAction::Replay)
                .then_some(previous_session)
                .flatten()
                .filter(|previous| session_id.as_deref() != Some(previous.as_str()));

            Ok(FileApplyResult {
                source_key: change.source_key.clone(),
                session_id,
                displaced_session_id,
                bytes_read: outcome.bytes_read,
                records_written: outcome.records_emitted,
                parse_failures: outcome.parse_failures,
                incomplete_tail: outcome.incomplete_tail,
                cancelled: outcome.cancelled,
            })
        })
    }

    /// 永久 session_daily 摘要先重建全局 rollup，再删除 90 天前事件明细。
    pub fn rebuild_rollups_and_prune(
        &self,
        now_utc_ms: i64,
        retain_days: u64,
        timezone: Tz,
    ) -> AppResult<RetentionResult> {
        self.with_writer(|transaction| {
            transaction.execute("DELETE FROM daily_usage_rollups", [])?;
            transaction.execute(
                "INSERT INTO daily_usage_rollups (
                    local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                    workspace_id, model_provider, model_raw, pricing_model_id, archived,
                    session_count, active_ms, input_tokens, fresh_input_tokens,
                    cached_input_tokens, output_tokens, reasoning_tokens, total_tokens,
                    priced_cost_microusd, unpriced_event_count, last_activity_at_ms,
                    agent, cache_write_tokens, cache_write_1h_tokens, reported_cost_microusd
                 )
                 SELECT local_date, timezone_id, MIN(day_start_utc_ms), MAX(day_end_utc_ms),
                        workspace_id, model_provider, model_raw, pricing_model_id, archived,
                        COUNT(DISTINCT session_id), SUM(active_ms), SUM(input_tokens),
                        SUM(fresh_input_tokens), SUM(cached_input_tokens), SUM(output_tokens),
                        SUM(reasoning_tokens), SUM(total_tokens), SUM(priced_cost_microusd),
                        SUM(unpriced_event_count), MAX(last_activity_at_ms), agent,
                        SUM(cache_write_tokens), SUM(cache_write_1h_tokens), SUM(reported_cost_microusd)
                 FROM session_daily_usage
                 GROUP BY local_date, timezone_id, workspace_id, model_provider,
                          model_raw, pricing_model_id, archived, agent",
                [],
            )?;

            transaction.execute("DELETE FROM daily_tool_rollups", [])?;
            transaction.execute(
                "INSERT INTO daily_tool_rollups (
                    local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                    workspace_id, archived, tool_name, category, operation_kind,
                    call_count, session_count, agent
                 )
                 SELECT local_date, timezone_id, MIN(day_start_utc_ms), MAX(day_end_utc_ms),
                        workspace_id, archived, tool_name, category, operation_kind,
                        SUM(call_count), COUNT(DISTINCT session_id), agent
                 FROM session_daily_tool
                 GROUP BY local_date, timezone_id, workspace_id, archived,
                          tool_name, category, operation_kind, agent",
                [],
            )?;

            let cutoff = retention_cutoff_utc_ms(now_utc_ms, retain_days, timezone)?;
            let usage_deleted = transaction.execute(
                "DELETE FROM usage_events WHERE occurred_at_ms < ?1",
                [cutoff],
            )? as u64;
            let tools_deleted = transaction.execute(
                "DELETE FROM tool_events WHERE occurred_at_ms < ?1",
                [cutoff],
            )? as u64;
            Ok(RetentionResult {
                usage_events_deleted: usage_deleted,
                tool_events_deleted: tools_deleted,
                cutoff_utc_ms: cutoff,
            })
        })
    }

    /// Rebuild a session after a replayed source is re-associated with a
    /// different session. Its old session may otherwise retain summaries that
    /// included the source's now-deleted events.
    pub fn rebuild_session_derived(
        &self,
        session_id: &str,
        timezone: Tz,
        idle_gap_ms: u64,
    ) -> AppResult<()> {
        self.with_writer(|transaction| {
            let exists: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                [session_id],
                |row| row.get(0),
            )?;
            if !exists {
                return Ok(());
            }
            rebuild_session_model_segments(transaction, session_id)?;
            let user_waits = stored_user_waits(transaction, session_id, None)?;
            rebuild_open_task_activity(transaction, session_id, timezone, &user_waits)?;
            rebuild_fallback_activity(
                transaction,
                session_id,
                ChangeAction::Replay,
                idle_gap_ms,
                timezone,
                &user_waits,
            )?;
            recompute_session_summary(
                transaction,
                session_id,
                &StreamOutcome {
                    cursor: SourceCursor::default(),
                    bytes_read: 0,
                    records_emitted: 0,
                    parse_failures: 0,
                    incomplete_tail: false,
                    cancelled: false,
                },
            )?;
            rebuild_session_daily(transaction, session_id, ChangeAction::Replay, timezone)
        })
    }
}

#[derive(Debug)]
struct ImportContext {
    source_file_id: i64,
    session_id: Option<String>,
    workspace_id: Option<String>,
    model_provider: String,
    model_raw: String,
    pricing_model_id: String,
    archived: bool,
}

fn empty_apply_result(change: &SourceChange) -> FileApplyResult {
    FileApplyResult {
        source_key: change.source_key.clone(),
        session_id: change.session_id.clone(),
        displaced_session_id: None,
        bytes_read: 0,
        records_written: 0,
        parse_failures: 0,
        incomplete_tail: false,
        cancelled: false,
    }
}

// A version-only refresh must not rebuild usage, activity, prices or expired
// summaries. Match the original event and source, including protected rollouts.
fn backfill_responses(
    tx: &Transaction<'_>,
    source: &dyn CodexSource,
    change: &SourceChange,
    session: &str,
    timezone: Tz,
    cancel: &AtomicBool,
) -> AppResult<Option<FileApplyResult>> {
    let old = tx
        .query_row(
            "SELECT id,codex_usage_json FROM source_files
         WHERE source_key=?1 AND response_backfill=1 AND file_size=?2 AND mtime_ns=?3
           AND prefix_hash=?4 AND relative_path=?5 AND status='ready' AND safe_offset=file_size",
            params![
                change.source_key,
                to_i64(change.file_size),
                u128_to_i64(change.mtime_ns),
                change.prefix_hash,
                change.relative_path
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((id, encoded)) = old else {
        return Ok(None);
    };
    // A pruned, single-source session can be matched to its permanent daily
    // totals. Shared summaries cannot establish ownership of missing events.
    let expired_zone: Option<String> = tx
        .query_row(
            "SELECT MIN(timezone_id) FROM session_daily_usage WHERE session_id=?1
         HAVING COUNT(DISTINCT timezone_id)=1
           AND (SELECT COUNT(*) FROM source_files WHERE session_id=?1)=1
           AND NOT EXISTS (SELECT 1 FROM usage_events WHERE session_id=?1)
           AND SUM(output_tokens)>0",
            [session],
            |r| r.get(0),
        )
        .optional()?;
    let expired_zone = expired_zone.and_then(|zone| zone.parse::<Tz>().ok());
    let mut expired = std::collections::BTreeMap::new();
    let mut update = tx.prepare_cached(
        "UPDATE usage_events SET response_end_ms=?1, response_ms=?2, response_estimated=?3
         WHERE event_key=?4 AND session_id=?5 AND source_file_id=?6 AND model_raw=?7
            AND model_provider=?8 AND output_tokens=?9 AND occurred_at_ms=?10
            AND response_ms IS NULL RETURNING timezone_id",
    )?;
    let mut matched = 0;
    let result = source.stream(
        change,
        &mut |record| {
            if let ParsedRecord::Usage(mut event) = record
                && !is_statistics_excluded_model(&event.model_raw)
            {
                event.model_raw = canonical_model_name(&event.model_raw);
                if expired_zone.is_some() {
                    expired.entry(usage_key(change, &event)).or_insert(event);
                    return Ok(());
                }
                let Some(t) = &event.response else {
                    return Ok(());
                };
                let zone = update
                    .query_row(
                        params![
                            t.end_ms,
                            t.duration_ms,
                            t.estimated,
                            usage_key(change, &event),
                            session,
                            id,
                            event.model_raw,
                            event.model_provider,
                            to_i64(event.output_tokens),
                            event.occurred_at_ms
                        ],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?;
                if let Some(zone) = zone {
                    let tz = zone.parse::<Tz>().unwrap_or(timezone);
                    add_response(
                        tx,
                        session,
                        id,
                        &event,
                        &day_context(event.occurred_at_ms, tz)?,
                        tz,
                    )?;
                    matched += 1;
                }
            }
            Ok(())
        },
        cancel,
    )?;
    if result.cancelled {
        return Err(AppError::new("sync_cancelled", "同步已取消"));
    }
    if let Some(tz) = expired_zone {
        let mut sums = std::collections::BTreeMap::new();
        for event in expired.values() {
            let key = (
                date_at(event.occurred_at_ms, tz)?,
                event.model_provider.clone(),
                event.model_raw.clone(),
            );
            *sums.entry(key).or_insert(0_i64) += to_i64(event.output_tokens);
        }
        let ledger = tx.prepare(
            "SELECT local_date,model_provider,model_raw,SUM(output_tokens) FROM session_daily_usage
             WHERE session_id=?1 GROUP BY 1,2,3 HAVING SUM(output_tokens)>0")?
            .query_map([session], |r| Ok(((r.get(0)?,r.get(1)?,r.get(2)?),r.get(3)?)))?
            .collect::<Result<std::collections::BTreeMap<_,i64>,_>>()?;
        sums.retain(|_, n| *n > 0);
        if sums == ledger && result.parse_failures == 0 && !result.incomplete_tail {
            for event in expired.values().filter(|event| event.response.is_some()) {
                add_response(
                    tx,
                    session,
                    id,
                    event,
                    &day_context(event.occurred_at_ms, tz)?,
                    tz,
                )?;
                matched += 1;
            }
        }
    }
    let mut prior: crate::source::CodexUsageCursor =
        serde_json::from_str(&encoded).map_err(|_| AppError::database())?;
    prior.copy_response_state(result.cursor.codex_usage);
    tx.execute("UPDATE source_files SET response_backfill=0, parser_version=?1, codex_usage_json=?2 WHERE id=?3",
        params![PARSER_VERSION,serde_json::to_string(&prior).map_err(|_| AppError::database())?,id])?;
    Ok(Some(FileApplyResult {
        session_id: Some(session.to_owned()),
        bytes_read: result.bytes_read,
        records_written: matched,
        parse_failures: result.parse_failures,
        incomplete_tail: result.incomplete_tail,
        ..empty_apply_result(change)
    }))
}

/// Return the end of the preserved accounting window for a partial replacement.
/// A parser upgrade of the same complete file may legitimately lower its total.
fn protected_history(
    transaction: &Transaction<'_>,
    change: &SourceChange,
    session: &str,
    records: &[ParsedRecord],
) -> AppResult<Option<(i64, u64)>> {
    if records
        .iter()
        .any(|record| matches!(record, ParsedRecord::SessionMetadata(m) if m.session_id != session))
    {
        // A previously misattributed fork must be allowed to move to its owner.
        return Ok(None);
    }
    let prior = transaction.query_row(
        "SELECT f.file_size,f.prefix_hash,f.status,f.codex_usage_json,f.relevant_event_ordinal,
                s.total_tokens, s.ended_at_ms,
                (SELECT MIN(occurred_at_ms) FROM usage_events WHERE source_file_id=f.id),
                (SELECT MAX(occurred_at_ms) FROM usage_events WHERE source_file_id=f.id),
                (SELECT COUNT(*) FROM usage_events WHERE source_file_id=f.id),
                (SELECT COUNT(*) FROM source_files WHERE session_id=f.session_id),
                (SELECT COALESCE(SUM(total_tokens),0) FROM usage_events WHERE session_id=f.session_id)
         FROM source_files f JOIN sessions s ON s.id=f.session_id WHERE f.source_key=?1",
        [&change.source_key], |row| Ok((
            row.get::<_,i64>(0)?,row.get::<_,String>(1)?,row.get::<_,String>(2)?,
            row.get::<_,String>(3)?, row.get::<_,i64>(4)?, row.get::<_,i64>(5)?,
            row.get::<_,Option<i64>>(6)?,row.get::<_,Option<i64>>(7)?,
            row.get::<_,Option<i64>>(8)?,row.get::<_,i64>(9)?,row.get::<_,i64>(10)?,row.get::<_,i64>(11)?
        ))).optional()?;
    let Some((
        size,
        prefix,
        status,
        encoded,
        ordinal,
        total,
        ended,
        first,
        last,
        count,
        files,
        detail,
    )) = prior
    else {
        return Ok(None);
    };
    let prior_cursor =
        serde_json::from_str::<crate::source::CodexUsageCursor>(&encoded).unwrap_or_default();
    let mut times = records.iter().filter_map(|r| match r {
        ParsedRecord::Usage(event) => Some(event.occurred_at_ms),
        _ => None,
    });
    let earliest = times.clone().min();
    let latest = times.clone().max();
    // A shorter but otherwise intact original can be an intentional rollback.
    let replaced = status == "missing" || change.prefix_hash != prefix;
    let incomplete = first.zip(earliest).is_some_and(|(a, b)| b > a)
        || last.zip(latest).is_some_and(|(a, b)| b < a)
        || (times.by_ref().count() as i64) < count;
    let pruned = total > detail;
    let keep = prior_cursor.protected_history
        || (earliest.is_none() && (total > 0 || status == "missing"))
        || (replaced && incomplete)
        || (pruned && (files > 1 || replaced || to_i64(change.file_size) < size));
    Ok(keep.then_some((last.or(ended).unwrap_or(i64::MIN), nonnegative_u64(ordinal))))
}

#[derive(Clone, Copy)]
struct RetainedHistory {
    usage: i64,
    tools: i64,
}

/// Once event retention has run, rebuilding an entire session from the
/// remaining rows would erase its early days. Only fold in newly inserted IDs.
fn retained_history(
    transaction: &Transaction<'_>,
    session: &str,
) -> AppResult<Option<RetainedHistory>> {
    transaction
        .query_row(
            "SELECT COALESCE((SELECT MAX(id) FROM usage_events),0),
                COALESCE((SELECT MAX(id) FROM tool_events),0)
         WHERE (SELECT COALESCE(SUM(total_tokens),0) FROM session_daily_usage WHERE session_id=?1)
               > (SELECT COALESCE(SUM(total_tokens),0) FROM usage_events WHERE session_id=?1)
            OR (SELECT COALESCE(SUM(call_count),0) FROM session_daily_tool WHERE session_id=?1)
               > (SELECT COUNT(*) FROM tool_events WHERE session_id=?1)",
            [session],
            |row| {
                Ok(RetainedHistory {
                    usage: row.get(0)?,
                    tools: row.get(1)?,
                })
            },
        )
        .optional()
        .map_err(AppError::from)
}

fn upsert_source_file(
    transaction: &Transaction<'_>,
    change: &SourceChange,
    status: &str,
) -> AppResult<i64> {
    transaction
        .query_row(
            "INSERT INTO source_files (
                source_key, relative_path, source_kind, file_size, mtime_ns,
                prefix_hash, safe_offset, complete_line_offset, session_id,
                current_model_raw, current_pricing_model_id, model_provider,
                cumulative_input_tokens, cumulative_cached_input_tokens,
                cumulative_output_tokens, cumulative_reasoning_tokens,
                relevant_event_ordinal, open_task_turn_id, open_task_started_at_ms,
                logs_rowid_watermark, parser_version, status, last_seen_at_ms, user_wait_timing_json
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24
             )
             ON CONFLICT(source_key) DO UPDATE SET
                relative_path = excluded.relative_path,
                source_kind = excluded.source_kind,
                file_size = excluded.file_size,
                mtime_ns = excluded.mtime_ns,
                prefix_hash = excluded.prefix_hash,
                parser_version = excluded.parser_version, response_backfill = 0,
                status = excluded.status,
                last_seen_at_ms = excluded.last_seen_at_ms
             RETURNING id",
            params![
                change.source_key,
                change.relative_path,
                change.kind.as_str(),
                to_i64(change.file_size),
                u128_to_i64(change.mtime_ns),
                change.prefix_hash,
                to_i64(change.cursor.safe_offset),
                to_i64(change.cursor.complete_line_offset),
                change.session_id,
                change.cursor.current_model_raw,
                change.cursor.current_pricing_model_id,
                change.cursor.model_provider,
                to_i64(change.cursor.cumulative_input_tokens),
                to_i64(change.cursor.cumulative_cached_input_tokens),
                to_i64(change.cursor.cumulative_output_tokens),
                to_i64(change.cursor.cumulative_reasoning_tokens),
                to_i64(change.cursor.relevant_event_ordinal),
                change.cursor.open_task_turn_id,
                change.cursor.open_task_started_at_ms,
                to_i64(change.cursor.logs_rowid_watermark),
                PARSER_VERSION,
                status,
                now_ms(),
                serde_json::to_string(&change.cursor.user_wait_timing)
                    .map_err(|_| AppError::database())?,
            ],
            |row| row.get(0),
        )
        .map_err(AppError::from)
}

fn mark_source_ready(
    transaction: &Transaction<'_>,
    source_file_id: i64,
    change: &SourceChange,
    cursor: &SourceCursor,
    session_id: Option<&str>,
) -> AppResult<()> {
    transaction.execute(
        "UPDATE source_files SET
            relative_path = ?2, source_kind = ?3, file_size = ?4, mtime_ns = ?5,
            prefix_hash = ?6, safe_offset = ?7, complete_line_offset = ?8,
            session_id = COALESCE(?9, session_id), current_model_raw = ?10,
            current_pricing_model_id = ?11, model_provider = ?12,
            cumulative_input_tokens = ?13, cumulative_cached_input_tokens = ?14,
            cumulative_output_tokens = ?15, cumulative_reasoning_tokens = ?16,
            relevant_event_ordinal = ?17, open_task_turn_id = ?18,
            open_task_started_at_ms = ?19, logs_rowid_watermark = ?20, parser_version = ?21,
            contains_embedded_history = ?22,
            status = 'ready', last_error_code = NULL, last_seen_at_ms = ?23,
            user_wait_timing_json = ?24, first_token_context_json = ?25, codex_usage_json = ?26
         WHERE id = ?1",
        params![
            source_file_id,
            change.relative_path,
            change.kind.as_str(),
            to_i64(change.file_size),
            u128_to_i64(change.mtime_ns),
            change.prefix_hash,
            to_i64(cursor.safe_offset),
            to_i64(cursor.complete_line_offset),
            session_id,
            cursor.current_model_raw,
            cursor.current_pricing_model_id,
            cursor.model_provider,
            to_i64(cursor.cumulative_input_tokens),
            to_i64(cursor.cumulative_cached_input_tokens),
            to_i64(cursor.cumulative_output_tokens),
            to_i64(cursor.cumulative_reasoning_tokens),
            to_i64(cursor.relevant_event_ordinal),
            cursor.open_task_turn_id,
            cursor.open_task_started_at_ms,
            to_i64(cursor.logs_rowid_watermark),
            PARSER_VERSION,
            i64::from(cursor.contains_embedded_history),
            now_ms(),
            serde_json::to_string(&cursor.user_wait_timing).map_err(|_| AppError::database())?,
            serde_json::to_string(&cursor.first_token_context).map_err(|_| AppError::database())?,
            serde_json::to_string(&cursor.codex_usage).map_err(|_| AppError::database())?,
        ],
    )?;
    Ok(())
}

fn clear_file_derivatives(
    transaction: &Transaction<'_>,
    source_file_id: i64,
    session_id: Option<&str>,
) -> AppResult<()> {
    transaction.execute(
        "DELETE FROM session_daily_responses WHERE source_file_id = ?1",
        [source_file_id],
    )?;
    transaction.execute(
        "DELETE FROM session_turn_latencies WHERE source_file_id = ?1",
        [source_file_id],
    )?;
    transaction.execute(
        "DELETE FROM usage_events WHERE source_file_id = ?1",
        [source_file_id],
    )?;
    transaction.execute(
        "DELETE FROM tool_events WHERE source_file_id = ?1",
        [source_file_id],
    )?;
    if let Some(session_id) = session_id {
        transaction.execute(
            "DELETE FROM session_model_segments WHERE session_id = ?1",
            [session_id],
        )?;
        transaction.execute(
            "DELETE FROM activity_segments WHERE session_id = ?1
                AND (source_file_id = ?2 OR source_file_id IS NULL)",
            params![session_id, source_file_id],
        )?;
        transaction.execute(
            "DELETE FROM session_daily_usage WHERE session_id = ?1",
            [session_id],
        )?;
        transaction.execute(
            "DELETE FROM session_daily_tool WHERE session_id = ?1",
            [session_id],
        )?;
        transaction.execute(
            "UPDATE sessions SET
                started_at_ms = NULL, ended_at_ms = NULL, active_ms = 0,
                active_method = 'unknown', active_is_estimate = 1,
                input_tokens = 0, fresh_input_tokens = 0, cached_input_tokens = 0,
                output_tokens = 0, reasoning_tokens = 0, total_tokens = 0,
                estimated_cost_microusd = NULL, unpriced_event_count = 0,
                integrity_status = 'partial', warning_count = 0
             WHERE id = ?1",
            [session_id],
        )?;
    }
    Ok(())
}

fn load_context(
    transaction: &Transaction<'_>,
    source_file_id: i64,
    change: &SourceChange,
    session_id: Option<String>,
) -> AppResult<ImportContext> {
    let existing = session_id.as_deref().and_then(|id| {
        transaction
            .query_row(
                "SELECT workspace_id, model_provider, latest_model_raw,
                            COALESCE(latest_pricing_model_id, '')
                     FROM sessions WHERE id = ?1",
                [id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .ok()
            .flatten()
    });
    Ok(ImportContext {
        source_file_id,
        session_id,
        workspace_id: existing.as_ref().map(|value| value.0.clone()),
        model_provider: change
            .cursor
            .model_provider
            .clone()
            .or_else(|| existing.as_ref().map(|value| value.1.clone()))
            .unwrap_or_else(|| "unknown".to_string()),
        model_raw: change
            .cursor
            .current_model_raw
            .clone()
            .or_else(|| existing.as_ref().map(|value| value.2.clone()))
            .unwrap_or_else(|| "unknown".to_string()),
        pricing_model_id: change
            .cursor
            .current_pricing_model_id
            .clone()
            .or_else(|| existing.as_ref().map(|value| value.3.clone()))
            .unwrap_or_default(),
        archived: change.kind == SourceKind::ArchivedSession,
    })
}

fn ingest_stage(stage: &str, error: AppError) -> AppError {
    AppError::new(format!("ingest_{stage}_{}", error.code), "结构化源处理失败")
}

fn write_record(
    transaction: &Transaction<'_>,
    change: &SourceChange,
    context: &mut ImportContext,
    record: ParsedRecord,
    pricing: &PricingCatalog,
    timezone: Tz,
) -> AppResult<()> {
    let record_kind = match &record {
        ParsedRecord::SessionMetadata(_) => "session_metadata",
        ParsedRecord::SessionAttributes { .. } => "session_attributes",
        ParsedRecord::StateSessionMetadata(_) => "state_session_metadata",
        ParsedRecord::LogsAdvanced(_) => "logs_advanced",
        ParsedRecord::ModelChanged(_) => "model_changed",
        ParsedRecord::Usage(_) => "usage",
        ParsedRecord::Activity(_) => "activity",
        ParsedRecord::FirstTokenLatency(_) => "first_token_latency",
        ParsedRecord::Tool(_) => "tool",
    };
    let result = match record {
        ParsedRecord::SessionMetadata(mut metadata) => {
            metadata.legacy_model = metadata
                .legacy_model
                .map(|name| canonical_model_name(&name));
            apply_session_metadata(transaction, context, metadata)
        }
        ParsedRecord::SessionAttributes {
            parent_session_id,
            archived,
        } => {
            context.archived = archived;
            transaction.execute(
                "UPDATE sessions SET parent_session_id=?2, archived=?3 WHERE id=?1",
                params![context.session_id, parent_session_id, i64::from(archived)],
            )?;
            Ok(())
        }
        ParsedRecord::StateSessionMetadata(mut metadata) => {
            metadata.model_raw = metadata.model_raw.map(|name| canonical_model_name(&name));
            apply_state_session_metadata(transaction, metadata)
        }
        ParsedRecord::LogsAdvanced(_) => Ok(()),
        ParsedRecord::ModelChanged(mut model) => {
            model.model_raw = canonical_model_name(&model.model_raw);
            model.pricing_model_id = canonical_model_name(&model.pricing_model_id);
            ensure_session(transaction, change, context, model.occurred_at_ms)?;
            apply_model_change(transaction, context, model)
        }
        ParsedRecord::Usage(mut event) => {
            event.model_raw = canonical_model_name(&event.model_raw);
            event.pricing_model_id = canonical_model_name(&event.pricing_model_id);
            ensure_session(transaction, change, context, Some(event.occurred_at_ms))?;
            apply_usage_event(transaction, change, context, event, pricing, timezone)
        }
        ParsedRecord::FirstTokenLatency(mut event) => {
            event.model_raw = canonical_model_name(&event.model_raw);
            ensure_session(transaction, change, context, Some(event.occurred_at_ms))?;
            apply_first_token_latency(transaction, context, event, timezone)
        }
        ParsedRecord::Activity(segment) => {
            ensure_session(transaction, change, context, Some(segment.started_at_ms))?;
            apply_activity_segment(transaction, context, segment, timezone)
        }
        ParsedRecord::Tool(event) => {
            ensure_session(transaction, change, context, Some(event.occurred_at_ms))?;
            apply_tool_event(transaction, change, context, event, timezone)
        }
    };
    result.map_err(|error| {
        AppError::new(
            format!("record_{record_kind}_{}", error.code),
            "结构化记录写入失败",
        )
    })
}

fn apply_first_token_latency(
    transaction: &Transaction<'_>,
    context: &ImportContext,
    event: FirstTokenLatency,
    timezone: Tz,
) -> AppResult<()> {
    if is_statistics_excluded_model(&event.model_raw) {
        return Ok(());
    }
    let day = day_context(event.occurred_at_ms, timezone)?;
    transaction.execute(
        "INSERT INTO session_turn_latencies (
            source_file_id, session_id, byte_offset, turn_id, occurred_at_ms,
            local_date, timezone_id, model_provider, model_raw, latency_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT DO NOTHING",
        params![
            context.source_file_id,
            context.session_id,
            to_i64(event.byte_offset),
            event.turn_id,
            event.occurred_at_ms,
            day.local_date,
            day.timezone_id,
            event.model_provider,
            event.model_raw,
            event.latency_ms,
        ],
    )?;
    Ok(())
}

fn apply_state_session_metadata(
    transaction: &Transaction<'_>,
    metadata: StateSessionMetadata,
) -> AppResult<()> {
    let normalized_path = normalize_workspace_path(&metadata.cwd);
    let workspace_id = upsert_workspace(transaction, &metadata.session_id, &normalized_path)?;
    let model = metadata.model_raw.as_deref().unwrap_or("unknown");
    let pricing_model = metadata
        .model_raw
        .as_deref()
        .map(normalize_model_id)
        .map(|normalized| normalized.exact)
        .unwrap_or_default();
    let short_id: String = metadata.session_id.chars().take(8).collect();
    transaction.execute(
        "INSERT INTO sessions (
            id, workspace_id, synthetic_title, started_at_ms, ended_at_ms,
            model_provider, latest_model_raw, latest_pricing_model_id,
            primary_model_raw, primary_pricing_model_id, archived,
            integrity_status, parser_version, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?7, ?8, ?9, 'partial', ?10, ?5)
         ON CONFLICT(id) DO UPDATE SET
            workspace_id = excluded.workspace_id,
            started_at_ms = COALESCE(sessions.started_at_ms, excluded.started_at_ms),
            ended_at_ms = MAX(COALESCE(sessions.ended_at_ms, 0), excluded.ended_at_ms),
            model_provider = CASE WHEN excluded.model_provider <> 'unknown'
                THEN excluded.model_provider ELSE sessions.model_provider END,
            latest_model_raw = CASE WHEN excluded.latest_model_raw <> 'unknown'
                THEN excluded.latest_model_raw ELSE sessions.latest_model_raw END,
            latest_pricing_model_id = CASE WHEN excluded.latest_pricing_model_id <> ''
                THEN excluded.latest_pricing_model_id ELSE sessions.latest_pricing_model_id END,
            archived = excluded.archived,
            updated_at_ms = MAX(sessions.updated_at_ms, excluded.updated_at_ms)",
        params![
            metadata.session_id,
            workspace_id,
            format!("Session {short_id}"),
            metadata.created_at_ms,
            metadata.updated_at_ms,
            metadata.model_provider,
            model,
            pricing_model,
            i64::from(metadata.archived),
            PARSER_VERSION,
        ],
    )?;
    transaction.execute(
        "UPDATE session_daily_usage
         SET workspace_id = ?2, archived = ?3 WHERE session_id = ?1",
        params![
            metadata.session_id,
            workspace_id,
            i64::from(metadata.archived)
        ],
    )?;
    transaction.execute(
        "UPDATE session_daily_tool
         SET workspace_id = ?2, archived = ?3 WHERE session_id = ?1",
        params![
            metadata.session_id,
            workspace_id,
            i64::from(metadata.archived)
        ],
    )?;
    Ok(())
}

fn apply_session_metadata(
    transaction: &Transaction<'_>,
    context: &mut ImportContext,
    metadata: SessionMetadata,
) -> AppResult<()> {
    let normalized_path = normalize_workspace_path(metadata.cwd.as_deref().unwrap_or("(unknown)"));
    let workspace_id = upsert_workspace(transaction, &metadata.session_id, &normalized_path)?;
    context.session_id = Some(metadata.session_id.clone());
    context.workspace_id = Some(workspace_id.clone());
    if let Some(provider) = metadata.model_provider.as_deref() {
        context.model_provider = provider.to_string();
    }
    if let Some(model) = metadata.legacy_model.as_deref() {
        context.model_raw = model.to_string();
        context.pricing_model_id = normalize_model_id(model).exact;
    }
    upsert_session(
        transaction,
        context,
        metadata.occurred_at_ms,
        &synthetic_title(&metadata.session_id, metadata.occurred_at_ms),
    )?;
    transaction.execute(
        "UPDATE source_files SET session_id = ?2, model_provider = ?3 WHERE id = ?1",
        params![
            context.source_file_id,
            metadata.session_id,
            context.model_provider
        ],
    )?;
    Ok(())
}

fn ensure_session(
    transaction: &Transaction<'_>,
    change: &SourceChange,
    context: &mut ImportContext,
    occurred_at_ms: Option<i64>,
) -> AppResult<()> {
    if context.session_id.is_none() {
        context.session_id = Some(change.source_key.trim_start_matches("jsonl:").to_string());
    }
    let id = context.session_id.as_deref().unwrap_or("unknown");
    if context.workspace_id.is_none() {
        context.workspace_id = Some(upsert_workspace(transaction, id, "(unknown)")?);
    }
    upsert_session(
        transaction,
        context,
        occurred_at_ms,
        &synthetic_title(id, occurred_at_ms),
    )
}

pub(super) fn workspace_basename(normalized_path: &str) -> &str {
    normalized_path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|value| !value.is_empty())
        .unwrap_or(normalized_path)
}

fn upsert_workspace(
    transaction: &Transaction<'_>,
    session_id: &str,
    normalized_path: &str,
) -> AppResult<String> {
    let agent = crate::source::agents::session_agent(session_id);
    let id = workspace_id(agent, normalized_path);
    transaction.execute(
        "INSERT INTO workspaces (
            id, normalized_path, display_name, ignored, created_at_ms, updated_at_ms, agent
         ) VALUES (?1, ?2, ?3, 0, ?4, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET
            normalized_path = excluded.normalized_path,
            display_name = excluded.display_name,
            updated_at_ms = excluded.updated_at_ms",
        params![
            id,
            normalized_path,
            workspace_basename(normalized_path),
            now_ms(),
            agent
        ],
    )?;
    Ok(id)
}

fn upsert_session(
    transaction: &Transaction<'_>,
    context: &ImportContext,
    occurred_at_ms: Option<i64>,
    synthetic_title: &str,
) -> AppResult<()> {
    let session_id = context.session_id.as_deref().unwrap_or("unknown");
    let workspace_id = context
        .workspace_id
        .as_deref()
        .unwrap_or("workspace:unknown");
    transaction.execute(
        "INSERT INTO sessions (
            id, source_file_id, workspace_id, synthetic_title, started_at_ms,
            ended_at_ms, model_provider, latest_model_raw, latest_pricing_model_id,
            primary_model_raw, primary_pricing_model_id, archived,
            integrity_status, parser_version, updated_at_ms
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, NULLIF(?8, ''),
            ?7, NULLIF(?8, ''), ?9, 'partial', ?10, ?11
         )
         ON CONFLICT(id) DO UPDATE SET
            source_file_id = excluded.source_file_id,
            workspace_id = excluded.workspace_id,
            synthetic_title = excluded.synthetic_title,
            started_at_ms = CASE
                WHEN sessions.started_at_ms IS NULL THEN excluded.started_at_ms
                WHEN excluded.started_at_ms IS NULL THEN sessions.started_at_ms
                ELSE MIN(sessions.started_at_ms, excluded.started_at_ms) END,
            ended_at_ms = CASE
                WHEN sessions.ended_at_ms IS NULL THEN excluded.ended_at_ms
                WHEN excluded.ended_at_ms IS NULL THEN sessions.ended_at_ms
                ELSE MAX(sessions.ended_at_ms, excluded.ended_at_ms) END,
            model_provider = CASE WHEN excluded.model_provider = 'unknown'
                THEN sessions.model_provider ELSE excluded.model_provider END,
            archived = excluded.archived,
            parser_version = excluded.parser_version,
            updated_at_ms = excluded.updated_at_ms",
        params![
            session_id,
            context.source_file_id,
            workspace_id,
            synthetic_title,
            occurred_at_ms,
            context.model_provider,
            context.model_raw,
            context.pricing_model_id,
            i64::from(context.archived),
            PARSER_VERSION,
            now_ms(),
        ],
    )?;
    Ok(())
}

fn apply_model_change(
    transaction: &Transaction<'_>,
    context: &mut ImportContext,
    model: ModelChanged,
) -> AppResult<()> {
    let session_id = context.session_id.as_deref().unwrap_or("unknown");
    context.model_provider = model.model_provider;
    context.model_raw = model.model_raw;
    context.pricing_model_id = model.pricing_model_id;
    transaction.execute(
        "UPDATE sessions SET model_provider = ?2, latest_model_raw = ?3,
            latest_pricing_model_id = NULLIF(?4, ''), updated_at_ms = ?5
         WHERE id = ?1",
        params![
            session_id,
            context.model_provider,
            context.model_raw,
            context.pricing_model_id,
            now_ms(),
        ],
    )?;
    Ok(())
}

fn apply_usage_event(
    transaction: &Transaction<'_>,
    change: &SourceChange,
    context: &mut ImportContext,
    event: UsageEvent,
    pricing: &PricingCatalog,
    timezone: Tz,
) -> AppResult<()> {
    context.model_provider = event.model_provider.clone();
    context.model_raw = event.model_raw.clone();
    context.pricing_model_id = event.pricing_model_id.clone();
    if is_statistics_excluded_model(&event.model_raw) {
        return Ok(());
    }
    let session_id = context.session_id.as_deref().unwrap_or("unknown");
    let day = day_context(event.occurred_at_ms, timezone)?;
    let quote = pricing.quote_at(
        &event.model_provider,
        &event.model_raw,
        PriceableTokens {
            cache_write_1h: event.cache_write_1h_tokens,
            fresh_input: event.fresh_input_tokens,
            cached_input: event.cached_input_tokens,
            output: event.output_tokens,
            cache_write: event.cache_write_tokens,
        },
        event.occurred_at_ms,
    );
    let (cost, revision, pricing_id, _cost_excluded) = match quote {
        PriceQuote::Priced {
            pricing_id,
            revision,
            total_microusd,
        } => (Some(total_microusd), Some(revision), pricing_id, false),
        PriceQuote::Excluded => (None, None, event.pricing_model_id.clone(), true),
        // Keep usage lacking a required rate separate from priced requests of
        // the same model so history can be repriced after events expire.
        PriceQuote::Unpriced if pricing.has_price(&event.pricing_model_id) => {
            (None, None, String::new(), false)
        }
        PriceQuote::Unpriced => (None, None, event.pricing_model_id.clone(), false),
    };
    let event_key = usage_key(change, &event);
    let response = event.response.as_ref();
    let inserted = transaction.execute(
        "INSERT OR IGNORE INTO usage_events (
            event_key, source_file_id, session_id, byte_offset, event_ordinal,
            occurred_at_ms, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
            model_provider, model_raw, pricing_model_id, input_tokens,
            fresh_input_tokens, cached_input_tokens, output_tokens, reasoning_tokens,
            total_tokens, estimated_cost_microusd, pricing_revision, integrity_status,
            cache_write_tokens, cache_write_1h_tokens, reported_cost_microusd, timed_output_tokens,
            response_end_ms, response_ms, response_estimated
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
            NULLIF(?13, ''), ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, 'complete', ?22, ?23, ?24, ?25, ?26, ?27, ?28
         )",
        params![
            event_key,
            context.source_file_id,
            session_id,
            to_i64(event.byte_offset),
            to_i64(event.event_ordinal),
            event.occurred_at_ms,
            day.local_date,
            day.timezone_id,
            day.start_utc_ms,
            day.end_utc_ms,
            event.model_provider,
            event.model_raw,
            pricing_id,
            to_i64(event.input_tokens),
            to_i64(event.fresh_input_tokens),
            to_i64(event.cached_input_tokens),
            to_i64(event.output_tokens),
            to_i64(event.reasoning_tokens),
            to_i64(event.total_tokens),
            cost,
            revision,
            to_i64(event.cache_write_tokens),
            to_i64(event.cache_write_1h_tokens),
            event.reported_cost_microusd,
            event.timed_output_tokens.map(to_i64),
            response.map(|r| r.end_ms),
            response.map(|r| r.duration_ms),
            response.map(|r| r.estimated),
        ],
    )?;
    if inserted != 0 {
        add_response(
            transaction,
            session_id,
            context.source_file_id,
            &event,
            &day,
            timezone,
        )?;
    }
    Ok(())
}

fn usage_key(change: &SourceChange, event: &UsageEvent) -> String {
    event
        .native_event_id
        .as_ref()
        .map(|id| blake3::hash(id.as_bytes()).to_hex().to_string())
        .unwrap_or_else(|| format!("{}:usage:{}", change.source_key, event.event_ordinal))
}

fn add_response(
    tx: &Transaction<'_>,
    session: &str,
    source_id: i64,
    event: &UsageEvent,
    usage_day: &DayContext,
    tz: Tz,
) -> AppResult<()> {
    let Some(timing) = &event.response else {
        return Ok(());
    };
    let output = to_i64(event.output_tokens);
    let end_day = date_at(timing.end_ms, tz)?;
    let mut insert = tx.prepare_cached(
        "INSERT INTO session_daily_responses (
            session_id, source_file_id, local_date, timezone_id, model_provider, model_raw,
            measured_output, response_ms, sample_count, estimated_count, output_shift
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT DO UPDATE SET measured_output=measured_output+excluded.measured_output,
            response_ms=response_ms+excluded.response_ms,
            sample_count=sample_count+excluded.sample_count,
            estimated_count=estimated_count+excluded.estimated_count,
            output_shift=output_shift+excluded.output_shift",
    )?;
    let shift = if end_day == usage_day.local_date {
        0
    } else {
        output
    };
    insert.execute(params![
        session,
        source_id,
        end_day,
        tz.name(),
        event.model_provider,
        event.model_raw,
        output,
        timing.duration_ms,
        1,
        timing.estimated,
        shift
    ])?;
    if shift != 0 {
        // Keep billed output and activity on their original dates.
        insert.execute(params![
            session,
            source_id,
            usage_day.local_date,
            tz.name(),
            event.model_provider,
            event.model_raw,
            0,
            0,
            0,
            0,
            -shift
        ])?;
    }
    Ok(())
}

fn date_at(time: i64, timezone: Tz) -> AppResult<String> {
    DateTime::<Utc>::from_timestamp_millis(time)
        .map(|t| t.with_timezone(&timezone).date_naive().to_string())
        .ok_or_else(|| AppError::new("invalid_timestamp", "时间戳超出支持范围"))
}

#[derive(Debug)]
struct ModelSegmentAccumulator {
    source_file_id: i64,
    model_provider: String,
    model_raw: String,
    pricing_model_id: String,
    started_at_ms: i64,
    ended_at_ms: i64,
    input_tokens: i64,
    cached_input_tokens: i64,
    output_tokens: i64,
    reasoning_tokens: i64,
    estimated_cost_microusd: Option<i64>,
    unpriced_event_count: i64,
    cache_write_tokens: i64,
    cache_write_1h_tokens: i64,
    reported_cost_microusd: Option<i64>,
}

impl ModelSegmentAccumulator {
    fn matches(&self, source_file_id: i64, provider: &str, model: &str, pricing_id: &str) -> bool {
        self.source_file_id == source_file_id
            && self.model_provider == provider
            && self.model_raw == model
            && self.pricing_model_id == pricing_id
    }

    fn add(
        &mut self,
        occurred_at_ms: i64,
        input_tokens: i64,
        cached_input_tokens: i64,
        output_tokens: i64,
        reasoning_tokens: i64,
        estimated_cost_microusd: Option<i64>,
    ) {
        self.started_at_ms = self.started_at_ms.min(occurred_at_ms);
        self.ended_at_ms = self.ended_at_ms.max(occurred_at_ms);
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.cached_input_tokens = self.cached_input_tokens.saturating_add(cached_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(reasoning_tokens);
        if let Some(cost) = estimated_cost_microusd {
            self.estimated_cost_microusd = Some(
                self.estimated_cost_microusd
                    .unwrap_or(0)
                    .saturating_add(cost),
            );
        } else {
            self.unpriced_event_count = self.unpriced_event_count.saturating_add(1);
        }
    }
}

/// Rebuild from event-level attribution after every source update. A single
/// Codex session can span several JSONL files whose local event ordinals
/// overlap, so incrementally updating the session's latest segment can attach
/// one source's model usage to another source's model change.
pub(super) fn rebuild_session_model_segments(
    transaction: &Transaction<'_>,
    session_id: &str,
) -> AppResult<()> {
    write_model_segments(transaction, session_id, None)
}

fn write_model_segments(
    transaction: &Transaction<'_>,
    session_id: &str,
    after: Option<i64>,
) -> AppResult<()> {
    let mut segments = Vec::new();
    {
        let mut statement = transaction.prepare(
            "SELECT source_file_id, occurred_at_ms, model_provider, model_raw,
                    COALESCE(pricing_model_id, ''), input_tokens, cached_input_tokens,
                    output_tokens, reasoning_tokens, estimated_cost_microusd,
                    cache_write_tokens, cache_write_1h_tokens, reported_cost_microusd
             FROM usage_events
             WHERE session_id = ?1 AND id > ?2 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'
             ORDER BY source_file_id, event_ordinal, id",
        )?;
        let rows = statement.query_map(params![session_id, after.unwrap_or(0)], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, Option<i64>>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, i64>(11)?,
                row.get::<_, Option<i64>>(12)?,
            ))
        })?;
        for row in rows {
            let (
                source_file_id,
                occurred_at_ms,
                model_provider,
                model_raw,
                pricing_model_id,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                reasoning_tokens,
                estimated_cost_microusd,
                cache_write_tokens,
                cache_write_1h_tokens,
                reported_cost_microusd,
            ) = row?;
            if let Some(segment) =
                segments
                    .last_mut()
                    .filter(|segment: &&mut ModelSegmentAccumulator| {
                        segment.matches(
                            source_file_id,
                            &model_provider,
                            &model_raw,
                            &pricing_model_id,
                        )
                    })
            {
                segment.cache_write_tokens += cache_write_tokens;
                segment.cache_write_1h_tokens += cache_write_1h_tokens;
                if let Some(cost) = reported_cost_microusd {
                    segment.reported_cost_microusd = Some(
                        segment
                            .reported_cost_microusd
                            .unwrap_or(0)
                            .saturating_add(cost),
                    );
                }
                segment.add(
                    occurred_at_ms,
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    reasoning_tokens,
                    estimated_cost_microusd,
                );
            } else {
                segments.push(ModelSegmentAccumulator {
                    source_file_id,
                    model_provider,
                    model_raw,
                    pricing_model_id,
                    started_at_ms: occurred_at_ms,
                    ended_at_ms: occurred_at_ms,
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    reasoning_tokens,
                    estimated_cost_microusd,
                    unpriced_event_count: i64::from(estimated_cost_microusd.is_none()),
                    cache_write_tokens,
                    cache_write_1h_tokens,
                    reported_cost_microusd,
                });
            }
        }
    }

    segments.sort_by_key(|segment| {
        (
            segment.started_at_ms,
            segment.ended_at_ms,
            segment.source_file_id,
        )
    });
    let first_index = if after.is_some() {
        transaction.query_row("SELECT COALESCE(MAX(segment_index)+1,0) FROM session_model_segments WHERE session_id=?1",
            [session_id], |row| row.get::<_,i64>(0))?
    } else {
        transaction.execute(
            "DELETE FROM session_model_segments WHERE session_id = ?1",
            [session_id],
        )?;
        0
    };
    for (segment_index, segment) in segments.into_iter().enumerate() {
        transaction.execute(
            "INSERT INTO session_model_segments (
                session_id, segment_index, started_at_ms, ended_at_ms,
                model_provider, model_raw, pricing_model_id, input_tokens,
                cached_input_tokens, output_tokens, reasoning_tokens,
                estimated_cost_microusd, unpriced_event_count, cache_write_tokens, cache_write_1h_tokens, reported_cost_microusd
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULLIF(?7, ''), ?8, ?9,
                       ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                session_id,
                first_index + segment_index as i64,
                segment.started_at_ms,
                segment.ended_at_ms,
                segment.model_provider,
                segment.model_raw,
                segment.pricing_model_id,
                segment.input_tokens,
                segment.cached_input_tokens,
                segment.output_tokens,
                segment.reasoning_tokens,
                segment.estimated_cost_microusd,
                segment.unpriced_event_count,
                segment.cache_write_tokens, segment.cache_write_1h_tokens, segment.reported_cost_microusd,
            ],
        )?;
    }
    Ok(())
}

fn apply_activity_segment(
    transaction: &Transaction<'_>,
    context: &ImportContext,
    segment: crate::source::ActivitySegment,
    timezone: Tz,
) -> AppResult<()> {
    if is_statistics_excluded_model(&context.model_raw) {
        return Ok(());
    }
    let session_id = context.session_id.as_deref().unwrap_or("unknown");
    let day = day_context(segment.started_at_ms, timezone)?;
    transaction.execute(
        "INSERT OR IGNORE INTO activity_segments (
            session_id, segment_index, started_at_ms, ended_at_ms, active_ms,
            method, is_estimate, local_date, timezone_id, model_provider,
            model_raw, pricing_model_id, exclude_from_tps, source_file_id
         ) VALUES (?1, COALESCE((SELECT MAX(segment_index)+1 FROM activity_segments
                       WHERE session_id=?1 AND method='lifecycle'), ?2), ?3, ?4, ?5, 'lifecycle', 0, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            session_id,
            to_i64(segment.event_ordinal),
            segment.started_at_ms,
            segment.ended_at_ms,
            to_i64(segment.active_ms),
            day.local_date,
            day.timezone_id,
            context.model_provider,
            context.model_raw,
            context.pricing_model_id,
            segment.exclude_from_tps,
            context.source_file_id,
        ],
    )?;
    Ok(())
}

fn apply_tool_event(
    transaction: &Transaction<'_>,
    change: &SourceChange,
    context: &ImportContext,
    event: ToolEvent,
    timezone: Tz,
) -> AppResult<()> {
    if is_statistics_excluded_model(&context.model_raw) {
        return Ok(());
    }
    let session_id = context.session_id.as_deref().unwrap_or("unknown");
    let day = day_context(event.occurred_at_ms, timezone)?;
    let event_key = format!(
        "{}:tool:{}:{}",
        change.source_key, event.event_ordinal, event.sub_index
    );
    transaction.execute(
        "INSERT OR IGNORE INTO tool_events (
            event_key, source_file_id, session_id, byte_offset, event_ordinal,
            sub_index, occurred_at_ms, local_date, timezone_id,
            day_start_utc_ms, day_end_utc_ms, tool_name, category, operation_kind
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            event_key,
            context.source_file_id,
            session_id,
            to_i64(event.byte_offset),
            to_i64(event.event_ordinal),
            i64::from(event.sub_index),
            event.occurred_at_ms,
            day.local_date,
            day.timezone_id,
            day.start_utc_ms,
            day.end_utc_ms,
            event.tool_name,
            event.category.as_str(),
            event.operation_kind.as_str(),
        ],
    )?;
    Ok(())
}

fn stored_user_waits(
    transaction: &Transaction<'_>,
    session_id: &str,
    exclude_source_file_id: Option<i64>,
) -> AppResult<Vec<TimeInterval>> {
    let mut statement = transaction
        .prepare("SELECT user_wait_timing_json FROM source_files WHERE session_id = ?1 AND (?2 IS NULL OR id <> ?2)")?;
    let values = statement.query_map(params![session_id, exclude_source_file_id], |row| {
        row.get::<_, String>(0)
    })?;
    let mut intervals = Vec::new();
    for value in values {
        let timing: UserWaitTiming =
            serde_json::from_str(&value?).map_err(|_| AppError::database())?;
        intervals.extend(timing.excluded_intervals());
    }
    Ok(merge_intervals(intervals))
}

fn rebuild_open_task_activity(
    transaction: &Transaction<'_>,
    session_id: &str,
    timezone: Tz,
    user_waits: &[TimeInterval],
) -> AppResult<()> {
    transaction.execute(
        "DELETE FROM activity_segments WHERE session_id = ?1 AND method = 'span_estimate'",
        [session_id],
    )?;
    let mut statement = transaction.prepare(
        "SELECT open_task_started_at_ms, user_wait_timing_json,
                COALESCE(model_provider, 'unknown'), COALESCE(current_model_raw, 'unknown'),
                COALESCE(current_pricing_model_id, '')
         FROM source_files WHERE session_id = ?1 AND open_task_started_at_ms IS NOT NULL
         ORDER BY open_task_started_at_ms, id",
    )?;
    let rows = statement.query_map([session_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    // These replaceable snapshots must not collide with parser event ordinals or
    // timestamp-based idle estimates while the next append closes the turn.
    let mut segment_index = i64::MAX / 2;
    for row in rows {
        let (start, encoded_timing, provider, model, pricing_model) = row?;
        if is_statistics_excluded_model(&model) {
            continue;
        }
        let timing: UserWaitTiming =
            serde_json::from_str(&encoded_timing).map_err(|_| AppError::database())?;
        let Some(end) = timing.observed_until_ms().filter(|end| *end > start) else {
            continue;
        };
        // Use observed log time, never wall-clock time after the last write.
        for piece in subtract_intervals(&[TimeInterval { start, end }], user_waits) {
            let day = day_context(piece.start, timezone)?;
            transaction.execute(
                "INSERT INTO activity_segments (
                    session_id, segment_index, started_at_ms, ended_at_ms, active_ms,
                    method, is_estimate, local_date, timezone_id, model_provider,
                    model_raw, pricing_model_id
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'span_estimate', 1, ?6, ?7, ?8, ?9, ?10)",
                params![
                    session_id,
                    segment_index,
                    piece.start,
                    piece.end,
                    to_i64(piece.duration_ms()),
                    day.local_date,
                    day.timezone_id,
                    provider,
                    model,
                    pricing_model,
                ],
            )?;
            segment_index += 1;
        }
    }
    Ok(())
}

fn rebuild_fallback_activity(
    transaction: &Transaction<'_>,
    session_id: &str,
    action: ChangeAction,
    idle_gap_ms: u64,
    timezone: Tz,
    user_waits: &[TimeInterval],
) -> AppResult<()> {
    // These sources use native timing only. Missing timing must not become
    // activity or TPS inferred from gaps between unrelated model requests.
    if ["workbuddy:", "zcode:", "antigravity:"]
        .iter()
        .any(|prefix| session_id.starts_with(prefix))
    {
        return Ok(());
    }
    let earliest_detail: Option<i64> = transaction.query_row(
        "SELECT MIN(occurred_at_ms) FROM usage_events WHERE session_id = ?1",
        [session_id],
        |row| row.get(0),
    )?;
    if action == ChangeAction::Replay {
        transaction.execute(
            "DELETE FROM activity_segments WHERE session_id = ?1 AND method = 'idle_estimate'",
            [session_id],
        )?;
    } else if let Some(earliest) = earliest_detail {
        transaction.execute(
            "DELETE FROM activity_segments
             WHERE session_id = ?1 AND method = 'idle_estimate' AND started_at_ms >= ?2",
            params![session_id, earliest],
        )?;
    }

    let lifecycle_count: i64 = transaction.query_row(
        "SELECT COUNT(*) FROM activity_segments
         WHERE session_id = ?1 AND method IN ('lifecycle', 'span_estimate')",
        [session_id],
        |row| row.get(0),
    )?;
    if lifecycle_count > 0 {
        return Ok(());
    }

    let points = {
        let mut statement = transaction.prepare(
            "SELECT occurred_at_ms, model_provider, model_raw,
                    COALESCE(pricing_model_id, '')
             FROM usage_events WHERE session_id = ?1
             ORDER BY occurred_at_ms, id",
        )?;
        statement
            .query_map([session_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    for pair in points.windows(2) {
        let started = pair[0].0;
        let ended = pair[1].0;
        let gap = ended.saturating_sub(started);
        if gap <= 0 {
            continue;
        }
        let pieces = subtract_intervals(
            &[TimeInterval {
                start: started,
                end: ended,
            }],
            user_waits,
        );
        if pieces.iter().map(|piece| piece.duration_ms()).sum::<u64>() > idle_gap_ms {
            continue;
        }
        for piece in pieces {
            let day = day_context(piece.start, timezone)?;
            transaction.execute(
                "INSERT OR REPLACE INTO activity_segments (
                session_id, segment_index, started_at_ms, ended_at_ms, active_ms,
                method, is_estimate, local_date, timezone_id, model_provider,
                model_raw, pricing_model_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'idle_estimate', 1, ?6, ?7, ?8, ?9, ?10)",
                params![
                    session_id,
                    // Time identity survives retention and splitting around user waits.
                    2_000_000_000_i64.saturating_add(piece.start),
                    piece.start,
                    piece.end,
                    to_i64(piece.duration_ms()),
                    day.local_date,
                    day.timezone_id,
                    pair[0].1,
                    pair[0].2,
                    pair[0].3,
                ],
            )?;
        }
    }
    Ok(())
}

fn recompute_session_summary(
    transaction: &Transaction<'_>,
    session_id: &str,
    outcome: &StreamOutcome,
) -> AppResult<()> {
    let totals = transaction.query_row(
        "SELECT COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(input_tokens - cached_input_tokens - cache_write_tokens), 0),
                COALESCE(SUM(cached_input_tokens), 0),
                COALESCE(SUM(output_tokens), 0),
                COALESCE(SUM(reasoning_tokens), 0),
                SUM(estimated_cost_microusd),
                COALESCE(SUM(unpriced_event_count), 0)
         FROM session_model_segments
         WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'",
        [session_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, i64>(6)?,
            ))
        },
    )?;
    transaction.execute("UPDATE sessions SET
        timed_output_tokens=CASE WHEN agent='antigravity' THEN (SELECT SUM(timed_output_tokens) FROM usage_events WHERE session_id=?1) END,
        cache_write_tokens=(SELECT COALESCE(SUM(cache_write_tokens),0) FROM session_model_segments WHERE session_id=?1),
        cache_write_1h_tokens=(SELECT COALESCE(SUM(cache_write_1h_tokens),0) FROM session_model_segments WHERE session_id=?1),
        reported_cost_microusd=(SELECT SUM(reported_cost_microusd) FROM session_model_segments WHERE session_id=?1)
        WHERE id=?1", [session_id])?;
    let activity = transaction.query_row(
        "SELECT COALESCE(SUM(active_ms), 0),
                COALESCE(SUM(CASE WHEN method = 'lifecycle' THEN 1 ELSE 0 END), 0),
                COUNT(*), COALESCE(MAX(is_estimate), 1),
                COALESCE(SUM(CASE WHEN method = 'span_estimate' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN exclude_from_tps THEN active_ms ELSE 0 END), 0)
         FROM activity_segments
         WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'",
        [session_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        },
    )?;
    let bounds = transaction.query_row(
        "SELECT MIN(timestamp_ms), MAX(timestamp_ms) FROM (
            SELECT started_at_ms AS timestamp_ms FROM session_model_segments
                WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'
            UNION ALL SELECT ended_at_ms FROM session_model_segments
                WHERE session_id = ?1 AND ended_at_ms IS NOT NULL
                  AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'
            UNION ALL SELECT started_at_ms FROM activity_segments
                WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'
            UNION ALL SELECT ended_at_ms FROM activity_segments
                WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'
            UNION ALL SELECT occurred_at_ms FROM usage_events
                WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'
            UNION ALL SELECT occurred_at_ms FROM tool_events WHERE session_id = ?1
         )",
        [session_id],
        |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?)),
    )?;
    let existing_bounds = transaction.query_row(
        "SELECT started_at_ms, ended_at_ms FROM sessions WHERE id = ?1",
        [session_id],
        |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?)),
    )?;
    let started = option_min(existing_bounds.0, bounds.0);
    let ended = option_max(existing_bounds.1, bounds.1);
    let primary = transaction
        .query_row(
            "SELECT model_provider, model_raw, COALESCE(pricing_model_id, '')
             FROM session_model_segments
             WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'
             GROUP BY model_raw
             ORDER BY SUM(input_tokens + output_tokens) DESC, MAX(segment_index) DESC
             LIMIT 1",
            [session_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let (active_method, active_estimate) = if activity.1 > 0 {
        ("lifecycle", activity.3)
    } else if activity.4 > 0 {
        ("span_estimate", 1_i64)
    } else if activity.2 > 0 {
        ("idle_estimate", 1_i64)
    } else {
        ("unknown", 1_i64)
    };
    let integrity = if outcome.parse_failures > 0 {
        "warning"
    } else if outcome.incomplete_tail {
        "partial"
    } else {
        "complete"
    };
    transaction.execute(
        "UPDATE sessions SET
            started_at_ms = ?2, ended_at_ms = ?3, active_ms = ?4,
            active_method = ?5, active_is_estimate = ?6,
            input_tokens = ?7, fresh_input_tokens = ?8, cached_input_tokens = ?9,
            output_tokens = ?10, reasoning_tokens = ?11,
            total_tokens = ?7 + ?10, estimated_cost_microusd = ?12,
            unpriced_event_count = ?13,
            model_provider = COALESCE(?14, model_provider),
            primary_model_raw = COALESCE(?15, primary_model_raw),
            primary_pricing_model_id = NULLIF(COALESCE(?16, primary_pricing_model_id), ''),
            integrity_status = ?17, warning_count = ?18, updated_at_ms = ?19, tps_excluded_ms = ?20
         WHERE id = ?1",
        params![
            session_id,
            started,
            ended,
            activity.0,
            active_method,
            active_estimate,
            totals.0,
            totals.1,
            totals.2,
            totals.3,
            totals.4,
            totals.5,
            totals.6,
            primary.as_ref().map(|value| value.0.as_str()),
            primary.as_ref().map(|value| value.1.as_str()),
            primary.as_ref().map(|value| value.2.as_str()),
            integrity,
            to_i64(outcome.parse_failures),
            now_ms(),
            activity.5,
        ],
    )?;
    Ok(())
}

fn rebuild_session_daily(
    transaction: &Transaction<'_>,
    session_id: &str,
    action: ChangeAction,
    timezone: Tz,
) -> AppResult<()> {
    write_session_daily(transaction, session_id, action, timezone, None)
}

fn write_session_daily(
    transaction: &Transaction<'_>,
    session_id: &str,
    action: ChangeAction,
    timezone: Tz,
    retained: Option<RetainedHistory>,
) -> AppResult<()> {
    if retained.is_some() {
        transaction.execute(
            "DELETE FROM session_daily_usage WHERE session_id=?1 AND total_tokens=0",
            [session_id],
        )?;
        transaction.execute(
            "UPDATE session_daily_usage SET active_ms=0, tps_excluded_ms=0 WHERE session_id=?1",
            [session_id],
        )?;
    } else if action == ChangeAction::Replay {
        transaction.execute(
            "DELETE FROM session_daily_usage WHERE session_id = ?1",
            [session_id],
        )?;
        transaction.execute(
            "DELETE FROM session_daily_tool WHERE session_id = ?1",
            [session_id],
        )?;
    } else {
        transaction.execute(
            "DELETE FROM session_daily_usage
             WHERE session_id = ?1 AND (local_date, timezone_id) IN (
                SELECT local_date, timezone_id FROM usage_events WHERE session_id = ?1
                UNION SELECT local_date, timezone_id FROM activity_segments WHERE session_id = ?1
             )",
            [session_id],
        )?;
        transaction.execute(
            "DELETE FROM session_daily_tool
             WHERE session_id = ?1 AND (local_date, timezone_id) IN (
                SELECT local_date, timezone_id FROM tool_events WHERE session_id = ?1
             )",
            [session_id],
        )?;
    }

    transaction.execute(
        "INSERT INTO session_daily_usage (
            session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
            workspace_id, model_provider, model_raw, pricing_model_id, archived,
            active_ms, input_tokens, fresh_input_tokens, cached_input_tokens,
            output_tokens, reasoning_tokens, total_tokens, priced_cost_microusd,
            priced_event_count, unpriced_event_count, last_activity_at_ms,
            cache_write_tokens, cache_write_1h_tokens, reported_cost_microusd, timed_output_tokens
         )
         SELECT e.session_id, e.local_date, e.timezone_id,
                MIN(e.day_start_utc_ms), MAX(e.day_end_utc_ms), s.workspace_id,
                e.model_provider, e.model_raw, COALESCE(e.pricing_model_id, ''), s.archived,
                0, SUM(e.input_tokens), SUM(e.fresh_input_tokens),
                SUM(e.cached_input_tokens), SUM(e.output_tokens),
                SUM(e.reasoning_tokens), SUM(e.total_tokens),
                COALESCE(SUM(e.estimated_cost_microusd), 0),
                SUM(CASE WHEN e.estimated_cost_microusd IS NOT NULL THEN 1 ELSE 0 END),
                SUM(CASE WHEN e.estimated_cost_microusd IS NULL
                          AND NOT (LOWER(e.model_provider) = 'openai'
                                   AND LOWER(e.model_raw) = 'codex-auto-review')
                         THEN 1 ELSE 0 END),
                MAX(e.occurred_at_ms), SUM(e.cache_write_tokens), SUM(e.cache_write_1h_tokens), SUM(e.reported_cost_microusd), SUM(e.timed_output_tokens)
         FROM usage_events e JOIN sessions s ON s.id = e.session_id
         WHERE e.session_id = ?1 AND e.id > ?2 AND LOWER(TRIM(e.model_raw)) <> 'codex-auto-review'
         GROUP BY e.session_id, e.local_date, e.timezone_id, s.workspace_id,
                  e.model_provider, e.model_raw, e.pricing_model_id, s.archived
         ON CONFLICT(session_id, local_date, timezone_id, model_provider, model_raw, pricing_model_id, archived)
         DO UPDATE SET input_tokens=input_tokens+excluded.input_tokens,
            fresh_input_tokens=fresh_input_tokens+excluded.fresh_input_tokens,
            cached_input_tokens=cached_input_tokens+excluded.cached_input_tokens,
            output_tokens=output_tokens+excluded.output_tokens,
            reasoning_tokens=reasoning_tokens+excluded.reasoning_tokens,
            total_tokens=total_tokens+excluded.total_tokens,
            priced_cost_microusd=priced_cost_microusd+excluded.priced_cost_microusd,
            priced_event_count=priced_event_count+excluded.priced_event_count,
            unpriced_event_count=unpriced_event_count+excluded.unpriced_event_count,
            last_activity_at_ms=MAX(last_activity_at_ms,excluded.last_activity_at_ms),
            cache_write_tokens=cache_write_tokens+excluded.cache_write_tokens,
            cache_write_1h_tokens=cache_write_1h_tokens+excluded.cache_write_1h_tokens,
            reported_cost_microusd=CASE WHEN reported_cost_microusd IS NOT NULL OR excluded.reported_cost_microusd IS NOT NULL
                THEN COALESCE(reported_cost_microusd,0)+COALESCE(excluded.reported_cost_microusd,0) END,
            timed_output_tokens=CASE WHEN timed_output_tokens IS NOT NULL OR excluded.timed_output_tokens IS NOT NULL
                THEN COALESCE(timed_output_tokens,0)+COALESCE(excluded.timed_output_tokens,0) END",
        params![session_id,retained.map_or(0,|r|r.usage)],
    )?;

    let session_scope = transaction.query_row(
        "SELECT workspace_id, archived FROM sessions WHERE id = ?1",
        [session_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
    )?;
    let segments = {
        let mut statement = transaction.prepare(
            "SELECT started_at_ms, ended_at_ms, active_ms, model_provider,
                    model_raw, COALESCE(pricing_model_id, ''), exclude_from_tps
             FROM activity_segments
             WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'
             ORDER BY started_at_ms",
        )?;
        statement
            .query_map([session_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, bool>(6)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    for segment in segments {
        for piece in split_activity_segment(segment.0, segment.1, segment.2, timezone)? {
            transaction.execute(
                "INSERT INTO session_daily_usage (
                    session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                    workspace_id, model_provider, model_raw, pricing_model_id, archived,
                    active_ms, input_tokens, fresh_input_tokens, cached_input_tokens,
                    output_tokens, reasoning_tokens, total_tokens, priced_cost_microusd,
                    priced_event_count, unpriced_event_count, last_activity_at_ms, tps_excluded_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                           ?11, 0, 0, 0, 0, 0, 0, 0, 0, 0, ?12, ?13)
                 ON CONFLICT(session_id, local_date, timezone_id, model_provider,
                             model_raw, pricing_model_id, archived)
                 DO UPDATE SET active_ms = active_ms + excluded.active_ms,
                               tps_excluded_ms = tps_excluded_ms + excluded.tps_excluded_ms,
                               last_activity_at_ms = MAX(last_activity_at_ms, excluded.last_activity_at_ms)",
                params![
                    session_id,
                    piece.day.local_date,
                    piece.day.timezone_id,
                    piece.day.start_utc_ms,
                    piece.day.end_utc_ms,
                    session_scope.0,
                    segment.3,
                    segment.4,
                    segment.5,
                    session_scope.1,
                    piece.active_ms,
                    piece.ended_at_ms,
                    if segment.6 { piece.active_ms } else { 0 },
                ],
            )?;
        }
    }

    transaction.execute(
        "INSERT INTO session_daily_tool (
            session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
            workspace_id, archived, tool_name, category, operation_kind,
            call_count, last_activity_at_ms
         )
         SELECT e.session_id, e.local_date, e.timezone_id,
                MIN(e.day_start_utc_ms), MAX(e.day_end_utc_ms),
                s.workspace_id, s.archived, e.tool_name, e.category,
                e.operation_kind, COUNT(*), MAX(e.occurred_at_ms)
         FROM tool_events e JOIN sessions s ON s.id = e.session_id
         WHERE e.session_id = ?1 AND e.id > ?2
         GROUP BY e.session_id, e.local_date, e.timezone_id, s.workspace_id,
                  s.archived, e.tool_name, e.category, e.operation_kind
         ON CONFLICT DO UPDATE SET call_count=call_count+excluded.call_count,
            last_activity_at_ms=MAX(last_activity_at_ms,excluded.last_activity_at_ms)",
        params![session_id, retained.map_or(0, |r| r.tools)],
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
struct DayContext {
    local_date: String,
    timezone_id: String,
    start_utc_ms: i64,
    end_utc_ms: i64,
}

#[derive(Debug)]
struct ActivityPiece {
    day: DayContext,
    active_ms: i64,
    ended_at_ms: i64,
}

fn day_context(timestamp_ms: i64, timezone: Tz) -> AppResult<DayContext> {
    let utc = DateTime::<Utc>::from_timestamp_millis(timestamp_ms)
        .ok_or_else(|| AppError::new("invalid_timestamp", "时间戳超出支持范围"))?;
    day_context_for_date(utc.with_timezone(&timezone).date_naive(), timezone)
}

fn day_context_for_date(date: NaiveDate, timezone: Tz) -> AppResult<DayContext> {
    let next_date = date
        .succ_opt()
        .ok_or_else(|| AppError::new("invalid_date", "日期超出支持范围"))?;
    let start = resolve_day_start(date, timezone)?;
    let end = resolve_day_start(next_date, timezone)?;
    Ok(DayContext {
        local_date: date.format("%Y-%m-%d").to_string(),
        timezone_id: timezone.name().to_string(),
        start_utc_ms: start.with_timezone(&Utc).timestamp_millis(),
        end_utc_ms: end.with_timezone(&Utc).timestamp_millis(),
    })
}

fn resolve_day_start(date: NaiveDate, timezone: Tz) -> AppResult<DateTime<Tz>> {
    for minute in 0..=180_u32 {
        let time = NaiveTime::from_num_seconds_from_midnight_opt(minute * 60, 0)
            .ok_or_else(|| AppError::new("invalid_time", "本地时间无效"))?;
        match timezone.from_local_datetime(&date.and_time(time)) {
            LocalResult::Single(value) => return Ok(value),
            LocalResult::Ambiguous(first, second) => return Ok(min(first, second)),
            LocalResult::None => continue,
        }
    }
    Err(AppError::new("timezone_gap", "无法确定本地日期的 UTC 边界"))
}

fn split_activity_segment(
    started_at_ms: i64,
    ended_at_ms: i64,
    active_ms: i64,
    timezone: Tz,
) -> AppResult<Vec<ActivityPiece>> {
    if ended_at_ms <= started_at_ms {
        let day = day_context(started_at_ms, timezone)?;
        return Ok(vec![ActivityPiece {
            day,
            active_ms: active_ms.max(0),
            ended_at_ms,
        }]);
    }
    let total_span = ended_at_ms - started_at_ms;
    let mut cursor = started_at_ms;
    let mut allocated = 0_i64;
    let mut pieces = Vec::new();
    while cursor < ended_at_ms {
        let day = day_context(cursor, timezone)?;
        let piece_end = min(ended_at_ms, day.end_utc_ms);
        let piece_span = piece_end.saturating_sub(cursor);
        let is_last = piece_end >= ended_at_ms;
        let piece_active = if is_last {
            active_ms.saturating_sub(allocated)
        } else {
            active_ms.saturating_mul(piece_span) / total_span
        }
        .max(0);
        allocated = allocated.saturating_add(piece_active);
        pieces.push(ActivityPiece {
            day,
            active_ms: piece_active,
            ended_at_ms: piece_end,
        });
        cursor = piece_end;
    }
    Ok(pieces)
}

pub fn retention_cutoff_utc_ms(now_utc_ms: i64, retain_days: u64, timezone: Tz) -> AppResult<i64> {
    let utc = DateTime::<Utc>::from_timestamp_millis(now_utc_ms)
        .ok_or_else(|| AppError::new("invalid_timestamp", "时间戳超出支持范围"))?;
    let today = utc.with_timezone(&timezone).date_naive();
    let cutoff_date = today
        .checked_sub_days(Days::new(retain_days))
        .ok_or_else(|| AppError::new("invalid_date", "保留日期超出支持范围"))?;
    Ok(day_context_for_date(cutoff_date, timezone)?.start_utc_ms)
}

fn normalize_workspace_path(raw: &str) -> String {
    let replaced = if cfg!(windows) {
        raw.trim().replace('\\', "/")
    } else {
        raw.trim().to_string()
    };
    let mut normalized = String::with_capacity(replaced.len());
    let mut previous_slash = false;
    for character in replaced.chars() {
        let slash = character == '/';
        if slash && previous_slash && !normalized.is_empty() {
            continue;
        }
        normalized.push(character);
        previous_slash = slash;
    }
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    if normalized.is_empty() {
        "(unknown)".to_string()
    } else {
        normalized
    }
}

fn workspace_id(agent: &str, normalized_path: &str) -> String {
    let platform_identity = crate::platform::workspace_identity_path(normalized_path);
    let identity = if cfg!(windows) {
        platform_identity.to_ascii_lowercase()
    } else {
        platform_identity
    };
    let digest = blake3::hash(identity.as_bytes()).to_hex();
    let path_id = format!("workspace:{}", &digest[..24]);
    if agent == "codex" {
        path_id
    } else {
        format!("{agent}:{path_id}")
    }
}

fn synthetic_title(session_id: &str, timestamp_ms: Option<i64>) -> String {
    // External session namespaces are identity, not the visible short ID.
    let session_id = if ["claude:", "opencode:", "dsh:", "antigravity:"]
        .iter()
        .any(|prefix| session_id.starts_with(prefix))
    {
        session_id.rsplit(':').next().unwrap_or(session_id)
    } else {
        session_id
    };
    let date = timestamp_ms
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map_or_else(
            || "未知日期".to_string(),
            |value| value.format("%Y-%m-%d").to_string(),
        );
    let short_id: String = session_id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .take(8)
        .collect();
    format!("Session {date} · {short_id}")
}

fn source_kind_from_db(value: &str) -> SourceKind {
    match value {
        "archived_session" => SourceKind::ArchivedSession,
        "state_db" => SourceKind::StateDb,
        "logs_db" => SourceKind::LogsDb,
        _ => SourceKind::Session,
    }
}

fn option_min(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn option_max(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn u128_to_i64(value: u128) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn nonnegative_u64(value: i64) -> u64 {
    u64::try_from(value.max(0)).unwrap_or(0)
}

fn nonnegative_u128(value: i64) -> u128 {
    u128::try_from(value.max(0)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use chrono::TimeZone;
    use rusqlite::Connection;
    use serde_json::{Value, json};

    use super::*;
    use crate::source::{CodexSource, FsCodexSource};

    fn json_line(value: Value) -> String {
        serde_json::to_string(&value).unwrap()
    }

    #[test]
    fn first_token_latency_survives_restart_replay_archival_and_retention() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let source_path = sessions.join("rollout-latency.jsonl");
        let prefix = [
            json!({"timestamp":"2026-07-11T03:59:55Z","type":"session_meta","payload":{"id":"latency","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-11T03:59:55Z","type":"event_msg","payload":{"type":"task_started","turn_id":"first"}}),
            json!({"timestamp":"2026-07-11T03:59:55Z","type":"turn_context","payload":{"turn_id":"first","model":"gpt-5.6-sol"}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n") + "\n";
        std::fs::write(&source_path, prefix).unwrap();
        let database = tempfile::tempdir().unwrap();
        let database_path = database.path().join("usage.sqlite3");
        let source = FsCodexSource::new(codex.path());
        let timezone = chrono_tz::America::New_York;
        let sync = |store: &UsageStore| {
            for change in source
                .plan(&store.source_checkpoints().unwrap())
                .unwrap()
                .changes
            {
                store
                    .apply_source_change(
                        &source,
                        &change,
                        &PricingCatalog::default(),
                        timezone,
                        30 * 60 * 1000,
                        &AtomicBool::new(false),
                    )
                    .unwrap();
            }
        };
        let store = UsageStore::open(&database_path).unwrap();
        sync(&store);
        let query = crate::query::UsageQuery::new(Arc::new(store.clone()), timezone);
        assert_eq!(
            query
                .session_detail("latency")
                .unwrap()
                .session
                .first_token_latency_sample_count,
            0
        );
        drop(query);
        drop(store);
        let store = UsageStore::open(&database_path).unwrap();
        assert_eq!(
            store.source_checkpoints().unwrap()[0]
                .cursor
                .first_token_context
                .model_raw
                .as_deref(),
            Some("gpt-5.6-sol")
        );
        let secret = "TTFT_PRIVATE_REPLY_9f1b";
        let suffix = [
            json!({"timestamp":"2026-07-11T04:00:01.125Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"first","time_to_first_token_ms":1000,"last_agent_message":secret}}),
            json!({"timestamp":"2026-07-11T04:00:01.125Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"first","time_to_first_token_ms":9999}}),
            json!({"timestamp":"2026-07-11T04:00:02Z","type":"event_msg","payload":{"type":"task_started","turn_id":"second"}}),
            json!({"timestamp":"2026-07-11T04:00:02Z","type":"turn_context","payload":{"turn_id":"second","model":"gpt-5.6-terra"}}),
            json!({"timestamp":"2026-07-11T04:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"output_tokens":20}}}}),
            json!({"timestamp":"2026-07-11T04:00:04Z","type":"event_msg","payload":{"type":"task_completed","turn_id":"second","time_to_first_token_ms":3000}}),
            json!({"timestamp":"2026-07-11T04:00:05Z","type":"event_msg","payload":{"type":"task_complete","time_to_first_token_ms":0}}),
            json!({"timestamp":"2026-07-11T04:00:06Z","type":"event_msg","payload":{"type":"task_complete","time_to_first_token_ms":120}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n") + "\n";
        OpenOptions::new()
            .append(true)
            .open(&source_path)
            .unwrap()
            .write_all(suffix.as_bytes())
            .unwrap();
        sync(&store);
        sync(&store);
        let check = || {
            let query = crate::query::UsageQuery::new(Arc::new(store.clone()), timezone);
            let session = query.session_detail("latency").unwrap().session;
            assert_eq!(session.first_token_latency_sample_count, 4);
            assert_eq!(session.average_first_token_latency_ms, Some(1030.0));
            store.with_reader(|connection| {
                let (count, min_date, max_date): (i64, String, String) = connection.query_row(
                    "SELECT COUNT(*), MIN(local_date), MAX(local_date) FROM session_turn_latencies", [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                assert_eq!((count, min_date.as_str(), max_date.as_str()), (4, "2026-07-11", "2026-07-11"));
                Ok(())
            }).unwrap();
        };
        check();
        store
            .rebuild_session_derived("latency", timezone, 30 * 60 * 1000)
            .unwrap();
        let mut checkpoints = store.source_checkpoints().unwrap();
        checkpoints[0].parser_version = PARSER_VERSION - 1;
        let replay = source.plan(&checkpoints).unwrap().changes.remove(0);
        assert_eq!(replay.action, ChangeAction::Replay);
        store
            .apply_source_change(
                &source,
                &replay,
                &PricingCatalog::default(),
                timezone,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        check();
        let now = Utc
            .with_ymd_and_hms(2026, 11, 1, 0, 0, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(
            store
                .rebuild_rollups_and_prune(now, 90, timezone)
                .unwrap()
                .usage_events_deleted,
            1
        );
        check();
        let archived = codex.path().join("archived_sessions");
        std::fs::create_dir_all(&archived).unwrap();
        let archived_path = archived.join("rollout-latency.jsonl");
        std::fs::rename(&source_path, &archived_path).unwrap();
        sync(&store);
        check();
        let query = crate::query::UsageQuery::new(Arc::new(store.clone()), timezone);
        assert!(query.session_detail("latency").unwrap().session.archived);
        let original = std::fs::read(&archived_path).unwrap();
        for path in [
            database_path.clone(),
            database_path.with_file_name("usage.sqlite3-wal"),
        ] {
            if path.exists() {
                assert!(!String::from_utf8_lossy(&std::fs::read(path).unwrap()).contains(secret));
            }
        }
        store.clear_analysis().unwrap();
        store
            .with_reader(|connection| {
                assert_eq!(
                    connection.query_row(
                        "SELECT COUNT(*) FROM session_turn_latencies",
                        [],
                        |row| row.get::<_, i64>(0)
                    )?,
                    0
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(std::fs::read(&archived_path).unwrap(), original);
    }

    #[test]
    fn open_turn_tps_survives_restart_replay_and_user_wait_then_uses_final_timing() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        let source_path = sessions.join("rollout-open-turn.jsonl");
        let prefix = [
            json!({"timestamp":"2026-07-10T23:59:40Z","type":"session_meta","payload":{"id":"open-turn","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T23:59:40Z","type":"turn_context","payload":{"model":"gpt-5.6-sol"}}),
            json!({"timestamp":"2026-07-10T23:59:40Z","type":"event_msg","payload":{"type":"task_started","turn_id":"first"}}),
            json!({"timestamp":"2026-07-10T23:59:50Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":100}}}}),
            json!({"timestamp":"2026-07-10T23:59:50Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"first","duration_ms":10000}}),
            json!({"timestamp":"2026-07-10T23:59:55Z","type":"event_msg","payload":{"type":"task_started","turn_id":"second"}}),
            json!({"timestamp":"2026-07-11T00:00:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200,"output_tokens":200}}}}),
            json!({"timestamp":"2026-07-11T00:00:05Z","type":"response_item","payload":{"type":"function_call","name":"request_user_input","call_id":"question","arguments":"PRIVATE_QUESTION"}}),
            json!({"timestamp":"2026-07-11T00:00:15Z","type":"event_msg","payload":{"type":"agent_message","message":"PRIVATE_PROGRESS"}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n") + "\n";
        std::fs::write(&source_path, prefix).unwrap();
        let database = tempfile::tempdir().unwrap();
        let database_path = database.path().join("usage.sqlite3");
        let source = FsCodexSource::new(codex.path());
        let store = UsageStore::open(&database_path).unwrap();
        store
            .apply_source_change(
                &source,
                &source.plan(&[]).unwrap().changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        let request: crate::query::ListQuery =
            serde_json::from_value(json!({"filters":{"range":{"preset":"all"}}})).unwrap();
        {
            let query = crate::query::UsageQuery::new(Arc::new(store.clone()), chrono_tz::UTC);
            let session = query.session_detail("open-turn").unwrap().session;
            assert_eq!(session.output_tokens, 200);
            assert_eq!(session.active_ms, 20000);
            assert_eq!(session.tokens_per_second, Some(10.0));
            assert!(session.active_is_estimate);
            assert_eq!(
                query.sessions(&request).unwrap().items[0].tokens_per_second,
                Some(10.0)
            );
            assert_eq!(
                query.models(&request).unwrap().items[0].average_tokens_per_second,
                Some(10.0)
            );
            store.with_reader(|connection| {
                let mut statement = connection.prepare(
                    "SELECT local_date, active_ms FROM session_daily_usage WHERE session_id = 'open-turn' ORDER BY local_date",
                )?;
                let daily = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                assert_eq!(daily, vec![("2026-07-10".into(), 15000), ("2026-07-11".into(), 5000)]);
                Ok(())
            }).unwrap();
        }
        drop(store);
        let store = UsageStore::open(&database_path).unwrap();
        // A derived rebuild must recover the open turn solely from its checkpoint.
        store
            .rebuild_session_derived("open-turn", chrono_tz::UTC, 30 * 60 * 1000)
            .unwrap();
        store
            .with_writer(|transaction| {
                transaction.execute(
                    "UPDATE source_files SET parser_version = ?1",
                    [PARSER_VERSION - 1],
                )?;
                transaction.execute(
                    "UPDATE sessions SET active_ms = 10000 WHERE id = 'open-turn'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let upgrade = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        assert_eq!(upgrade.changes[0].action, ChangeAction::Replay);
        store
            .apply_source_change(
                &source,
                &upgrade.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        let query = crate::query::UsageQuery::new(Arc::new(store.clone()), chrono_tz::UTC);
        assert_eq!(
            query.session_detail("open-turn").unwrap().session.active_ms,
            20000
        );
        let suffix = [
            json!({"timestamp":"2026-07-11T00:00:25Z","type":"response_item","payload":{"type":"function_call_output","call_id":"question","output":"PRIVATE_ANSWER"}}),
            json!({"timestamp":"2026-07-11T00:00:35Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":300,"output_tokens":300}}}}),
            json!({"timestamp":"2026-07-11T00:00:35Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"second","duration_ms":40000}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n") + "\n";
        OpenOptions::new()
            .append(true)
            .open(&source_path)
            .unwrap()
            .write_all(suffix.as_bytes())
            .unwrap();
        let append = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        assert_eq!(append.changes[0].action, ChangeAction::Append);
        store
            .apply_source_change(
                &source,
                &append.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        let session = query.session_detail("open-turn").unwrap().session;
        assert_eq!(session.output_tokens, 300);
        assert_eq!(session.active_ms, 30000);
        assert_eq!(session.tokens_per_second, Some(10.0));
        assert!(!session.active_is_estimate);
        assert_eq!(
            query.models(&request).unwrap().items[0].average_tokens_per_second,
            Some(10.0)
        );
        store
            .with_reader(|connection| {
                let count: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM activity_segments WHERE method = 'span_estimate'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(count, 0);
                let timing: String = connection.query_row(
                    "SELECT user_wait_timing_json FROM source_files",
                    [],
                    |row| row.get(0),
                )?;
                assert!(!timing.contains("PRIVATE_"));
                Ok(())
            })
            .unwrap();
        store
            .rebuild_rollups_and_prune(
                Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0)
                    .unwrap()
                    .timestamp_millis(),
                90,
                chrono_tz::UTC,
            )
            .unwrap();
        assert_eq!(
            query
                .session_detail("open-turn")
                .unwrap()
                .retained_event_count,
            0
        );
        assert_eq!(
            query.models(&request).unwrap().items[0].average_tokens_per_second,
            Some(10.0)
        );
    }

    #[test]
    fn first_open_turn_timing_replaces_snapshots_without_idle_double_counting() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let source_path = sessions.join("rollout-first-open.jsonl");
        let prefix = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"first-open","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"turn_context","payload":{"model":"gpt-5.6-sol"}}),
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
            json!({"timestamp":"2026-07-10T01:00:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":50,"output_tokens":50}}}}),
            json!({"timestamp":"2026-07-10T01:00:10Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":100}}}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n") + "\n";
        std::fs::write(&source_path, prefix).unwrap();
        let source = FsCodexSource::new(codex.path());
        let store = UsageStore::open_in_memory().unwrap();
        store
            .apply_source_change(
                &source,
                &source.plan(&[]).unwrap().changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        let query = crate::query::UsageQuery::new(Arc::new(store.clone()), chrono_tz::UTC);
        let session = query.session_detail("first-open").unwrap().session;
        assert_eq!(session.active_ms, 10000);
        assert_eq!(session.active_method, "span_estimate");
        assert_eq!(session.tokens_per_second, Some(10.0));
        for _ in 0..2 {
            store
                .rebuild_session_derived("first-open", chrono_tz::UTC, 30 * 60 * 1000)
                .unwrap();
            assert_eq!(
                query
                    .session_detail("first-open")
                    .unwrap()
                    .session
                    .active_ms,
                10000
            );
        }
        OpenOptions::new().append(true).open(&source_path).unwrap().write_all(
            (json_line(json!({"timestamp":"2026-07-10T01:00:20Z","type":"event_msg","payload":{"type":"agent_message"}})) + "\n").as_bytes(),
        ).unwrap();
        let append = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        store
            .apply_source_change(
                &source,
                &append.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        let session = query.session_detail("first-open").unwrap().session;
        assert_eq!(session.active_ms, 20000);
        // Appending progress alone cannot slow an already measured response.
        assert_eq!(session.tokens_per_second, Some(10.0));
        assert_eq!(session.tps_timing.duration_ms, 10000);
    }

    #[test]
    fn user_wait_checkpoint_survives_restart_and_corrects_daily_tps_and_history() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        let source_path = sessions.join("rollout-user-wait.jsonl");
        let prefix = [
            json!({"timestamp":"2026-07-10T23:59:50Z","type":"session_meta","payload":{"id":"wait-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T23:59:50Z","type":"turn_context","payload":{"model":"gpt-5.6-sol"}}),
            json!({"timestamp":"2026-07-10T23:59:50Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
            json!({"timestamp":"2026-07-10T23:59:55Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":100,"reasoning_output_tokens":20}}}}),
            json!({"timestamp":"2026-07-10T23:59:55Z","type":"response_item","payload":{"type":"function_call","name":"request_user_input","call_id":"question","arguments":"PRIVATE_QUESTION"}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n") + "\n";
        std::fs::write(&source_path, prefix).unwrap();
        let db = tempfile::tempdir().unwrap();
        let db_path = db.path().join("usage.sqlite3");
        let source = FsCodexSource::new(codex.path());
        let store = UsageStore::open(&db_path).unwrap();
        store
            .apply_source_change(
                &source,
                &source.plan(&[]).unwrap().changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        drop(store);
        let store = UsageStore::open(&db_path).unwrap();
        let suffix = [
            json!({"timestamp":"2026-07-11T00:10:00Z","type":"response_item","payload":{"type":"function_call_output","call_id":"question","output":"PRIVATE_ANSWER"}}),
            json!({"timestamp":"2026-07-11T00:10:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200,"output_tokens":200,"reasoning_output_tokens":40}}}}),
            json!({"timestamp":"2026-07-11T00:10:05Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn","duration_ms":615000}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n") + "\n";
        OpenOptions::new()
            .append(true)
            .open(&source_path)
            .unwrap()
            .write_all(suffix.as_bytes())
            .unwrap();
        let plan = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        assert_eq!(plan.changes[0].action, ChangeAction::Append);
        store
            .apply_source_change(
                &source,
                &plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        store.with_reader(|connection| {
            let active: i64 = connection.query_row("SELECT active_ms FROM sessions WHERE id = 'wait-session'", [], |row| row.get(0))?;
            assert_eq!(active, 10_000);
            let mut statement = connection.prepare("SELECT local_date, active_ms FROM session_daily_usage WHERE session_id = 'wait-session' ORDER BY local_date")?;
            let daily = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
            assert_eq!(daily, vec![("2026-07-10".into(), 5000), ("2026-07-11".into(), 5000)]);
            let timing: String = connection.query_row("SELECT user_wait_timing_json FROM source_files", [], |row| row.get(0))?;
            assert!(!timing.contains("PRIVATE_"));
            Ok(())
        }).unwrap();
        let query = crate::query::UsageQuery::new(Arc::new(store.clone()), chrono_tz::UTC);
        let mut request: crate::query::ListQuery = serde_json::from_value(
            json!({"filters":{"range":{"preset":"all"},"model":"gpt-5.6-sol"}}),
        )
        .unwrap();
        assert_eq!(
            query.sessions(&request).unwrap().items[0].tokens_per_second,
            Some(20.0)
        );
        assert_eq!(
            query
                .session_detail("wait-session")
                .unwrap()
                .session
                .tokens_per_second,
            Some(20.0)
        );
        assert_eq!(
            query.models(&request).unwrap().items[0].average_tokens_per_second,
            Some(20.0)
        );
        request.filters.range = serde_json::from_value(json!({"preset":"custom","startMs":Utc.with_ymd_and_hms(2026,7,11,0,0,0).unwrap().timestamp_millis(),"endMs":Utc.with_ymd_and_hms(2026,7,12,0,0,0).unwrap().timestamp_millis()})).unwrap();
        assert_eq!(
            query.models(&request).unwrap().items[0].average_tokens_per_second,
            Some(20.0)
        );
        store
            .with_writer(|transaction| {
                transaction.execute(
                    "UPDATE source_files SET parser_version = ?1",
                    [PARSER_VERSION - 1],
                )?;
                transaction.execute(
                    "UPDATE sessions SET active_ms = 615000 WHERE id = 'wait-session'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let upgrade = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        assert_eq!(upgrade.changes[0].action, ChangeAction::Replay);
        store
            .apply_source_change(
                &source,
                &upgrade.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(
            query
                .session_detail("wait-session")
                .unwrap()
                .session
                .tokens_per_second,
            Some(20.0)
        );
        assert_eq!(
            store.source_checkpoints().unwrap()[0]
                .cursor
                .user_wait_timing
                .excluded_intervals()
                .len(),
            1
        );
        store
            .with_writer(|transaction| {
                transaction.execute("DELETE FROM usage_events", [])?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            query
                .session_detail("wait-session")
                .unwrap()
                .retained_event_count,
            0
        );
        assert_eq!(
            query.models(&request).unwrap().items[0].average_tokens_per_second,
            Some(20.0)
        );
    }

    #[test]
    fn legacy_estimates_preserve_other_source_waits_and_replace_replayed_timing() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        let input = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"legacy-wait","cwd":"C:/workspace/demo","model_provider":"openai","model":"gpt-5.6-sol"}}),
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":100}}}}),
            json!({"timestamp":"2026-07-10T01:00:10Z","type":"response_item","payload":{"type":"function_call","name":"request_user_input","call_id":"question"}}),
            json!({"timestamp":"2026-07-10T01:01:30Z","type":"response_item","payload":{"type":"function_call_output","call_id":"question","output":"PRIVATE_ANSWER"}}),
            json!({"timestamp":"2026-07-10T01:01:40Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200,"output_tokens":200}}}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n") + "\n";
        let original_path = sessions.join("rollout-legacy-wait.jsonl");
        std::fs::write(&original_path, &input).unwrap();
        let store = UsageStore::open_in_memory().unwrap();
        let source = FsCodexSource::new(codex.path());
        store
            .apply_source_change(
                &source,
                &source.plan(&[]).unwrap().changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        store
            .rebuild_session_derived("legacy-wait", chrono_tz::UTC, 30 * 60 * 1000)
            .unwrap();
        store.with_reader(|connection| {
            let summary: (i64, String, i64) = connection.query_row("SELECT active_ms, active_method, active_is_estimate FROM sessions WHERE id = 'legacy-wait'", [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
            assert_eq!(summary, (20_000, "idle_estimate".into(), 1));
            Ok(())
        }).unwrap();
        let continuation = [
            json!({"timestamp":"2026-07-10T01:01:50Z","type":"session_meta","payload":{"id":"legacy-wait","cwd":"C:/workspace/demo","model_provider":"openai","model":"gpt-5.6-sol"}}),
            json!({"timestamp":"2026-07-10T01:01:50Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":20,"output_tokens":20}}}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n") + "\n";
        std::fs::write(sessions.join("rollout-continuation.jsonl"), continuation).unwrap();
        let plan = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        assert_eq!(plan.changes.len(), 1);
        store
            .apply_source_change(
                &source,
                &plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        store
            .with_reader(|connection| {
                let active: i64 = connection.query_row(
                    "SELECT active_ms FROM sessions WHERE id = 'legacy-wait'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(active, 30_000);
                Ok(())
            })
            .unwrap();
        // Replacing the first log must discard its old waits without losing the continuation.
        let corrected = input
            .lines()
            .filter(|line| !line.contains("\"type\":\"response_item\""))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&original_path, corrected).unwrap();
        let replay = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        assert_eq!(replay.changes.len(), 1);
        assert_eq!(replay.changes[0].action, ChangeAction::Replay);
        store
            .apply_source_change(
                &source,
                &replay.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        store
            .with_reader(|connection| {
                let summary: (i64, i64) = connection.query_row(
                    "SELECT active_ms, output_tokens FROM sessions WHERE id = 'legacy-wait'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!(summary, (110_000, 220));
                Ok(())
            })
            .unwrap();
    }

    fn synthetic_session(sensitive: &str) -> String {
        [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"thread-integration","cwd":"C:\\workspace\\demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"turn_context","payload":{"model":"gpt-5.6-sol"}}),
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1","started_at":"2026-07-10T01:00:02Z"}}),
            json!({"timestamp":"2026-07-10T01:00:03Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":format!("await tools.shell_command({{command: 'Get-Content {sensitive}'}}); await tools.apply_patch('{sensitive}');")}}),
            json!({"timestamp":"2026-07-10T01:00:04Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}}),
            json!({"timestamp":"2026-07-10T01:00:09Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":"2026-07-10T01:00:09Z","duration_ms":7000,"last_agent_message":sensitive}}),
        ]
        .into_iter()
        .map(json_line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n"
    }

    fn session_with_model_usage(model: &str, input: u64, cached: u64, output: u64) -> String {
        [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"shared-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"model":model,"total_token_usage":{"input_tokens":input,"cached_input_tokens":cached,"output_tokens":output,"reasoning_output_tokens":0}}}}),
        ]
        .into_iter()
        .map(json_line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n"
    }

    #[test]
    fn day_boundaries_follow_dst_instead_of_assuming_24_hours() {
        let timezone: Tz = "America/New_York".parse().unwrap();
        let spring =
            day_context_for_date(NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(), timezone).unwrap();
        let fall =
            day_context_for_date(NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(), timezone).unwrap();
        assert_eq!(spring.end_utc_ms - spring.start_utc_ms, 23 * 60 * 60 * 1000);
        assert_eq!(fall.end_utc_ms - fall.start_utc_ms, 25 * 60 * 60 * 1000);
    }

    #[test]
    fn retention_cutoff_is_local_midnight() {
        let timezone: Tz = "Asia/Shanghai".parse().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap();
        let cutoff = retention_cutoff_utc_ms(now.timestamp_millis(), 90, timezone).unwrap();
        let local = DateTime::<Utc>::from_timestamp_millis(cutoff)
            .unwrap()
            .with_timezone(&timezone);
        assert_eq!(
            local.date_naive(),
            NaiveDate::from_ymd_opt(2026, 4, 11).unwrap()
        );
        assert_eq!(local.time(), NaiveTime::MIN);
    }

    #[test]
    fn workspace_normalization_preserves_readable_posix_unicode_and_spaces() {
        assert_eq!(
            normalize_workspace_path(" /Users/高帅/Project With Spaces/Δelta/ "),
            "/Users/高帅/Project With Spaces/Δelta"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_workspace_identity_remains_case_insensitive() {
        assert_eq!(normalize_workspace_path(r"C:\work\repo\\"), "C:/work/repo");
        assert_eq!(
            workspace_id("codex", r"C:/work/repo"),
            workspace_id("codex", r"c:/WORK/repo")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_missing_workspace_identity_is_case_conservative() {
        assert_eq!(
            normalize_workspace_path(r"/Users/test/Project\WithBackslash"),
            r"/Users/test/Project\WithBackslash"
        );
        assert_ne!(
            workspace_id("codex", "/Volumes/Missing/Project"),
            workspace_id("codex", "/Volumes/Missing/project")
        );
    }

    #[test]
    fn synthetic_title_never_contains_source_title_or_prompt() {
        let title = synthetic_title("thread-sensitive-id", Some(0));
        assert_eq!(title, "Session 1970-01-01 · threadse");
        assert!(!title.contains("prompt"));
    }

    #[test]
    fn replay_with_no_usage_records_creates_a_checkpoint_without_a_phantom_session() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("rollout-metadata-pending.jsonl"),
            "{\"timestamp\":\"2026-07-10T01:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\"}}\n",
        )
        .unwrap();

        let store = UsageStore::open_in_memory().unwrap();
        let source = FsCodexSource::new(codex.path());
        let plan = source.plan(&[]).unwrap();
        let result = store
            .apply_source_change(
                &source,
                &plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(result.records_written, 0);
        store
            .with_reader(|connection| {
                let session_count: i64 =
                    connection.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
                let status: String =
                    connection
                        .query_row("SELECT status FROM source_files", [], |row| row.get(0))?;
                assert_eq!(session_count, 0);
                assert_eq!(status, "ready");
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn auto_review_records_are_not_written_to_usage_activity_or_tool_statistics() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        let content = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"auto-review","cwd":"C:/workspace/demo","model_provider":"codex_local_access"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"turn_context","payload":{"model":"codex-auto-review"}}),
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}),
            json!({"timestamp":"2026-07-10T01:00:03Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"ignored"}}),
            json!({"timestamp":"2026-07-10T01:00:04Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":10,"reasoning_output_tokens":2}}}}),
            json!({"timestamp":"2026-07-10T01:00:09Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","duration_ms":7000}}),
        ]
        .into_iter()
        .map(json_line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        std::fs::write(sessions.join("rollout-auto-review.jsonl"), content).unwrap();

        let store = UsageStore::open_in_memory().unwrap();
        let source = FsCodexSource::new(codex.path());
        let plan = source.plan(&[]).unwrap();
        store
            .apply_source_change(
                &source,
                &plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();

        store
            .with_reader(|connection| {
                for table in [
                    "usage_events",
                    "activity_segments",
                    "tool_events",
                    "session_daily_usage",
                    "session_daily_tool",
                ] {
                    let count: i64 = connection.query_row(
                        &format!("SELECT COUNT(*) FROM {table}"),
                        [],
                        |row| row.get(0),
                    )?;
                    assert_eq!(count, 0, "{table} should not contain auto-review data");
                }
                let provider: String = connection.query_row(
                    "SELECT model_provider FROM sessions WHERE id = 'auto-review'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(provider, "custom");
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn model_segments_match_event_models_when_a_session_spans_multiple_sources() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("rollout-sol.jsonl"),
            session_with_model_usage("gpt-5.6-sol", 100, 40, 20),
        )
        .unwrap();
        std::fs::write(
            sessions.join("rollout-terra.jsonl"),
            session_with_model_usage("gpt-5.6-terra", 200, 50, 60),
        )
        .unwrap();

        let store = UsageStore::open_in_memory().unwrap();
        let source = FsCodexSource::new(codex.path());
        for change in source.plan(&[]).unwrap().changes {
            store
                .apply_source_change(
                    &source,
                    &change,
                    &PricingCatalog::default(),
                    chrono_tz::UTC,
                    30 * 60 * 1000,
                    &AtomicBool::new(false),
                )
                .unwrap();
        }

        store
            .with_reader(|connection| {
                let models: Vec<(String, i64, i64, i64, i64)> = connection
                    .prepare(
                        "SELECT model_raw, SUM(input_tokens), SUM(cached_input_tokens),
                                SUM(output_tokens), SUM(reasoning_tokens)
                         FROM session_model_segments
                         WHERE session_id = 'shared-session'
                         GROUP BY model_raw ORDER BY model_raw",
                    )?
                    .query_map([], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })?
                    .collect::<Result<_, _>>()?;
                assert_eq!(
                    models,
                    vec![
                        ("gpt-5.6-sol".to_string(), 100, 40, 20, 0),
                        ("gpt-5.6-terra".to_string(), 200, 50, 60, 0),
                    ]
                );
                let mismatches: i64 = connection.query_row(
                    "WITH event_totals AS (
                         SELECT model_raw, SUM(total_tokens) AS tokens
                         FROM usage_events WHERE session_id = 'shared-session'
                         GROUP BY model_raw
                     ), segment_totals AS (
                         SELECT model_raw, SUM(input_tokens + output_tokens) AS tokens
                         FROM session_model_segments WHERE session_id = 'shared-session'
                         GROUP BY model_raw
                     )
                     SELECT COUNT(*) FROM event_totals e
                     LEFT JOIN segment_totals s USING (model_raw)
                     WHERE e.tokens <> COALESCE(s.tokens, 0)",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(mismatches, 0);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn repair_keeps_shared_session_history_after_event_retention() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        for (name, model, input, output) in [
            ("sol", "gpt-5.6-sol", 100, 20),
            ("terra", "gpt-5.6-terra", 200, 60),
        ] {
            std::fs::write(
                sessions.join(format!("rollout-{name}.jsonl")),
                session_with_model_usage(model, input, 0, output),
            )
            .unwrap();
        }
        let store = UsageStore::open_in_memory().unwrap();
        let source = FsCodexSource::new(codex.path());
        let plan = source.plan(&[]).unwrap();
        for change in &plan.changes {
            store
                .apply_source_change(
                    &source,
                    change,
                    &PricingCatalog::default(),
                    chrono_tz::UTC,
                    30 * 60 * 1000,
                    &AtomicBool::new(false),
                )
                .unwrap();
        }
        store
            .rebuild_rollups_and_prune(
                Utc::now().timestamp_millis() + 200 * 86_400_000,
                90,
                chrono_tz::UTC,
            )
            .unwrap();
        assert_eq!(
            store
                .ensure_repairable_source(&plan.changes[0])
                .unwrap_err()
                .code,
            "repair_history_unavailable"
        );
        store
            .with_reader(|connection| {
                let tokens: i64 = connection.query_row(
                    "SELECT total_tokens FROM sessions WHERE id='shared-session'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(tokens, 380);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn embedded_parent_transcript_does_not_duplicate_usage_or_reassign_source_owner() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        let parent = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"parent-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}}),
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":150,"cached_input_tokens":70,"output_tokens":30,"reasoning_output_tokens":8}}}}),
        ]
        .into_iter()
        .map(json_line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        let child_snapshot = [
            json!({"timestamp":"2026-07-10T02:00:00Z","type":"session_meta","payload":{"id":"child-session","session_id":"parent-session","forked_from_id":"parent-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T02:00:00Z","type":"session_meta","payload":{"id":"parent-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T02:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}}),
            json!({"timestamp":"2026-07-10T02:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":150,"cached_input_tokens":70,"output_tokens":30,"reasoning_output_tokens":8}}}}),
            json!({"timestamp":"2026-07-10T02:00:03Z","type":"session_meta","payload":{"id":"child-session","session_id":"parent-session","forked_from_id":"parent-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T02:00:04Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}}),
        ]
        .into_iter()
        .map(json_line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        std::fs::write(sessions.join("rollout-parent.jsonl"), parent).unwrap();
        std::fs::write(sessions.join("rollout-child.jsonl"), child_snapshot).unwrap();

        let store = UsageStore::open_in_memory().unwrap();
        let source = FsCodexSource::new(codex.path());
        for change in source.plan(&[]).unwrap().changes {
            store
                .apply_source_change(
                    &source,
                    &change,
                    &PricingCatalog::default(),
                    chrono_tz::UTC,
                    30 * 60 * 1000,
                    &AtomicBool::new(false),
                )
                .unwrap();
        }

        store
            .with_reader(|connection| {
                let totals: Vec<(String, i64)> = connection
                    .prepare(
                        "SELECT id, total_tokens FROM sessions
                         WHERE id IN ('parent-session', 'child-session') ORDER BY id",
                    )?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                assert_eq!(
                    totals,
                    vec![
                        ("child-session".to_string(), 120),
                        ("parent-session".to_string(), 180),
                    ]
                );
                let events: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM usage_events",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(events, 3);
                let child_owner: String = connection.query_row(
                    "SELECT session_id FROM source_files WHERE relative_path LIKE '%rollout-child.jsonl'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(child_owner, "child-session");
                let child_offsets: (i64, i64, i64) = connection.query_row(
                    "SELECT file_size, safe_offset, contains_embedded_history
                     FROM source_files WHERE relative_path LIKE '%rollout-child.jsonl'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                assert_eq!(child_offsets.0, child_offsets.1);
                assert_eq!(child_offsets.2, 0);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn replaying_a_misattributed_fork_rebuilds_its_former_parent_summary() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        let parent = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"parent-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}}),
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":150,"cached_input_tokens":70,"output_tokens":30,"reasoning_output_tokens":8}}}}),
        ]
        .into_iter()
        .map(json_line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        let child_snapshot = [
            json!({"timestamp":"2026-07-10T02:00:00Z","type":"session_meta","payload":{"id":"child-session","session_id":"parent-session","forked_from_id":"parent-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T02:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}}),
            json!({"timestamp":"2026-07-10T02:00:02Z","type":"session_meta","payload":{"id":"parent-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T02:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}}),
            json!({"timestamp":"2026-07-10T02:00:04Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":150,"cached_input_tokens":70,"output_tokens":30,"reasoning_output_tokens":8}}}}),
        ]
        .into_iter()
        .map(json_line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        std::fs::write(sessions.join("rollout-parent.jsonl"), parent).unwrap();
        std::fs::write(sessions.join("rollout-child.jsonl"), child_snapshot).unwrap();

        let store = UsageStore::open_in_memory().unwrap();
        let source = FsCodexSource::new(codex.path());
        for change in source.plan(&[]).unwrap().changes {
            store
                .apply_source_change(
                    &source,
                    &change,
                    &PricingCatalog::default(),
                    chrono_tz::UTC,
                    30 * 60 * 1000,
                    &AtomicBool::new(false),
                )
                .unwrap();
        }

        // Emulate the v3 checkpoint and rows written before fork ownership was
        // distinguished from the embedded parent session_id.
        store
            .with_writer(|transaction| {
                let source_file_id: i64 = transaction.query_row(
                    "SELECT id FROM source_files WHERE relative_path LIKE '%rollout-child.jsonl'",
                    [],
                    |row| row.get(0),
                )?;
                transaction.execute(
                    "UPDATE usage_events SET session_id = 'parent-session'
                     WHERE source_file_id = ?1",
                    [source_file_id],
                )?;
                transaction.execute(
                    "UPDATE source_files
                     SET session_id = 'parent-session', parser_version = 3,
                         contains_embedded_history = 0
                     WHERE id = ?1",
                    [source_file_id],
                )?;
                Ok(())
            })
            .unwrap();
        store
            .rebuild_session_derived("parent-session", chrono_tz::UTC, 30 * 60 * 1000)
            .unwrap();
        let corrupted_total: i64 = store
            .with_reader(|connection| {
                connection
                    .query_row(
                        "SELECT total_tokens FROM sessions WHERE id = 'parent-session'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(AppError::from)
            })
            .unwrap();
        assert_eq!(corrupted_total, 300);

        let replay = source
            .plan(&store.source_checkpoints().unwrap())
            .unwrap()
            .changes
            .into_iter()
            .find(|change| change.relative_path().ends_with("rollout-child.jsonl"))
            .unwrap();
        assert_eq!(replay.action(), ChangeAction::Replay);
        let result = store
            .apply_source_change(
                &source,
                &replay,
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(
            result.displaced_session_id.as_deref(),
            Some("parent-session")
        );
        store
            .rebuild_session_derived("parent-session", chrono_tz::UTC, 30 * 60 * 1000)
            .unwrap();

        store
            .with_reader(|connection| {
                let totals: Vec<(String, i64)> = connection
                    .prepare(
                        "SELECT id, total_tokens FROM sessions
                         WHERE id IN ('parent-session', 'child-session') ORDER BY id",
                    )?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                assert_eq!(
                    totals,
                    vec![
                        ("child-session".to_string(), 120),
                        ("parent-session".to_string(), 180),
                    ]
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn parser_upgrade_replays_normal_source_and_rebuilds_stale_derived_totals() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        let content = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"replay-summary","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}}),
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":150,"cached_input_tokens":60,"output_tokens":30,"reasoning_output_tokens":8}}}}),
        ]
        .into_iter()
        .map(json_line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        std::fs::write(sessions.join("rollout-replay-summary.jsonl"), content).unwrap();

        let store = UsageStore::open_in_memory().unwrap();
        let source = FsCodexSource::new(codex.path());
        let initial = source.plan(&[]).unwrap().changes.remove(0);
        store
            .apply_source_change(
                &source,
                &initial,
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();

        // Emulate a prior parser that left the denormalized summaries doubled
        // even though its event rows were already correct.
        store
            .with_writer(|transaction| {
                transaction.execute(
                    "UPDATE session_model_segments SET
                        input_tokens = input_tokens * 2,
                        cached_input_tokens = cached_input_tokens * 2,
                        output_tokens = output_tokens * 2,
                        reasoning_tokens = reasoning_tokens * 2
                     WHERE session_id = 'replay-summary'",
                    [],
                )?;
                transaction.execute(
                    "UPDATE sessions SET
                        input_tokens = input_tokens * 2,
                        fresh_input_tokens = fresh_input_tokens * 2,
                        cached_input_tokens = cached_input_tokens * 2,
                        output_tokens = output_tokens * 2,
                        reasoning_tokens = reasoning_tokens * 2,
                        total_tokens = total_tokens * 2
                     WHERE id = 'replay-summary'",
                    [],
                )?;
                transaction.execute(
                    "UPDATE session_daily_usage SET
                        input_tokens = input_tokens * 2,
                        fresh_input_tokens = fresh_input_tokens * 2,
                        cached_input_tokens = cached_input_tokens * 2,
                        output_tokens = output_tokens * 2,
                        reasoning_tokens = reasoning_tokens * 2,
                        total_tokens = total_tokens * 2
                     WHERE session_id = 'replay-summary'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();

        let mut checkpoints = store.source_checkpoints().unwrap();
        for checkpoint in &mut checkpoints {
            checkpoint.parser_version = PARSER_VERSION - 1;
        }
        let replay = source.plan(&checkpoints).unwrap().changes.remove(0);
        assert_eq!(replay.action(), ChangeAction::Replay);
        store
            .apply_source_change(
                &source,
                &replay,
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();

        store
            .with_reader(|connection| {
                let session: (i64, i64, i64, i64, i64) = connection.query_row(
                    "SELECT input_tokens, cached_input_tokens, output_tokens,
                            reasoning_tokens, total_tokens
                     FROM sessions WHERE id = 'replay-summary'",
                    [],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )?;
                let segments: (i64, i64, i64, i64, i64) = connection.query_row(
                    "SELECT SUM(input_tokens), SUM(cached_input_tokens),
                            SUM(output_tokens), SUM(reasoning_tokens),
                            SUM(input_tokens + output_tokens)
                     FROM session_model_segments WHERE session_id = 'replay-summary'",
                    [],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )?;
                let daily: (i64, i64, i64, i64, i64) = connection.query_row(
                    "SELECT SUM(input_tokens), SUM(cached_input_tokens),
                            SUM(output_tokens), SUM(reasoning_tokens), SUM(total_tokens)
                     FROM session_daily_usage WHERE session_id = 'replay-summary'",
                    [],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )?;
                assert_eq!(session, (150, 60, 30, 8, 180));
                assert_eq!(segments, session);
                assert_eq!(daily, session);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn metadata_only_session_recomputes_zero_activity_without_sql_nulls() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("rollout-metadata-only.jsonl"),
            "{\"timestamp\":\"2026-07-10T01:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"metadata-only\",\"cwd\":\"C:\\\\workspace\\\\demo\",\"model_provider\":\"openai\"}}\n",
        )
        .unwrap();

        let store = UsageStore::open_in_memory().unwrap();
        let source = FsCodexSource::new(codex.path());
        let plan = source.plan(&[]).unwrap();
        store
            .apply_source_change(
                &source,
                &plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        store
            .with_reader(|connection| {
                let values: (i64, String) = connection.query_row(
                    "SELECT active_ms, integrity_status FROM sessions WHERE id = 'metadata-only'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!(values, (0, "complete".into()));
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn idle_gap_fallback_is_configurable_and_explicitly_marked_as_estimated() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        let content = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"fallback-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"reasoning_output_tokens":0}}}}),
            json!({"timestamp":"2026-07-10T01:05:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"reasoning_output_tokens":0}}}}),
        ]
        .into_iter()
        .map(json_line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        std::fs::write(sessions.join("rollout-fallback.jsonl"), content).unwrap();
        let source = FsCodexSource::new(codex.path());

        let short_gap_store = UsageStore::open_in_memory().unwrap();
        let short_plan = source.plan(&[]).unwrap();
        short_gap_store
            .apply_source_change(
                &source,
                &short_plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                4 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        let short_active: i64 = short_gap_store
            .with_reader(|connection| {
                connection
                    .query_row(
                        "SELECT active_ms FROM sessions WHERE id = 'fallback-session'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(AppError::from)
            })
            .unwrap();
        assert_eq!(short_active, 0);

        let long_gap_store = UsageStore::open_in_memory().unwrap();
        let long_plan = source.plan(&[]).unwrap();
        long_gap_store
            .apply_source_change(
                &source,
                &long_plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                6 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        long_gap_store
            .with_reader(|connection| {
                let session: (i64, String, i64) = connection.query_row(
                    "SELECT active_ms, active_method, active_is_estimate
                     FROM sessions WHERE id = 'fallback-session'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                assert_eq!(session, (5 * 60 * 1000, "idle_estimate".into(), 1));
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn retention_prunes_old_events_after_preserving_daily_and_session_rollups() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        let content = [
            json!({"timestamp":"2026-03-01T01:00:00Z","type":"session_meta","payload":{"id":"retention-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":"2026-03-01T01:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}),
            json!({"timestamp":"2026-07-01T01:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}),
        ]
        .into_iter()
        .map(json_line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        std::fs::write(sessions.join("rollout-retention.jsonl"), content).unwrap();

        let source = FsCodexSource::new(codex.path());
        let store = UsageStore::open_in_memory().unwrap();
        let plan = source.plan(&[]).unwrap();
        store
            .apply_source_change(
                &source,
                &plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        let retention = store
            .rebuild_rollups_and_prune(
                Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0)
                    .unwrap()
                    .timestamp_millis(),
                90,
                chrono_tz::UTC,
            )
            .unwrap();
        assert_eq!(retention.usage_events_deleted, 1);
        store
            .with_reader(|connection| {
                let retained_events: i64 =
                    connection
                        .query_row("SELECT COUNT(*) FROM usage_events", [], |row| row.get(0))?;
                let permanent_days: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM daily_usage_rollups WHERE workspace_id <> ''",
                    [],
                    |row| row.get(0),
                )?;
                let rollup_tokens: i64 = connection.query_row(
                    "SELECT COALESCE(SUM(total_tokens), 0) FROM daily_usage_rollups",
                    [],
                    |row| row.get(0),
                )?;
                let session_tokens: i64 = connection.query_row(
                    "SELECT total_tokens FROM sessions WHERE id = 'retention-session'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(retained_events, 1);
                assert_eq!(permanent_days, 2);
                assert_eq!(rollup_tokens, 200);
                assert_eq!(session_tokens, 200);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn state_and_logs_sources_use_safe_columns_and_incremental_log_watermarks() {
        const SENSITIVE: &str = "UNIQUE_STATE_LOG_PRIVACY_MARKER";
        let codex = tempfile::tempdir().unwrap();
        let state_path = codex.path().join("state_5.sqlite");
        let state = Connection::open(&state_path).unwrap();
        state
            .execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY, cwd TEXT NOT NULL, model_provider TEXT NOT NULL,
                    model TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                    created_at_ms INTEGER, updated_at_ms INTEGER, archived INTEGER NOT NULL,
                    title TEXT NOT NULL, preview TEXT NOT NULL, first_user_message TEXT NOT NULL
                 );",
            )
            .unwrap();
        state
            .execute(
                "INSERT INTO threads VALUES (
                    'state-thread', 'C:/safe/project', 'openai', 'gpt-5.6-terra',
                    10, 20, 10000, 20000, 1, ?1, ?1, ?1
                 )",
                [SENSITIVE],
            )
            .unwrap();
        drop(state);

        let logs_path = codex.path().join("logs_2.sqlite");
        let logs = Connection::open(&logs_path).unwrap();
        logs.execute_batch(
            "CREATE TABLE logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                feedback_log_body TEXT, file TEXT
             );",
        )
        .unwrap();
        logs.execute(
            "INSERT INTO logs (feedback_log_body, file) VALUES (?1, ?1)",
            [SENSITIVE],
        )
        .unwrap();
        drop(logs);

        let source = FsCodexSource::new(codex.path());
        let plan = source.plan(&[]).unwrap();
        assert_eq!(plan.changes.len(), 2);
        assert_eq!(plan.changes[0].kind(), SourceKind::StateDb);
        assert_eq!(plan.changes[1].kind(), SourceKind::LogsDb);

        let database_dir = tempfile::tempdir().unwrap();
        let database_path = database_dir.path().join("usage.sqlite3");
        let store = UsageStore::open(&database_path).unwrap();
        for change in &plan.changes {
            store
                .apply_source_change(
                    &source,
                    change,
                    &PricingCatalog::default(),
                    chrono_tz::UTC,
                    30 * 60 * 1000,
                    &AtomicBool::new(false),
                )
                .unwrap();
        }
        store
            .with_reader(|connection| {
                let metadata: (String, String, i64, i64) = connection.query_row(
                    "SELECT model_provider, latest_model_raw, archived, input_tokens
                     FROM sessions WHERE id = 'state-thread'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;
                assert_eq!(metadata, ("openai".into(), "gpt-5.6-terra".into(), 1, 0));
                Ok(())
            })
            .unwrap();
        let checkpoint = store
            .source_checkpoints()
            .unwrap()
            .into_iter()
            .find(|value| value.kind == SourceKind::LogsDb)
            .unwrap();
        assert_eq!(checkpoint.cursor.logs_rowid_watermark, 1);

        let logs = Connection::open(&logs_path).unwrap();
        logs.execute(
            "INSERT INTO logs (feedback_log_body, file) VALUES (?1, ?1)",
            [SENSITIVE],
        )
        .unwrap();
        drop(logs);
        let incremental = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        let logs_change = incremental
            .changes
            .iter()
            .find(|value| value.kind() == SourceKind::LogsDb)
            .unwrap();
        store
            .apply_source_change(
                &source,
                logs_change,
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        let watermark = store
            .source_checkpoints()
            .unwrap()
            .into_iter()
            .find(|value| value.kind == SourceKind::LogsDb)
            .unwrap()
            .cursor
            .logs_rowid_watermark;
        assert_eq!(watermark, 2);

        let mut persisted = std::fs::read(&database_path).unwrap();
        let wal_path = database_path.with_extension("sqlite3-wal");
        if wal_path.exists() {
            persisted.extend(std::fs::read(wal_path).unwrap());
        }
        assert!(!String::from_utf8_lossy(&persisted).contains(SENSITIVE));
    }

    fn apply_fixture(store: &UsageStore, source: &FsCodexSource) -> Vec<FileApplyResult> {
        let plan = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        plan.changes
            .iter()
            .map(|change| {
                store
                    .apply_source_change(
                        source,
                        change,
                        &PricingCatalog::default(),
                        chrono_tz::UTC,
                        30 * 60_000,
                        &AtomicBool::new(false),
                    )
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn codex_tps_pairs_each_model_with_its_own_response_not_the_turn_or_tool() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("sessions");
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("rollout-speed.jsonl");
        let source = FsCodexSource::new(root.path());
        let store = Arc::new(UsageStore::open_in_memory().unwrap());
        let query = crate::query::UsageQuery::new(store.clone(), chrono_tz::UTC);
        let usage = |sec: u32, model: &str, id: &str, n: i64| {
            json!({
                "timestamp":format!("2026-07-10T01:00:{sec:02}Z"), "type":"token_usage_record",
                "payload":{"thread_id":"speed","response_id":id,"model":model,
                    "usage":{"input_tokens":100,"output_tokens":n}}
            })
        };
        let first = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"speed","cwd":"C:/work"}}),
            usage(1,"gpt-5.6-sol","untimed",900),
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t"}}),
            json!({"timestamp":"2026-07-10T01:00:04Z","type":"response_item","payload":{"type":"function_call","name":"shell","call_id":"x"}}),
            usage(5,"gpt-5.6-sol","r1",100),
            usage(6,"gpt-5.6-sol","r1",100),
            json!({"timestamp":"2026-07-10T01:00:40Z","type":"response_item","payload":{"type":"function_call_output","call_id":"x"}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n")+"\n";
        std::fs::write(&path, first).unwrap();
        apply_fixture(&store, &source);
        let tail = [
            usage(45,"gpt-6-luna","r2",125),
            json!({"timestamp":"2026-07-10T01:00:52Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"t","duration_ms":50000}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n")+"\n";
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(tail.as_bytes())
            .unwrap();
        apply_fixture(&store, &source);
        let session = query.session_detail("speed").unwrap().session;
        assert_eq!(session.active_ms, 50000);
        assert_eq!(session.output_tokens, 1125);
        assert_eq!(session.tps_timing.measured_output, 225);
        assert_eq!(session.tps_timing.duration_ms, 7000);
        assert_eq!(session.tps_timing.estimated_count, 2);
        assert_eq!(session.tps_timing.coverage, Some(0.2));
        assert_eq!(session.tokens_per_second, Some(225.0 / 7.0));
        let request =
            serde_json::from_value(json!({"filters":{"range":{"preset":"all"}}})).unwrap();
        let models = query.models(&request).unwrap();
        let a = models
            .items
            .iter()
            .find(|m| m.model == "gpt-5.6-sol")
            .unwrap();
        let b = models
            .items
            .iter()
            .find(|m| m.model == "gpt-6-luna")
            .unwrap();
        assert_eq!(a.average_tokens_per_second, Some(50.0));
        assert_eq!(a.tps_timing.coverage, Some(0.1));
        assert_eq!(b.average_tokens_per_second, Some(25.0));
        assert_eq!(b.tps_timing.coverage, Some(1.0));
        assert!(apply_fixture(&store, &source).is_empty());
    }

    #[test]
    fn response_backfill_preserves_activity_and_requires_matching_historical_output() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("sessions");
        std::fs::create_dir(&folder).unwrap();
        let source = FsCodexSource::new(root.path());
        let store = Arc::new(UsageStore::open_in_memory().unwrap());
        let query = crate::query::UsageQuery::new(store.clone(), chrono_tz::UTC);
        let body = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"historical","cwd":"C:/work"}}),
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"event_msg","payload":{"type":"task_started"}}),
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"model":"gpt-5.6-sol","input_tokens":10,"output_tokens":80}}}}),
            json!({"timestamp":"2026-07-10T01:00:10Z","type":"event_msg","payload":{"type":"task_complete"}}),
        ].into_iter().map(json_line).collect::<Vec<_>>().join("\n")+"\n";
        std::fs::write(folder.join("rollout-history.jsonl"), body).unwrap();
        apply_fixture(&store, &source);
        for mode in ["detail", "expired", "mismatch"] {
            store.with_writer(|tx| {
                tx.execute_batch("DELETE FROM session_daily_responses;
                    UPDATE source_files SET parser_version=12,response_backfill=1;
                    UPDATE usage_events SET response_end_ms=NULL,response_ms=NULL,response_estimated=NULL;
                    UPDATE sessions SET active_ms=23;")?;
                if mode!="detail" { tx.execute("DELETE FROM usage_events",[])?; }
                if mode=="mismatch" { tx.execute("UPDATE session_daily_usage SET output_tokens=81",[])?; }
                Ok(())
            }).unwrap();
            let prior = query.session_detail("historical").unwrap().session;
            assert_eq!(prior.tokens_per_second, None);
            assert_eq!(prior.tps_timing.coverage, Some(0.0));
            apply_fixture(&store, &source);
            assert!(apply_fixture(&store, &source).is_empty());
            let row = query.session_detail("historical").unwrap().session;
            assert_eq!(row.active_ms, 23);
            assert_eq!(row.output_tokens, 80);
            assert_eq!(row.tokens_per_second, (mode != "mismatch").then_some(40.0));
        }
    }

    fn fixture_totals(store: &UsageStore, id: &str) -> (i64, i64, i64, i64) {
        store.with_reader(|db| Ok(db.query_row("SELECT total_tokens,
            (SELECT COALESCE(SUM(total_tokens),0) FROM session_daily_usage WHERE session_id=?1),
            (SELECT COALESCE(SUM(input_tokens+output_tokens),0) FROM session_model_segments WHERE session_id=?1),
            (SELECT COALESCE(SUM(call_count),0) FROM session_daily_tool WHERE session_id=?1)
            FROM sessions WHERE id=?1",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?)).unwrap()
    }

    #[test]
    fn new_segment_of_a_retired_session_keeps_its_older_days() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("sessions");
        std::fs::create_dir(&folder).unwrap();
        let store = UsageStore::open_in_memory().unwrap();
        let source = FsCodexSource::new(dir.path());
        std::fs::write(
            folder.join("rollout-main.jsonl"),
            session_with_model_usage("gpt-5.6-sol", 100, 40, 20),
        )
        .unwrap();
        apply_fixture(&store, &source);
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .timestamp_millis();
        store
            .rebuild_rollups_and_prune(now, 90, chrono_tz::UTC)
            .unwrap();
        std::fs::write(
            folder.join("rollout-edit.jsonl"),
            session_with_model_usage("gpt-6-sol", 200, 50, 60).replace("2026-07-10", "2026-12-02"),
        )
        .unwrap();
        assert_eq!(apply_fixture(&store, &source).len(), 1);
        assert_eq!(fixture_totals(&store, "shared-session"), (380, 380, 380, 0));
        assert!(apply_fixture(&store, &source).is_empty());
    }

    #[test]
    fn restored_text_cannot_erase_usage_or_tools_even_after_retention_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let source = FsCodexSource::new(dir.path());
        let db = dir.path().join("history.sqlite3");
        let folder = dir.path().join("sessions");
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("rollout-test.jsonl");
        let id = "thread-integration";
        std::fs::write(&file, synthetic_session("redacted")).unwrap();
        let store = UsageStore::open(&db).unwrap();
        apply_fixture(&store, &source);
        assert_eq!(fixture_totals(&store, id), (120, 120, 120, 2));
        let retired = chrono::DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .timestamp_millis();
        store
            .rebuild_rollups_and_prune(retired, 90, chrono_tz::UTC)
            .unwrap();
        std::fs::rename(&file, dir.path().join("old-file")).unwrap();
        assert_eq!(apply_fixture(&store, &source).len(), 1);
        assert!(apply_fixture(&store, &source).is_empty());
        let header =
            json_line(json!({"type":"session_meta","payload":{"id":id,"model":"gpt-6-sol"}}));
        std::fs::write(&file, format!("{header}\n")).unwrap();
        apply_fixture(&store, &source);
        assert_eq!(fixture_totals(&store, id), (120, 120, 120, 2));
        drop(store);
        let store = UsageStore::open(&db).unwrap();
        let native = json!({"type":"token_usage_record","timestamp":"2026-12-02T03:00:00Z",
            "payload":{"thread_id":id,"response_id":"new-request","model":"gpt-6-sol",
            "usage":{"input_tokens":50,"cached_input_tokens":20,"cache_write_input_tokens":5,"output_tokens":6,"reasoning_output_tokens":4}}});
        let mut f = OpenOptions::new().append(true).open(&file).unwrap();
        writeln!(f, "{native}").unwrap();
        assert_eq!(apply_fixture(&store, &source).len(), 1);
        assert_eq!(fixture_totals(&store, id), (176, 176, 176, 2));
        store
            .with_writer(|tx| {
                tx.execute("UPDATE source_files SET parser_version=0", [])?;
                Ok(())
            })
            .unwrap();
        apply_fixture(&store, &source);
        assert_eq!(fixture_totals(&store, id), (176, 176, 176, 2));
    }

    #[test]
    fn request_identity_and_legacy_report_state_survive_fork_and_append() {
        let dir = tempfile::tempdir().unwrap();
        let source = FsCodexSource::new(dir.path());
        let db = dir.path().join("request-test.sqlite3");
        let folder = dir.path().join("sessions");
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("fork.jsonl");
        let mut f = std::fs::File::create(&file).unwrap();
        let store = UsageStore::open(&db).unwrap();
        let write_record = |f: &mut std::fs::File, kind: &str, payload: Value| {
            writeln!(
                f,
                "{}",
                json!({"type":kind,"timestamp":"2026-12-01T00:00:01Z","payload":payload})
            )
            .unwrap();
        };
        let legacy = |n| {
            json!({"type":"token_count","info":{
            "total_token_usage":{"input_tokens":n,"cached_input_tokens":4,"output_tokens":6},
            "last_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}}})
        };
        let native = |id: &str, owner: &str| {
            json!({"thread_id":owner,"session_id":"parent","model":"gpt-6.3-astra","response_id":id,
            "usage":{"input_tokens":10,"cached_input_tokens":3,"cache_write_input_tokens":2,"output_tokens":3,"reasoning_output_tokens":1}})
        };
        write_record(
            &mut f,
            "session_meta",
            json!({"id":"child","session_id":"parent","model":"gpt-6-sol"}),
        );
        write_record(&mut f, "event_msg", legacy(10));
        apply_fixture(&store, &source);
        drop(store);
        let store = UsageStore::open(&db).unwrap();
        write_record(&mut f, "event_msg", legacy(10));
        write_record(&mut f, "event_msg", legacy(20));
        write_record(&mut f, "session_meta", json!({"id":"parent"}));
        write_record(&mut f, "token_usage_record", native("copied", "parent"));
        apply_fixture(&store, &source);
        assert_eq!(fixture_totals(&store, "child"), (26, 26, 26, 0));
        write_record(
            &mut f,
            "event_msg",
            json!({"type":"thread_settings_applied","thread_id":"child"}),
        );
        write_record(&mut f, "token_usage_record", native("one", "child"));
        apply_fixture(&store, &source);
        drop(store);
        let store = UsageStore::open(&db).unwrap();
        write_record(&mut f, "event_msg", legacy(30));
        write_record(&mut f, "token_usage_record", native("one", "child"));
        write_record(&mut f, "token_usage_record", native("two", "child"));
        write_record(&mut f, "token_usage_record", native("three", "parent"));
        write_record(&mut f, "event_msg", legacy(40));
        apply_fixture(&store, &source);
        assert_eq!(fixture_totals(&store, "child"), (52, 52, 52, 0));
        store.with_reader(|db| {
            let sums:(i64,i64,i64,i64)=db.query_row("SELECT count(*),sum(fresh_input_tokens),sum(cached_input_tokens),sum(cache_write_tokens) FROM usage_events
                WHERE model_raw='gpt-6.3-astra'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
            assert_eq!(sums,(2,10,6,4));
            Ok(())
        }).unwrap();
    }

    #[test]
    fn compressed_archive_and_plain_copy_have_one_logical_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("archived_sessions");
        std::fs::create_dir(&folder).unwrap();
        let plain = folder.join("test.jsonl");
        let archive = folder.join("test.jsonl.zst");
        let body = synthetic_session("redacted");
        std::fs::write(
            &archive,
            zstd::stream::encode_all(body.as_bytes(), 1).unwrap(),
        )
        .unwrap();
        let source = FsCodexSource::new(dir.path());
        let store = UsageStore::open_in_memory().unwrap();
        assert_eq!(apply_fixture(&store, &source).len(), 1);
        assert_eq!(
            fixture_totals(&store, "thread-integration"),
            (120, 120, 120, 2)
        );
        assert!(apply_fixture(&store, &source).is_empty());
        std::fs::write(&plain, body).unwrap();
        assert_eq!(apply_fixture(&store, &source).len(), 1);
        assert_eq!(store.source_checkpoints().unwrap().len(), 1);
        assert_eq!(
            fixture_totals(&store, "thread-integration"),
            (120, 120, 120, 2)
        );
        assert!(apply_fixture(&store, &source).is_empty());
    }

    #[test]
    fn imports_appends_idempotently_and_never_persists_sensitive_arguments() {
        const SENSITIVE: &str = "UNIQUE_DB_PRIVACY_MARKER_C:\\secret\\source.rs";
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        let session_path = sessions.join("rollout-integration.jsonl");
        std::fs::write(&session_path, synthetic_session(SENSITIVE)).unwrap();

        let database_dir = tempfile::tempdir().unwrap();
        let database_path = database_dir.path().join("usage.sqlite3");
        let store = UsageStore::open(&database_path).unwrap();
        let source = FsCodexSource::new(codex.path());
        let plan = source.plan(&[]).unwrap();
        assert_eq!(plan.changes.len(), 1);
        let result = store
            .apply_source_change(
                &source,
                &plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(!result.cancelled);

        store
            .with_reader(|connection| {
                let session: (i64, i64, i64, i64, String, String) = connection.query_row(
                    "SELECT input_tokens, cached_input_tokens, output_tokens, active_ms,
                            latest_model_raw, model_provider
                     FROM sessions WHERE id = 'thread-integration'",
                    [],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )?;
                assert_eq!(
                    session,
                    (100, 40, 20, 7000, "gpt-5.6-sol".into(), "openai".into())
                );
                let usage_count: i64 =
                    connection
                        .query_row("SELECT COUNT(*) FROM usage_events", [], |row| row.get(0))?;
                let tool_count: i64 =
                    connection
                        .query_row("SELECT COUNT(*) FROM tool_events", [], |row| row.get(0))?;
                assert_eq!(usage_count, 1);
                assert_eq!(tool_count, 2);
                Ok(())
            })
            .unwrap();

        let checkpoints = store.source_checkpoints().unwrap();
        assert!(source.plan(&checkpoints).unwrap().changes.is_empty());

        let appended = json_line(
            json!({"timestamp":"2026-07-10T01:00:10Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":180,"cached_input_tokens":60,"output_tokens":50,"reasoning_output_tokens":10}}}}),
        );
        let mut file = OpenOptions::new().append(true).open(&session_path).unwrap();
        writeln!(file, "{appended}").unwrap();
        drop(file);
        let append_plan = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        assert_eq!(append_plan.changes.len(), 1);
        assert_eq!(append_plan.changes[0].action(), ChangeAction::Append);
        store
            .apply_source_change(
                &source,
                &append_plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        store
            .with_reader(|connection| {
                let values: (i64, i64, i64, i64) = connection.query_row(
                    "SELECT input_tokens, cached_input_tokens, output_tokens, total_tokens
                     FROM sessions WHERE id = 'thread-integration'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;
                assert_eq!(values, (180, 60, 50, 230));
                let usage_count: i64 =
                    connection
                        .query_row("SELECT COUNT(*) FROM usage_events", [], |row| row.get(0))?;
                assert_eq!(usage_count, 2);
                Ok(())
            })
            .unwrap();

        std::fs::write(&session_path, synthetic_session(SENSITIVE)).unwrap();
        let replay_plan = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        assert_eq!(replay_plan.changes.len(), 1);
        assert_eq!(replay_plan.changes[0].action(), ChangeAction::Replay);
        store
            .apply_source_change(
                &source,
                &replay_plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        store
            .with_reader(|connection| {
                let values: (i64, i64) = connection.query_row(
                    "SELECT input_tokens, total_tokens FROM sessions WHERE id = 'thread-integration'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let event_count: i64 =
                    connection.query_row("SELECT COUNT(*) FROM usage_events", [], |row| row.get(0))?;
                assert_eq!(values, (100, 120));
                assert_eq!(event_count, 1);
                Ok(())
            })
            .unwrap();

        let archived_dir = codex.path().join("archived_sessions");
        std::fs::create_dir_all(&archived_dir).unwrap();
        let archived_path = archived_dir.join("rollout-integration.jsonl");
        std::fs::rename(&session_path, &archived_path).unwrap();
        let archive_plan = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        assert_eq!(archive_plan.changes.len(), 1);
        assert_eq!(archive_plan.changes[0].kind(), SourceKind::ArchivedSession);
        assert_eq!(archive_plan.changes[0].action(), ChangeAction::MetadataOnly);
        store
            .apply_source_change(
                &source,
                &archive_plan.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        let archived: i64 = store
            .with_reader(|connection| {
                connection
                    .query_row(
                        "SELECT archived FROM sessions WHERE id = 'thread-integration'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(AppError::from)
            })
            .unwrap();
        assert_eq!(archived, 1);

        store
            .rebuild_rollups_and_prune(
                Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0)
                    .unwrap()
                    .timestamp_millis(),
                90,
                chrono_tz::UTC,
            )
            .unwrap();
        let mut persisted = std::fs::read(&database_path).unwrap();
        let wal = database_path.with_extension("sqlite3-wal");
        if wal.exists() {
            persisted.extend(std::fs::read(wal).unwrap());
        }
        assert!(!String::from_utf8_lossy(&persisted).contains(SENSITIVE));
        assert!(!String::from_utf8_lossy(&persisted).contains("secret\\source.rs"));

        let query = Arc::new(crate::query::UsageQuery::new(
            Arc::new(store.clone()),
            chrono_tz::UTC,
        ));
        let exporter = crate::export::UsageExporter::new(query);
        let export_path = database_dir.path().join("privacy-export.json");
        exporter
            .export_to_path(
                &crate::export::ExportRequest {
                    format: crate::export::ExportFormat::Json,
                    scope: crate::export::ExportScope::Sessions,
                    privacy: crate::export::ExportPrivacy::FullPath,
                    filters: crate::query::UsageFilters {
                        agent: None,
                        range: crate::query::RangeSelection {
                            preset: crate::query::RangePreset::Custom,
                            start_ms: Some(1_783_641_600_000),
                            end_ms: Some(1_783_728_000_000),
                            live_end: false,
                        },
                        workspace_id: None,
                        model_provider: None,
                        model_vendors: Vec::new(),
                        model: None,
                        archived: crate::query::ArchiveFilter::All,
                    },
                },
                export_path.to_string_lossy().as_ref(),
            )
            .unwrap();
        let exported = std::fs::read_to_string(export_path).unwrap();
        assert!(!exported.contains(SENSITIVE));
        assert!(!exported.contains("secret\\source.rs"));
    }

    #[test]
    fn cancellation_commits_only_safe_offset_and_resumes_without_source_change() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("rollout-cancel.jsonl"),
            synthetic_session("PRIVATE_CANCEL_MARKER"),
        )
        .unwrap();
        let source = FsCodexSource::new(codex.path());
        let store = UsageStore::open_in_memory().unwrap();
        let first = source.plan(&[]).unwrap();
        let cancelled = AtomicBool::new(true);
        let result = store
            .apply_source_change(
                &source,
                &first.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &cancelled,
            )
            .unwrap();
        assert!(result.cancelled);
        assert_eq!(store.source_checkpoints().unwrap()[0].cursor.safe_offset, 0);

        let resume = source.plan(&store.source_checkpoints().unwrap()).unwrap();
        assert_eq!(resume.changes[0].action(), ChangeAction::Append);
        store
            .apply_source_change(
                &source,
                &resume.changes[0],
                &PricingCatalog::default(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        store
            .with_reader(|connection| {
                let count: i64 =
                    connection.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
                assert_eq!(count, 1);
                Ok(())
            })
            .unwrap();
    }
}
