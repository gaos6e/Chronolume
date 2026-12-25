use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::{AppError, AppResult};
use crate::query::{
    DashboardSnapshot, ListQuery, ModelRow, Page, SessionRow, ToolsSnapshot, UsageFilters,
    UsageQuery, WorkspaceRow,
};
use crate::source::agents::workspace_label;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Csv,
    Json,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportScope {
    Dashboard,
    Workspaces,
    Sessions,
    Models,
    Tools,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportPrivacy {
    Anonymous,
    FullPath,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    pub format: ExportFormat,
    pub scope: ExportScope,
    pub privacy: ExportPrivacy,
    pub filters: UsageFilters,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub path: String,
    pub bytes_written: u64,
    pub rows_written: usize,
}

pub struct UsageExporter {
    query: Arc<UsageQuery>,
}

impl UsageExporter {
    pub fn new(query: Arc<UsageQuery>) -> Self {
        Self { query }
    }

    pub fn export_to_path(&self, request: &ExportRequest, path: &str) -> AppResult<ExportResult> {
        let output = self.build(request)?;
        std::fs::write(path, output.content.as_bytes())?;
        Ok(ExportResult {
            path: path.to_string(),
            bytes_written: output.content.len() as u64,
            rows_written: output.rows,
        })
    }

    fn build(&self, request: &ExportRequest) -> AppResult<ExportOutput> {
        match request.scope {
            ExportScope::Dashboard => {
                let mut snapshot = self.query.dashboard(&request.filters)?;
                if matches!(request.privacy, ExportPrivacy::Anonymous) {
                    for (index, option) in snapshot.filter_options.workspaces.iter_mut().enumerate()
                    {
                        option.label =
                            workspace_label(&option.agent, &format!("Workspace {}", index + 1));
                    }
                }
                export_dashboard(request.format, snapshot)
            }
            ExportScope::Workspaces => {
                let mut rows = self.collect_workspaces(&request.filters)?;
                if matches!(request.privacy, ExportPrivacy::Anonymous) {
                    anonymize_workspaces(&mut rows);
                }
                export_workspaces(request.format, rows)
            }
            ExportScope::Sessions => {
                let mut rows = self.collect_sessions(&request.filters)?;
                if matches!(request.privacy, ExportPrivacy::Anonymous) {
                    anonymize_sessions(&mut rows);
                }
                export_sessions(request.format, rows)
            }
            ExportScope::Models => {
                export_models(request.format, self.collect_models(&request.filters)?)
            }
            ExportScope::Tools => export_tools(request.format, self.query.tools(&request.filters)?),
        }
    }

    fn collect_workspaces(&self, filters: &UsageFilters) -> AppResult<Vec<WorkspaceRow>> {
        collect_pages(|page| self.query.workspaces(&list_query(filters, page, "recent")))
    }

    fn collect_sessions(&self, filters: &UsageFilters) -> AppResult<Vec<SessionRow>> {
        collect_pages(|page| self.query.sessions(&list_query(filters, page, "recent")))
    }

    fn collect_models(&self, filters: &UsageFilters) -> AppResult<Vec<ModelRow>> {
        collect_pages(|page| self.query.models(&list_query(filters, page, "tokens")))
    }
}

fn list_query(filters: &UsageFilters, page: u32, sort: &str) -> ListQuery {
    ListQuery {
        filters: filters.clone(),
        workspace_ids: None,
        search: String::new(),
        sort: sort.into(),
        descending: true,
        page,
        page_size: 100,
    }
}

struct ExportOutput {
    content: String,
    rows: usize,
}

fn collect_pages<T>(mut query: impl FnMut(u32) -> AppResult<Page<T>>) -> AppResult<Vec<T>> {
    let mut page = 0_u32;
    let mut items = Vec::new();
    loop {
        let result = query(page)?;
        let total = result.total as usize;
        let page_empty = result.items.is_empty();
        items.extend(result.items);
        if page_empty || items.len() >= total {
            return Ok(items);
        }
        page = page.saturating_add(1);
        if page > 100_000 {
            return Err(AppError::new("export_too_large", "导出页数超出安全上限"));
        }
    }
}

fn export_dashboard(format: ExportFormat, snapshot: DashboardSnapshot) -> AppResult<ExportOutput> {
    if matches!(format, ExportFormat::Json) {
        let rows = snapshot.trend.len();
        return json_output(&snapshot, rows);
    }
    let mut csv = String::from("metric,value\r\n");
    let hero = snapshot.hero;
    for (metric, value) in [
        ("real_total_tokens", hero.real_total_tokens.to_string()),
        ("fresh_input_tokens", hero.fresh_input_tokens.to_string()),
        ("cached_input_tokens", hero.cached_input_tokens.to_string()),
        ("output_tokens", hero.output_tokens.to_string()),
        ("reasoning_tokens", hero.reasoning_tokens.to_string()),
        (
            "estimated_cost_microusd",
            optional_i64(hero.estimated_cost_microusd),
        ),
        ("session_count", hero.session_count.to_string()),
        (
            "active_ms",
            optional_i64(hero.active_timing_available.then_some(hero.active_ms)),
        ),
        ("active_days", hero.active_days.to_string()),
        ("cache_write_tokens", hero.cache_write_tokens.to_string()),
    ] {
        push_csv_row(&mut csv, &[metric, &value]);
    }
    Ok(ExportOutput {
        content: csv,
        rows: 10,
    })
}

fn export_workspaces(format: ExportFormat, rows: Vec<WorkspaceRow>) -> AppResult<ExportOutput> {
    if matches!(format, ExportFormat::Json) {
        return json_output_with_count(rows);
    }
    let mut csv = String::from(
        "workspace,path,sessions,total_tokens,cost_microusd,active_ms,active_days,last_activity_ms\r\n",
    );
    for row in &rows {
        push_csv_row(
            &mut csv,
            &[
                &row.label,
                &row.normalized_path,
                &row.session_count.to_string(),
                &row.total_tokens.to_string(),
                &optional_i64(row.estimated_cost_microusd),
                &optional_i64(row.active_timing_available.then_some(row.active_ms)),
                &row.active_days.to_string(),
                &optional_i64(row.last_activity_at_ms),
            ],
        );
    }
    Ok(ExportOutput {
        content: csv,
        rows: rows.len(),
    })
}

fn export_sessions(format: ExportFormat, rows: Vec<SessionRow>) -> AppResult<ExportOutput> {
    if matches!(format, ExportFormat::Json) {
        return json_output_with_count(rows);
    }
    let mut csv = String::from(
        "session,workspace,started_ms,ended_ms,active_ms,active_method,provider,model,input_tokens,cached_tokens,output_tokens,reasoning_tokens,total_tokens,cost_microusd,archived,integrity,tokens_per_second,average_first_token_latency_ms,first_token_latency_sample_count,agent,parent_session_id,cache_write_tokens,cache_write_1h_tokens,reported_cost_microusd,tps_measured_output,tps_total_output,tps_duration_ms,tps_sample_count,tps_estimated_count,tps_coverage\r\n",
    );
    for row in &rows {
        push_csv_row(
            &mut csv,
            &[
                &row.title,
                &row.workspace_label,
                &optional_i64(row.started_at_ms),
                &optional_i64(row.ended_at_ms),
                &optional_i64(row.active_timing_available.then_some(row.active_ms)),
                &row.active_method,
                &row.model_provider,
                &row.latest_model,
                &row.input_tokens.to_string(),
                &row.cached_input_tokens.to_string(),
                &row.output_tokens.to_string(),
                &row.reasoning_tokens.to_string(),
                &row.total_tokens.to_string(),
                &optional_i64(row.estimated_cost_microusd),
                &row.archived.to_string(),
                &row.integrity_status,
                &optional_f64(row.tokens_per_second),
                &optional_f64(row.average_first_token_latency_ms),
                &row.first_token_latency_sample_count.to_string(),
                &row.agent,
                row.parent_session_id.as_deref().unwrap_or(""),
                &row.cache_write_tokens.to_string(),
                &row.cache_write_1h_tokens.to_string(),
                &optional_i64(row.reported_cost_microusd),
                &row.tps_timing.measured_output.to_string(),
                &row.tps_timing.total_output.to_string(),
                &row.tps_timing.duration_ms.to_string(),
                &row.tps_timing.sample_count.to_string(),
                &row.tps_timing.estimated_count.to_string(),
                &optional_f64(row.tps_timing.coverage),
            ],
        );
    }
    Ok(ExportOutput {
        content: csv,
        rows: rows.len(),
    })
}

fn export_models(format: ExportFormat, rows: Vec<ModelRow>) -> AppResult<ExportOutput> {
    if matches!(format, ExportFormat::Json) {
        return json_output_with_count(rows);
    }
    let mut csv = String::from(
        "model,pricing_id,sessions,input_tokens,cached_tokens,output_tokens,reasoning_tokens,total_tokens,cost_microusd,unpriced_events,last_used_ms,average_tokens_per_second,average_first_token_latency_ms,first_token_latency_sample_count,cache_write_tokens,tps_measured_output,tps_total_output,tps_duration_ms,tps_sample_count,tps_estimated_count,tps_coverage\r\n",
    );
    for row in &rows {
        push_csv_row(
            &mut csv,
            &[
                &row.model,
                row.pricing_model_id.as_deref().unwrap_or(""),
                &row.session_count.to_string(),
                &row.input_tokens.to_string(),
                &row.cached_input_tokens.to_string(),
                &row.output_tokens.to_string(),
                &row.reasoning_tokens.to_string(),
                &row.total_tokens.to_string(),
                &optional_i64(row.estimated_cost_microusd),
                &row.unpriced_event_count.to_string(),
                &optional_i64(row.last_used_at_ms),
                &optional_f64(row.average_tokens_per_second),
                &optional_f64(row.average_first_token_latency_ms),
                &row.first_token_latency_sample_count.to_string(),
                &row.cache_write_tokens.to_string(),
                &row.tps_timing.measured_output.to_string(),
                &row.tps_timing.total_output.to_string(),
                &row.tps_timing.duration_ms.to_string(),
                &row.tps_timing.sample_count.to_string(),
                &row.tps_timing.estimated_count.to_string(),
                &optional_f64(row.tps_timing.coverage),
            ],
        );
    }
    Ok(ExportOutput {
        content: csv,
        rows: rows.len(),
    })
}

fn export_tools(format: ExportFormat, snapshot: ToolsSnapshot) -> AppResult<ExportOutput> {
    if matches!(format, ExportFormat::Json) {
        let rows = snapshot.top_tools.len();
        return json_output(&snapshot, rows);
    }
    let mut csv = String::from("tool,category,operation_kind,calls,sessions\r\n");
    for row in &snapshot.top_tools {
        push_csv_row(
            &mut csv,
            &[
                &row.tool_name,
                &row.category,
                &row.operation_kind,
                &row.call_count.to_string(),
                &row.session_count.to_string(),
            ],
        );
    }
    Ok(ExportOutput {
        content: csv,
        rows: snapshot.top_tools.len(),
    })
}

fn json_output_with_count<T: Serialize>(value: Vec<T>) -> AppResult<ExportOutput> {
    let rows = value.len();
    json_output(&value, rows)
}

fn json_output(value: &impl Serialize, rows: usize) -> AppResult<ExportOutput> {
    fn mark_missing_timing(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(object) => {
                if object
                    .get("activeTimingAvailable")
                    .and_then(serde_json::Value::as_bool)
                    == Some(false)
                {
                    for key in ["activeMs", "averageActiveMsPerDay"] {
                        if let Some(value) = object.get_mut(key) {
                            *value = serde_json::Value::Null;
                        }
                    }
                }
                for child in object.values_mut() {
                    mark_missing_timing(child);
                }
            }
            serde_json::Value::Array(array) => {
                for child in array {
                    mark_missing_timing(child);
                }
            }
            _ => {}
        }
    }
    let mut data = serde_json::to_value(value)
        .map_err(|_| AppError::new("export_serialization_failed", "导出序列化失败"))?;
    mark_missing_timing(&mut data);
    let envelope = json!({
        "exportedAtMs": Utc::now().timestamp_millis(),
        "privacyNotice": "No conversation content or tool arguments are included.",
        "data": data,
    });
    Ok(ExportOutput {
        content: serde_json::to_string_pretty(&envelope)
            .map_err(|_| AppError::new("export_serialization_failed", "导出序列化失败"))?,
        rows,
    })
}

fn anonymize_workspaces(rows: &mut [WorkspaceRow]) {
    for (index, row) in rows.iter_mut().enumerate() {
        row.label = workspace_label(&row.agent, &format!("Workspace {}", index + 1));
        row.alias = None;
        row.normalized_path = "<anonymous>".to_string();
    }
}

fn anonymize_sessions(rows: &mut [SessionRow]) {
    let mut workspaces = HashMap::<String, usize>::new();
    let mut next = 1_usize;
    for row in rows {
        let index = *workspaces
            .entry(row.workspace_id.clone())
            .or_insert_with(|| {
                let value = next;
                next += 1;
                value
            });
        row.workspace_label = workspace_label(&row.agent, &format!("Workspace {index}"));
    }
}

fn push_csv_row(output: &mut String, fields: &[&str]) {
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        output.push_str(&csv_field(field));
    }
    output.push_str("\r\n");
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn optional_i64(value: Option<i64>) -> String {
    value.map_or_else(String::new, |value| value.to_string())
}

fn optional_f64(value: Option<f64>) -> String {
    value.map_or_else(String::new, |value| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_escaping_preserves_columns() {
        assert_eq!(csv_field("repo,one"), "\"repo,one\"");
        assert_eq!(csv_field("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn tps_exports_append_csv_columns_and_serialize_json_numbers_or_null() {
        let session = SessionRow {
            active_timing_available: true,
            agent: "codex".into(),
            parent_session_id: None,
            cache_write_tokens: 0,
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            id: "s1".into(),
            title: "Session 1".into(),
            workspace_id: "w1".into(),
            workspace_label: "Workspace 1".into(),
            started_at_ms: None,
            ended_at_ms: None,
            active_ms: 500,
            active_method: "lifecycle".into(),
            active_is_estimate: false,
            model_provider: "openai".into(),
            model_vendor: "openai".into(),
            latest_model: "gpt-5.6-sol".into(),
            total_tokens: 120,
            input_tokens: 100,
            fresh_input_tokens: 60,
            cached_input_tokens: 40,
            output_tokens: 20,
            reasoning_tokens: 5,
            tokens_per_second: Some(40.0),
            tps_timing: crate::query::TpsTiming {
                measured_output: 20,
                total_output: 20,
                duration_ms: 500,
                sample_count: 1,
                estimated_count: 1,
                coverage: Some(1.0),
            },
            average_first_token_latency_ms: Some(1250.5),
            first_token_latency_sample_count: 2,
            estimated_cost_microusd: None,
            unpriced_event_count: 1,
            archived: false,
            integrity_status: "complete".into(),
        };
        let model = ModelRow {
            cache_write_tokens: 0,
            model: session.latest_model.clone(),
            pricing_model_id: None,
            session_count: 1,
            input_tokens: 100,
            fresh_input_tokens: 60,
            cached_input_tokens: 40,
            output_tokens: 20,
            reasoning_tokens: 5,
            total_tokens: 120,
            cache_hit_rate: Some(0.4),
            estimated_cost_microusd: None,
            unpriced_event_count: 1,
            average_cost_microusd_per_million_tokens: None,
            average_tokens_per_second: Some(40.0),
            tps_timing: session.tps_timing.clone(),
            average_first_token_latency_ms: Some(1250.5),
            first_token_latency_sample_count: 2,
            last_used_at_ms: None,
        };
        let mut missing_session = session.clone();
        missing_session.tokens_per_second = None;
        missing_session.average_first_token_latency_ms = None;
        missing_session.first_token_latency_sample_count = 0;
        let mut missing_model = model.clone();
        missing_model.average_tokens_per_second = None;
        missing_model.average_first_token_latency_ms = None;
        missing_model.first_token_latency_sample_count = 0;
        missing_model.tps_timing = crate::query::TpsTiming {
            measured_output: 0,
            total_output: 20,
            duration_ms: 0,
            sample_count: 0,
            estimated_count: 0,
            coverage: Some(0.0),
        };
        missing_session.tps_timing = missing_model.tps_timing.clone();

        let csv = export_sessions(
            ExportFormat::Csv,
            vec![session.clone(), missing_session.clone()],
        )
        .unwrap();
        let lines: Vec<_> = csv.content.lines().collect();
        assert!(lines[0].ends_with(
            ",tokens_per_second,average_first_token_latency_ms,first_token_latency_sample_count,agent,parent_session_id,cache_write_tokens,cache_write_1h_tokens,reported_cost_microusd,tps_measured_output,tps_total_output,tps_duration_ms,tps_sample_count,tps_estimated_count,tps_coverage"
        ));
        assert!(lines[1].ends_with(",40,1250.5,2,codex,,0,0,,20,20,500,1,1,1"));
        assert!(lines[2].ends_with(",,,0,codex,,0,0,,0,20,0,0,0,0"));
        assert_eq!(lines[0].split(',').count(), lines[2].split(',').count());
        let json = export_sessions(ExportFormat::Json, vec![session, missing_session]).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json.content).unwrap();
        assert_eq!(value["data"][0]["tokensPerSecond"], 40.0);
        assert_eq!(value["data"][0]["tpsTiming"]["coverage"], 1.0);
        assert_eq!(value["data"][1]["tpsTiming"]["coverage"], 0.0);
        assert!(value["data"][1]["tokensPerSecond"].is_null());
        assert_eq!(value["data"][0]["averageFirstTokenLatencyMs"], 1250.5);
        assert_eq!(value["data"][0]["firstTokenLatencySampleCount"], 2);
        assert!(value["data"][1]["averageFirstTokenLatencyMs"].is_null());
        assert_eq!(value["data"][1]["firstTokenLatencySampleCount"], 0);

        let csv = export_models(
            ExportFormat::Csv,
            vec![model.clone(), missing_model.clone()],
        )
        .unwrap();
        let lines: Vec<_> = csv.content.lines().collect();
        assert!(lines[0].ends_with(",average_tokens_per_second,average_first_token_latency_ms,first_token_latency_sample_count,cache_write_tokens,tps_measured_output,tps_total_output,tps_duration_ms,tps_sample_count,tps_estimated_count,tps_coverage"));
        assert!(lines[1].ends_with(",40,1250.5,2,0,20,20,500,1,1,1"));
        assert!(lines[2].ends_with(",,,0,0,0,20,0,0,0,0"));
        assert_eq!(lines[0].split(',').count(), lines[2].split(',').count());
        let json = export_models(ExportFormat::Json, vec![model, missing_model]).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json.content).unwrap();
        assert_eq!(value["data"][0]["averageTokensPerSecond"], 40.0);
        assert!(value["data"][1]["averageTokensPerSecond"].is_null());
        assert_eq!(value["data"][0]["averageFirstTokenLatencyMs"], 1250.5);
        assert_eq!(value["data"][0]["firstTokenLatencySampleCount"], 2);
        assert!(value["data"][1]["averageFirstTokenLatencyMs"].is_null());
        assert_eq!(value["data"][1]["firstTokenLatencySampleCount"], 0);
    }

    #[test]
    fn anonymous_workspace_export_removes_names_and_paths() {
        let mut rows = vec![WorkspaceRow {
            active_timing_available: true,
            id: "w1".into(),
            label: "secret-repo".into(),
            agent: "codex".into(),
            alias: Some("secret alias".into()),
            normalized_path: "C:/secret/repo".into(),
            ignored: false,
            session_count: 1,
            total_tokens: 2,
            estimated_cost_microusd: None,
            unpriced_event_count: 1,
            active_ms: 3,
            active_days: 1,
            last_activity_at_ms: None,
        }];
        anonymize_workspaces(&mut rows);
        let serialized = serde_json::to_string(&rows).unwrap();
        assert!(!serialized.contains("secret"));
        assert_eq!(rows[0].label, "Codex-Workspace 1");
        assert_eq!(rows[0].normalized_path, "<anonymous>");
    }
}
