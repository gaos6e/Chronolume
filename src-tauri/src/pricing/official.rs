//! Audited vendor snapshots. Rate brackets are separate pricing IDs so permanent
//! summaries retain the request's bracket after event retention and repricing.
use std::{collections::HashMap, sync::OnceLock};

use chrono::{Datelike, Timelike, Utc};
use serde::Deserialize;

use super::{BUILTIN_PRICING_REVISION, ModelPrice, PriceableTokens};

#[derive(Deserialize)]
pub(super) struct Rates {
    input: String,
    output: String,
    read: Option<String>,
    write: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Tier {
    pub suffix: String,
    pub label: String,
    rates: Rates,
    min_input_tokens: Option<u64>,
    starts_at_ms: Option<i64>,
    #[serde(default)]
    off_peak: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OfficialModel {
    pub provider: String,
    pub id: String,
    pub source_url: String,
    pub note: String,
    pub aliases: Vec<String>,
    checked_on: Option<String>,
    rates: Rates,
    pub tiers: Vec<Tier>,
}

pub(super) fn models() -> &'static [OfficialModel] {
    static MODELS: OnceLock<Vec<OfficialModel>> = OnceLock::new();
    MODELS.get_or_init(|| {
        serde_json::from_str(include_str!("official-prices.json"))
            .expect("audited official pricing snapshot")
    })
}

pub(super) fn model(provider: &str, id: &str) -> Option<&'static OfficialModel> {
    let base = id.split('@').next().unwrap_or(id);
    models()
        .iter()
        .find(|m| m.provider == provider && m.id == base)
}

pub(super) fn identity(id: &str) -> Option<&'static str> {
    static IDENTITIES: OnceLock<HashMap<&str, &str>> = OnceLock::new();
    IDENTITIES
        .get_or_init(|| {
            models()
                .iter()
                .flat_map(|model| {
                    std::iter::once(&model.id)
                        .chain(&model.aliases)
                        .map(|alias| (alias.as_str(), model.id.as_str()))
                })
                .chain([
                    ("nemotron-3.5-super-vl", "nemotron-3.5-super-vl-120b-a12b"),
                    ("nemotron-3-ultra", "nemotron-3-ultra-550b-a55b"),
                    // xAI shipped these as distinct model families.
                    ("grok-4-fast", "grok-4-fast"),
                    ("grok-4-1-fast", "grok-4-1-fast"),
                ])
                .collect()
        })
        .get(id)
        .copied()
}

pub(super) fn prices() -> Vec<ModelPrice> {
    let mut prices = Vec::new();
    for model in models() {
        for (id, rates) in std::iter::once((model.id.clone(), &model.rates)).chain(
            model
                .tiers
                .iter()
                .map(|t| (format!("{}@{}", model.id, t.suffix), &t.rates)),
        ) {
            prices.push(ModelPrice {
                provider: model.provider.clone(),
                pricing_id: id,
                input_per_million_usd: rates.input.parse().expect("official input price"),
                output_per_million_usd: rates.output.parse().expect("official output price"),
                cache_read_per_million_usd: rates
                    .read
                    .as_deref()
                    .unwrap_or("0")
                    .parse()
                    .expect("official cached price"),
                cache_write_per_million_usd: rates
                    .write
                    .as_ref()
                    .map(|v| v.parse().expect("official write price")),
                revision: BUILTIN_PRICING_REVISION,
            });
        }
    }
    prices
}

pub(crate) fn has_long_tier(provider: &str, id: &str) -> bool {
    model(provider, id).is_some_and(|model| model.tiers.iter().any(|tier| tier.suffix == "long"))
}

pub fn cache_read_known(provider: &str, id: &str) -> bool {
    model(provider, id).is_none_or(|model| {
        id.split_once('@')
            .and_then(|(_, suffix)| model.tiers.iter().find(|tier| tier.suffix == suffix))
            .map_or(&model.rates, |tier| &tier.rates)
            .read
            .is_some()
    })
}

pub(super) fn tier_id(
    provider: &str,
    id: &str,
    tokens: PriceableTokens,
    at: Option<i64>,
) -> Option<String> {
    let model = model(provider, id)?;
    let input = tokens
        .fresh_input
        .saturating_add(tokens.cached_input)
        .saturating_add(tokens.cache_write);
    // The first match wins. List newer dates and larger input thresholds first.
    model
        .tiers
        .iter()
        .find(|tier| {
            tier.min_input_tokens.is_none_or(|min| input >= min)
                && tier
                    .starts_at_ms
                    .is_none_or(|start| at.is_some_and(|time| time >= start))
                && (!tier.off_peak || at.is_some_and(deepseek_off_peak))
        })
        .map(|tier| format!("{}@{}", model.id, tier.suffix))
}

fn deepseek_off_peak(at: i64) -> bool {
    let Some(time) = chrono::DateTime::<Utc>::from_timestamp_millis(at) else {
        return false;
    };
    // Calendar snapshots: 国办发明电〔2025〕7号 and 〔2026〕10号. Weekend make-up days
    // remain off-peak because DeepSeek's published rule is Monday–Friday.
    let date = time.with_timezone(&chrono_tz::Asia::Shanghai);
    let holiday = match date.year() {
        2026 => matches!(
            (date.month(), date.day()),
            (1, 1..=3)
                | (2, 15..=23)
                | (4, 4..=6)
                | (5, 1..=5)
                | (6, 19..=21)
                | (9, 25..=27)
                | (10, 1..=7)
        ),
        2027 => matches!(
            (date.month(), date.day()),
            (1, 1..=3) | (2, 5..=13) | (4, 3..=5) | (5, 1..=5) | (6, 9) | (9, 15) | (10, 1..=7)
        ),
        _ => false,
    };
    time.weekday().number_from_monday() > 5 || holiday || !matches!(time.hour(), 1..=3 | 6..=9)
}

pub fn source(provider: &str) -> &'static str {
    match provider {
        "anthropic" => super::ANTHROPIC_PRICING_SOURCE,
        "deepseek" => "https://api-docs.deepseek.com/quick_start/pricing/",
        "google" => "https://ai.google.dev/gemini-api/docs/pricing",
        "zai" => "https://docs.z.ai/guides/overview/pricing",
        "minimax" => "https://platform.minimax.io/docs/pricing/overview",
        "moonshotai" => "https://platform.kimi.ai/",
        "alibaba" => "https://www.alibabacloud.com/help/en/model-studio/model-pricing",
        "xai" => "https://docs.x.ai/developers/pricing",
        _ => super::OFFICIAL_PRICING_SOURCE,
    }
}

pub fn price_source(provider: &str, id: &str) -> &'static str {
    model(provider, id).map_or_else(|| source(provider), |model| model.source_url.as_str())
}

pub fn snapshot_ms(provider: &str, id: &str) -> i64 {
    let date = model(provider, id)
        .and_then(|model| model.checked_on.as_deref())
        .unwrap_or(if provider == "openai" {
            "2026-10-27"
        } else {
            "2026-10-26"
        });
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .expect("pricing snapshot date")
        .and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc()
        .timestamp_millis()
}

pub fn description(provider: &str, id: &str) -> Option<String> {
    let model = model(provider, id)?;
    let bracket = id
        .split_once('@')
        .and_then(|(_, suffix)| model.tiers.iter().find(|t| t.suffix == suffix));
    Some(bracket.map_or_else(
        || model.note.clone(),
        |t| format!("{} · {}", t.label, model.note),
    ))
}
