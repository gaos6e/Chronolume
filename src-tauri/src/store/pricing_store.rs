use std::str::FromStr;

use chrono::Utc;
use chrono_tz::Tz;
use rusqlite::params;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::UsageStore;
use crate::error::{AppError, AppResult};
use crate::pricing::{
    BUILTIN_PRICING_REVISION, ModelPrice, OFFICIAL_PRICING_SOURCE, PriceQuote, PriceableTokens,
    PricingCatalog, builtin_model_prices, canonical_model_provider, canonical_pricing_id, official,
};
use crate::pricing_update::{TrustedPriceRow, official_display_name};

fn builtin_display_name(pricing_id: &str) -> String {
    if let Some((base, bracket)) = pricing_id.split_once('@') {
        return format!("{} · {}", base, bracket);
    }
    official_display_name(pricing_id)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPriceRecord {
    pub provider: String,
    pub pricing_id: String,
    pub display_name: String,
    pub input_per_million_usd: String,
    pub output_per_million_usd: String,
    pub cache_read_per_million_usd: Option<String>,
    pub cache_write_per_million_usd: Option<String>,
    pub is_builtin: bool,
    pub is_overridden: bool,
    pub is_deleted: bool,
    pub revision: i64,
    pub source_url: Option<String>,
    pub source_updated_at_ms: Option<i64>,
    pub pricing_note: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPriceInput {
    pub provider: String,
    pub pricing_id: String,
    pub display_name: String,
    pub input_per_million_usd: String,
    pub output_per_million_usd: String,
    pub cache_read_per_million_usd: String,
    pub cache_write_per_million_usd: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepriceResult {
    pub events_repriced: u64,
    pub model_segments_repriced: u64,
    pub daily_rows_repriced: u64,
}

#[derive(Debug)]
struct DailyUsageForReprice {
    tps_excluded_ms: i64,
    timed_output_tokens: Option<i64>,
    pricing_model_id: String,
    session_id: String,
    local_date: String,
    timezone_id: String,
    day_start_utc_ms: i64,
    day_end_utc_ms: i64,
    workspace_id: String,
    model_provider: String,
    model_raw: String,
    archived: i64,
    active_ms: i64,
    input_tokens: i64,
    fresh_input_tokens: i64,
    cached_input_tokens: i64,
    output_tokens: i64,
    reasoning_tokens: i64,
    total_tokens: i64,
    event_count: i64,
    last_activity_at_ms: i64,
    cache_write_tokens: i64,
    cache_write_1h_tokens: i64,
    reported_cost_microusd: Option<i64>,
}

impl UsageStore {
    pub fn apply_trusted_prices(
        &self,
        rows: &[TrustedPriceRow],
        fetched_at_ms: i64,
    ) -> AppResult<()> {
        for row in rows {
            canonical_price(&row.input_per_million_usd)?;
            canonical_price(&row.output_per_million_usd)?;
            canonical_price(&row.cache_read_per_million_usd)?;
            if let Some(value) = row.cache_write_per_million_usd.as_deref() {
                canonical_price(value)?;
            }
        }
        self.with_writer(|transaction| {
            for row in rows {
                transaction.execute(
                    "INSERT INTO model_prices (
                        pricing_id, provider, display_name,
                        input_per_million_usd, output_per_million_usd,
                        cache_read_per_million_usd, cache_write_per_million_usd,
                        default_input_per_million_usd, default_output_per_million_usd,
                        default_cache_read_per_million_usd, default_cache_write_per_million_usd,
                        is_builtin, is_overridden, is_deleted, revision,
                        source_url, source_updated_at_ms, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?4, ?5, ?6, ?7,
                               1, 0, 0, 1, ?8, ?9, ?9, ?9)
                     ON CONFLICT(pricing_id) DO UPDATE SET
                        provider = excluded.provider,
                        display_name = CASE WHEN model_prices.is_builtin = 0 OR model_prices.is_overridden = 1
                            THEN model_prices.display_name ELSE excluded.display_name END,
                        default_input_per_million_usd = excluded.default_input_per_million_usd,
                        default_output_per_million_usd = excluded.default_output_per_million_usd,
                        default_cache_read_per_million_usd = excluded.default_cache_read_per_million_usd,
                        default_cache_write_per_million_usd = excluded.default_cache_write_per_million_usd,
                        input_per_million_usd = CASE WHEN model_prices.is_builtin = 1 AND model_prices.is_overridden = 0
                            THEN excluded.input_per_million_usd ELSE model_prices.input_per_million_usd END,
                        output_per_million_usd = CASE WHEN model_prices.is_builtin = 1 AND model_prices.is_overridden = 0
                            THEN excluded.output_per_million_usd ELSE model_prices.output_per_million_usd END,
                        cache_read_per_million_usd = CASE WHEN model_prices.is_builtin = 1 AND model_prices.is_overridden = 0
                            THEN excluded.cache_read_per_million_usd ELSE model_prices.cache_read_per_million_usd END,
                        cache_write_per_million_usd = CASE WHEN model_prices.is_builtin = 1 AND model_prices.is_overridden = 0
                            THEN excluded.cache_write_per_million_usd ELSE model_prices.cache_write_per_million_usd END,
                        is_overridden = (model_prices.is_builtin = 0 OR model_prices.is_overridden = 1),
                        is_builtin = 1, revision = model_prices.revision + 1,
                        source_url = excluded.source_url,
                        source_updated_at_ms = excluded.source_updated_at_ms,
                        updated_at_ms = excluded.updated_at_ms",
                    params![
                        canonical_pricing_id(&row.pricing_id),
                        row.provider,
                        row.display_name,
                        row.input_per_million_usd,
                        row.output_per_million_usd,
                        row.cache_read_per_million_usd,
                        row.cache_write_per_million_usd,
                        OFFICIAL_PRICING_SOURCE,
                        fetched_at_ms,
                    ],
                )?;
            }
            Ok(())
        })
    }

    pub fn seed_builtin_prices(&self) -> AppResult<()> {
        let prices = builtin_model_prices();
        self.with_writer(|transaction| {
            for price in prices {
                let cache_write = price.cache_write_per_million_usd.map(|value| value.to_string());
                let display_name = builtin_display_name(&price.pricing_id);
                transaction.execute(
                    "INSERT INTO model_prices (
                        pricing_id, provider, display_name,
                        input_per_million_usd, output_per_million_usd,
                        cache_read_per_million_usd, cache_write_per_million_usd,
                        default_input_per_million_usd, default_output_per_million_usd,
                        default_cache_read_per_million_usd, default_cache_write_per_million_usd,
                        is_builtin, is_overridden, is_deleted, revision,
                        source_url, source_updated_at_ms, created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?4, ?5, ?6, ?7,
                        1, 0, 0, ?8, ?9, ?10, ?11, ?11
                     )
                     ON CONFLICT(pricing_id) DO UPDATE SET
                        provider = excluded.provider,
                        display_name = CASE WHEN model_prices.is_builtin = 0 OR model_prices.is_overridden = 1
                            THEN model_prices.display_name ELSE excluded.display_name END,
                        default_input_per_million_usd = excluded.default_input_per_million_usd,
                        default_output_per_million_usd = excluded.default_output_per_million_usd,
                        default_cache_read_per_million_usd = excluded.default_cache_read_per_million_usd,
                        default_cache_write_per_million_usd = excluded.default_cache_write_per_million_usd,
                        input_per_million_usd = CASE WHEN model_prices.is_builtin = 1 AND model_prices.is_overridden = 0
                            THEN excluded.input_per_million_usd ELSE model_prices.input_per_million_usd END,
                        output_per_million_usd = CASE WHEN model_prices.is_builtin = 1 AND model_prices.is_overridden = 0
                            THEN excluded.output_per_million_usd ELSE model_prices.output_per_million_usd END,
                        cache_read_per_million_usd = CASE WHEN model_prices.is_builtin = 1 AND model_prices.is_overridden = 0
                            THEN excluded.cache_read_per_million_usd ELSE model_prices.cache_read_per_million_usd END,
                        cache_write_per_million_usd = CASE WHEN model_prices.is_builtin = 1 AND model_prices.is_overridden = 0
                            THEN excluded.cache_write_per_million_usd ELSE model_prices.cache_write_per_million_usd END,
                        is_overridden = (model_prices.is_builtin = 0 OR model_prices.is_overridden = 1),
                        is_builtin = 1, revision = MAX(model_prices.revision, excluded.revision),
                        source_url = excluded.source_url,
                        source_updated_at_ms = excluded.source_updated_at_ms,
                        updated_at_ms = excluded.updated_at_ms
                     WHERE model_prices.is_builtin = 0 OR model_prices.provider <> excluded.provider
                        OR model_prices.source_updated_at_ms IS NULL
                        OR model_prices.source_updated_at_ms <= excluded.source_updated_at_ms",
                    params![
                        price.pricing_id,
                        price.provider,
                        display_name,
                        price.input_per_million_usd.to_string(),
                        price.output_per_million_usd.to_string(),
                        price.cache_read_per_million_usd.to_string(),
                        cache_write,
                        BUILTIN_PRICING_REVISION,
                        official::price_source(&price.provider, &price.pricing_id),
                        official::snapshot_ms(&price.provider, &price.pricing_id),
                        Utc::now().timestamp_millis(),
                    ],
                )?;
            }
            Ok(())
        })
    }

    pub fn model_prices(&self, include_deleted: bool) -> AppResult<Vec<ModelPriceRecord>> {
        self.with_reader(|connection| {
            let sql = if include_deleted {
                "SELECT provider, pricing_id, display_name, input_per_million_usd,
                        output_per_million_usd, cache_read_per_million_usd,
                        cache_write_per_million_usd, is_builtin, is_overridden,
                        is_deleted, revision, source_url, source_updated_at_ms
                 FROM model_prices
                 ORDER BY model_strength_key(pricing_id) DESC,
                          pricing_id COLLATE NOCASE ASC, provider COLLATE NOCASE ASC"
            } else {
                "SELECT provider, pricing_id, display_name, input_per_million_usd,
                        output_per_million_usd, cache_read_per_million_usd,
                        cache_write_per_million_usd, is_builtin, is_overridden,
                        is_deleted, revision, source_url, source_updated_at_ms
                 FROM model_prices WHERE is_deleted = 0
                 ORDER BY model_strength_key(pricing_id) DESC,
                          pricing_id COLLATE NOCASE ASC, provider COLLATE NOCASE ASC"
            };
            let mut statement = connection.prepare(sql)?;
            let rows = statement.query_map([], |row| {
                let provider: String = row.get(0)?;
                let pricing_id: String = row.get(1)?;
                let is_builtin = row.get::<_, i64>(7)? != 0;
                let is_overridden = row.get::<_, i64>(8)? != 0;
                Ok(ModelPriceRecord {
                    pricing_note: official::description(&provider, &pricing_id),
                    cache_read_per_million_usd: (!is_builtin
                        || is_overridden
                        || official::cache_read_known(&provider, &pricing_id))
                    .then(|| row.get(5))
                    .transpose()?,
                    provider,
                    pricing_id,
                    display_name: row.get(2)?,
                    input_per_million_usd: row.get(3)?,
                    output_per_million_usd: row.get(4)?,
                    cache_write_per_million_usd: row.get(6)?,
                    is_builtin,
                    is_overridden,
                    is_deleted: row.get::<_, i64>(9)? != 0,
                    revision: row.get(10)?,
                    source_url: row.get(11)?,
                    source_updated_at_ms: row.get(12)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>().map_err(AppError::from)
        })
    }

    pub fn pricing_catalog(&self) -> AppResult<PricingCatalog> {
        let records = self.model_prices(false)?;
        let overrides = records
            .iter()
            .filter(|r| r.is_overridden || !r.is_builtin)
            .map(|r| r.pricing_id.clone())
            .collect();
        let prices = records
            .into_iter()
            .map(|record| {
                Ok(ModelPrice {
                    provider: record.provider,
                    pricing_id: record.pricing_id,
                    input_per_million_usd: parse_price(&record.input_per_million_usd)?,
                    output_per_million_usd: parse_price(&record.output_per_million_usd)?,
                    cache_read_per_million_usd: record
                        .cache_read_per_million_usd
                        .as_deref()
                        .map(parse_price)
                        .transpose()?
                        .unwrap_or(Decimal::ZERO),
                    cache_write_per_million_usd: record
                        .cache_write_per_million_usd
                        .as_deref()
                        .map(parse_price)
                        .transpose()?,
                    revision: record.revision,
                })
            })
            .collect::<AppResult<Vec<_>>>()?;
        Ok(PricingCatalog::new(prices).with_overrides(overrides))
    }

    /// Non-Codex sources were previously unpriced or kept only a flat reference
    /// rate. Replay their accessible snapshots once to retain request brackets.
    pub fn refresh_official_pricing_sources(&self) -> AppResult<()> {
        self.with_writer(|transaction| {
            transaction.execute("UPDATE source_files SET parser_version = 0 WHERE agent IN ('claude','opencode','dsh','workbuddy')", [])?;
            Ok(())
        })
    }

    pub fn save_model_price(&self, input: &ModelPriceInput) -> AppResult<()> {
        validate_price_input(input)?;
        let raw_provider = input.provider.trim().to_ascii_lowercase();
        let provider = if raw_provider == "codex_local_access" {
            canonical_model_provider(&raw_provider)
        } else {
            raw_provider
        };
        let pricing_id = canonical_pricing_id(&input.pricing_id);
        let now = Utc::now().timestamp_millis();
        self.with_writer(|transaction| {
            transaction.execute(
                "INSERT INTO model_prices (
                    pricing_id, provider, display_name,
                    input_per_million_usd, output_per_million_usd,
                    cache_read_per_million_usd, cache_write_per_million_usd,
                    default_input_per_million_usd, default_output_per_million_usd,
                    default_cache_read_per_million_usd, default_cache_write_per_million_usd,
                    is_builtin, is_overridden, is_deleted, revision, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?4, ?5, ?6, ?7, 0, 0, 0, 1, ?8, ?8)
                 ON CONFLICT(pricing_id) DO UPDATE SET
                    display_name = excluded.display_name,
                    input_per_million_usd = excluded.input_per_million_usd,
                    output_per_million_usd = excluded.output_per_million_usd,
                    cache_read_per_million_usd = excluded.cache_read_per_million_usd,
                    cache_write_per_million_usd = excluded.cache_write_per_million_usd,
                    is_overridden = model_prices.is_builtin, is_deleted = 0,
                    revision = model_prices.revision + 1, updated_at_ms = excluded.updated_at_ms",
                params![
                    pricing_id,
                    provider,
                    input.display_name.trim(),
                    canonical_price(&input.input_per_million_usd)?,
                    canonical_price(&input.output_per_million_usd)?,
                    canonical_price(&input.cache_read_per_million_usd)?,
                    canonical_optional_price(input.cache_write_per_million_usd.as_deref())?,
                    now,
                ],
            )?;
            Ok(())
        })
    }

    pub fn delete_model_price(&self, _provider: &str, pricing_id: &str) -> AppResult<()> {
        let pricing_id = canonical_pricing_id(pricing_id);
        self.with_writer(|transaction| {
            transaction.execute(
                "DELETE FROM model_prices WHERE pricing_id = ?1 AND is_builtin = 0",
                [&pricing_id],
            )?;
            transaction.execute(
                "UPDATE model_prices SET is_deleted = 1, updated_at_ms = ?2
                 WHERE pricing_id = ?1 AND is_builtin = 1",
                params![pricing_id, Utc::now().timestamp_millis()],
            )?;
            Ok(())
        })
    }

    pub fn restore_builtin_price(&self, _provider: &str, pricing_id: &str) -> AppResult<()> {
        self.with_writer(|transaction| {
            let changed = transaction.execute(
                "UPDATE model_prices SET
                    input_per_million_usd = default_input_per_million_usd,
                    output_per_million_usd = default_output_per_million_usd,
                    cache_read_per_million_usd = default_cache_read_per_million_usd,
                    cache_write_per_million_usd = default_cache_write_per_million_usd,
                    is_overridden = 0, is_deleted = 0, revision = revision + 1,
                    updated_at_ms = ?2
                 WHERE pricing_id = ?1 AND is_builtin = 1",
                params![
                    canonical_pricing_id(pricing_id),
                    Utc::now().timestamp_millis()
                ],
            )?;
            if changed == 0 {
                return Err(AppError::new("price_not_builtin", "未找到可恢复的内置价格"));
            }
            Ok(())
        })
    }

    pub fn reprice_all(&self, timezone: Tz) -> AppResult<RepriceResult> {
        let catalog = self.pricing_catalog()?;
        let result = self.with_writer(|transaction| {
            let events = {
                let mut statement = transaction.prepare(
                    "SELECT id, model_provider, model_raw, fresh_input_tokens,
                            cached_input_tokens, output_tokens, cache_write_tokens, cache_write_1h_tokens, occurred_at_ms FROM usage_events",
                )?;
                statement
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, i64>(6)?, row.get::<_, i64>(7)?, row.get::<_, i64>(8)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for event in &events {
                let quote = catalog.quote_at(
                    &event.1,
                    &event.2,
                    PriceableTokens {
                        cache_write_1h: nonnegative(event.7),
                        fresh_input: nonnegative(event.3),
                        cached_input: nonnegative(event.4),
                        output: nonnegative(event.5),
                        cache_write: nonnegative(event.6),
                    },
                    event.8,
                );
                let (pricing_id, revision, cost, _) = quote_parts(quote);
                transaction.execute(
                    "UPDATE usage_events SET pricing_model_id = NULLIF(?2, ''),
                        pricing_revision = ?3, estimated_cost_microusd = ?4
                     WHERE id = ?1",
                    params![event.0, pricing_id, revision, cost],
                )?;
            }

            let segments = {
                let mut statement = transaction.prepare(
                    "SELECT id, model_provider, model_raw, input_tokens,
                            cached_input_tokens, output_tokens, cache_write_tokens, cache_write_1h_tokens, COALESCE(pricing_model_id, '')
                     FROM session_model_segments",
                )?;
                statement
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, i64>(6)?, row.get::<_, i64>(7)?, row.get::<_, String>(8)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for segment in &segments {
                let quote = catalog.quote_summary(
                    &segment.1,
                    &segment.2,
                    PriceableTokens {
                        cache_write_1h: nonnegative(segment.7),
                        fresh_input: nonnegative(segment.3.saturating_sub(segment.4).saturating_sub(segment.6)),
                        cached_input: nonnegative(segment.4),
                        output: nonnegative(segment.5),
                        cache_write: nonnegative(segment.6),
                    },
                    &segment.8,
                );
                let (pricing_id, _, cost, excluded) = quote_parts(quote);
                transaction.execute(
                    "UPDATE session_model_segments SET pricing_model_id = NULLIF(?2, ''),
                        estimated_cost_microusd = ?3,
                        unpriced_event_count = CASE WHEN ?3 IS NULL AND ?4 = 0
                            THEN MAX(unpriced_event_count, 1) ELSE 0 END
                     WHERE id = ?1",
                    params![segment.0, pricing_id, cost, i64::from(excluded)],
                )?;
            }

            let daily = {
                let mut statement = transaction.prepare(
                    "SELECT session_id, local_date, timezone_id,
                            day_start_utc_ms, day_end_utc_ms, workspace_id,
                            model_provider, model_raw, archived, active_ms,
                            input_tokens, fresh_input_tokens, cached_input_tokens,
                            output_tokens, reasoning_tokens, total_tokens,
                            priced_event_count + unpriced_event_count,
                            last_activity_at_ms, cache_write_tokens, cache_write_1h_tokens, reported_cost_microusd, pricing_model_id, timed_output_tokens, tps_excluded_ms
                     FROM session_daily_usage",
                )?;
                statement
                    .query_map([], |row| {
                        Ok(DailyUsageForReprice {
                            session_id: row.get(0)?,
                            local_date: row.get(1)?,
                            timezone_id: row.get(2)?,
                            day_start_utc_ms: row.get(3)?,
                            day_end_utc_ms: row.get(4)?,
                            workspace_id: row.get(5)?,
                            model_provider: row.get(6)?,
                            model_raw: row.get(7)?,
                            archived: row.get(8)?,
                            active_ms: row.get(9)?,
                            input_tokens: row.get(10)?,
                            fresh_input_tokens: row.get(11)?,
                            cached_input_tokens: row.get(12)?,
                            output_tokens: row.get(13)?,
                            reasoning_tokens: row.get(14)?,
                            total_tokens: row.get(15)?,
                            event_count: row.get(16)?,
                            last_activity_at_ms: row.get(17)?,
                            cache_write_tokens: row.get(18)?, cache_write_1h_tokens: row.get(19)?, reported_cost_microusd: row.get(20)?,
                            pricing_model_id: row.get(21)?,
                            timed_output_tokens: row.get(22)?,
                            tps_excluded_ms: row.get(23)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?
            };
            // 价格 ID 是永久汇总主键的一部分。先清空再按新 ID 合并回写，避免旧的
            // “未定价”行与既有已定价行在主键更新时发生冲突。
            transaction.execute("DELETE FROM session_daily_usage", [])?;
            for row in &daily {
                let quote = catalog.quote_summary(
                    &row.model_provider,
                    &row.model_raw,
                    PriceableTokens {
                        cache_write_1h: nonnegative(row.cache_write_1h_tokens),
                        fresh_input: nonnegative(row.fresh_input_tokens),
                        cached_input: nonnegative(row.cached_input_tokens),
                        output: nonnegative(row.output_tokens),
                        cache_write: nonnegative(row.cache_write_tokens),
                    },
                    &row.pricing_model_id,
                );
                let (next_pricing_id, _, cost, excluded) = quote_parts(quote);
                let priced_count = if cost.is_some() { row.event_count } else { 0 };
                let unpriced_count = if cost.is_none() && !excluded {
                    row.event_count
                } else {
                    0
                };
                transaction.execute(
                    "INSERT INTO session_daily_usage (
                        session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                        workspace_id, model_provider, model_raw, pricing_model_id, archived,
                        active_ms, input_tokens, fresh_input_tokens, cached_input_tokens,
                        output_tokens, reasoning_tokens, total_tokens, priced_cost_microusd,
                        priced_event_count, unpriced_event_count, last_activity_at_ms, cache_write_tokens, cache_write_1h_tokens, reported_cost_microusd, timed_output_tokens, tps_excluded_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                               ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26)
                     ON CONFLICT(session_id, local_date, timezone_id, model_provider,
                                 model_raw, pricing_model_id, archived)
                     DO UPDATE SET
                        day_start_utc_ms = MIN(day_start_utc_ms, excluded.day_start_utc_ms),
                        day_end_utc_ms = MAX(day_end_utc_ms, excluded.day_end_utc_ms),
                        active_ms = active_ms + excluded.active_ms,
                        tps_excluded_ms = tps_excluded_ms + excluded.tps_excluded_ms,
                        timed_output_tokens = CASE WHEN timed_output_tokens IS NOT NULL OR excluded.timed_output_tokens IS NOT NULL
                            THEN COALESCE(timed_output_tokens, 0) + COALESCE(excluded.timed_output_tokens, 0) END,
                        input_tokens = input_tokens + excluded.input_tokens,
                        fresh_input_tokens = fresh_input_tokens + excluded.fresh_input_tokens,
                        cached_input_tokens = cached_input_tokens + excluded.cached_input_tokens,
                        cache_write_tokens = cache_write_tokens + excluded.cache_write_tokens,
                        cache_write_1h_tokens = cache_write_1h_tokens + excluded.cache_write_1h_tokens,
                        reported_cost_microusd = CASE WHEN reported_cost_microusd IS NULL AND excluded.reported_cost_microusd IS NULL THEN NULL ELSE COALESCE(reported_cost_microusd, 0) + COALESCE(excluded.reported_cost_microusd, 0) END,
                        output_tokens = output_tokens + excluded.output_tokens,
                        reasoning_tokens = reasoning_tokens + excluded.reasoning_tokens,
                        total_tokens = total_tokens + excluded.total_tokens,
                        priced_cost_microusd = priced_cost_microusd + excluded.priced_cost_microusd,
                        priced_event_count = priced_event_count + excluded.priced_event_count,
                        unpriced_event_count = unpriced_event_count + excluded.unpriced_event_count,
                        last_activity_at_ms = MAX(last_activity_at_ms, excluded.last_activity_at_ms)",
                    params![
                        row.session_id,
                        row.local_date,
                        row.timezone_id,
                        row.day_start_utc_ms,
                        row.day_end_utc_ms,
                        row.workspace_id,
                        row.model_provider,
                        row.model_raw,
                        next_pricing_id,
                        row.archived,
                        row.active_ms,
                        row.input_tokens,
                        row.fresh_input_tokens,
                        row.cached_input_tokens,
                        row.output_tokens,
                        row.reasoning_tokens,
                        row.total_tokens,
                        cost.unwrap_or(0),
                        priced_count,
                        unpriced_count,
                        row.last_activity_at_ms,
                        row.cache_write_tokens, row.cache_write_1h_tokens, row.reported_cost_microusd, row.timed_output_tokens, row.tps_excluded_ms,
                    ],
                )?;
            }

            // The old bracket is the only evidence left for pruned days.
            // For fully retained usage the request-level price is authoritative.
            transaction.execute_batch(include_str!("reprice_retained.sql"))?;
            let complete = {
                let mut statement = transaction.prepare(
                    "SELECT e.session_id FROM usage_events e JOIN sessions s ON s.id=e.session_id
                     GROUP BY e.session_id HAVING SUM(e.total_tokens)=s.total_tokens
                        AND SUM(e.input_tokens)=s.input_tokens AND SUM(e.output_tokens)=s.output_tokens"
                )?;
                statement.query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for session in complete {
                super::ingest::rebuild_session_model_segments(transaction, &session)?;
            }
            transaction.execute(
                "UPDATE sessions SET
                    estimated_cost_microusd = (
                        SELECT CASE WHEN SUM(d.priced_event_count)>0 THEN SUM(d.priced_cost_microusd) END
                        FROM session_daily_usage d WHERE d.session_id = sessions.id
                    ),
                    unpriced_event_count = COALESCE((
                        SELECT SUM(d.unpriced_event_count)
                        FROM session_daily_usage d WHERE d.session_id = sessions.id
                    ), 0),
                    updated_at_ms = ?1
                 WHERE EXISTS (SELECT 1 FROM session_daily_usage d WHERE d.session_id=sessions.id)",
                [Utc::now().timestamp_millis()],
            )?;
            Ok(RepriceResult {
                events_repriced: events.len() as u64,
                model_segments_repriced: segments.len() as u64,
                daily_rows_repriced: daily.len() as u64,
            })
        })?;
        self.rebuild_rollups_and_prune(Utc::now().timestamp_millis(), 90, timezone)?;
        Ok(result)
    }
}

fn quote_parts(quote: PriceQuote) -> (String, Option<i64>, Option<i64>, bool) {
    match quote {
        PriceQuote::Priced {
            pricing_id,
            revision,
            total_microusd,
        } => (pricing_id, Some(revision), Some(total_microusd), false),
        PriceQuote::Excluded => (String::new(), None, None, true),
        PriceQuote::Unpriced => (String::new(), None, None, false),
    }
}

fn validate_price_input(input: &ModelPriceInput) -> AppResult<()> {
    if input.provider.trim().is_empty()
        || input.pricing_id.trim().is_empty()
        || input.display_name.trim().is_empty()
    {
        return Err(AppError::new(
            "invalid_price",
            "提供方、模型 ID 和名称不能为空",
        ));
    }
    canonical_price(&input.input_per_million_usd)?;
    canonical_price(&input.output_per_million_usd)?;
    canonical_price(&input.cache_read_per_million_usd)?;
    canonical_optional_price(input.cache_write_per_million_usd.as_deref())?;
    Ok(())
}

fn parse_price(value: &str) -> AppResult<Decimal> {
    let parsed = Decimal::from_str(value)
        .map_err(|_| AppError::new("invalid_price", "价格必须是非负十进制数"))?;
    if parsed.is_sign_negative() {
        return Err(AppError::new("invalid_price", "价格不能为负数"));
    }
    Ok(parsed)
}

fn canonical_price(value: &str) -> AppResult<String> {
    Ok(parse_price(value.trim())?.normalize().to_string())
}

fn canonical_optional_price(value: Option<&str>) -> AppResult<Option<String>> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(canonical_price)
        .transpose()
}

fn nonnegative(value: i64) -> u64 {
    u64::try_from(value.max(0)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use serde_json::json;

    use super::*;
    use crate::source::{CodexSource, FsCodexSource};

    #[test]
    fn seeds_official_gpt_prices_and_preserves_user_override() {
        let store = UsageStore::open_in_memory().unwrap();
        store.seed_builtin_prices().unwrap();
        let prices = store.model_prices(false).unwrap();
        for (id, name, input, output) in [
            ("gpt-6.3-astra", "GPT-6.3 Astra", "8", "40"),
            ("gpt-6.2-astra", "GPT-6.2 Astra", "8", "40"),
            ("gpt-6.2-sol", "GPT-6.2 Sol", "2", "10"),
        ] {
            let price = prices.iter().find(|price| price.pricing_id == id).unwrap();
            assert_eq!(price.display_name, name);
            assert_eq!(price.input_per_million_usd, input);
            assert_eq!(price.output_per_million_usd, output);
            assert!(price.is_builtin);
        }
        let sol_61 = prices
            .iter()
            .find(|price| price.pricing_id == "gpt-6.1-sol")
            .unwrap();
        assert_eq!(sol_61.display_name, "GPT-6.1 Sol");
        assert_eq!(sol_61.input_per_million_usd, "2");
        assert_eq!(sol_61.output_per_million_usd, "10");
        assert_eq!(sol_61.cache_read_per_million_usd.as_deref(), Some("0.1"));
        assert_eq!(sol_61.cache_write_per_million_usd.as_deref(), Some("2.5"));
        assert_eq!(sol_61.source_updated_at_ms, Some(1_798_070_400_000));
        let terra_61 = prices
            .iter()
            .find(|price| price.pricing_id == "gpt-6.1-terra")
            .unwrap();
        assert_eq!(terra_61.display_name, "GPT-6.1 Terra");
        assert_eq!(terra_61.input_per_million_usd, "1");
        assert_eq!(terra_61.output_per_million_usd, "5");
        assert_eq!(terra_61.cache_read_per_million_usd.as_deref(), Some("0.05"));
        assert_eq!(
            terra_61.cache_write_per_million_usd.as_deref(),
            Some("1.25")
        );
        assert_eq!(terra_61.revision, BUILTIN_PRICING_REVISION);
        assert_eq!(terra_61.source_updated_at_ms, Some(1_798_070_400_000));
        assert_eq!(
            terra_61.source_url.as_deref(),
            Some(OFFICIAL_PRICING_SOURCE)
        );
        let astra = prices
            .iter()
            .find(|price| price.pricing_id == "gpt-6-astra")
            .unwrap();
        assert_eq!(astra.display_name, "GPT-6 Astra");
        assert_eq!(astra.input_per_million_usd, "10");
        assert_eq!(astra.output_per_million_usd, "50");
        assert_eq!(astra.cache_read_per_million_usd.as_deref(), Some("1"));
        assert_eq!(astra.cache_write_per_million_usd.as_deref(), Some("12.5"));
        let sol = prices
            .iter()
            .find(|price| price.pricing_id == "gpt-6-sol")
            .unwrap();
        assert_eq!(sol.display_name, "GPT-6 Sol");
        assert_eq!(sol.input_per_million_usd, "2");
        assert_eq!(sol.output_per_million_usd, "10");
        assert_eq!(sol.cache_read_per_million_usd.as_deref(), Some("0.2"));
        assert_eq!(sol.cache_write_per_million_usd.as_deref(), Some("2.5"));
        let luna = prices
            .iter()
            .find(|price| price.pricing_id == "gpt-6-luna")
            .unwrap();
        assert_eq!(luna.display_name, "GPT-6 Luna");
        assert_eq!(luna.input_per_million_usd, "0.1");
        assert_eq!(luna.output_per_million_usd, "0.5");
        assert_eq!(luna.cache_read_per_million_usd.as_deref(), Some("0.01"));
        assert_eq!(luna.cache_write_per_million_usd.as_deref(), Some("0.125"));
        let legacy_sol = prices
            .iter()
            .find(|price| price.pricing_id == "gpt-5.6-sol")
            .unwrap();
        assert_eq!(legacy_sol.input_per_million_usd, "5");
        assert_eq!(
            legacy_sol.cache_read_per_million_usd.as_deref(),
            Some("0.5")
        );
        assert_eq!(
            legacy_sol.cache_write_per_million_usd.as_deref(),
            Some("6.25")
        );
        assert_eq!(legacy_sol.output_per_million_usd, "30");
        assert_eq!(
            legacy_sol.source_url.as_deref(),
            Some(OFFICIAL_PRICING_SOURCE)
        );

        store
            .save_model_price(&ModelPriceInput {
                provider: "openai".into(),
                pricing_id: "gpt-5.6-sol".into(),
                display_name: "Custom Sol".into(),
                input_per_million_usd: "7".into(),
                output_per_million_usd: "31".into(),
                cache_read_per_million_usd: "0.7".into(),
                cache_write_per_million_usd: Some("8".into()),
            })
            .unwrap();
        store.seed_builtin_prices().unwrap();
        let overridden = store
            .model_prices(false)
            .unwrap()
            .into_iter()
            .find(|price| price.pricing_id == "gpt-5.6-sol")
            .unwrap();
        assert!(overridden.is_overridden);
        assert_eq!(overridden.input_per_million_usd, "7");

        store
            .restore_builtin_price("openai", "gpt-5.6-sol")
            .unwrap();
        let restored = store
            .model_prices(false)
            .unwrap()
            .into_iter()
            .find(|price| price.pricing_id == "gpt-5.6-sol")
            .unwrap();
        assert!(!restored.is_overridden);
        assert_eq!(restored.input_per_million_usd, "5");
    }

    #[test]
    fn custom_prices_can_be_deleted_while_builtins_can_be_restored() {
        let store = UsageStore::open_in_memory().unwrap();
        store.seed_builtin_prices().unwrap();
        store.delete_model_price("openai", "gpt-5.6-luna").unwrap();
        assert!(
            store
                .model_prices(false)
                .unwrap()
                .iter()
                .all(|price| price.pricing_id != "gpt-5.6-luna")
        );
        store
            .restore_builtin_price("openai", "gpt-5.6-luna")
            .unwrap();
        assert!(
            store
                .model_prices(false)
                .unwrap()
                .iter()
                .any(|price| price.pricing_id == "gpt-5.6-luna")
        );

        store
            .save_model_price(&ModelPriceInput {
                provider: "codex_local_access".into(),
                pricing_id: "gpt-custom".into(),
                display_name: "Custom".into(),
                input_per_million_usd: "1".into(),
                output_per_million_usd: "8".into(),
                cache_read_per_million_usd: "0.1".into(),
                cache_write_per_million_usd: None,
            })
            .unwrap();
        let custom = store
            .model_prices(false)
            .unwrap()
            .into_iter()
            .find(|price| price.pricing_id == "gpt-custom")
            .unwrap();
        assert_eq!(custom.provider, "custom");
    }

    #[test]
    fn new_builtin_reprices_previously_unpriced_model_history() {
        for (model, expected_cost) in [
            ("gpt-6.3-astra", 8960),
            ("gpt-6.1-sol", 2240),
            ("gpt-6.1-terra", 1120),
        ] {
            let codex = tempfile::tempdir().unwrap();
            let sessions = codex.path().join("sessions/2026/10/26");
            std::fs::create_dir_all(&sessions).unwrap();
            let content = [
                json!({"timestamp":"2026-10-26T01:00:00Z","type":"session_meta","payload":{"id":"new-model-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
                json!({"timestamp":"2026-10-26T01:00:01Z","type":"turn_context","payload":{"model":model}}),
                json!({"timestamp":"2026-10-26T01:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":100,"reasoning_output_tokens":0}}}}),
            ]
            .into_iter()
            .map(|value| serde_json::to_string(&value).unwrap())
            .collect::<Vec<_>>()
            .join("\n") + "\n";
            std::fs::write(sessions.join("rollout-new-model.jsonl"), content).unwrap();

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
                    let unpriced: i64 = connection.query_row(
                        "SELECT COUNT(*) FROM usage_events WHERE estimated_cost_microusd IS NULL",
                        [],
                        |row| row.get(0),
                    )?;
                    assert_eq!(unpriced, 1);
                    Ok(())
                })
                .unwrap();

            store.seed_builtin_prices().unwrap();
            store.reprice_all(chrono_tz::UTC).unwrap();
            store
                .with_reader(|connection| {
                    let event: (String, i64) = connection.query_row(
                        "SELECT pricing_model_id, estimated_cost_microusd FROM usage_events",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    assert_eq!(event, (model.to_string(), expected_cost));
                    let session_cost: i64 = connection.query_row(
                        "SELECT estimated_cost_microusd FROM sessions WHERE id = 'new-model-session'",
                        [],
                        |row| row.get(0),
                    )?;
                    let daily: (i64, i64) = connection.query_row(
                        "SELECT priced_cost_microusd, unpriced_event_count FROM daily_usage_rollups",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    assert_eq!(session_cost, expected_cost);
                    assert_eq!(daily, (expected_cost, 0));
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn user_price_change_reprices_events_sessions_and_daily_rollups_without_jsonl_reparse() {
        let codex = tempfile::tempdir().unwrap();
        let sessions = codex.path().join("sessions/2026/07/10");
        std::fs::create_dir_all(&sessions).unwrap();
        // Repricing prunes details older than 90 days; keep this fixture inside
        // that window so its event-cost assertions remain valid as time passes.
        let timestamp = Utc::now().to_rfc3339();
        let content = [
            json!({"timestamp":timestamp,"type":"session_meta","payload":{"id":"reprice-session","cwd":"C:/workspace/demo","model_provider":"openai"}}),
            json!({"timestamp":timestamp,"type":"turn_context","payload":{"model":"gpt-5.6-sol"}}),
            json!({"timestamp":timestamp,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":100000,"reasoning_output_tokens":0}}}}),
        ]
        .into_iter()
        .map(|value| serde_json::to_string(&value).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        std::fs::write(sessions.join("rollout-reprice.jsonl"), content).unwrap();

        let store = UsageStore::open_in_memory().unwrap();
        store.seed_builtin_prices().unwrap();
        let source = FsCodexSource::new(codex.path());
        let plan = source.plan(&[]).unwrap();
        store
            .apply_source_change(
                &source,
                &plan.changes[0],
                &store.pricing_catalog().unwrap(),
                chrono_tz::UTC,
                30 * 60 * 1000,
                &AtomicBool::new(false),
            )
            .unwrap();
        let before: i64 = store
            .with_reader(|connection| {
                connection
                    .query_row(
                        "SELECT estimated_cost_microusd FROM sessions WHERE id = 'reprice-session'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(AppError::from)
            })
            .unwrap();
        assert_eq!(before, 14_500_000);

        // 现实数据库可能同时保留同一模型的“未定价”和“已定价”日汇总行；二者
        // 重算后会收敛到同一个 pricing_model_id，必须合并而不是触发主键冲突。
        store
            .with_writer(|transaction| {
                transaction.execute(
                    "INSERT INTO session_daily_usage (
                        session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                        workspace_id, model_provider, model_raw, pricing_model_id, archived,
                        active_ms, input_tokens, fresh_input_tokens, cached_input_tokens,
                        output_tokens, reasoning_tokens, total_tokens, priced_cost_microusd,
                        priced_event_count, unpriced_event_count, last_activity_at_ms
                     ) SELECT session_id, local_date, timezone_id, day_start_utc_ms, day_end_utc_ms,
                              workspace_id, model_provider, model_raw, '', archived,
                              0, 0, 0, 0, 0, 0, 0, 0, 0, 0, last_activity_at_ms
                       FROM session_daily_usage LIMIT 1",
                    [],
                )?;
                Ok(())
            })
            .unwrap();

        store
            .save_model_price(&ModelPriceInput {
                provider: "openai".into(),
                pricing_id: "gpt-5.6-sol".into(),
                display_name: "GPT-5.6 Sol custom".into(),
                input_per_million_usd: "10".into(),
                output_per_million_usd: "40".into(),
                cache_read_per_million_usd: "1".into(),
                cache_write_per_million_usd: None,
            })
            .unwrap();
        let result = store.reprice_all(chrono_tz::UTC).unwrap();
        assert_eq!(result.events_repriced, 1);
        assert_eq!(result.model_segments_repriced, 1);
        assert_eq!(result.daily_rows_repriced, 2);
        store
            .with_reader(|connection| {
                let event_cost: i64 = connection.query_row(
                    "SELECT estimated_cost_microusd FROM usage_events",
                    [],
                    |row| row.get(0),
                )?;
                let session_cost: i64 = connection.query_row(
                    "SELECT estimated_cost_microusd FROM sessions WHERE id = 'reprice-session'",
                    [],
                    |row| row.get(0),
                )?;
                let daily_cost: i64 = connection.query_row(
                    "SELECT priced_cost_microusd FROM daily_usage_rollups",
                    [],
                    |row| row.get(0),
                )?;
                let daily_rows: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM session_daily_usage",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(event_cost, 14_000_000);
                assert_eq!(session_cost, 14_000_000);
                assert_eq!(daily_cost, 14_000_000);
                assert_eq!(daily_rows, 1);
                Ok(())
            })
            .unwrap();
    }
}
