use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use chrono::Utc;
use parking_lot::Mutex;
use serde::Serialize;
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::pricing::{OFFICIAL_PRICING_SOURCE, canonical_pricing_id};
use crate::store::ModelPriceRecord;

const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustedPriceRow {
    pub provider: String,
    pub pricing_id: String,
    pub display_name: String,
    pub input_per_million_usd: String,
    pub output_per_million_usd: String,
    pub cache_read_per_million_usd: String,
    pub cache_write_per_million_usd: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PriceChangeKind {
    Added,
    Updated,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PriceChange {
    pub kind: PriceChangeKind,
    pub pricing_id: String,
    pub before: Option<TrustedPriceRow>,
    pub after: TrustedPriceRow,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PriceUpdatePreview {
    pub preview_id: String,
    pub source_url: &'static str,
    pub fetched_at_ms: i64,
    pub changes: Vec<PriceChange>,
    pub unchanged_count: usize,
}

#[derive(Debug, Clone)]
struct PendingUpdate {
    id: String,
    fetched_at_ms: i64,
    rows: Vec<TrustedPriceRow>,
}

#[derive(Default)]
pub struct PriceUpdateService {
    pending: Mutex<Option<PendingUpdate>>,
}

impl PriceUpdateService {
    pub async fn preview(&self, current: &[ModelPriceRecord]) -> AppResult<PriceUpdatePreview> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| network_error())?;
        let response = client
            .get(format!("{OFFICIAL_PRICING_SOURCE}.md"))
            .send()
            .await
            .map_err(|_| network_error())?;
        if !response.status().is_success() {
            return Err(AppError::new(
                "pricing_source_unavailable",
                "OpenAI 官方价格页暂时不可用",
            ));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
        {
            return Err(AppError::new(
                "pricing_response_too_large",
                "官方价格页响应超出安全上限",
            ));
        }
        let bytes = response.bytes().await.map_err(|_| network_error())?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(AppError::new(
                "pricing_response_too_large",
                "官方价格页响应超出安全上限",
            ));
        }
        let markdown = std::str::from_utf8(&bytes)
            .map_err(|_| AppError::new("pricing_parse_failed", "官方价格页编码无效"))?;
        let rows = parse_official_pricing(markdown)?;
        let current_by_id: HashMap<_, _> = current
            .iter()
            .filter(|price| price.provider == "openai")
            .map(|price| (price.pricing_id.as_str(), price))
            .collect();
        let mut changes = Vec::new();
        let mut unchanged_count = 0;
        for row in &rows {
            let before = current_by_id
                .get(row.pricing_id.as_str())
                .and_then(|price| {
                    Some(TrustedPriceRow {
                        provider: price.provider.clone(),
                        pricing_id: price.pricing_id.clone(),
                        display_name: price.display_name.clone(),
                        input_per_million_usd: price.input_per_million_usd.clone(),
                        output_per_million_usd: price.output_per_million_usd.clone(),
                        cache_read_per_million_usd: price.cache_read_per_million_usd.clone()?,
                        cache_write_per_million_usd: price.cache_write_per_million_usd.clone(),
                    })
                });
            if before.as_ref().is_some_and(|value| same_prices(value, row)) {
                unchanged_count += 1;
            } else {
                changes.push(PriceChange {
                    kind: if before.is_some() {
                        PriceChangeKind::Updated
                    } else {
                        PriceChangeKind::Added
                    },
                    pricing_id: row.pricing_id.clone(),
                    before,
                    after: row.clone(),
                });
            }
        }
        let preview_id = Uuid::new_v4().to_string();
        let fetched_at_ms = Utc::now().timestamp_millis();
        *self.pending.lock() = Some(PendingUpdate {
            id: preview_id.clone(),
            fetched_at_ms,
            rows,
        });
        Ok(PriceUpdatePreview {
            preview_id,
            source_url: OFFICIAL_PRICING_SOURCE,
            fetched_at_ms,
            changes,
            unchanged_count,
        })
    }

    pub fn take(&self, preview_id: &str) -> AppResult<(i64, Vec<TrustedPriceRow>)> {
        let pending = self.pending.lock().take().ok_or_else(|| {
            AppError::new("pricing_preview_expired", "价格预览不存在，请重新检查")
        })?;
        if pending.id != preview_id
            || Utc::now()
                .timestamp_millis()
                .saturating_sub(pending.fetched_at_ms)
                > 10 * 60 * 1000
        {
            return Err(AppError::new(
                "pricing_preview_expired",
                "价格预览已过期，请重新检查",
            ));
        }
        Ok((pending.fetched_at_ms, pending.rows))
    }
}

fn parse_official_pricing(markdown: &str) -> AppResult<Vec<TrustedPriceRow>> {
    const SHORT_LONG: &[&str] = &[
        "Model",
        "Short context input",
        "Short context output",
        "Short context cached input",
        "Short context 30m write",
        "Short context 12h write",
        "Long context input",
        "Long context output",
        "Long context cached input",
        "Long context 30m write",
        "Long context 12h write",
    ];
    const FLAT: &[&str] = &["Model", "Input", "Output", "Cached input"];
    let invalid = || {
        AppError::new(
            "pricing_parse_failed",
            "官方价格页格式已变化，未应用任何更新",
        )
    };
    let mut lines = markdown.lines().map(str::trim);
    if !lines.any(|line| line == "### Standard pricing data") {
        return Err(invalid());
    }
    let mut width = 0;
    let mut rows = BTreeMap::new();
    for line in lines.filter(|line| !line.is_empty()) {
        // Stop before Fast, Batch and other service tiers, even if they use the same columns.
        if !line.starts_with('|') {
            break;
        }
        let fields: Vec<_> = line.trim_matches('|').split('|').map(str::trim).collect();
        if fields == SHORT_LONG || fields == FLAT {
            width = fields.len();
            continue;
        }
        if fields.len() != width {
            return Err(invalid());
        }
        if fields.iter().all(|cell| *cell == "---") {
            continue;
        }
        let base = fields[0]
            .strip_suffix(" (<272K context length)")
            .unwrap_or(fields[0]);
        if !is_openai_model_id(base) || canonical_pricing_id(base) != base {
            continue;
        }
        for start in if width == SHORT_LONG.len() {
            &[1, 6][..]
        } else {
            &[1][..]
        } {
            let pricing_id = if *start == 6 {
                // The threshold must be explicitly supported by the bundled catalog.
                if !crate::pricing::official::has_long_tier("openai", base) {
                    continue;
                }
                format!("{base}@long")
            } else {
                base.to_owned()
            };
            if fields[start + 2] == "-" {
                continue;
            }
            let write = if width == FLAT.len() || fields[start + 3] == "-" {
                None
            } else {
                Some(parse_price(fields[start + 3]).ok_or_else(invalid)?)
            };
            let row = TrustedPriceRow {
                provider: "openai".into(),
                display_name: official_display_name(&pricing_id),
                pricing_id: pricing_id.clone(),
                input_per_million_usd: parse_price(fields[*start]).ok_or_else(invalid)?,
                output_per_million_usd: parse_price(fields[start + 1]).ok_or_else(invalid)?,
                cache_read_per_million_usd: parse_price(fields[start + 2]).ok_or_else(invalid)?,
                cache_write_per_million_usd: write,
            };
            if rows.insert(pricing_id, row).is_some() {
                return Err(invalid());
            }
        }
    }
    if rows.keys().filter(|id| !id.contains('@')).count() < 8 {
        return Err(invalid());
    }
    Ok(rows.into_values().collect())
}

pub(crate) fn official_display_name(pricing_id: &str) -> String {
    match pricing_id {
        "gpt-6.3-astra" => "GPT-6.3 Astra".to_string(),
        "gpt-6.3-astra-healthcare" => "GPT-6.3 Astra for Healthcare".to_string(),
        "gpt-6.2-astra-healthcare" => "GPT-6.2 Astra for Healthcare".to_string(),
        "gpt-6-luna-decision" => "GPT-6 Luna Decision".to_string(),
        "gpt-6.2-astra" => "GPT-6.2 Astra".to_string(),
        "gpt-6.2-sol" => "GPT-6.2 Sol".to_string(),
        "gpt-6.2-astra-law" => "GPT-6.2 Astra for Law".to_string(),
        "gpt-6-cyber" => "GPT-6 Cyber".to_string(),
        "gpt-6-rosalind" => "GPT-6 Rosalind".to_string(),
        "gpt-6.1-sol" => "GPT-6.1 Sol".to_string(),
        "gpt-6.1-terra" => "GPT-6.1 Terra".to_string(),
        "gpt-6-astra" => "GPT-6 Astra".to_string(),
        "gpt-6-sol" => "GPT-6 Sol".to_string(),
        "gpt-6-luna" => "GPT-6 Luna".to_string(),
        _ => pricing_id.to_string(),
    }
}

fn is_openai_model_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() < 100
        && value
            .bytes()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, b'-' | b'.'))
        && (value.starts_with("gpt-")
            || value
                .strip_prefix('o')
                .and_then(|rest| rest.chars().next())
                .is_some_and(|ch| ch.is_ascii_digit()))
}

fn parse_price(raw: &str) -> Option<String> {
    let value = raw.strip_prefix('$')?;
    if !value.bytes().all(|ch| ch.is_ascii_digit() || ch == b'.') {
        return None;
    }
    value
        .parse::<rust_decimal::Decimal>()
        .ok()
        .map(|decimal| decimal.normalize().to_string())
}

fn same_prices(left: &TrustedPriceRow, right: &TrustedPriceRow) -> bool {
    let equal = |a: &str, b: &str| {
        matches!((a.parse::<rust_decimal::Decimal>(), b.parse::<rust_decimal::Decimal>()),
            (Ok(a), Ok(b)) if a == b)
    };
    equal(&left.input_per_million_usd, &right.input_per_million_usd)
        && equal(&left.output_per_million_usd, &right.output_per_million_usd)
        && equal(
            &left.cache_read_per_million_usd,
            &right.cache_read_per_million_usd,
        )
        && match (
            &left.cache_write_per_million_usd,
            &right.cache_write_per_million_usd,
        ) {
            (Some(a), Some(b)) => equal(a, b),
            (None, None) => true,
            _ => false,
        }
}

fn network_error() -> AppError {
    AppError::new(
        "pricing_network_failed",
        "无法连接 OpenAI 官方价格页；没有应用任何更改",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"### Standard pricing data
| Model | Short context input | Short context output | Short context cached input | Short context 30m write | Short context 12h write | Long context input | Long context output | Long context cached input | Long context 30m write | Long context 12h write |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| gpt-5.6-sol | $5.00 | $30.00 | $0.50 | $6.25 | $12.50 | $10.00 | $45.00 | $1.00 | $12.50 | $25.00 |
| gpt-5.5 (<272K context length) | $5 | $30 | $0.50 | - | - | $10 | $45 | $1 | - | - |
| Model | Input | Output | Cached input |
| --- | --- | --- | --- |
| gpt-5.4-mini | $0.75 | $4.50 | $0.075 |
| gpt-5.4-nano | $0.20 | $1.25 | $0.02 |
| gpt-5.2 | $1.75 | $14.00 | $0.175 |
| gpt-5.2-pro | $21.00 | $168.00 | - |
| gpt-5.1 | $1.25 | $10.00 | $0.125 |
| gpt-4.1 | $2 | $8 | $0.5 |
| gpt-4.1-mini | $0.40 | $1.60 | $0.10 |
| external-model | $0 | $0 | $0 |
### Fast pricing data
| gpt-4.1 | $4 | $16 | $1 |
"#;
    #[test]
    #[ignore = "explicit online verification of the public pricing endpoint"]
    fn live_standard_price_preview_does_not_modify_local_rates() {
        let store = crate::store::UsageStore::open_in_memory().unwrap();
        store.seed_builtin_prices().unwrap();
        let service = PriceUpdateService::default();
        let prices = store.model_prices(false).unwrap();
        let preview = tauri::async_runtime::block_on(service.preview(&prices)).unwrap();
        let (_, rows) = service.take(&preview.preview_id).unwrap();
        assert!(rows.iter().any(|r| r.pricing_id.ends_with("@long")));
        assert!(rows.iter().any(|r| r.pricing_id == "gpt-5.4-mini"));
        assert_eq!(preview.unchanged_count + preview.changes.len(), rows.len());
        assert_eq!(store.model_prices(false).unwrap().len(), prices.len());
        println!(
            "Verified {} public rows, {} differences.",
            rows.len(),
            preview.changes.len()
        );
    }

    #[test]
    fn parses_only_safe_openai_rows_from_official_shape() {
        let rows = parse_official_pricing(SAMPLE).unwrap();
        assert_eq!(rows.len(), 10);
        let find = |id: &str| rows.iter().find(|row| row.pricing_id == id).unwrap();
        assert_eq!(
            find("gpt-5.6-sol").cache_write_per_million_usd.as_deref(),
            Some("6.25")
        );
        assert_eq!(
            find("gpt-5.6-sol@long")
                .cache_write_per_million_usd
                .as_deref(),
            Some("12.5")
        );
        assert_eq!(find("gpt-5.5").cache_write_per_million_usd, None);
        assert_eq!(find("gpt-4.1").input_per_million_usd, "2");
        assert!(
            rows.iter()
                .all(|row| !row.pricing_id.contains("external") && row.pricing_id != "gpt-5.2-pro")
        );
        assert_eq!(official_display_name("gpt-6-sol"), "GPT-6 Sol");
        assert_eq!(official_display_name("gpt-6-luna"), "GPT-6 Luna");
    }

    #[test]
    fn compares_prices_numerically_but_keeps_missing_distinct_from_zero() {
        let rows = parse_official_pricing(SAMPLE).unwrap();
        let sol = rows
            .iter()
            .find(|row| row.pricing_id == "gpt-5.6-sol")
            .unwrap();
        let mut same = sol.clone();
        same.cache_read_per_million_usd = "0.500".into();
        same.cache_write_per_million_usd = Some("6.2500".into());
        assert!(same_prices(sol, &same));
        same.cache_write_per_million_usd = Some("6.26".into());
        assert!(!same_prices(sol, &same));
        let mut absent = same.clone();
        absent.cache_write_per_million_usd = None;
        same.cache_write_per_million_usd = Some("0".into());
        assert!(!same_prices(&same, &absent));
    }

    #[test]
    fn refuses_misaligned_rows_and_ambiguous_or_discounted_tables() {
        for (old, new) in [
            ("Standard", "Fast"),
            ("$0.075", "$-1"),
            ("$1.25 | $0.02", "$1.25"),
            ("gpt-5.4-mini", "gpt-5.4-nano"),
            ("Short context input", "Unknown column"),
        ] {
            assert!(
                parse_official_pricing(&SAMPLE.replace(old, new)).is_err(),
                "{old}"
            );
        }
    }
}
