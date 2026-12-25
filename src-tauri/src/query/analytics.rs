use std::collections::BTreeMap;

use chrono::{Days, Utc};
use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension, params_from_iter};
use serde::{Deserialize, Serialize};

use super::{
    UsageFilters, UsageQuery, cache_hit_rate_sql, canonical_provider_sql, push_agent, push_archive,
    push_model_vendors, rollup_conditions,
};
use crate::error::{AppError, AppResult};
use crate::pricing::model_vendor;
use crate::source::PARSER_VERSION;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<T> {
    pub items: Vec<T>,
    pub page: u32,
    pub page_size: u32,
    pub total: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListQuery {
    pub filters: UsageFilters,
    /// 仅限制工作区列表。None 表示不限，Some([]) 表示显式不显示任何项目。
    #[serde(default)]
    pub workspace_ids: Option<Vec<String>>,
    #[serde(default)]
    pub search: String,
    #[serde(default)]
    pub sort: String,
    #[serde(default = "default_true")]
    pub descending: bool,
    #[serde(default)]
    pub page: u32,
    #[serde(default = "default_page_size")]
    pub page_size: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRow {
    pub active_timing_available: bool,
    pub id: String,
    pub label: String,
    pub agent: String,
    pub alias: Option<String>,
    pub normalized_path: String,
    pub ignored: bool,
    pub session_count: i64,
    pub total_tokens: i64,
    pub estimated_cost_microusd: Option<i64>,
    pub unpriced_event_count: i64,
    pub active_ms: i64,
    pub active_days: i64,
    pub last_activity_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceCatalogItem {
    pub value: String,
    pub label: String,
    pub agent: String,
    pub normalized_path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRow {
    pub active_timing_available: bool,
    pub agent: String,
    pub parent_session_id: Option<String>,
    pub cache_write_tokens: i64,
    pub cache_write_1h_tokens: i64,
    pub reported_cost_microusd: Option<i64>,
    pub id: String,
    pub title: String,
    pub workspace_id: String,
    pub workspace_label: String,
    pub started_at_ms: Option<i64>,
    pub ended_at_ms: Option<i64>,
    pub active_ms: i64,
    pub active_method: String,
    pub active_is_estimate: bool,
    pub model_provider: String,
    pub model_vendor: String,
    pub latest_model: String,
    pub total_tokens: i64,
    pub input_tokens: i64,
    pub fresh_input_tokens: i64,
    pub cached_input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub tokens_per_second: Option<f64>,
    pub tps_timing: TpsTiming,
    pub average_first_token_latency_ms: Option<f64>,
    pub first_token_latency_sample_count: i64,
    pub estimated_cost_microusd: Option<i64>,
    pub unpriced_event_count: i64,
    pub archived: bool,
    pub integrity_status: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TpsTiming {
    pub measured_output: i64,
    pub total_output: i64,
    pub duration_ms: i64,
    pub sample_count: i64,
    pub estimated_count: i64,
    pub coverage: Option<f64>,
}

impl TpsTiming {
    fn from_row(row: &rusqlite::Row<'_>, start: usize) -> rusqlite::Result<Self> {
        let measured_output = row.get::<_, Option<i64>>(start)?.unwrap_or_default();
        let total_output: i64 = row.get(start + 4)?;
        Ok(Self {
            measured_output,
            total_output,
            duration_ms: row.get::<_, Option<i64>>(start + 1)?.unwrap_or_default(),
            sample_count: row.get::<_, Option<i64>>(start + 2)?.unwrap_or_default(),
            estimated_count: row.get::<_, Option<i64>>(start + 3)?.unwrap_or_default(),
            coverage: (total_output > 0).then(|| measured_output as f64 / total_output as f64),
        })
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRow {
    pub cache_write_tokens: i64,
    pub model: String,
    pub pricing_model_id: Option<String>,
    pub session_count: i64,
    pub input_tokens: i64,
    pub fresh_input_tokens: i64,
    pub cached_input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub total_tokens: i64,
    pub cache_hit_rate: Option<f64>,
    pub estimated_cost_microusd: Option<i64>,
    pub unpriced_event_count: i64,
    pub average_cost_microusd_per_million_tokens: Option<f64>,
    pub average_tokens_per_second: Option<f64>,
    pub tps_timing: TpsTiming,
    pub average_first_token_latency_ms: Option<f64>,
    pub first_token_latency_sample_count: i64,
    pub last_used_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeatmapMetric {
    Sessions,
    Tokens,
    ActiveTime,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeatmapSpan {
    Week,
    Month,
    Year,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeatmapQuery {
    pub filters: UsageFilters,
    pub metric: HeatmapMetric,
    pub span: HeatmapSpan,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeatmapPoint {
    pub active_timing_available: bool,
    pub date: String,
    pub value: i64,
    pub session_count: i64,
    pub total_tokens: i64,
    pub active_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeatmapSnapshot {
    pub metric: HeatmapMetric,
    pub span: HeatmapSpan,
    pub start_date: String,
    pub end_date: String,
    pub points: Vec<HeatmapPoint>,
    pub max_value: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStat {
    pub tool_name: String,
    pub category: String,
    pub operation_kind: String,
    pub call_count: i64,
    pub session_count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryStat {
    pub category: String,
    pub call_count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolTrendPoint {
    pub date: String,
    pub call_count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsSnapshot {
    pub total_calls: i64,
    pub unique_tools: i64,
    pub top_tools: Vec<ToolStat>,
    pub categories: Vec<CategoryStat>,
    pub trend: Vec<ToolTrendPoint>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSegmentRow {
    pub segment_index: i64,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub provider: String,
    pub model: String,
    pub input_tokens: i64,
    pub cached_input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub estimated_cost_microusd: Option<i64>,
    pub unpriced_event_count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivitySegmentRow {
    pub segment_index: i64,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub active_ms: i64,
    pub method: String,
    pub is_estimate: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageEventRow {
    pub cache_write_tokens: i64,
    pub cache_write_1h_tokens: i64,
    pub reported_cost_microusd: Option<i64>,
    pub id: i64,
    pub occurred_at_ms: i64,
    pub provider: String,
    pub model_vendor: String,
    pub model: String,
    pub input_tokens: i64,
    pub cached_input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub total_tokens: i64,
    pub estimated_cost_microusd: Option<i64>,
    pub integrity_status: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDetail {
    pub session: SessionRow,
    pub parsing: SessionParsingSummary,
    pub model_segments: Vec<ModelSegmentRow>,
    pub activity_segments: Vec<ActivitySegmentRow>,
    pub tools: Vec<ToolStat>,
    pub recent_usage_events: Vec<UsageEventRow>,
    pub retained_event_count: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionParsingSummary {
    pub source_kind: String,
    pub source_status: String,
    pub parser_version: i64,
    pub warning_count: i64,
    pub last_error_code: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticSource {
    pub agent: String,
    pub kind: String,
    pub relative_path: String,
    pub status: String,
    pub file_size: i64,
    pub safe_offset: i64,
    pub logs_rowid_watermark: i64,
    pub parser_version: i64,
    pub last_error_code: Option<String>,
    pub last_seen_at_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentSyncRun {
    pub id: String,
    pub mode: String,
    pub status: String,
    pub stage: String,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub files_completed: i64,
    pub files_total: i64,
    pub bytes_read: i64,
    pub records_skipped: i64,
    pub elapsed_ms: Option<i64>,
    pub parse_failures: i64,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsSnapshot {
    pub database_size_bytes: u64,
    pub database_integrity_ok: bool,
    pub schema_version: i64,
    pub parser_version: i64,
    pub indexed_sessions: i64,
    pub retained_usage_events: i64,
    pub retained_tool_events: i64,
    pub sources: Vec<DiagnosticSource>,
    pub recent_runs: Vec<RecentSyncRun>,
    pub generated_at_ms: i64,
}

impl UsageQuery {
    pub fn workspaces(&self, query: &ListQuery) -> AppResult<Page<WorkspaceRow>> {
        let (page, page_size, offset) = page_args(query.page, query.page_size);
        let range = self.resolve_range(&query.filters.range, Utc::now().timestamp_millis())?;
        let (mut condition, mut values) = rollup_conditions(&query.filters, &range, "d");
        if let Some(workspace_ids) = query.workspace_ids.as_ref() {
            if workspace_ids.is_empty() {
                condition.push_str(" AND 1 = 0");
            } else {
                condition.push_str(" AND w.id IN (");
                condition.push_str(&vec!["?"; workspace_ids.len()].join(", "));
                condition.push(')');
                values.extend(workspace_ids.iter().cloned().map(SqlValue::Text));
            }
        }
        if !query.search.trim().is_empty() {
            condition.push_str(" AND (w.label LIKE ? OR w.normalized_path LIKE ?)");
            let needle = format!("%{}%", query.search.trim());
            values.push(SqlValue::Text(needle.clone()));
            values.push(SqlValue::Text(needle));
        }
        let order = workspace_order(&query.sort);
        let direction = if query.descending { "DESC" } else { "ASC" };
        self.store.with_reader(|connection| {
            let count_sql = format!(
                "SELECT COUNT(*) FROM (
                    SELECT w.id FROM session_daily_usage d
                    JOIN named_workspaces w ON w.id = d.workspace_id
                    WHERE {condition} GROUP BY w.id
                 )"
            );
            let total: i64 =
                connection.query_row(&count_sql, params_from_iter(values.iter()), |row| {
                    row.get(0)
                })?;
            let sql = format!(
                "SELECT w.id, w.label, w.normalized_path, w.ignored,
                        COUNT(DISTINCT d.session_id), SUM(d.total_tokens),
                        SUM(d.priced_cost_microusd), SUM(d.priced_event_count),
                        SUM(d.unpriced_event_count), SUM(d.active_ms),
                        COUNT(DISTINCT d.local_date), MAX(d.last_activity_at_ms), MAX(d.agent NOT IN ('workbuddy', 'zcode', 'antigravity') OR d.active_ms > 0),
                        w.agent, w.alias
                 FROM session_daily_usage d JOIN named_workspaces w ON w.id = d.workspace_id
                 WHERE {condition} GROUP BY w.id
                 ORDER BY {order} {direction}, w.id ASC LIMIT ? OFFSET ?"
            );
            let mut paged_values = values;
            paged_values.push(SqlValue::Integer(i64::from(page_size)));
            paged_values.push(SqlValue::Integer(offset));
            let mut statement = connection.prepare(&sql)?;
            let items = statement
                .query_map(params_from_iter(paged_values.iter()), |row| {
                    let priced_events: i64 = row.get(7)?;
                    Ok(WorkspaceRow {
                        active_timing_available: row.get(12)?,
                        agent: row.get(13)?,
                        alias: row.get(14)?,
                        id: row.get(0)?,
                        label: row.get(1)?,
                        normalized_path: row.get(2)?,
                        ignored: row.get::<_, i64>(3)? != 0,
                        session_count: row.get(4)?,
                        total_tokens: row.get(5)?,
                        estimated_cost_microusd: (priced_events > 0)
                            .then(|| row.get(6))
                            .transpose()?,
                        unpriced_event_count: row.get(8)?,
                        active_ms: row.get(9)?,
                        active_days: row.get(10)?,
                        last_activity_at_ms: row.get(11)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Page {
                items,
                page,
                page_size,
                total: total.max(0) as u64,
            })
        })
    }

    pub fn workspace_catalog(&self) -> AppResult<Vec<WorkspaceCatalogItem>> {
        self.store.with_reader(|connection| {
            let mut statement = connection.prepare(
                "SELECT w.id, w.label, w.normalized_path, w.agent
                 FROM named_workspaces w
                 WHERE w.ignored = 0
                 ORDER BY COALESCE((SELECT MAX(s.ended_at_ms) FROM sessions s
                                    WHERE s.workspace_id = w.id), w.updated_at_ms) DESC,
                          w.label COLLATE NOCASE ASC",
            )?;
            statement
                .query_map([], |row| {
                    Ok(WorkspaceCatalogItem {
                        value: row.get(0)?,
                        label: row.get(1)?,
                        normalized_path: row.get(2)?,
                        agent: row.get(3)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()
                .map_err(AppError::from)
        })
    }

    fn session_conditions(
        &self,
        filters: &UsageFilters,
    ) -> AppResult<(Vec<String>, Vec<SqlValue>)> {
        let range = self.resolve_range(&filters.range, Utc::now().timestamp_millis())?;
        let mut clauses = vec![
            "s.workspace_id IN (SELECT id FROM workspaces WHERE ignored = 0)".to_string(),
            "COALESCE(s.ended_at_ms, s.started_at_ms, 0) >= ?".to_string(),
            "COALESCE(s.started_at_ms, 0) < ?".to_string(),
            format!("LOWER(TRIM({SESSION_MODEL_SQL})) <> 'codex-auto-review'"),
        ];
        let mut values = vec![
            SqlValue::Integer(range.start_ms),
            SqlValue::Integer(range.end_ms),
        ];
        if let Some(workspace) = filters.workspace_id.as_deref() {
            clauses.push("s.workspace_id = ?".into());
            values.push(SqlValue::Text(workspace.into()));
        }
        if let Some(provider) = filters.model_provider.as_deref() {
            clauses.push(format!(
                "{} = ?",
                canonical_provider_sql("s.model_provider")
            ));
            values.push(SqlValue::Text(provider.into()));
        }
        if let Some(model) = filters.model.as_deref() {
            clauses.push(format!("{SESSION_MODEL_SQL} = ?"));
            values.push(SqlValue::Text(crate::pricing::canonical_model_name(model)));
        }
        push_agent(&mut clauses, &mut values, filters, "s");
        push_archive(&mut clauses, &mut values, filters.archived, "s");
        Ok((clauses, values))
    }

    pub fn sessions(&self, query: &ListQuery) -> AppResult<Page<SessionRow>> {
        let (page, page_size, offset) = page_args(query.page, query.page_size);
        let (mut clauses, mut values) = self.session_conditions(&query.filters)?;
        push_model_vendors(
            &mut clauses,
            &mut values,
            &query.filters.model_vendors,
            SESSION_MODEL_SQL,
        );
        if !query.search.trim().is_empty() {
            clauses.push("(s.synthetic_title LIKE ? OR w.label LIKE ?)".into());
            let needle = format!("%{}%", query.search.trim());
            values.push(SqlValue::Text(needle.clone()));
            values.push(SqlValue::Text(needle));
        }
        let condition = clauses.join(" AND ");
        let order = session_order(&query.sort);
        let direction = if query.descending { "DESC" } else { "ASC" };
        let nulls_last = if matches!(query.sort.as_str(), "tps" | "ttft") {
            format!("({order}) IS NULL ASC, ")
        } else {
            String::new()
        };
        self.store.with_reader(|connection| {
            let count_sql = format!(
                "SELECT COUNT(*) FROM sessions s JOIN named_workspaces w ON w.id = s.workspace_id WHERE {condition}"
            );
            let total: i64 = connection.query_row(
                &count_sql,
                params_from_iter(values.iter()),
                |row| row.get(0),
            )?;
            let sql = format!(
                "SELECT s.id, s.synthetic_title, s.workspace_id,
                        w.label, s.started_at_ms, s.ended_at_ms,
                        s.active_ms, s.active_method, s.active_is_estimate,
                        {provider}, {SESSION_MODEL_SQL},
                        s.total_tokens,
                        s.input_tokens, s.fresh_input_tokens, s.cached_input_tokens,
                        s.output_tokens, s.reasoning_tokens, s.estimated_cost_microusd,
                        s.unpriced_event_count, s.archived, s.integrity_status,
                        l.average_latency_ms, COALESCE(l.sample_count, 0),
                        s.agent, s.parent_session_id, s.cache_write_tokens, s.cache_write_1h_tokens, s.reported_cost_microusd,
                        {session_tps}, r.measured_output, r.response_ms,
                        r.sample_count, r.estimated_count, s.output_tokens
                 FROM sessions s JOIN named_workspaces w ON w.id = s.workspace_id
                 {latency_join}
                 WHERE {condition}
                 ORDER BY {nulls_last}{order} {direction}, s.id ASC LIMIT ? OFFSET ?",
                provider = canonical_provider_sql("s.model_provider"),
                session_tps = SESSION_TPS_SQL,
                latency_join = SESSION_LATENCY_JOIN_SQL,
            );
            let mut paged_values = values;
            paged_values.push(SqlValue::Integer(i64::from(page_size)));
            paged_values.push(SqlValue::Integer(offset));
            let mut statement = connection.prepare(&sql)?;
            let items = statement
                .query_map(params_from_iter(paged_values.iter()), session_from_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Page { items, page, page_size, total: total.max(0) as u64 })
        })
    }

    pub fn models(&self, query: &ListQuery) -> AppResult<Page<ModelRow>> {
        let (page, page_size, offset) = page_args(query.page, query.page_size);
        let range = self.resolve_range(&query.filters.range, Utc::now().timestamp_millis())?;
        let (mut condition, mut values) = rollup_conditions(&query.filters, &range, "d");
        let filter_models = |alias: &str, sql: &mut String, args: &mut Vec<SqlValue>| {
            sql.push_str(&format!(
                " AND TRIM(LOWER({alias}.model_raw)) NOT IN ('', 'unknown', '(unknown)')"
            ));
            if !query.search.trim().is_empty() {
                sql.push_str(&format!(" AND {alias}.model_raw LIKE ?"));
                args.push(SqlValue::Text(format!(
                    "%{}%",
                    crate::pricing::canonical_model_name(query.search.trim())
                )));
            }
        };
        filter_models("d", &mut condition, &mut values);
        // For recent partial days, filter the request end at millisecond
        // precision. Other model-page totals keep their existing date semantics.
        let now = Utc::now().timestamp_millis();
        let precise = match query.filters.range.preset {
            super::RangePreset::Last24Hours => true,
            super::RangePreset::Custom => {
                let start = super::local_midnight_utc_ms(range.start_date, self.timezone)?;
                let next = range
                    .end_date
                    .succ_opt()
                    .ok_or_else(|| AppError::new("invalid_range", "结束日期超出范围"))?;
                range.start_ms != start
                    || range.end_ms != super::local_midnight_utc_ms(next, self.timezone)?
            }
            _ => false,
        } && self.event_detail_available(&range, now)?;
        let (timing_sql, timing_values) = if precise {
            let (mut where_sql, mut args) = super::detail_time_conditions(
                &query.filters,
                &range,
                "s",
                "e",
                "COALESCE(e.response_end_ms, e.occurred_at_ms)",
            );
            filter_models("e", &mut where_sql, &mut args);
            (format!("SELECT e.model_raw,
                        SUM(CASE WHEN e.response_ms > 0 THEN e.output_tokens ELSE 0 END) measured_output,
                        SUM(e.response_ms) response_ms, COUNT(e.response_ms) sample_count,
                        SUM(e.response_estimated) estimated_count,
                        SUM(e.output_tokens) total_output, 0 output_shift
                      FROM usage_events e JOIN sessions s ON s.id=e.session_id
                      WHERE {where_sql} GROUP BY e.model_raw"), args)
        } else {
            (format!("SELECT d.model_raw, SUM(d.measured_output) measured_output,
                         SUM(d.response_ms) response_ms, SUM(d.sample_count) sample_count,
                         SUM(d.estimated_count) estimated_count, NULL total_output, SUM(d.output_shift) output_shift
                      FROM (SELECT r.*, s.workspace_id, s.archived, s.agent
                            FROM session_daily_responses r JOIN sessions s ON s.id=r.session_id) d
                      WHERE {condition} GROUP BY d.model_raw"), values.clone())
        };
        let timing_total = if precise {
            "COALESCE(MAX(r.total_output),0)"
        } else {
            "COALESCE(SUM(d.output_tokens),0) + COALESCE(MAX(r.output_shift),0)"
        };
        let order = model_order(&query.sort);
        let direction = if query.descending { "DESC" } else { "ASC" };
        let nulls_last = if matches!(query.sort.as_str(), "tps" | "ttft") {
            format!("({order}) IS NULL ASC, ")
        } else {
            String::new()
        };
        self.store.with_reader(|connection| {
            // A response may end on a day with neither billing nor activity
            // for that model. Keep its timing visible without moving any usage.
            let scope = format!(
                "WITH responses AS ({timing_sql}),
                      usage AS MATERIALIZED (
                          SELECT model_raw, session_id, pricing_model_id, input_tokens, fresh_input_tokens,
                                 cached_input_tokens, output_tokens, reasoning_tokens, total_tokens,
                                 priced_cost_microusd, priced_event_count, unpriced_event_count,
                                 last_activity_at_ms, cache_write_tokens
                          FROM session_daily_usage d WHERE {condition}
                      ),
                      models AS (
                          SELECT model_raw FROM usage
                          UNION SELECT model_raw FROM responses WHERE measured_output > 0
                      )"
            );
            let sql = format!(
                "{scope}, latency AS (
                    SELECT d.model_raw, AVG(d.latency_ms) AS average_latency_ms, COUNT(*) AS sample_count
                    FROM (
                        SELECT l.*, s.workspace_id, s.archived
                        FROM session_turn_latencies l JOIN sessions s ON s.id = l.session_id
                    ) d WHERE {condition} GROUP BY d.model_raw
                 )
                 SELECT m.model_raw, NULLIF(MAX(d.pricing_model_id), ''),
                        COUNT(DISTINCT d.session_id), COALESCE(SUM(d.input_tokens),0),
                        COALESCE(SUM(d.fresh_input_tokens),0), COALESCE(SUM(d.cached_input_tokens),0),
                        COALESCE(SUM(d.output_tokens),0), COALESCE(SUM(d.reasoning_tokens),0),
                        COALESCE(SUM(d.total_tokens),0), COALESCE(SUM(d.priced_cost_microusd),0),
                        COALESCE(SUM(d.priced_event_count),0), COALESCE(SUM(d.unpriced_event_count),0),
                        MAX(d.last_activity_at_ms), {tps}, MAX(l.average_latency_ms),
                        COALESCE(MAX(l.sample_count), 0), COALESCE(SUM(d.cache_write_tokens),0),
                        {cache_hit_rate}, MAX(r.measured_output), MAX(r.response_ms),
                        MAX(r.sample_count), MAX(r.estimated_count), {timing_total}, COUNT(*) OVER ()
                 FROM models m LEFT JOIN usage d ON d.model_raw = m.model_raw
                 LEFT JOIN latency l ON l.model_raw = m.model_raw
                 LEFT JOIN responses r ON r.model_raw = m.model_raw
                 GROUP BY m.model_raw
                 ORDER BY {nulls_last}{order} {direction}, m.model_raw ASC LIMIT ? OFFSET ?",
                tps = MODEL_TPS_SQL,
                cache_hit_rate = cache_hit_rate_sql("d"),
            );
            let mut scope_values = timing_values;
            scope_values.extend_from_slice(&values);
            let mut paged_values = scope_values.clone();
            paged_values.extend(values);
            paged_values.push(SqlValue::Integer(i64::from(page_size)));
            paged_values.push(SqlValue::Integer(offset));
            let mut total = 0_i64;
            let mut statement = connection.prepare(&sql)?;
            let items = statement
                .query_map(params_from_iter(paged_values.iter()), |row| {
                    total = row.get(23)?;
                    let sessions: i64 = row.get(2)?;
                    let input: i64 = row.get(3)?;
                    let cached: i64 = row.get(5)?;
                    let total_tokens: i64 = row.get(8)?;
                    let cost: i64 = row.get(9)?;
                    let priced_events: i64 = row.get(10)?;
                    let priced_cost = (priced_events > 0).then_some(cost);
                    Ok(ModelRow {
                        cache_write_tokens: row.get(16)?,
                        model: row.get(0)?,
                        pricing_model_id: row.get(1)?,
                        session_count: sessions,
                        input_tokens: input,
                        fresh_input_tokens: row.get(4)?,
                        cached_input_tokens: cached,
                        output_tokens: row.get(6)?,
                        reasoning_tokens: row.get(7)?,
                        total_tokens,
                        cache_hit_rate: row.get(17)?,
                        estimated_cost_microusd: priced_cost,
                        unpriced_event_count: row.get(11)?,
                        average_cost_microusd_per_million_tokens: priced_cost
                            .map(|value| value as f64 * 1_000_000_f64 / total_tokens.max(1) as f64),
                        average_tokens_per_second: row.get(13)?,
                        tps_timing: TpsTiming::from_row(row, 18)?,
                        average_first_token_latency_ms: row.get(14)?,
                        first_token_latency_sample_count: row.get(15)?,
                        last_used_at_ms: row.get(12)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            if items.is_empty() && offset > 0 {
                total = connection.query_row(
                    &format!("{scope} SELECT COUNT(*) FROM models"),
                    params_from_iter(scope_values.iter()),
                    |row| row.get(0),
                )?;
            }
            Ok(Page {
                items,
                page,
                page_size,
                total: total.max(0) as u64,
            })
        })
    }

    pub fn heatmap(&self, query: &HeatmapQuery) -> AppResult<HeatmapSnapshot> {
        let today = Utc::now().with_timezone(&self.timezone).date_naive();
        let start = today
            .checked_sub_days(Days::new(heatmap_day_count(query.span).saturating_sub(1)))
            .ok_or_else(|| AppError::new("invalid_heatmap_range", "热力图日期范围无效"))?;
        let mut clauses = vec![
            "d.local_date BETWEEN ? AND ?".to_string(),
            "d.workspace_id IN (SELECT id FROM workspaces WHERE ignored = 0)".to_string(),
            "LOWER(TRIM(d.model_raw)) <> 'codex-auto-review'".to_string(),
        ];
        let mut values = vec![
            SqlValue::Text(start.format("%Y-%m-%d").to_string()),
            SqlValue::Text(today.format("%Y-%m-%d").to_string()),
        ];
        if let Some(workspace) = query.filters.workspace_id.as_deref() {
            clauses.push("d.workspace_id = ?".into());
            values.push(SqlValue::Text(workspace.into()));
        }
        if let Some(provider) = query.filters.model_provider.as_deref() {
            clauses.push(format!(
                "{} = ?",
                canonical_provider_sql("d.model_provider")
            ));
            values.push(SqlValue::Text(provider.into()));
        }
        if let Some(model) = query.filters.model.as_deref() {
            clauses.push("d.model_raw = ?".into());
            values.push(SqlValue::Text(crate::pricing::canonical_model_name(model)));
        }
        push_model_vendors(
            &mut clauses,
            &mut values,
            &query.filters.model_vendors,
            "d.model_raw",
        );
        push_agent(&mut clauses, &mut values, &query.filters, "d");
        push_archive(&mut clauses, &mut values, query.filters.archived, "d");
        let rows = self.store.with_reader(|connection| {
            let sql = format!(
                "SELECT d.local_date, COUNT(DISTINCT d.session_id),
                        SUM(d.total_tokens), SUM(d.active_ms), MAX(d.agent NOT IN ('workbuddy', 'zcode', 'antigravity') OR d.active_ms > 0)
                 FROM session_daily_usage d WHERE {}
                 GROUP BY d.local_date ORDER BY d.local_date",
                clauses.join(" AND ")
            );
            let mut statement = connection.prepare(&sql)?;
            statement
                .query_map(params_from_iter(values.iter()), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()
                .map_err(AppError::from)
        })?;
        let by_date: BTreeMap<_, _> = rows
            .into_iter()
            .map(|(date, sessions, tokens, active, available)| {
                (date, (sessions, tokens, active, available))
            })
            .collect();
        let mut points = Vec::new();
        let mut cursor = start;
        let mut max_value = 0_i64;
        while cursor <= today {
            let date = cursor.format("%Y-%m-%d").to_string();
            let (session_count, total_tokens, active_ms, active_timing_available) =
                by_date.get(&date).copied().unwrap_or_default();
            let value = match query.metric {
                HeatmapMetric::Sessions => session_count,
                HeatmapMetric::Tokens => total_tokens,
                HeatmapMetric::ActiveTime => active_ms,
            };
            max_value = max_value.max(value);
            points.push(HeatmapPoint {
                active_timing_available,
                date,
                value,
                session_count,
                total_tokens,
                active_ms,
            });
            cursor = cursor
                .checked_add_days(Days::new(1))
                .ok_or_else(|| AppError::new("invalid_heatmap_range", "热力图日期溢出"))?;
        }
        Ok(HeatmapSnapshot {
            metric: query.metric,
            span: query.span,
            start_date: start.format("%Y-%m-%d").to_string(),
            end_date: today.format("%Y-%m-%d").to_string(),
            points,
            max_value,
        })
    }

    pub fn tools(&self, filters: &UsageFilters) -> AppResult<ToolsSnapshot> {
        let range = self.resolve_range(&filters.range, Utc::now().timestamp_millis())?;
        let (condition, values) = tool_conditions(
            filters,
            &range.start_date_string(),
            &range.end_date_string(),
        );
        self.store.with_reader(|connection| {
            let (total_calls, unique_tools): (i64, i64) = connection.query_row(
                &format!(
                    "SELECT COALESCE(SUM(t.call_count), 0), COUNT(DISTINCT t.tool_name)
                     FROM session_daily_tool t WHERE {condition}"
                ),
                params_from_iter(values.iter()),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let top_tools = {
                let mut statement = connection.prepare(&format!(
                    "SELECT t.tool_name, t.category, t.operation_kind,
                            SUM(t.call_count), COUNT(DISTINCT t.session_id)
                     FROM session_daily_tool t WHERE {condition}
                     GROUP BY t.tool_name, t.category, t.operation_kind
                     ORDER BY SUM(t.call_count) DESC, t.tool_name LIMIT 10"
                ))?;
                statement
                    .query_map(params_from_iter(values.iter()), |row| {
                        Ok(ToolStat {
                            tool_name: row.get(0)?,
                            category: row.get(1)?,
                            operation_kind: row.get(2)?,
                            call_count: row.get(3)?,
                            session_count: row.get(4)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            let categories = {
                let mut statement = connection.prepare(&format!(
                    "SELECT t.category, SUM(t.call_count) FROM session_daily_tool t
                     WHERE {condition} GROUP BY t.category ORDER BY SUM(t.call_count) DESC"
                ))?;
                statement
                    .query_map(params_from_iter(values.iter()), |row| {
                        Ok(CategoryStat {
                            category: row.get(0)?,
                            call_count: row.get(1)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            let trend = {
                let mut statement = connection.prepare(&format!(
                    "SELECT t.local_date, SUM(t.call_count) FROM session_daily_tool t
                     WHERE {condition} GROUP BY t.local_date ORDER BY t.local_date"
                ))?;
                statement
                    .query_map(params_from_iter(values.iter()), |row| {
                        Ok(ToolTrendPoint {
                            date: row.get(0)?,
                            call_count: row.get(1)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            Ok(ToolsSnapshot {
                total_calls,
                unique_tools,
                top_tools,
                categories,
                trend,
            })
        })
    }

    pub fn session_detail(&self, session_id: &str) -> AppResult<SessionDetail> {
        self.store.with_reader(|connection| {
            let session = connection
                .query_row(
                    &format!("SELECT s.id, s.synthetic_title, s.workspace_id,
                            w.label, s.started_at_ms, s.ended_at_ms,
                            s.active_ms, s.active_method, s.active_is_estimate,
                            {provider}, {SESSION_MODEL_SQL},
                            s.total_tokens,
                            s.input_tokens, s.fresh_input_tokens, s.cached_input_tokens,
                            s.output_tokens, s.reasoning_tokens, s.estimated_cost_microusd,
                            s.unpriced_event_count, s.archived, s.integrity_status,
                            l.average_latency_ms, COALESCE(l.sample_count, 0),
                        s.agent, s.parent_session_id, s.cache_write_tokens, s.cache_write_1h_tokens, s.reported_cost_microusd,
                        {session_tps}, r.measured_output, r.response_ms,
                        r.sample_count, r.estimated_count, s.output_tokens
                     FROM sessions s JOIN named_workspaces w ON w.id = s.workspace_id
                     {latency_join}
                     WHERE s.id = ?1
                       AND LOWER(TRIM({SESSION_MODEL_SQL})) <> 'codex-auto-review'",
                        provider = canonical_provider_sql("s.model_provider"),
                        session_tps = SESSION_TPS_SQL,
                        latency_join = SESSION_LATENCY_JOIN_SQL,
                    ),
                    [session_id],
                    session_from_row,
                )
                .optional()?
                .ok_or_else(|| AppError::new("session_not_found", "会话不存在"))?;
            let parsing = connection.query_row(
                "SELECT COALESCE(sf.source_kind, 'session'), COALESCE(sf.status, 'missing'),
                        s.parser_version, s.warning_count, sf.last_error_code
                 FROM sessions s LEFT JOIN source_files sf ON sf.id = s.source_file_id
                 WHERE s.id = ?1",
                [session_id],
                |row| {
                    Ok(SessionParsingSummary {
                        source_kind: row.get(0)?,
                        source_status: row.get(1)?,
                        parser_version: row.get(2)?,
                        warning_count: row.get(3)?,
                        last_error_code: row.get(4)?,
                    })
                },
            )?;
            let model_segments = {
                let mut statement = connection.prepare(
                    &format!("SELECT MIN(segment_index), MIN(started_at_ms), MAX(ended_at_ms),
                            {provider}, model_raw, SUM(input_tokens),
                            SUM(cached_input_tokens), SUM(output_tokens),
                            SUM(reasoning_tokens), SUM(estimated_cost_microusd),
                            SUM(unpriced_event_count)
                     FROM session_model_segments
                     WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'
                     GROUP BY model_provider, model_raw
                     ORDER BY MIN(started_at_ms), model_raw",
                        provider = canonical_provider_sql("model_provider")
                    ),
                )?;
                statement
                    .query_map([session_id], |row| {
                        Ok(ModelSegmentRow {
                            segment_index: row.get(0)?, started_at_ms: row.get(1)?,
                            ended_at_ms: row.get(2)?, provider: row.get(3)?, model: row.get(4)?,
                            input_tokens: row.get(5)?, cached_input_tokens: row.get(6)?,
                            output_tokens: row.get(7)?, reasoning_tokens: row.get(8)?,
                            estimated_cost_microusd: row.get(9)?, unpriced_event_count: row.get(10)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            let activity_segments = {
                let mut statement = connection.prepare(
                    "SELECT segment_index, started_at_ms, ended_at_ms, active_ms, method, is_estimate
                     FROM activity_segments
                     WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'
                     ORDER BY segment_index",
                )?;
                statement
                    .query_map([session_id], |row| {
                        Ok(ActivitySegmentRow {
                            segment_index: row.get(0)?, started_at_ms: row.get(1)?,
                            ended_at_ms: row.get(2)?, active_ms: row.get(3)?,
                            method: row.get(4)?, is_estimate: row.get::<_, i64>(5)? != 0,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            let tools = {
                let mut statement = connection.prepare(
                    "SELECT tool_name, category, operation_kind, SUM(call_count), 1
                     FROM session_daily_tool WHERE session_id = ?1
                     GROUP BY tool_name, category, operation_kind ORDER BY SUM(call_count) DESC",
                )?;
                statement
                    .query_map([session_id], |row| {
                        Ok(ToolStat {
                            tool_name: row.get(0)?, category: row.get(1)?, operation_kind: row.get(2)?,
                            call_count: row.get(3)?, session_count: row.get(4)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            let retained_event_count: i64 = connection.query_row(
                "SELECT COUNT(*) FROM usage_events
                 WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'",
                [session_id],
                |row| row.get(0),
            )?;
            let recent_usage_events = {
                let mut statement = connection.prepare(
                    &format!("SELECT id, occurred_at_ms, {provider}, model_raw,
                            input_tokens, cached_input_tokens, output_tokens,
                            reasoning_tokens, total_tokens, estimated_cost_microusd, integrity_status, cache_write_tokens, cache_write_1h_tokens, reported_cost_microusd
                     FROM usage_events
                     WHERE session_id = ?1 AND LOWER(TRIM(model_raw)) <> 'codex-auto-review'
                     ORDER BY occurred_at_ms DESC, id DESC LIMIT 200",
                        provider = canonical_provider_sql("model_provider")
                    ),
                )?;
                statement
                    .query_map([session_id], usage_event_from_row)?
                    .collect::<Result<Vec<_>, _>>()?
            };
            Ok(SessionDetail {
                session, parsing, model_segments, activity_segments, tools,
                recent_usage_events, retained_event_count,
            })
        })
    }

    pub fn usage_events(
        &self,
        session_id: &str,
        page: u32,
        requested_page_size: u32,
        vendors: &[String],
    ) -> AppResult<Page<UsageEventRow>> {
        let (page, page_size, offset) = page_args(page, requested_page_size);
        let mut clauses = vec![
            "session_id = ?".to_string(),
            "LOWER(TRIM(model_raw)) <> 'codex-auto-review'".to_string(),
        ];
        let mut values = vec![SqlValue::Text(session_id.into())];
        push_model_vendors(&mut clauses, &mut values, vendors, "model_raw");
        let condition = clauses.join(" AND ");
        self.store.with_reader(|connection| {
            let total: i64 = connection.query_row(
                &format!("SELECT COUNT(*) FROM usage_events WHERE {condition}"),
                params_from_iter(values.iter()),
                |row| row.get(0),
            )?;
            let mut statement = connection.prepare(&format!(
                "SELECT id, occurred_at_ms, {provider}, model_raw,
                        input_tokens, cached_input_tokens, output_tokens,
                        reasoning_tokens, total_tokens, estimated_cost_microusd, integrity_status, cache_write_tokens, cache_write_1h_tokens, reported_cost_microusd
                 FROM usage_events
                 WHERE {condition}
                 ORDER BY occurred_at_ms DESC, id DESC LIMIT ? OFFSET ?",
                provider = canonical_provider_sql("model_provider")
            ))?;
            values.extend([
                SqlValue::Integer(i64::from(page_size)),
                SqlValue::Integer(offset),
            ]);
            let items = statement
                .query_map(params_from_iter(values.iter()), usage_event_from_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Page {
                items,
                page,
                page_size,
                total: total.max(0) as u64,
            })
        })
    }

    pub fn diagnostics(&self) -> AppResult<DiagnosticsSnapshot> {
        let (indexed_sessions, retained_usage_events, retained_tool_events, sources, recent_runs) =
            self.store.with_reader(|connection| {
                let indexed_sessions = connection.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
                let retained_usage_events = connection.query_row("SELECT COUNT(*) FROM usage_events", [], |row| row.get(0))?;
                let retained_tool_events = connection.query_row("SELECT COUNT(*) FROM tool_events", [], |row| row.get(0))?;
                let sources = {
                    let mut statement = connection.prepare(
                        "SELECT source_kind, relative_path, status, file_size, safe_offset,
                                logs_rowid_watermark, parser_version, last_error_code, last_seen_at_ms, agent
                         FROM source_files ORDER BY source_kind, relative_path LIMIT 5000",
                    )?;
                    statement.query_map([], |row| {
                        Ok(DiagnosticSource {
                            agent: row.get(9)?,
                            kind: row.get(0)?, relative_path: row.get(1)?, status: row.get(2)?,
                            file_size: row.get(3)?, safe_offset: row.get(4)?,
                            logs_rowid_watermark: row.get(5)?, parser_version: row.get(6)?,
                            last_error_code: row.get(7)?, last_seen_at_ms: row.get(8)?,
                        })
                    })?.collect::<Result<Vec<_>, _>>()?
                };
                let recent_runs = {
                    let mut statement = connection.prepare(
                        "SELECT id, mode, status, stage, started_at_ms, finished_at_ms,
                                files_completed, files_total, bytes_read, records_skipped,
                                elapsed_ms, parse_failures, error_code
                         FROM sync_runs ORDER BY started_at_ms DESC LIMIT 20",
                    )?;
                    statement.query_map([], |row| {
                        Ok(RecentSyncRun {
                            id: row.get(0)?, mode: row.get(1)?, status: row.get(2)?, stage: row.get(3)?,
                            started_at_ms: row.get(4)?, finished_at_ms: row.get(5)?,
                            files_completed: row.get(6)?, files_total: row.get(7)?, bytes_read: row.get(8)?,
                            records_skipped: row.get(9)?, elapsed_ms: row.get(10)?,
                            parse_failures: row.get(11)?, error_code: row.get(12)?,
                        })
                    })?.collect::<Result<Vec<_>, _>>()?
                };
                Ok((indexed_sessions, retained_usage_events, retained_tool_events, sources, recent_runs))
            })?;
        Ok(DiagnosticsSnapshot {
            database_size_bytes: self.store.database_size_bytes()?,
            database_integrity_ok: self.store.integrity_check()?,
            schema_version: self.store.schema_version()?,
            parser_version: PARSER_VERSION,
            indexed_sessions,
            retained_usage_events,
            retained_tool_events,
            sources,
            recent_runs,
            generated_at_ms: Utc::now().timestamp_millis(),
        })
    }
}

const SESSION_MODEL_SQL: &str = "COALESCE(NULLIF(s.primary_model_raw, ''), s.latest_model_raw)";

// Aggregate timing separately so joining it cannot multiply usage totals.
const SESSION_LATENCY_JOIN_SQL: &str = "LEFT JOIN (
    SELECT session_id, AVG(latency_ms) AS average_latency_ms, COUNT(*) AS sample_count
    FROM session_turn_latencies WHERE LOWER(TRIM(model_raw)) <> 'codex-auto-review'
    GROUP BY session_id
) l ON l.session_id = s.id
LEFT JOIN (
    SELECT session_id, SUM(measured_output) measured_output, SUM(response_ms) response_ms,
           SUM(sample_count) sample_count, SUM(estimated_count) estimated_count
    FROM session_daily_responses GROUP BY session_id
) r ON r.session_id = s.id";

// Both sides of the rate must come from the same measured requests. MAX reads
// the single model aggregate without multiplying it across price brackets.
const SESSION_TPS_SQL: &str = "r.measured_output * 1000.0 / NULLIF(r.response_ms, 0)";
const MODEL_TPS_SQL: &str = "MAX(r.measured_output) * 1000.0 / NULLIF(MAX(r.response_ms), 0)";

fn session_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    let model: String = row.get(10)?;
    Ok(SessionRow {
        active_timing_available: row.get::<_, String>(7)? != "unknown",
        agent: row.get(23)?,
        parent_session_id: row.get(24)?,
        cache_write_tokens: row.get(25)?,
        cache_write_1h_tokens: row.get(26)?,
        reported_cost_microusd: row.get(27)?,
        id: row.get(0)?,
        title: row.get(1)?,
        workspace_id: row.get(2)?,
        workspace_label: row.get(3)?,
        started_at_ms: row.get(4)?,
        ended_at_ms: row.get(5)?,
        active_ms: row.get(6)?,
        active_method: row.get(7)?,
        active_is_estimate: row.get::<_, i64>(8)? != 0,
        model_provider: row.get(9)?,
        model_vendor: model_vendor(&model).into(),
        latest_model: model,
        total_tokens: row.get(11)?,
        input_tokens: row.get(12)?,
        fresh_input_tokens: row.get(13)?,
        cached_input_tokens: row.get(14)?,
        output_tokens: row.get(15)?,
        reasoning_tokens: row.get(16)?,
        tokens_per_second: row.get(28)?,
        tps_timing: TpsTiming::from_row(row, 29)?,
        average_first_token_latency_ms: row.get(21)?,
        first_token_latency_sample_count: row.get(22)?,
        estimated_cost_microusd: row.get(17)?,
        unpriced_event_count: row.get(18)?,
        archived: row.get::<_, i64>(19)? != 0,
        integrity_status: row.get(20)?,
    })
}

fn usage_event_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<UsageEventRow> {
    let model: String = row.get(3)?;
    Ok(UsageEventRow {
        cache_write_tokens: row.get(11)?,
        cache_write_1h_tokens: row.get(12)?,
        reported_cost_microusd: row.get(13)?,
        id: row.get(0)?,
        occurred_at_ms: row.get(1)?,
        provider: row.get(2)?,
        model_vendor: model_vendor(&model).into(),
        model,
        input_tokens: row.get(4)?,
        cached_input_tokens: row.get(5)?,
        output_tokens: row.get(6)?,
        reasoning_tokens: row.get(7)?,
        total_tokens: row.get(8)?,
        estimated_cost_microusd: row.get(9)?,
        integrity_status: row.get(10)?,
    })
}

fn page_args(page: u32, requested_size: u32) -> (u32, u32, i64) {
    let page_size = requested_size.clamp(1, 100);
    let offset = i64::from(page).saturating_mul(i64::from(page_size));
    (page, page_size, offset)
}

fn workspace_order(sort: &str) -> &'static str {
    match sort {
        "tokens" => "SUM(d.total_tokens)",
        "cost" => "SUM(d.priced_cost_microusd)",
        "active_time" => "SUM(d.active_ms)",
        "sessions" => "COUNT(DISTINCT d.session_id)",
        "name" => "w.label COLLATE NOCASE",
        _ => "MAX(d.last_activity_at_ms)",
    }
}

fn session_order(sort: &str) -> &'static str {
    match sort {
        "tokens" => "s.total_tokens",
        "cost" => "s.estimated_cost_microusd",
        "active_time" => "s.active_ms",
        "tps" => SESSION_TPS_SQL,
        "ttft" => "l.average_latency_ms",
        "started" => "s.started_at_ms",
        _ => "COALESCE(s.ended_at_ms, s.started_at_ms)",
    }
}

fn model_order(sort: &str) -> &'static str {
    match sort {
        "sessions" => "COUNT(DISTINCT d.session_id)",
        "cost" => "COALESCE(SUM(d.priced_cost_microusd),0)",
        "name" => "model_strength_key(m.model_raw)",
        "recent" => "MAX(d.last_activity_at_ms)",
        "tps" => MODEL_TPS_SQL,
        "ttft" => "MAX(l.average_latency_ms)",
        _ => "COALESCE(SUM(d.total_tokens),0)",
    }
}

fn tool_conditions(
    filters: &UsageFilters,
    start_date: &str,
    end_date: &str,
) -> (String, Vec<SqlValue>) {
    let mut clauses = vec![
        "t.local_date BETWEEN ? AND ?".to_string(),
        "t.workspace_id IN (SELECT id FROM workspaces WHERE ignored = 0)".to_string(),
    ];
    let mut values = vec![
        SqlValue::Text(start_date.into()),
        SqlValue::Text(end_date.into()),
    ];
    if let Some(workspace) = filters.workspace_id.as_deref() {
        clauses.push("t.workspace_id = ?".into());
        values.push(SqlValue::Text(workspace.into()));
    }
    push_agent(&mut clauses, &mut values, filters, "t");
    push_archive(&mut clauses, &mut values, filters.archived, "t");
    if filters.model_provider.is_some()
        || filters.model.is_some()
        || !filters.model_vendors.is_empty()
    {
        let mut nested = vec!["u.session_id = t.session_id".to_string()];
        if let Some(provider) = filters.model_provider.as_deref() {
            nested.push(format!(
                "{} = ?",
                canonical_provider_sql("u.model_provider")
            ));
            values.push(SqlValue::Text(provider.into()));
        }
        if let Some(model) = filters.model.as_deref() {
            nested.push("u.model_raw = ?".into());
            values.push(SqlValue::Text(crate::pricing::canonical_model_name(model)));
        }
        if !filters.model_vendors.is_empty() {
            nested.push("u.local_date = t.local_date".into());
            push_model_vendors(
                &mut nested,
                &mut values,
                &filters.model_vendors,
                "u.model_raw",
            );
        }
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM session_daily_usage u WHERE {})",
            nested.join(" AND ")
        ));
    }
    (clauses.join(" AND "), values)
}

fn default_page_size() -> u32 {
    25
}

fn heatmap_day_count(span: HeatmapSpan) -> u64 {
    match span {
        HeatmapSpan::Week => 7,
        HeatmapSpan::Month => 30,
        HeatmapSpan::Year => 365,
    }
}
fn default_true() -> bool {
    true
}

impl Serialize for HeatmapMetric {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(match self {
            Self::Sessions => "sessions",
            Self::Tokens => "tokens",
            Self::ActiveTime => "active_time",
        })
    }
}

impl Serialize for HeatmapSpan {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(match self {
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{ArchiveFilter, RangePreset, RangeSelection};
    use rusqlite::params;

    fn filters() -> UsageFilters {
        UsageFilters {
            agent: None,
            range: RangeSelection {
                preset: RangePreset::Custom,
                start_ms: Some(1_783_641_600_000),
                end_ms: Some(1_783_728_000_000),
                live_end: false,
            },
            workspace_id: None,
            model_provider: None,
            model_vendors: Vec::new(),
            model: None,
            archived: ArchiveFilter::All,
        }
    }

    fn list_query() -> ListQuery {
        ListQuery {
            filters: filters(),
            workspace_ids: None,
            search: String::new(),
            sort: String::new(),
            descending: true,
            page: 0,
            page_size: 25,
        }
    }

    fn tps_query() -> UsageQuery {
        let query = crate::query::tests::seeded_query();
        query.store.with_writer(|transaction| {
            transaction.execute(
                "UPDATE sessions SET output_tokens = 600, reasoning_tokens = 100,
                        total_tokens = input_tokens + 600, active_ms = 10000 WHERE id = 's1'",
                [],
            )?;
            transaction.execute(
                "UPDATE session_daily_usage SET output_tokens = 600, reasoning_tokens = 100,
                        total_tokens = input_tokens + 600, active_ms = 10000",
                [],
            )?;
            for (id, model, provider, output, reasoning, active_ms, archived) in [
                ("s2", "gpt-5.6-sol", "openai", 600, 200, 30000, 1),
                ("s3", "gpt-null", "openai", 50, 10, 0, 0),
                ("s4", "gpt-zero", "openai", 0, 0, 1000, 0),
                ("s5", "gpt-quick", "anthropic", 100, 25, 1000, 0),
            ] {
                transaction.execute(
                    "INSERT INTO sessions (
                        id, workspace_id, synthetic_title, started_at_ms, ended_at_ms,
                        model_provider, latest_model_raw, primary_model_raw, output_tokens,
                        reasoning_tokens, total_tokens, active_ms, archived, parser_version, updated_at_ms
                     ) VALUES (?1, 'w1', ?1, 1783641601000, 1783641641000,
                               ?3, ?2, ?2, ?4, ?5, ?4, ?6, ?7, 1, 0)",
                    params![id, model, provider, output, reasoning, active_ms, archived],
                )?;
                transaction.execute(
                    "INSERT INTO session_daily_usage (
                        session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                        workspace_id, model_provider, model_raw, archived, active_ms,
                        output_tokens, reasoning_tokens, total_tokens
                     ) VALUES (?1, '2026-07-10', 'UTC', 1783641600000, 1783728000000,
                               'w1', ?3, ?2, ?7, ?6, ?4, ?5, ?4)",
                    params![id, model, provider, output, reasoning, active_ms, archived],
                )?;
            }
            // A second model in one session and an out-of-range day must not
            // borrow the session's full duration or affect the selected model.
            transaction.execute(
                "INSERT INTO session_daily_usage (
                    session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                    workspace_id, model_provider, model_raw, archived, active_ms,
                    output_tokens, total_tokens
                 ) VALUES ('s2', '2026-07-10', 'UTC', 1783641600000, 1783728000000,
                           'w1', 'openai', 'gpt-other', 1, 2000, 100, 100),
                          ('s2', '2026-07-11', 'UTC', 1783728000000, 1783814400000,
                           'w1', 'openai', 'gpt-5.6-sol', 1, 1000, 9000, 9000)",
                [],
            )?;
            transaction.execute(
                "INSERT INTO session_daily_responses (session_id,source_file_id,local_date,timezone_id,
                    model_provider,model_raw,measured_output,response_ms,sample_count,estimated_count)
                 SELECT session_id,(SELECT id FROM source_files WHERE source_key='jsonl:s1'),local_date,
                    timezone_id,model_provider,model_raw,output_tokens,active_ms,1,1
                 FROM session_daily_usage WHERE output_tokens>0 AND active_ms>0", [])?;
            transaction.execute("UPDATE sessions SET output_tokens=9700 WHERE id='s2'", [])?;
            transaction.execute("DELETE FROM usage_events", [])?;
            Ok(())
        }).unwrap();
        query
    }

    fn latency_query() -> UsageQuery {
        let query = tps_query();
        query.store.with_writer(|transaction| {
            // The existing model list merges names across canonical providers.
            transaction.execute("UPDATE session_daily_usage SET model_provider = 'codex_local_access' WHERE session_id = 's2' AND model_raw = 'gpt-5.6-sol'", [])?;
            transaction.execute("UPDATE sessions SET model_provider = 'codex_local_access' WHERE id = 's2'", [])?;
            for (offset, (session, model, provider, date, latency)) in [
                ("s1", "gpt-5.6-sol", "openai", "2026-07-10", 1000),
                ("s1", "gpt-5.6-sol", "openai", "2026-07-10", 3000),
                ("s2", "gpt-5.6-sol", "codex_local_access", "2026-07-10", 9000),
                ("s2", "gpt-other", "openai", "2026-07-10", 500),
                ("s2", "gpt-5.6-sol", "codex_local_access", "2026-07-11", 19000),
                ("s4", "gpt-zero", "openai", "2026-07-10", 0),
                ("s5", "gpt-quick", "anthropic", "2026-07-10", 250),
                ("s1", "codex-auto-review", "openai", "2026-07-10", 1000000),
            ].into_iter().enumerate() {
                transaction.execute(
                    "INSERT INTO session_turn_latencies (
                        source_file_id, session_id, byte_offset, turn_id, occurred_at_ms,
                        local_date, timezone_id, model_provider, model_raw, latency_ms
                     ) VALUES ((SELECT id FROM source_files WHERE source_key = 'jsonl:s1'),
                               ?1, ?2, ?3, 1783641601000, ?4, 'UTC', ?5, ?6, ?7)",
                    params![session, offset as i64, format!("turn-{offset}"), date, provider, model, latency],
                )?;
            }
            Ok(())
        }).unwrap();
        query
    }

    #[test]
    fn first_token_latency_averages_turns_and_obeys_model_filters_without_multiplying_usage() {
        let query = latency_query();
        let mut request = list_query();
        request.filters.model = Some("gpt-5.6-sol".into());
        let model = query.models(&request).unwrap().items.remove(0);
        assert_eq!(model.session_count, 2);
        assert_eq!(model.output_tokens, 1200);
        assert_eq!(model.estimated_cost_microusd, Some(500));
        assert_eq!(model.first_token_latency_sample_count, 3);
        assert_eq!(model.average_first_token_latency_ms, Some(13000.0 / 3.0));
        let session = query.session_detail("s1").unwrap().session;
        assert_eq!(session.total_tokens, 700);
        assert_eq!(session.first_token_latency_sample_count, 2);
        assert_eq!(session.average_first_token_latency_ms, Some(2000.0));
        // Session rows and details report lifetime timing, even for a narrow date filter.
        let row = query
            .sessions(&request)
            .unwrap()
            .items
            .into_iter()
            .find(|row| row.id == "s2")
            .unwrap();
        assert_eq!(row.average_first_token_latency_ms, Some(9500.0));
        assert_eq!(row.first_token_latency_sample_count, 3);
        request.filters.archived = ArchiveFilter::Active;
        assert_eq!(
            query.models(&request).unwrap().items[0].average_first_token_latency_ms,
            Some(2000.0)
        );
        request.filters.archived = ArchiveFilter::All;
        request.filters.model_provider = Some("custom".into());
        assert_eq!(
            query.models(&request).unwrap().items[0].average_first_token_latency_ms,
            Some(9000.0)
        );
        request.filters.model_provider = Some("openai".into());
        assert_eq!(
            query.models(&request).unwrap().items[0].first_token_latency_sample_count,
            2
        );
        request.filters.model_provider = None;
        request.filters.range.start_ms = Some(1_783_728_000_000);
        request.filters.range.end_ms = Some(1_783_814_400_000);
        assert_eq!(
            query.models(&request).unwrap().items[0].average_first_token_latency_ms,
            Some(19000.0)
        );
        request = list_query();
        request.filters.model = Some("gpt-other".into());
        assert_eq!(
            query.models(&request).unwrap().items[0].average_first_token_latency_ms,
            Some(500.0)
        );
        request.filters.workspace_id = Some("missing-workspace".into());
        assert!(query.models(&request).unwrap().items.is_empty());
        query
            .store
            .with_writer(|transaction| {
                transaction.execute("UPDATE workspaces SET ignored = 1 WHERE id = 'w1'", [])?;
                Ok(())
            })
            .unwrap();
        assert!(query.models(&list_query()).unwrap().items.is_empty());
        assert!(query.sessions(&list_query()).unwrap().items.is_empty());
    }

    #[test]
    fn first_token_latency_sorting_distinguishes_zero_from_missing_and_paginates() {
        let query = latency_query();
        let mut request = list_query();
        request.sort = "ttft".into();
        for (descending, session_ids, model_names) in [
            (
                true,
                vec!["s2", "s1", "s5", "s4", "s3"],
                vec![
                    "gpt-5.6-sol",
                    "gpt-other",
                    "gpt-quick",
                    "gpt-zero",
                    "gpt-null",
                ],
            ),
            (
                false,
                vec!["s4", "s5", "s1", "s2", "s3"],
                vec![
                    "gpt-zero",
                    "gpt-quick",
                    "gpt-other",
                    "gpt-5.6-sol",
                    "gpt-null",
                ],
            ),
        ] {
            request.descending = descending;
            let sessions = query.sessions(&request).unwrap();
            assert_eq!(
                sessions
                    .items
                    .iter()
                    .map(|row| row.id.as_str())
                    .collect::<Vec<_>>(),
                session_ids
            );
            assert_eq!(
                sessions
                    .items
                    .last()
                    .unwrap()
                    .average_first_token_latency_ms,
                None
            );
            assert_eq!(
                sessions
                    .items
                    .last()
                    .unwrap()
                    .first_token_latency_sample_count,
                0
            );
            let models = query.models(&request).unwrap();
            assert_eq!(
                models
                    .items
                    .iter()
                    .map(|row| row.model.as_str())
                    .collect::<Vec<_>>(),
                model_names
            );
            assert_eq!(
                models.items.last().unwrap().average_first_token_latency_ms,
                None
            );
            assert_eq!(
                models
                    .items
                    .last()
                    .unwrap()
                    .first_token_latency_sample_count,
                0
            );
            assert_eq!(
                models
                    .items
                    .iter()
                    .find(|row| row.model == "gpt-zero")
                    .unwrap()
                    .average_first_token_latency_ms,
                Some(0.0)
            );
        }
        request.page_size = 2;
        request.page = 2;
        assert_eq!(query.sessions(&request).unwrap().items[0].id, "s3");
        assert_eq!(query.models(&request).unwrap().items[0].model, "gpt-null");
    }

    #[test]
    fn tps_uses_measured_responses_and_survives_event_retention() {
        let query = tps_query();
        let sessions = query.sessions(&list_query()).unwrap();
        let session = sessions.items.iter().find(|row| row.id == "s1").unwrap();
        let detail = query.session_detail("s1").unwrap();
        assert_eq!(session.tokens_per_second, Some(60.0));
        assert_eq!(session.tps_timing.coverage, Some(1.0));
        assert_eq!(session.tokens_per_second, detail.session.tokens_per_second);
        assert_eq!(detail.retained_event_count, 0);
        assert_eq!(
            query
                .session_detail("s3")
                .unwrap()
                .session
                .tokens_per_second,
            None
        );
        assert_eq!(
            query
                .session_detail("s4")
                .unwrap()
                .session
                .tokens_per_second,
            None
        );
    }

    #[test]
    fn model_tps_excludes_untimed_usage_without_changing_totals_or_sorting() {
        let query = tps_query();
        query
            .store
            .with_writer(|transaction| {
                transaction.execute(
                    "UPDATE session_daily_usage SET model_raw = 'gpt-5.6-sol',
                    output_tokens = 50000, total_tokens = 50000 WHERE session_id = 's3'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let mut request = list_query();
        request.sort = "tps".into();
        let models = query.models(&request).unwrap();
        assert_eq!(
            models
                .items
                .iter()
                .map(|row| row.model.as_str())
                .collect::<Vec<_>>(),
            vec!["gpt-quick", "gpt-other", "gpt-5.6-sol", "gpt-zero"],
        );
        let model = models
            .items
            .iter()
            .find(|row| row.model == "gpt-5.6-sol")
            .unwrap();
        assert_eq!(model.average_tokens_per_second, Some(30.0));
        assert_eq!(model.output_tokens, 51200);
        assert_eq!(model.tps_timing.measured_output, 1200);
        assert_eq!(model.tps_timing.coverage, Some(1200.0 / 51200.0));
        assert_eq!(model.session_count, 3);
        request.descending = false;
        assert_eq!(
            query.models(&request).unwrap().items[0].model,
            "gpt-5.6-sol"
        );
        request.filters.model = Some("gpt-5.6-sol".into());
        request.filters.archived = ArchiveFilter::Active;
        let model = query.models(&request).unwrap().items.remove(0);
        assert_eq!(model.average_tokens_per_second, Some(60.0));
        assert_eq!(model.output_tokens, 50600);
    }

    #[test]
    fn model_tps_is_time_weighted_and_follows_model_date_and_archive_filters() {
        let query = tps_query();
        let mut request = list_query();
        request.filters.model = Some("gpt-5.6-sol".into());
        let models = query.models(&request).unwrap();
        assert_eq!(models.total, 1);
        assert_eq!(models.items[0].session_count, 2);
        assert_eq!(models.items[0].average_tokens_per_second, Some(30.0));
        request.filters.archived = ArchiveFilter::Active;
        assert_eq!(
            query.models(&request).unwrap().items[0].average_tokens_per_second,
            Some(60.0)
        );
        request.filters.archived = ArchiveFilter::All;
        request.filters.range.start_ms = Some(1_783_728_000_000);
        request.filters.range.end_ms = Some(1_783_814_400_000);
        assert_eq!(
            query.models(&request).unwrap().items[0].average_tokens_per_second,
            Some(9000.0)
        );
        request = list_query();
        request.filters.model = Some("gpt-other".into());
        assert_eq!(
            query.models(&request).unwrap().items[0].average_tokens_per_second,
            Some(50.0)
        );
        request.filters.model_provider = Some("custom".into());
        assert!(query.models(&request).unwrap().items.is_empty());
        request.filters.model = Some("gpt-quick".into());
        assert!(query.models(&request).unwrap().items.is_empty());
        request.filters.model_provider = Some("anthropic".into());
        assert_eq!(
            query.models(&request).unwrap().items[0].average_tokens_per_second,
            Some(100.0)
        );
    }

    #[test]
    fn tps_sorting_keeps_missing_values_last_in_both_directions_and_paginates() {
        let query = tps_query();
        let mut request = list_query();
        request.sort = "tps".into();
        for (descending, session_ids, model_names) in [
            (
                true,
                vec!["s2", "s5", "s1", "s3", "s4"],
                vec![
                    "gpt-quick",
                    "gpt-other",
                    "gpt-5.6-sol",
                    "gpt-null",
                    "gpt-zero",
                ],
            ),
            (
                false,
                vec!["s1", "s5", "s2", "s3", "s4"],
                vec![
                    "gpt-5.6-sol",
                    "gpt-other",
                    "gpt-quick",
                    "gpt-null",
                    "gpt-zero",
                ],
            ),
        ] {
            request.descending = descending;
            let sessions = query.sessions(&request).unwrap();
            assert_eq!(
                sessions
                    .items
                    .iter()
                    .map(|row| row.id.as_str())
                    .collect::<Vec<_>>(),
                session_ids
            );
            let models = query.models(&request).unwrap();
            assert_eq!(
                models
                    .items
                    .iter()
                    .map(|row| row.model.as_str())
                    .collect::<Vec<_>>(),
                model_names
            );
            assert_eq!(models.items.last().unwrap().average_tokens_per_second, None);
            assert_eq!(
                models
                    .items
                    .iter()
                    .find(|row| row.model == "gpt-zero")
                    .unwrap()
                    .average_tokens_per_second,
                None
            );
        }
        request.page_size = 2;
        request.page = 2;
        assert_eq!(query.sessions(&request).unwrap().items[0].id, "s4");
        assert_eq!(query.models(&request).unwrap().items[0].model, "gpt-zero");
    }

    #[test]
    fn session_vendor_filters_match_model_identity_across_routes_before_paging() {
        let query = latency_query();
        query
            .store
            .with_writer(|transaction| {
                transaction.execute(
                    "UPDATE sessions SET primary_model_raw = 'claude-sonnet-4-6',
                        model_provider = 'custom' WHERE id = 's5'",
                    [],
                )?;
                for (offset, model) in [
                    "gpt-6.1-sol-fast",
                    "claude-sonnet-4-6",
                    "unrecognized-model",
                ]
                .into_iter()
                .enumerate()
                {
                    transaction.execute(
                        "INSERT INTO usage_events (
                        event_key, source_file_id, session_id, byte_offset, event_ordinal,
                        occurred_at_ms, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                        model_provider, model_raw, input_tokens, fresh_input_tokens,
                        cached_input_tokens, output_tokens, reasoning_tokens, total_tokens
                     ) VALUES (
                        ?1, (SELECT id FROM source_files WHERE source_key = 'jsonl:s1'),
                        's2', ?2, ?2, 1783641601000, '2026-07-10', 'UTC',
                        1783641600000, 1783728000000, 'custom', ?3, 10, 10, 0, 0, 0, 10
                     )",
                        params![format!("s2:{offset}"), offset as i64, model],
                    )?;
                }
                Ok(())
            })
            .unwrap();

        let mut request = list_query();
        request.filters.model_provider = Some("custom".into());
        request.filters.model_vendors = vec!["openai".into(), "anthropic".into()];
        request.page_size = 1;
        let first = query.sessions(&request).unwrap();
        assert_eq!(first.total, 2);
        assert_eq!(first.items[0].model_provider, "custom");
        assert_eq!(first.items[0].model_vendor, "openai");
        request.page = 1;
        assert_eq!(
            query.sessions(&request).unwrap().items[0].model_vendor,
            "anthropic"
        );

        let events = query
            .usage_events("s2", 0, 1, &request.filters.model_vendors)
            .unwrap();
        assert_eq!(events.total, 2);
        assert_eq!(events.items[0].model_vendor, "anthropic");
        let events = query
            .usage_events("s2", 1, 1, &request.filters.model_vendors)
            .unwrap();
        assert_eq!(events.items[0].model_vendor, "openai");
        assert_eq!(query.usage_events("s2", 0, 1, &[]).unwrap().total, 3);
    }

    #[test]
    fn vendor_filter_is_shared_by_usage_views_and_keeps_other_vendors_selectable() {
        let query = crate::query::tests::seeded_query();
        query.store.with_writer(|transaction| {
            transaction.execute(
                "INSERT INTO session_daily_usage (
                    session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                    workspace_id, model_provider, model_raw, pricing_model_id, archived,
                    active_ms, input_tokens, fresh_input_tokens, cached_input_tokens,
                    output_tokens, reasoning_tokens, total_tokens, priced_cost_microusd,
                    priced_event_count, unpriced_event_count, last_activity_at_ms
                 ) SELECT session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                          workspace_id, 'custom', 'claude-sonnet-4-6', 'claude-sonnet-4-6', archived,
                          800, 60, 60, 0, 20, 0, 80, 800, 1, 0, last_activity_at_ms + 100
                   FROM session_daily_usage WHERE session_id = 's1'",
                [],
            )?;
            transaction.execute(
                "INSERT INTO usage_events (
                    event_key, source_file_id, session_id, byte_offset, event_ordinal,
                    occurred_at_ms, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                    model_provider, model_raw, input_tokens, fresh_input_tokens, cached_input_tokens,
                    output_tokens, reasoning_tokens, total_tokens, estimated_cost_microusd
                 ) SELECT event_key || ':claude', source_file_id, session_id, byte_offset + 1, event_ordinal + 1,
                          occurred_at_ms + 100, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                          'custom', 'claude-sonnet-4-6', 60, 60, 0, 20, 0, 80, 800
                   FROM usage_events WHERE session_id = 's1'",
                [],
            )?;
            transaction.execute(
                "INSERT INTO activity_segments (
                    session_id, segment_index, started_at_ms, ended_at_ms, active_ms,
                    method, is_estimate, local_date, timezone_id, model_provider, model_raw
                 ) VALUES ('s1', 1, 1783641601100, 1783641601900, 800,
                           'lifecycle', 0, '2026-07-10', 'UTC', 'custom', 'claude-sonnet-4-6')",
                [],
            )?;
            transaction.execute(
                "INSERT INTO session_daily_tool (
                    session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                    workspace_id, archived, tool_name, category, operation_kind, call_count, last_activity_at_ms
                 ) VALUES ('s1', '2026-07-11', 'UTC', 1783728000000, 1783814400000,
                           'w1', 0, 'apply_patch', 'edit', 'mutating', 7, 1783728001000)",
                [],
            )?;
            Ok(())
        }).unwrap();
        let mut request = list_query();
        request.filters.model_vendors = vec!["anthropic".into()];
        let detail = query.dashboard(&request.filters).unwrap();
        assert_eq!(detail.hero.real_total_tokens, 80);
        assert_eq!(detail.hero.active_ms, 800);
        assert_eq!(detail.filter_options.vendors, ["anthropic", "openai"]);
        assert_eq!(
            detail
                .trend
                .iter()
                .map(|point| point.total_tokens)
                .sum::<i64>(),
            80
        );
        assert_eq!(
            query.models(&request).unwrap().items[0].model,
            "claude-sonnet-4-6"
        );
        assert_eq!(
            query.workspaces(&request).unwrap().items[0].total_tokens,
            80
        );
        assert_eq!(query.tools(&request.filters).unwrap().total_calls, 3);
        // The second day's tools have no matching model usage on that day.
        request.filters.range.end_ms = Some(1_783_814_400_000);
        let rollup = query.dashboard(&request.filters).unwrap();
        assert_eq!(rollup.hero.real_total_tokens, 80);
        assert_eq!(rollup.hero.estimated_cost_microusd, Some(800));
        assert_eq!(query.tools(&request.filters).unwrap().total_calls, 3);
        request.filters.model_vendors.push("openai".into());
        assert_eq!(
            query
                .dashboard(&request.filters)
                .unwrap()
                .hero
                .real_total_tokens,
            200
        );
        request.filters.model_vendors = vec!["google".into()];
        assert_eq!(
            query
                .dashboard(&request.filters)
                .unwrap()
                .hero
                .real_total_tokens,
            0
        );
        assert!(query.models(&request).unwrap().items.is_empty());
        assert_eq!(query.tools(&request.filters).unwrap().total_calls, 0);
        request.filters.model_vendors = vec!["anthropic".into()];
        let today = Utc::now()
            .with_timezone(&query.timezone)
            .date_naive()
            .to_string();
        query
            .store
            .with_writer(|transaction| {
                transaction.execute("UPDATE session_daily_usage SET local_date = ?1", [&today])?;
                Ok(())
            })
            .unwrap();
        let heatmap = query
            .heatmap(&HeatmapQuery {
                filters: request.filters,
                metric: HeatmapMetric::Tokens,
                span: HeatmapSpan::Week,
            })
            .unwrap();
        assert_eq!(
            heatmap
                .points
                .iter()
                .map(|point| point.total_tokens)
                .sum::<i64>(),
            80
        );
    }

    #[test]
    fn page_queries_are_server_paginated_and_keep_priced_values() {
        let query = crate::query::tests::seeded_query();
        let workspaces = query.workspaces(&list_query()).unwrap();
        let sessions = query.sessions(&list_query()).unwrap();
        let models = query.models(&list_query()).unwrap();
        let events = query.usage_events("s1", 0, 25, &[]).unwrap();
        let detail = query.session_detail("s1").unwrap();
        assert_eq!(workspaces.total, 1);
        assert_eq!(sessions.total, 1);
        assert_eq!(models.total, 1);
        assert_eq!(events.total, 1);
        assert_eq!(models.items[0].estimated_cost_microusd, Some(500));
        assert!(
            (models.items[0]
                .average_cost_microusd_per_million_tokens
                .unwrap()
                - 4_166_666.666_666_667)
                .abs()
                < 0.001
        );
        assert_eq!(detail.parsing.source_kind, "session");
        assert_eq!(detail.parsing.source_status, "ready");
    }

    #[test]
    fn workspace_visibility_only_limits_the_projects_list() {
        let query = crate::query::tests::seeded_query();
        let mut list = list_query();
        list.workspace_ids = Some(Vec::new());
        assert_eq!(query.workspaces(&list).unwrap().total, 0);

        list.workspace_ids = Some(vec!["w1".into()]);
        assert_eq!(query.workspaces(&list).unwrap().total, 1);
        assert_eq!(query.workspace_catalog().unwrap()[0].value, "w1");

        let dashboard = query.dashboard(&filters()).unwrap();
        assert_eq!(dashboard.hero.session_count, 1);
    }

    #[test]
    fn tools_and_heatmap_are_aggregated_in_sql() {
        let query = crate::query::tests::seeded_query();
        let tools = query.tools(&filters()).unwrap();
        assert_eq!(tools.total_calls, 3);
        assert_eq!(tools.top_tools[0].tool_name, "apply_patch");
        // Heatmaps use a trailing window, unlike the fixed-range tools fixture.
        let today = Utc::now().with_timezone(&query.timezone).date_naive();
        query
            .store
            .with_writer(|transaction| {
                transaction.execute(
                    "UPDATE session_daily_usage SET local_date = ?1",
                    [today.format("%Y-%m-%d").to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        let heatmap = query
            .heatmap(&HeatmapQuery {
                filters: filters(),
                metric: HeatmapMetric::Tokens,
                span: HeatmapSpan::Month,
            })
            .unwrap();
        assert!(heatmap.points.iter().any(|point| point.total_tokens == 120));
        assert_eq!(heatmap.points.len(), 30);
    }

    #[test]
    fn heatmap_spans_are_trailing_days_instead_of_calendar_boundaries() {
        assert_eq!(heatmap_day_count(HeatmapSpan::Week), 7);
        assert_eq!(heatmap_day_count(HeatmapSpan::Month), 30);
        assert_eq!(heatmap_day_count(HeatmapSpan::Year), 365);
    }

    #[test]
    fn model_list_merges_providers_and_price_tiers_and_hides_internal_or_unknown_rows() {
        let query = crate::query::tests::seeded_query();
        query
            .store
            .with_writer(|transaction| {
                for (provider, model, pricing_id, cost) in [
                    ("unknown", "gpt-5.6-terra", "gpt-5.6-terra", None),
                    ("custom", "gpt-5.6-sol", "gpt-5.6-sol", None),
                    ("openai", "gpt-5.5", "gpt-5.5", None),
                    ("openai", "codex-auto-review", "", None),
                    ("openai", "unknown", "", None),
                    ("deepseek", "deepseek-v4-pro", "deepseek-v4-pro", Some(13)),
                    (
                        "deepseek",
                        "deepseek-v4-pro",
                        "deepseek-v4-pro@offpeak",
                        Some(7),
                    ),
                ] {
                    transaction.execute(
                        "INSERT INTO session_daily_usage (
                            session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                            workspace_id, model_provider, model_raw, pricing_model_id, archived,
                            active_ms, input_tokens, fresh_input_tokens, cached_input_tokens,
                            output_tokens, reasoning_tokens, total_tokens, priced_cost_microusd,
                            priced_event_count, unpriced_event_count, last_activity_at_ms
                         ) VALUES ('s1', '2026-07-10', 'UTC', 1783641600000, 1783728000000,
                                   'w1', ?1, ?2, ?3, 0, 0, 10, 10, 0, 0, 0, 10,
                                   COALESCE(?4, 0), ?4 IS NOT NULL, ?4 IS NULL, 1783641601000)",
                        (provider, model, pricing_id, cost),
                    )?;
                }
                Ok(())
            })
            .unwrap();

        let mut request = list_query();
        request.sort = "name".to_string();
        let models = query.models(&request).unwrap();
        assert_eq!(
            models
                .items
                .iter()
                .map(|row| row.model.as_str())
                .collect::<Vec<_>>(),
            vec!["gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.5", "deepseek-v4-pro"]
        );
        assert_eq!(models.items[0].total_tokens, 130);
        let deepseek = &models.items[3];
        assert_eq!(deepseek.session_count, 1);
        assert_eq!(deepseek.total_tokens, 20);
        assert_eq!(deepseek.estimated_cost_microusd, Some(20));
    }

    #[test]
    fn top_tools_is_bounded_to_ten_rows() {
        let query = crate::query::tests::seeded_query();
        query
            .store
            .with_writer(|transaction| {
                for index in 0..12 {
                    transaction.execute(
                        "INSERT INTO session_daily_tool (
                            session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                            workspace_id, archived, tool_name, category, operation_kind,
                            call_count, last_activity_at_ms
                         ) VALUES ('s1', '2026-07-10', 'UTC', 1783641600000, 1783728000000,
                                   'w1', 0, ?1, 'other', 'read_only', 1, 1783641601000)",
                        [format!("tool-{index:02}")],
                    )?;
                }
                Ok(())
            })
            .unwrap();

        assert_eq!(query.tools(&filters()).unwrap().top_tools.len(), 10);
    }
}
