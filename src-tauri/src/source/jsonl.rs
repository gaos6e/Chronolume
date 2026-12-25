use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::DateTime;
use serde_json::Value;

use super::{
    ActivitySegment, ChangeAction, FirstTokenContext, FirstTokenLatency, ModelChanged,
    ParsedRecord, SessionMetadata, SourceChange, SourceCursor, StreamOutcome, ToolEvent,
    UsageEvent,
};
use crate::activity::{ToolInvocation, classify};
use crate::error::{AppError, AppResult};
use crate::pricing::{canonical_model_name, canonical_model_provider, normalize_model_id};

pub(super) fn stream_jsonl(
    change: &SourceChange,
    sink: &mut dyn FnMut(ParsedRecord) -> AppResult<()>,
    cancel: &AtomicBool,
) -> AppResult<StreamOutcome> {
    let mut cursor = match change.action {
        ChangeAction::Replay => SourceCursor::default(),
        ChangeAction::Append => change.cursor.clone(),
        ChangeAction::MetadataOnly | ChangeAction::Missing => return Err(AppError::filesystem()),
    };
    // A replay must establish ownership from the file itself: a prior parser
    // version may have incorrectly associated this source with its parent.
    let mut owner_session_id = match change.action {
        ChangeAction::Append => change.session_id.clone(),
        ChangeAction::Replay => None,
        ChangeAction::MetadataOnly | ChangeAction::Missing => None,
    };
    // This flag means the prior safe offset ended inside a copied parent
    // transcript. Continue scanning until the owner metadata resumes rather
    // than treating the rest of a forked rollout as permanently irrelevant.
    let mut skipping_embedded_history = cursor.contains_embedded_history;
    let start_offset = cursor.safe_offset;
    let mut file = File::open(&change.path)?;
    let compressed = super::is_zstd(&change.path);
    let input: Box<dyn Read> = if compressed {
        // Compressed files are immutable snapshots. Event offsets refer to the
        // decoded stream; the checkpoint always refers to the on-disk file.
        if change.action != ChangeAction::Replay {
            return Err(AppError::filesystem());
        }
        Box::new(zstd::stream::read::Decoder::new(file)?)
    } else {
        file.seek(SeekFrom::Start(start_offset))?;
        Box::new(file)
    };
    let mut reader = BufReader::with_capacity(128 * 1024, input);
    let mut line = Vec::with_capacity(16 * 1024);
    let mut records_emitted = 0_u64;
    let mut parse_failures = 0_u64;
    let mut bytes_read = 0_u64;
    let mut incomplete_tail = false;
    let mut cancelled = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        line.clear();
        let line_start = cursor.safe_offset;
        let length = reader.read_until(b'\n', &mut line)?;
        if length == 0 {
            break;
        }
        bytes_read = bytes_read.saturating_add(length as u64);
        if line.last() != Some(&b'\n') {
            incomplete_tail = true;
            break;
        }

        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        let next_offset = line_start.saturating_add(length as u64);
        // Parent snapshots can be gigabytes long. While skipping one, only
        // inspect lines that could contain the owner-resume metadata.
        let could_resume_owner = !skipping_embedded_history
            || [
                b"\"session_meta\"".as_slice(),
                b"\"thread_settings_applied\"",
                b"\"token_usage_record\"",
            ]
            .iter()
            .any(|needle| line.windows(needle.len()).any(|w| w == *needle));
        if could_resume_owner && !line.iter().all(u8::is_ascii_whitespace) {
            match serde_json::from_slice::<Value>(&line) {
                Ok(value) => {
                    if skipping_embedded_history {
                        if resumes_owner_session(&value, owner_session_id.as_deref()) {
                            skipping_embedded_history = false;
                            cursor.contains_embedded_history = false;
                            for record in
                                parse_value(&value, line_start, &mut cursor, &mut owner_session_id)
                            {
                                sink(record)?;
                                records_emitted = records_emitted.saturating_add(1);
                            }
                        }
                    } else {
                        for record in
                            parse_value(&value, line_start, &mut cursor, &mut owner_session_id)
                        {
                            sink(record)?;
                            records_emitted = records_emitted.saturating_add(1);
                        }
                        skipping_embedded_history = cursor.contains_embedded_history;
                    }
                }
                Err(_) => {
                    if !skipping_embedded_history {
                        parse_failures = parse_failures.saturating_add(1);
                    }
                }
            }
        }
        // 只有完整换行才推进安全偏移；不完整尾行会在下次追加后重新读取。
        cursor.safe_offset = next_offset;
        cursor.complete_line_offset = next_offset;
    }

    if compressed {
        let position = if cancelled || incomplete_tail {
            0
        } else {
            change.file_size
        };
        cursor.safe_offset = position;
        cursor.complete_line_offset = position;
        bytes_read = change.file_size;
    }

    Ok(StreamOutcome {
        cursor,
        bytes_read,
        records_emitted,
        parse_failures,
        incomplete_tail,
        cancelled,
    })
}

fn resumes_owner_session(value: &Value, owner_session_id: Option<&str>) -> bool {
    let Some(owner_session_id) = owner_session_id else {
        return false;
    };
    let Some(payload) = value.get("payload").and_then(Value::as_object) else {
        return false;
    };
    match value.get("type").and_then(Value::as_str) {
        Some("session_meta") => session_metadata_id(payload) == Some(owner_session_id),
        Some("event_msg")
            if payload.get("type").and_then(Value::as_str) == Some("thread_settings_applied") =>
        {
            payload.get("thread_id").and_then(Value::as_str) == Some(owner_session_id)
        }
        Some("token_usage_record") => {
            payload.get("thread_id").and_then(Value::as_str) == Some(owner_session_id)
        }
        _ => false,
    }
}

impl super::CodexUsageCursor {
    pub(crate) fn copy_response_state(&mut self, other: Self) {
        self.response_start_ms = other.response_start_ms;
        self.response_end_ms = other.response_end_ms;
        self.awaiting_tool = other.awaiting_tool;
        self.pending_tool_response = other.pending_tool_response;
        self.last_response_hash = other.last_response_hash;
    }

    // Only keep timestamps and a digest across appends. A tool result, not the
    // call that launched it, starts the next window (including parallel calls).
    fn observe_response(
        &mut self,
        kind: &str,
        payload: &serde_json::Map<String, Value>,
        time: i64,
    ) {
        let item = payload.get("type").and_then(Value::as_str);
        let role = payload.get("role").and_then(Value::as_str);
        match (kind, item, role) {
            ("event_msg", Some("task_started" | "user_message"), _)
            | ("response_item", Some("message"), Some("user")) => {
                self.pending_tool_response = None;
                self.response_start_ms = Some(time);
                self.response_end_ms = None;
                self.awaiting_tool = false;
            }
            (
                "response_item",
                Some(
                    "function_call_output" | "custom_tool_call_output" | "local_shell_call_output",
                ),
                _,
            ) => {
                if self.awaiting_tool {
                    self.pending_tool_response = self
                        .response_start_ms
                        .zip(self.response_end_ms)
                        .filter(|(start, end)| end > start && *end <= time);
                }
                self.response_start_ms = Some(time);
                self.response_end_ms = None;
                self.awaiting_tool = false;
            }
            (
                "response_item",
                Some("function_call" | "custom_tool_call" | "local_shell_call"),
                _,
            ) => {
                self.pending_tool_response = None;
                self.response_end_ms = Some(time);
                self.awaiting_tool = true;
            }
            ("response_item", Some("message"), Some("assistant")) => {
                self.pending_tool_response = None;
                self.response_end_ms = Some(time);
            }
            ("event_msg", Some("task_complete" | "task_completed" | "turn_aborted"), _)
            | ("session_meta" | "compacted", _, _) => {
                self.pending_tool_response = None;
                self.response_start_ms = None;
                self.response_end_ms = None;
                self.awaiting_tool = false;
            }
            _ => {}
        }
    }

    fn finish_response(
        &mut self,
        time: i64,
        native_id: Option<&str>,
    ) -> Option<super::ResponseTiming> {
        if let Some(id) = native_id {
            let digest = blake3::hash(id.as_bytes()).to_hex().to_string();
            if self.last_response_hash.as_ref() == Some(&digest) {
                return None;
            }
            self.last_response_hash = Some(digest);
        }
        if let Some((start, end)) = self.pending_tool_response.take() {
            return super::ResponseTiming::new(start, end, true).filter(|_| end <= time);
        }
        let start = self.response_start_ms.take();
        let end = self.response_end_ms.take().unwrap_or(time);
        // Do not create an anchor from a free-standing usage notification.
        // Without a preceding input even a positive timestamp gap is ambiguous.
        if !self.awaiting_tool && start.is_some_and(|t| time >= t) {
            self.response_start_ms = Some(time);
        }
        start
            .filter(|_| end <= time)
            .and_then(|start| super::ResponseTiming::new(start, end, true))
    }
}

fn parse_value(
    value: &Value,
    byte_offset: u64,
    cursor: &mut SourceCursor,
    owner_session_id: &mut Option<String>,
) -> Vec<ParsedRecord> {
    let Some(event_type) = value.get("type").and_then(Value::as_str) else {
        return Vec::new();
    };
    let Some(payload) = value.get("payload").and_then(Value::as_object) else {
        return Vec::new();
    };
    let occurred_at_ms = parse_timestamp(value.get("timestamp"));
    if let Some(time) = occurred_at_ms {
        if event_type == "turn_context" && cursor.open_task_started_at_ms.is_none() {
            cursor.user_wait_timing.seal(time);
        }
        cursor.user_wait_timing.observe(event_type, payload, time);
        cursor
            .codex_usage
            .observe_response(event_type, payload, time);
    }

    match event_type {
        "session_meta" => parse_session_metadata(
            payload,
            occurred_at_ms,
            byte_offset,
            cursor,
            owner_session_id,
        ),
        "turn_context" => parse_turn_context(payload, occurred_at_ms, byte_offset, cursor),
        "event_msg" => parse_event_message(payload, occurred_at_ms, byte_offset, cursor),
        "token_usage_record" => parse_native_usage(
            payload,
            occurred_at_ms,
            byte_offset,
            cursor,
            owner_session_id.as_deref(),
        ),
        "response_item" => parse_tool_call(payload, occurred_at_ms, byte_offset, cursor),
        _ => Vec::new(),
    }
}

fn parse_session_metadata(
    payload: &serde_json::Map<String, Value>,
    outer_timestamp: Option<i64>,
    byte_offset: u64,
    cursor: &mut SourceCursor,
    owner_session_id: &mut Option<String>,
) -> Vec<ParsedRecord> {
    // Current fork metadata keeps the owner thread in `id`, while
    // `session_id` can point to its parent transcript. Prefer `id` so an
    // embedded parent snapshot cannot be mistaken for the child source.
    let Some(session_id) = session_metadata_id(payload) else {
        return Vec::new();
    };
    match owner_session_id {
        Some(owner) if owner != session_id => {
            // Forked rollouts begin with their own metadata, then embed the
            // parent transcript. Those records describe already-indexed work,
            // not new activity for either session.
            cursor.contains_embedded_history = true;
            return Vec::new();
        }
        Some(_) => {}
        None => *owner_session_id = Some(session_id.to_string()),
    }
    let provider = payload
        .get("model_provider")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(canonical_model_provider);
    if let Some(provider) = &provider {
        cursor.model_provider = Some(provider.clone());
    }
    let legacy_model = payload
        .get("model")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let occurred_at_ms = payload
        .get("timestamp")
        .and_then(|value| parse_timestamp(Some(value)))
        .or(outer_timestamp);
    let ordinal = next_ordinal(cursor);
    let mut records = vec![ParsedRecord::SessionMetadata(SessionMetadata {
        event_ordinal: ordinal,
        occurred_at_ms,
        session_id: session_id.to_string(),
        cwd: payload
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_string),
        model_provider: provider,
        legacy_model: legacy_model.clone(),
    })];

    if let Some(model) = legacy_model {
        records.push(ParsedRecord::ModelChanged(set_current_model(
            model,
            occurred_at_ms,
            byte_offset,
            ordinal,
            cursor,
        )));
    }
    records
}

fn session_metadata_id(payload: &serde_json::Map<String, Value>) -> Option<&str> {
    ["id", "session_id", "sessionId"]
        .iter()
        .find_map(|key| payload.get(*key).and_then(Value::as_str))
        .filter(|value| !value.is_empty())
}

fn parse_turn_context(
    payload: &serde_json::Map<String, Value>,
    occurred_at_ms: Option<i64>,
    byte_offset: u64,
    cursor: &mut SourceCursor,
) -> Vec<ParsedRecord> {
    let model = payload
        .get("model")
        .or_else(|| payload.get("info").and_then(|info| info.get("model")))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let Some(model) = model else {
        return Vec::new();
    };
    let canonical = canonical_model_name(model);
    let model = canonical.as_str();
    let turn_id = payload
        .get("turn_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    if turn_id.is_some() && cursor.first_token_context.turn_id.as_deref() != turn_id {
        cursor.first_token_context = FirstTokenContext {
            turn_id: turn_id.map(str::to_string),
            ..FirstTokenContext::default()
        };
    }
    if cursor.first_token_context.model_raw.is_none() {
        cursor.first_token_context.model_raw = Some(model.to_string());
        cursor.first_token_context.model_provider = cursor.model_provider.clone();
    }
    if cursor.current_model_raw.as_deref() == Some(model) {
        return Vec::new();
    }
    let ordinal = next_ordinal(cursor);
    vec![ParsedRecord::ModelChanged(set_current_model(
        model.to_string(),
        occurred_at_ms,
        byte_offset,
        ordinal,
        cursor,
    ))]
}

fn parse_event_message(
    payload: &serde_json::Map<String, Value>,
    occurred_at_ms: Option<i64>,
    byte_offset: u64,
    cursor: &mut SourceCursor,
) -> Vec<ParsedRecord> {
    match payload.get("type").and_then(Value::as_str) {
        Some("token_count") => parse_token_count(payload, occurred_at_ms, byte_offset, cursor),
        Some("task_started") => {
            if let Some(time) = occurred_at_ms {
                cursor.user_wait_timing.start_task(time);
            }
            cursor.open_task_turn_id = payload
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            cursor.open_task_started_at_ms =
                task_timestamp(payload.get("started_at"), occurred_at_ms);
            cursor.first_token_context = FirstTokenContext {
                turn_id: cursor.open_task_turn_id.clone(),
                ..FirstTokenContext::default()
            };
            Vec::new()
        }
        Some("task_complete" | "task_completed" | "turn_aborted") => {
            // Native TTFT remains usable even when lifecycle timing is incomplete.
            let latency = parse_first_token_latency(payload, occurred_at_ms, byte_offset, cursor);
            let mut records = parse_task_end(payload, occurred_at_ms, byte_offset, cursor);
            records.extend(latency.map(ParsedRecord::FirstTokenLatency));
            records
        }
        _ => Vec::new(),
    }
}

fn parse_native_usage(
    payload: &serde_json::Map<String, Value>,
    occurred_at_ms: Option<i64>,
    byte_offset: u64,
    cursor: &mut SourceCursor,
    owner: Option<&str>,
) -> Vec<ParsedRecord> {
    let Some(thread) = payload
        .get("thread_id")
        .and_then(Value::as_str)
        .filter(|thread| !thread.is_empty() && Some(*thread) == owner)
    else {
        return Vec::new();
    };
    let Some(response) = payload
        .get("response_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
    else {
        return Vec::new();
    };
    let Some(usage) = payload.get("usage").and_then(parse_token_values) else {
        return Vec::new();
    };
    if occurred_at_ms.is_none()
        || usage
            .input
            .checked_add(usage.output)
            .is_none_or(|t| t == 0 || t > i64::MAX as u64)
        || usage.cached.saturating_add(usage.write) > usage.input
        || usage.reasoning > usage.output
    {
        return Vec::new();
    }
    if let Some(model) = payload
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
    {
        cursor.current_model_raw = Some(canonical_model_name(model));
        cursor.current_pricing_model_id = Some(normalize_model_id(model).exact);
    }
    if let Some(total) = payload
        .get("thread_token_usage")
        .and_then(parse_token_values)
    {
        store_cumulative(total, cursor);
    }
    // A response may be followed by several UI token_count notifications,
    // including zeroed compaction totals. Only the native request is billable.
    cursor.codex_usage.native = true;
    usage_record(
        usage,
        occurred_at_ms,
        byte_offset,
        cursor,
        Some(format!("codex:{thread}:{response}")),
    )
}

fn store_cumulative(total: TokenValues, cursor: &mut SourceCursor) {
    cursor.cumulative_input_tokens = total.input;
    cursor.cumulative_cached_input_tokens = total.cached;
    cursor.cumulative_output_tokens = total.output;
    cursor.cumulative_reasoning_tokens = total.reasoning;
    cursor.codex_usage.cumulative_write = total.write;
}

fn parse_token_count(
    payload: &serde_json::Map<String, Value>,
    occurred_at_ms: Option<i64>,
    byte_offset: u64,
    cursor: &mut SourceCursor,
) -> Vec<ParsedRecord> {
    if cursor.codex_usage.native {
        return Vec::new();
    }
    let Some(info) = payload.get("info").and_then(Value::as_object) else {
        return Vec::new();
    };
    if let Some(model) = info
        .get("model")
        .or_else(|| info.get("model_name"))
        .or_else(|| payload.get("model"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        && cursor.current_model_raw.as_deref() != Some(model)
    {
        let normalized = normalize_model_id(model);
        cursor.current_model_raw = Some(canonical_model_name(model));
        cursor.current_pricing_model_id = Some(normalized.exact);
    }

    let (usage, cumulative) =
        if let Some(total) = info.get("total_token_usage").and_then(parse_token_values) {
            // `last_token_usage` is the increment for this token event. A
            // fork's first `total_token_usage` can include the parent's full
            // history, so it must only seed the cursor when the per-event
            // value is present. Older records without `last_token_usage`
            // continue to use the cumulative delta.
            let usage = info
                .get("last_token_usage")
                .and_then(parse_token_values)
                .unwrap_or_else(|| delta_from_cursor(&total, cursor));
            (usage, Some(total))
        } else if let Some(last) = info.get("last_token_usage").and_then(parse_token_values) {
            (last, None)
        } else {
            return Vec::new();
        };
    if let Some(total) = cumulative {
        let signature = [
            usage.input,
            usage.cached,
            usage.write,
            usage.output,
            usage.reasoning,
        ];
        let duplicate = cursor.codex_usage.last_report == Some(signature)
            && total.input == cursor.cumulative_input_tokens
            && total.cached == cursor.cumulative_cached_input_tokens
            && total.write == cursor.codex_usage.cumulative_write
            && total.output == cursor.cumulative_output_tokens
            && total.reasoning == cursor.cumulative_reasoning_tokens;
        if duplicate {
            return Vec::new();
        }
        store_cumulative(total, cursor);
        cursor.codex_usage.last_report = Some(signature);
    } else {
        // Equal independent requests are legitimate without a cumulative counter.
        cursor.codex_usage.last_report = None;
    }
    usage_record(usage, occurred_at_ms, byte_offset, cursor, None)
}

fn usage_record(
    usage: TokenValues,
    occurred_at_ms: Option<i64>,
    byte_offset: u64,
    cursor: &mut SourceCursor,
    native_event_id: Option<String>,
) -> Vec<ParsedRecord> {
    let cached = usage.cached.min(usage.input);
    let write = usage.write.min(usage.input - cached);
    let reasoning = usage.reasoning.min(usage.output);
    let fresh = usage.input - cached - write;
    if usage.input == 0 && usage.output == 0 && reasoning == 0 {
        return Vec::new();
    }
    let Some(occurred_at_ms) = occurred_at_ms else {
        return Vec::new();
    };
    let ordinal = next_ordinal(cursor);
    let model_raw = cursor
        .current_model_raw
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    let pricing_model_id = cursor
        .current_pricing_model_id
        .clone()
        .unwrap_or_else(|| normalize_model_id(&model_raw).exact);
    vec![ParsedRecord::Usage(UsageEvent {
        response: cursor
            .codex_usage
            .finish_response(occurred_at_ms, native_event_id.as_deref())
            .filter(|_| usage.output > 0),
        timed_output_tokens: None,
        cache_write_tokens: write,
        cache_write_1h_tokens: 0,
        reported_cost_microusd: None,
        native_event_id,
        byte_offset,
        event_ordinal: ordinal,
        occurred_at_ms,
        model_provider: cursor
            .model_provider
            .clone()
            .unwrap_or_else(|| "unknown".to_string()),
        model_raw,
        pricing_model_id,
        input_tokens: usage.input,
        fresh_input_tokens: fresh,
        cached_input_tokens: cached,
        output_tokens: usage.output,
        reasoning_tokens: reasoning,
        total_tokens: usage.input.saturating_add(usage.output),
    })]
}

fn parse_first_token_latency(
    payload: &serde_json::Map<String, Value>,
    occurred_at_ms: Option<i64>,
    byte_offset: u64,
    cursor: &SourceCursor,
) -> Option<FirstTokenLatency> {
    let latency_ms = i64::try_from(payload.get("time_to_first_token_ms")?.as_u64()?).ok()?;
    let occurred_at_ms =
        occurred_at_ms.or_else(|| task_timestamp(payload.get("completed_at"), None))?;
    let turn_id = payload
        .get("turn_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let context = &cursor.first_token_context;
    let matching =
        turn_id.is_none() || context.turn_id.is_none() || context.turn_id.as_deref() == turn_id;
    // An out-of-order end event must not inherit a different turn's model.
    let model_raw = matching
        .then(|| {
            context
                .model_raw
                .clone()
                .or_else(|| cursor.current_model_raw.clone())
        })
        .flatten();
    let model_provider = matching
        .then(|| {
            context
                .model_provider
                .clone()
                .or_else(|| cursor.model_provider.clone())
        })
        .flatten();
    Some(FirstTokenLatency {
        byte_offset,
        turn_id: turn_id.map(str::to_string),
        occurred_at_ms,
        model_provider: model_provider.unwrap_or_else(|| "unknown".to_string()),
        model_raw: model_raw.unwrap_or_else(|| "unknown".to_string()),
        latency_ms,
    })
}

fn parse_task_end(
    payload: &serde_json::Map<String, Value>,
    occurred_at_ms: Option<i64>,
    byte_offset: u64,
    cursor: &mut SourceCursor,
) -> Vec<ParsedRecord> {
    let ended_at_ms = task_timestamp(payload.get("completed_at"), occurred_at_ms);
    let Some(ended_at_ms) = ended_at_ms else {
        return Vec::new();
    };
    let duration_ms = payload.get("duration_ms").and_then(Value::as_u64);
    let turn_id = payload.get("turn_id").and_then(Value::as_str);
    let matching_open = cursor.open_task_turn_id.as_deref().is_none()
        || turn_id.is_none()
        || cursor.open_task_turn_id.as_deref() == turn_id;
    let started_at_ms = if matching_open {
        cursor.open_task_started_at_ms
    } else {
        None
    }
    .or_else(|| {
        duration_ms.and_then(|duration| ended_at_ms.checked_sub(i64::try_from(duration).ok()?))
    });
    let Some(started_at_ms) = started_at_ms else {
        return Vec::new();
    };
    if ended_at_ms < started_at_ms {
        return Vec::new();
    }
    let active_ms = duration_ms.unwrap_or_else(|| (ended_at_ms - started_at_ms) as u64);
    if !matching_open {
        return vec![ParsedRecord::Activity(ActivitySegment {
            exclude_from_tps: false,
            byte_offset,
            event_ordinal: next_ordinal(cursor),
            started_at_ms,
            ended_at_ms,
            active_ms,
        })];
    }
    let pieces = cursor
        .user_wait_timing
        .active_pieces(started_at_ms, ended_at_ms, active_ms);
    cursor.open_task_turn_id = None;
    cursor.open_task_started_at_ms = None;
    pieces
        .into_iter()
        .map(|(interval, active_ms)| {
            ParsedRecord::Activity(ActivitySegment {
                exclude_from_tps: false,
                byte_offset,
                event_ordinal: next_ordinal(cursor),
                started_at_ms: interval.start,
                ended_at_ms: interval.end,
                active_ms,
            })
        })
        .collect()
}

fn parse_tool_call(
    payload: &serde_json::Map<String, Value>,
    occurred_at_ms: Option<i64>,
    byte_offset: u64,
    cursor: &mut SourceCursor,
) -> Vec<ParsedRecord> {
    let payload_type = payload.get("type").and_then(Value::as_str);
    if !matches!(payload_type, Some("custom_tool_call" | "function_call")) {
        return Vec::new();
    }
    let Some(occurred_at_ms) = occurred_at_ms else {
        return Vec::new();
    };
    let Some(tool_name) = payload.get("name").and_then(Value::as_str) else {
        return Vec::new();
    };
    let raw_arguments = match payload_type {
        Some("custom_tool_call") => payload.get("input").and_then(Value::as_str),
        Some("function_call") => payload.get("arguments").and_then(Value::as_str),
        _ => None,
    };
    let classifications = classify(ToolInvocation {
        tool_name,
        raw_arguments,
    });
    if classifications.is_empty() {
        return Vec::new();
    }
    let ordinal = next_ordinal(cursor);
    classifications
        .into_iter()
        .enumerate()
        .map(|(index, tool)| {
            ParsedRecord::Tool(ToolEvent {
                byte_offset,
                event_ordinal: ordinal,
                sub_index: index as u32,
                occurred_at_ms,
                tool_name: tool.tool_name,
                category: tool.category,
                operation_kind: tool.operation_kind,
            })
        })
        .collect()
}

fn set_current_model(
    model_raw: String,
    occurred_at_ms: Option<i64>,
    byte_offset: u64,
    event_ordinal: u64,
    cursor: &mut SourceCursor,
) -> ModelChanged {
    let model_raw = canonical_model_name(&model_raw);
    let pricing_model_id = normalize_model_id(&model_raw).exact;
    cursor.current_model_raw = Some(model_raw.clone());
    cursor.current_pricing_model_id = Some(pricing_model_id.clone());
    ModelChanged {
        byte_offset,
        event_ordinal,
        occurred_at_ms,
        model_provider: cursor
            .model_provider
            .clone()
            .unwrap_or_else(|| "unknown".to_string()),
        model_raw,
        pricing_model_id,
    }
}

#[derive(Debug, Clone, Copy)]
struct TokenValues {
    input: u64,
    write: u64,
    cached: u64,
    output: u64,
    reasoning: u64,
}

fn parse_token_values(value: &Value) -> Option<TokenValues> {
    let object = value.as_object()?;
    Some(TokenValues {
        write: object
            .get("cache_write_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        input: object
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cached: object
            .get("cached_input_tokens")
            .or_else(|| object.get("cache_read_input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output: object
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        reasoning: object
            .get("reasoning_output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

fn delta_from_cursor(current: &TokenValues, cursor: &SourceCursor) -> TokenValues {
    TokenValues {
        write: current
            .write
            .saturating_sub(cursor.codex_usage.cumulative_write),
        input: current.input.saturating_sub(cursor.cumulative_input_tokens),
        cached: current
            .cached
            .saturating_sub(cursor.cumulative_cached_input_tokens),
        output: current
            .output
            .saturating_sub(cursor.cumulative_output_tokens),
        reasoning: current
            .reasoning
            .saturating_sub(cursor.cumulative_reasoning_tokens),
    }
}

fn task_timestamp(value: Option<&Value>, recorded_at_ms: Option<i64>) -> Option<i64> {
    let parsed = parse_timestamp(value).or(recorded_at_ms)?;
    // Codex's numeric task timestamps may have second precision. The same
    // record's timestamp retains the milliseconds needed to clip user waits.
    if value
        .and_then(Value::as_i64)
        .is_some_and(|value| value.abs() < 100_000_000_000)
    {
        if let Some(recorded) = recorded_at_ms {
            if (0..1000).contains(&recorded.saturating_sub(parsed)) {
                return Some(recorded);
            }
        }
    }
    Some(parsed)
}

fn parse_timestamp(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(text) = value.as_str() {
        return DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|timestamp| timestamp.timestamp_millis());
    }
    let numeric = value.as_i64()?;
    Some(if numeric.abs() < 100_000_000_000 {
        numeric.saturating_mul(1000)
    } else {
        numeric
    })
}

fn next_ordinal(cursor: &mut SourceCursor) -> u64 {
    cursor.relevant_event_ordinal = cursor.relevant_event_ordinal.saturating_add(1);
    cursor.relevant_event_ordinal
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use serde_json::json;

    use super::*;
    use crate::source::{SourceKind, prefix_hash};

    #[test]
    fn delayed_usage_does_not_charge_tool_time_or_consume_the_next_response_anchor() {
        let mut cursor = SourceCursor::default();
        let timing = &mut cursor.codex_usage;
        let mut observe = |kind, item, time| {
            timing.observe_response(kind, json!({"type":item}).as_object().unwrap(), time)
        };
        observe("event_msg", "task_started", 1000);
        observe("response_item", "function_call", 3000);
        observe("response_item", "function_call_output", 63000);
        observe("response_item", "custom_tool_call_output", 64000);
        let encoded = serde_json::to_string(&cursor.codex_usage).unwrap();
        let mut resumed: crate::source::CodexUsageCursor = serde_json::from_str(&encoded).unwrap();
        let first = resumed.finish_response(64001, Some("private-id")).unwrap();
        assert_eq!((first.duration_ms, first.end_ms), (2000, 3000));
        assert_eq!(resumed.finish_response(64002, Some("private-id")), None);
        assert!(
            !serde_json::to_string(&resumed)
                .unwrap()
                .contains("private-id")
        );
        assert_eq!(
            resumed
                .finish_response(68000, Some("second"))
                .unwrap()
                .duration_ms,
            4000
        );
        resumed.observe_response(
            "event_msg",
            json!({"type":"turn_aborted"}).as_object().unwrap(),
            69000,
        );
        assert_eq!(resumed.finish_response(80000, None), None);
    }

    fn line(value: &Value) -> String {
        serde_json::to_string(&value).unwrap()
    }

    fn change(path: &std::path::Path, action: ChangeAction, cursor: SourceCursor) -> SourceChange {
        let metadata = std::fs::metadata(path).unwrap();
        SourceChange {
            source_key: "jsonl:test".to_string(),
            relative_path: "sessions/test.jsonl".to_string(),
            path: path.to_path_buf(),
            kind: SourceKind::Session,
            session_id: None,
            action,
            file_size: metadata.len(),
            mtime_ns: 1,
            prefix_hash: prefix_hash(path).unwrap(),
            cursor,
        }
    }

    fn run(
        path: &std::path::Path,
        action: ChangeAction,
        cursor: SourceCursor,
    ) -> (Vec<ParsedRecord>, StreamOutcome) {
        let mut records = Vec::new();
        let outcome = stream_jsonl(
            &change(path, action, cursor),
            &mut |record| {
                records.push(record);
                Ok(())
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        (records, outcome)
    }

    fn run_for_session(
        path: &std::path::Path,
        action: ChangeAction,
        cursor: SourceCursor,
        session_id: &str,
    ) -> (Vec<ParsedRecord>, StreamOutcome) {
        let mut records = Vec::new();
        let mut source_change = change(path, action, cursor);
        source_change.session_id = Some(session_id.to_string());
        let outcome = stream_jsonl(
            &source_change,
            &mut |record| {
                records.push(record);
                Ok(())
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        (records, outcome)
    }

    #[test]
    fn native_first_token_latency_is_independent_of_lifecycle_and_rejects_invalid_values() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("latency.jsonl");
        let mut values = vec![
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"latency"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"event_msg","payload":{"type":"task_complete"}}),
        ];
        for latency in [
            json!(0),
            json!(1234),
            Value::Null,
            json!(-1),
            json!(1.5),
            json!("12"),
            json!(true),
            json!(u64::MAX),
        ] {
            values.push(json!({"timestamp":"2026-07-10T01:00:02.125Z","type":"event_msg","payload":{"type":"task_complete","time_to_first_token_ms":latency}}));
        }
        values.push(json!({"timestamp":"2026-07-10T01:00:03Z","type":"event_msg","payload":{"type":"turn_aborted","time_to_first_token_ms":42}}));
        std::fs::write(
            &path,
            values.iter().map(line).collect::<Vec<_>>().join("\n") + "\n",
        )
        .unwrap();
        let (records, _) = run(&path, ChangeAction::Replay, SourceCursor::default());
        let samples: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                ParsedRecord::FirstTokenLatency(event) => Some(event),
                _ => None,
            })
            .collect();
        assert_eq!(
            samples
                .iter()
                .map(|sample| sample.latency_ms)
                .collect::<Vec<_>>(),
            vec![0, 1234, 42]
        );
        assert_eq!(samples[0].occurred_at_ms, 1_783_645_202_125);
        assert!(
            !records
                .iter()
                .any(|record| matches!(record, ParsedRecord::Activity(_)))
        );
    }

    #[test]
    fn first_token_latency_keeps_first_turn_model_across_appends_and_model_switches() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("latency-context.jsonl");
        let prefix = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"latency","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"first"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"turn_context","payload":{"turn_id":"first","model":"gpt-first"}}),
        ];
        std::fs::write(
            &path,
            prefix.iter().map(line).collect::<Vec<_>>().join("\n") + "\n",
        )
        .unwrap();
        let (records, first) = run(&path, ChangeAction::Replay, SourceCursor::default());
        assert!(
            !records
                .iter()
                .any(|record| matches!(record, ParsedRecord::FirstTokenLatency(_)))
        );
        let suffix = [
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"turn_context","payload":{"turn_id":"first","model":"gpt-second"}}),
            json!({"timestamp":"2026-07-10T01:00:03Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"first","time_to_first_token_ms":312}}),
            json!({"timestamp":"2026-07-10T01:00:04Z","type":"event_msg","payload":{"type":"task_started","turn_id":"second"}}),
            json!({"timestamp":"2026-07-10T01:00:04Z","type":"turn_context","payload":{"turn_id":"second","model":"gpt-second"}}),
            json!({"timestamp":"2026-07-10T01:00:05Z","type":"event_msg","payload":{"type":"task_completed","turn_id":"second","time_to_first_token_ms":21}}),
            json!({"timestamp":"2026-07-10T01:00:06Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"unrelated","time_to_first_token_ms":1}}),
        ];
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        use std::io::Write;
        writeln!(
            file,
            "{}",
            suffix.iter().map(line).collect::<Vec<_>>().join("\n")
        )
        .unwrap();
        let (records, _) = run_for_session(&path, ChangeAction::Append, first.cursor, "latency");
        let samples: Vec<_> = records
            .into_iter()
            .filter_map(|record| match record {
                ParsedRecord::FirstTokenLatency(event) => Some(event),
                _ => None,
            })
            .collect();
        assert_eq!(samples.len(), 3);
        assert_eq!(
            (&samples[0].model_raw, samples[0].latency_ms),
            (&"gpt-first".to_string(), 312)
        );
        assert_eq!(
            (&samples[1].model_raw, samples[1].latency_ms),
            (&"gpt-second".to_string(), 21)
        );
        assert_eq!(samples[2].model_raw, "unknown");
    }

    #[test]
    fn first_token_latency_skips_embedded_parent_history() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("latency-fork.jsonl");
        let values = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"child","session_id":"parent"}}),
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"parent"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"event_msg","payload":{"type":"task_complete","time_to_first_token_ms":900}}),
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"session_meta","payload":{"id":"child"}}),
            json!({"timestamp":"2026-07-10T01:00:03Z","type":"event_msg","payload":{"type":"task_complete","time_to_first_token_ms":100}}),
        ];
        std::fs::write(
            &path,
            values.iter().map(line).collect::<Vec<_>>().join("\n") + "\n",
        )
        .unwrap();
        let (records, _) = run(&path, ChangeAction::Replay, SourceCursor::default());
        let samples: Vec<_> = records
            .into_iter()
            .filter_map(|record| match record {
                ParsedRecord::FirstTokenLatency(event) => Some(event.latency_ms),
                _ => None,
            })
            .collect();
        assert_eq!(samples, vec![100]);
    }

    #[test]
    fn parses_current_model_provider_switches_and_token_deltas() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let values = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"thread-1","cwd":"C:\\work","model_provider":"openai"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"turn_context","payload":{"model":"gpt-5.6-sol"}}),
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}}),
            json!({"timestamp":"2026-07-10T01:00:03Z","type":"turn_context","payload":{"model":"gpt-5.6-terra"}}),
            json!({"timestamp":"2026-07-10T01:00:04Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":180,"cached_input_tokens":60,"output_tokens":50,"reasoning_output_tokens":10}}}}),
        ];
        std::fs::write(
            &path,
            values.iter().map(line).collect::<Vec<_>>().join("\n") + "\n",
        )
        .unwrap();

        let (records, outcome) = run(&path, ChangeAction::Replay, SourceCursor::default());
        let usage: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                ParsedRecord::Usage(event) => Some(event),
                _ => None,
            })
            .collect();
        assert_eq!(usage.len(), 2);
        assert_eq!(usage[0].model_raw, "gpt-5.6-sol");
        assert_eq!(usage[0].model_provider, "openai");
        assert_eq!(usage[0].fresh_input_tokens, 60);
        assert_eq!(usage[0].reasoning_tokens, 5);
        assert_eq!(usage[1].model_raw, "gpt-5.6-terra");
        assert_eq!(usage[1].input_tokens, 80);
        assert_eq!(usage[1].cached_input_tokens, 20);
        assert_eq!(usage[1].output_tokens, 30);
        assert_eq!(usage[1].reasoning_tokens, 5);
        assert_eq!(
            outcome.cursor.current_model_raw.as_deref(),
            Some("gpt-5.6-terra")
        );
    }

    #[test]
    fn supports_legacy_session_model_and_cached_compatibility_field() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("legacy.jsonl");
        let content = [
            json!({"timestamp":"2025-01-01T00:00:00Z","type":"session_meta","payload":{"id":"legacy","model":"gpt-5.1","model_provider":"openai"}}),
            json!({"timestamp":"2025-01-01T00:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":50,"cache_read_input_tokens":20,"output_tokens":10,"reasoning_output_tokens":3}}}}),
        ]
        .iter()
        .map(line)
        .collect::<Vec<_>>()
        .join("\n") + "\n";
        std::fs::write(&path, content).unwrap();

        let (records, _) = run(&path, ChangeAction::Replay, SourceCursor::default());
        let usage = records
            .iter()
            .find_map(|record| match record {
                ParsedRecord::Usage(event) => Some(event),
                _ => None,
            })
            .unwrap();
        assert_eq!(usage.model_raw, "gpt-5.1");
        assert_eq!(usage.cached_input_tokens, 20);
        assert_eq!(usage.fresh_input_tokens, 30);
        assert_eq!(usage.reasoning_tokens, 3);
    }

    #[test]
    fn resumes_a_fork_after_an_embedded_parent_transcript() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fork.jsonl");
        let initial = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"child","session_id":"parent","forked_from_id":"parent"}}),
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"parent"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}}),
        ]
        .iter()
        .map(line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        std::fs::write(&path, initial).unwrap();

        let (first_records, first) = run(&path, ChangeAction::Replay, SourceCursor::default());
        assert!(first.cursor.contains_embedded_history);
        assert!(
            !first_records
                .iter()
                .any(|record| matches!(record, ParsedRecord::Usage(_)))
        );

        let resumed = [
            json!({"timestamp":"2026-07-10T01:01:00Z","type":"session_meta","payload":{"id":"child","session_id":"parent","forked_from_id":"parent"}}),
            json!({"timestamp":"2026-07-10T01:01:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}}),
        ]
        .iter()
        .map(line)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(resumed.as_bytes()).unwrap();
        drop(file);

        let (records, outcome) =
            run_for_session(&path, ChangeAction::Append, first.cursor, "child");
        let usage = records
            .iter()
            .find_map(|record| match record {
                ParsedRecord::Usage(event) => Some(event),
                _ => None,
            })
            .unwrap();
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 20);
        assert!(!outcome.cursor.contains_embedded_history);
    }

    #[test]
    fn seeds_a_fork_total_without_charging_zero_last_usage() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fork-token-seed.jsonl");
        let values = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"child","session_id":"parent","forked_from_id":"parent"}}),
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"parent"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":700,"cached_input_tokens":600,"output_tokens":70,"reasoning_output_tokens":10}}}}),
            json!({"timestamp":"2026-07-10T01:01:00Z","type":"session_meta","payload":{"id":"child","session_id":"parent","forked_from_id":"parent"}}),
            json!({"timestamp":"2026-07-10T01:01:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":900,"output_tokens":100,"reasoning_output_tokens":20},"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}),
            json!({"timestamp":"2026-07-10T01:01:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1030,"cached_input_tokens":910,"output_tokens":103,"reasoning_output_tokens":23},"last_token_usage":{"input_tokens":30,"cached_input_tokens":10,"output_tokens":3,"reasoning_output_tokens":3}}}}),
        ];
        std::fs::write(
            &path,
            values.iter().map(line).collect::<Vec<_>>().join("\n") + "\n",
        )
        .unwrap();

        let (records, outcome) = run(&path, ChangeAction::Replay, SourceCursor::default());
        let usage: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                ParsedRecord::Usage(event) => Some(event),
                _ => None,
            })
            .collect();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].input_tokens, 30);
        assert_eq!(usage[0].cached_input_tokens, 10);
        assert_eq!(usage[0].output_tokens, 3);
        assert_eq!(usage[0].reasoning_tokens, 3);
        assert_eq!(outcome.cursor.cumulative_input_tokens, 1030);
        assert_eq!(outcome.cursor.cumulative_cached_input_tokens, 910);
        assert_eq!(outcome.cursor.cumulative_output_tokens, 103);
        assert_eq!(outcome.cursor.cumulative_reasoning_tokens, 23);
    }

    #[test]
    fn uses_last_usage_when_a_fork_total_includes_parent_history() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fork-token-delta.jsonl");
        let values = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"session_meta","payload":{"id":"child","session_id":"parent","forked_from_id":"parent"}}),
            json!({"timestamp":"2026-07-10T01:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":900,"output_tokens":100,"reasoning_output_tokens":20},"last_token_usage":{"input_tokens":30,"cached_input_tokens":10,"output_tokens":3,"reasoning_output_tokens":3}}}}),
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1030,"cached_input_tokens":910,"output_tokens":103,"reasoning_output_tokens":23},"last_token_usage":{"input_tokens":30,"cached_input_tokens":10,"output_tokens":3,"reasoning_output_tokens":3}}}}),
        ];
        std::fs::write(
            &path,
            values.iter().map(line).collect::<Vec<_>>().join("\n") + "\n",
        )
        .unwrap();

        let (records, _) = run(&path, ChangeAction::Replay, SourceCursor::default());
        let usage: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                ParsedRecord::Usage(event) => Some(event),
                _ => None,
            })
            .collect();
        assert_eq!(usage.len(), 2);
        for event in usage {
            assert_eq!(event.input_tokens, 30);
            assert_eq!(event.cached_input_tokens, 10);
            assert_eq!(event.output_tokens, 3);
            assert_eq!(event.reasoning_tokens, 3);
        }
    }

    #[test]
    fn resumes_from_last_complete_newline_after_incomplete_tail() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tail.jsonl");
        let metadata = line(
            &json!({"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"tail","model":"gpt-5.6","model_provider":"openai"}}),
        );
        let token = line(
            &json!({"timestamp":"2026-01-01T00:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3,"reasoning_output_tokens":1}}}}),
        );
        std::fs::write(&path, format!("{metadata}\n{token}")).unwrap();

        let (first_records, first) = run(&path, ChangeAction::Replay, SourceCursor::default());
        assert!(first.incomplete_tail);
        assert!(
            !first_records
                .iter()
                .any(|record| matches!(record, ParsedRecord::Usage(_)))
        );
        assert_eq!(first.cursor.safe_offset, (metadata.len() + 1) as u64);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file).unwrap();
        let (second_records, second) = run(&path, ChangeAction::Append, first.cursor);
        assert!(!second.incomplete_tail);
        assert_eq!(
            second_records
                .iter()
                .filter(|record| matches!(record, ParsedRecord::Usage(_)))
                .count(),
            1
        );
    }

    #[test]
    fn lifecycle_events_produce_non_estimated_activity_segments() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("activity.jsonl");
        let content = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1","started_at":"2026-07-10T01:00:00Z"}}),
            json!({"timestamp":"2026-07-10T01:00:07Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":"2026-07-10T01:00:07Z","duration_ms":7000}}),
        ]
        .iter()
        .map(line)
        .collect::<Vec<_>>()
        .join("\n") + "\n";
        std::fs::write(&path, content).unwrap();

        let (records, _) = run(&path, ChangeAction::Replay, SourceCursor::default());
        let segment = records
            .iter()
            .find_map(|record| match record {
                ParsedRecord::Activity(segment) => Some(segment),
                _ => None,
            })
            .unwrap();
        assert_eq!(segment.active_ms, 7000);
        assert_eq!(segment.ended_at_ms - segment.started_at_ms, 7000);
    }

    #[test]
    fn user_wait_resumes_across_append_without_losing_millisecond_precision_or_content() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user-wait.jsonl");
        let base = DateTime::parse_from_rfc3339("2026-07-10T01:00:00Z")
            .unwrap()
            .timestamp();
        let before = [
            json!({"timestamp":"2026-07-10T01:00:00.250Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1","started_at":base}}),
            json!({"timestamp":"2026-07-10T01:00:01.750Z","type":"response_item","payload":{"type":"function_call","name":"request_user_input","call_id":"question","arguments":"PRIVATE_QUESTION"}}),
        ];
        std::fs::write(
            &path,
            before.iter().map(line).collect::<Vec<_>>().join("\n") + "\n",
        )
        .unwrap();
        let (first, outcome) = run(&path, ChangeAction::Replay, SourceCursor::default());
        assert!(
            !first
                .iter()
                .any(|record| matches!(record, ParsedRecord::Activity(_)))
        );
        let after = [
            json!({"timestamp":"2026-07-10T01:00:04.800Z","type":"response_item","payload":{"type":"message","role":"user","content":"PRIVATE_ANSWER"}}),
            json!({"timestamp":"2026-07-10T01:00:04.850Z","type":"response_item","payload":{"type":"function_call_output","call_id":"question","output":"PRIVATE_ANSWER"}}),
            json!({"timestamp":"2026-07-10T01:00:05.250Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","completed_at":base + 5,"duration_ms":5000}}),
        ];
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all((after.iter().map(line).collect::<Vec<_>>().join("\n") + "\n").as_bytes())
            .unwrap();
        let (records, final_outcome) = run(&path, ChangeAction::Append, outcome.cursor);
        let activity: Vec<_> = records
            .iter()
            .filter_map(|record| {
                if let ParsedRecord::Activity(segment) = record {
                    Some(segment)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(activity.len(), 2);
        assert_eq!(
            activity
                .iter()
                .map(|segment| segment.active_ms)
                .sum::<u64>(),
            1950
        );
        assert_eq!(activity[0].started_at_ms, base * 1000 + 250);
        assert_eq!(activity[1].started_at_ms, base * 1000 + 4800);
        assert_eq!(activity[1].ended_at_ms, base * 1000 + 5250);
        assert!(!format!("{records:?}{:?}", final_outcome.cursor).contains("PRIVATE_"));
        let (replayed, _) = run(&path, ChangeAction::Replay, SourceCursor::default());
        let replayed_activity: Vec<_> = replayed
            .iter()
            .filter_map(|record| {
                if let ParsedRecord::Activity(segment) = record {
                    Some(segment)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(activity, replayed_activity);
    }

    #[test]
    fn aborted_question_excludes_wait_and_unrelated_turn_end_keeps_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("abort.jsonl");
        let input = [
            json!({"timestamp":"2026-07-10T01:00:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"own"}}),
            json!({"timestamp":"2026-07-10T01:00:02Z","type":"response_item","payload":{"type":"function_call","name":"request_user_input","call_id":"question"}}),
            json!({"timestamp":"2026-07-10T01:00:04Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"other","duration_ms":1000}}),
            json!({"timestamp":"2026-07-10T01:00:06Z","type":"event_msg","payload":{"type":"turn_aborted","turn_id":"own"}}),
        ];
        std::fs::write(
            &path,
            input.iter().map(line).collect::<Vec<_>>().join("\n") + "\n",
        )
        .unwrap();
        let (records, outcome) = run(&path, ChangeAction::Replay, SourceCursor::default());
        let durations: Vec<_> = records
            .iter()
            .filter_map(|record| {
                if let ParsedRecord::Activity(segment) = record {
                    Some(segment.active_ms)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(durations, vec![1000, 2000]);
        assert!(outcome.cursor.open_task_started_at_ms.is_none());
    }

    #[test]
    fn tool_arguments_never_cross_the_source_interface() {
        const SENSITIVE: &str = "UNIQUE_PRIVATE_ARGUMENT_C:\\top-secret\\code.rs";
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tools.jsonl");
        let input = format!(
            "await tools.shell_command({{command: 'Get-Content {SENSITIVE}'}}); await tools.apply_patch('{SENSITIVE}');"
        );
        std::fs::write(
            &path,
            line(&json!({"timestamp":"2026-07-10T01:00:00Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":input}})) + "\n",
        )
        .unwrap();

        let (records, _) = run(&path, ChangeAction::Replay, SourceCursor::default());
        let tools: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                ParsedRecord::Tool(tool) => Some(tool),
                _ => None,
            })
            .collect();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].tool_name, "shell_command");
        assert_eq!(tools[1].tool_name, "apply_patch");
        let debug = format!("{records:?}");
        assert!(!debug.contains(SENSITIVE));
        assert!(!debug.contains("top-secret"));
    }
}
