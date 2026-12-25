mod ingest;
mod maintenance;
mod pricing_store;
mod sync_runs;

pub use ingest::{FileApplyResult, RetentionResult, retention_cutoff_utc_ms};
pub use maintenance::WorkspaceSettingsRecord;
pub use pricing_store::{ModelPriceInput, ModelPriceRecord, RepriceResult};
pub use sync_runs::SyncRunProgress;

use std::path::{Path, PathBuf};
use std::time::Duration;

use r2d2::{ManageConnection, Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use crate::error::{AppError, AppResult};
use crate::pricing::{
    canonical_model_name, canonical_pricing_id, legacy_model_name, model_strength_sort_key,
    model_vendor,
};

const MIGRATIONS: &[(i64, &str)] = &[
    // Data-only migrations also run for databases whose source events expired.
    (1, include_str!("../../migrations/0001_initial.sql")),
    (
        2,
        include_str!("../../migrations/0002_embedded_transcript.sql"),
    ),
    (
        3,
        include_str!("../../migrations/0003_user_wait_timing.sql"),
    ),
    (
        4,
        include_str!("../../migrations/0004_first_token_latency.sql"),
    ),
    (5, include_str!("../../migrations/0005_multi_agent.sql")),
    (
        6,
        include_str!("../../migrations/0006_deepseek_harness.sql"),
    ),
    (
        7,
        include_str!("../../migrations/0007_canonical_model_identity.sql"),
    ),
    (
        8,
        include_str!("../../migrations/0008_flash_model_identity.sql"),
    ),
    (9, include_str!("../../migrations/0009_workbuddy.sql")),
    (
        10,
        concat!(
            include_str!("../../migrations/merge_model_usage.sql"),
            include_str!("../../migrations/0010_shared_model_identity.sql")
        ),
    ),
    (11, include_str!("../../migrations/0011_zcode.sql")),
    (12, include_str!("../../migrations/0012_antigravity.sql")),
    (
        13,
        concat!(
            include_str!("../../migrations/merge_model_usage.sql"),
            include_str!("../../migrations/0013_reasoning_effort.sql")
        ),
    ),
    (
        14,
        include_str!("../../migrations/0014_agent_workspaces.sql"),
    ),
    (
        15,
        include_str!("../../migrations/0015_native_timed_output.sql"),
    ),
    (
        16,
        concat!(
            include_str!("../../migrations/0016_collect_alias_timing.sql"),
            include_str!("../../migrations/collect_alias_timing.sql"),
            include_str!("../../migrations/merge_model_usage.sql"),
            include_str!("../../migrations/0013_reasoning_effort.sql"),
            include_str!("../../migrations/restore_alias_timing.sql"),
            include_str!("../../migrations/0016_catalog_aliases.sql")
        ),
    ),
    (17, include_str!("../../migrations/0017_request_cursor.sql")),
    (
        18,
        concat!(
            include_str!("../../migrations/collect_alias_timing.sql"),
            include_str!("../../migrations/merge_model_usage.sql"),
            include_str!("../../migrations/0013_reasoning_effort.sql"),
            include_str!("../../migrations/restore_alias_timing.sql"),
            include_str!("../../migrations/0018_hydrogen_alias.sql")
        ),
    ),
    (
        19,
        include_str!("../../migrations/0019_response_timing.sql"),
    ),
];

/// v2 分析库的深 Module。连接配置、迁移、池化和事务策略留在实现内部。
#[derive(Clone)]
pub struct UsageStore {
    pool: Pool<SqliteConnectionManager>,
    path: PathBuf,
}

impl UsageStore {
    pub fn open(path: impl AsRef<Path>) -> AppResult<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let manager = SqliteConnectionManager::file(&path)
            .with_flags(
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_CREATE
                    | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
            )
            .with_init(configure_connection);
        // Open and migrate directly so startup retains SQLite's extended error code.
        // r2d2 retries connection errors and eventually reports only a pool timeout.
        let mut first = manager.connect()?;
        Self::migrate(&mut first)?;
        let pool = Pool::builder()
            .max_size(6)
            .min_idle(Some(1))
            .connection_timeout(Duration::from_secs(5))
            .build(manager)?;

        Ok(Self { pool, path })
    }

    #[cfg(test)]
    pub fn open_in_memory() -> AppResult<Self> {
        let manager = SqliteConnectionManager::memory().with_init(configure_connection);
        let pool = Pool::builder().max_size(1).build(manager)?;
        let store = Self {
            pool,
            path: PathBuf::from(":memory:"),
        };
        Self::migrate(&mut *store.connection()?)?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn schema_version(&self) -> AppResult<i64> {
        self.with_reader(|connection| {
            connection
                .query_row(
                    "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                    [],
                    |row| row.get(0),
                )
                .map_err(AppError::from)
        })
    }

    pub fn integrity_check(&self) -> AppResult<bool> {
        self.with_reader(|connection| {
            let result: String =
                connection.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
            Ok(result == "ok")
        })
    }

    pub fn database_size_bytes(&self) -> AppResult<u64> {
        if self.path == Path::new(":memory:") {
            return Ok(0);
        }
        Ok(std::fs::metadata(&self.path)?.len())
    }

    pub(crate) fn with_reader<T>(
        &self,
        operation: impl FnOnce(&Connection) -> AppResult<T>,
    ) -> AppResult<T> {
        let connection = self.connection()?;
        operation(&connection)
    }

    pub(crate) fn with_writer<T>(
        &self,
        operation: impl FnOnce(&Transaction<'_>) -> AppResult<T>,
    ) -> AppResult<T> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = operation(&transaction)?;
        transaction.commit()?;
        Ok(value)
    }

    fn connection(&self) -> AppResult<PooledConnection<SqliteConnectionManager>> {
        self.pool.get().map_err(AppError::from)
    }

    fn migrate(connection: &mut Connection) -> AppResult<()> {
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                applied_at_ms INTEGER NOT NULL
            ) STRICT;",
        )?;
        let current: i64 = connection.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )?;

        for (version, sql) in MIGRATIONS.iter().copied().filter(|(v, _)| *v > current) {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Exclusive)?;
            transaction.execute_batch(sql)?;
            transaction.execute(
                "INSERT INTO schema_migrations(version, name, applied_at_ms)
                 VALUES (?1, ?2, CAST(unixepoch('subsec') * 1000 AS INTEGER))",
                (version, format!("migration_{version:04}")),
            )?;
            transaction.commit()?;
        }
        Ok(())
    }
}

fn configure_connection(connection: &mut Connection) -> rusqlite::Result<()> {
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.set_prepared_statement_cache_capacity(128);
    let deterministic = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    connection.create_scalar_function("workspace_basename", 1, deterministic, |context| {
        Ok(ingest::workspace_basename(context.get_raw(0).as_str()?).to_owned())
    })?;
    connection.create_scalar_function("workspace_label", 2, deterministic, |context| {
        Ok(crate::source::agents::workspace_label(
            context.get_raw(0).as_str()?,
            context.get_raw(1).as_str()?,
        ))
    })?;
    connection.create_scalar_function(
        "canonical_model_name",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            let model = context.get::<Option<String>>(0)?;
            Ok(model.map(|model| legacy_model_name(&model)))
        },
    )?;
    for (name, canonicalize) in [
        (
            "current_model_name",
            canonical_model_name as fn(&str) -> String,
        ),
        ("current_pricing_id", canonical_pricing_id),
    ] {
        connection.create_scalar_function(
            name,
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            move |context| {
                let model = context.get::<Option<String>>(0)?;
                Ok(model.as_deref().map(canonicalize))
            },
        )?;
    }
    connection.create_scalar_function(
        "canonical_sol_model_name",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            let model = context.get::<Option<String>>(0)?;
            // Freeze migration 7's original alias scope when upgrading older
            // databases; Flash prices and summary collisions are handled by 8.
            Ok(model.map(|model| {
                let canonical = legacy_model_name(&model);
                if canonical == "gpt-6.1-sol" {
                    canonical
                } else {
                    model
                }
            }))
        },
    )?;
    connection.create_scalar_function(
        "model_strength_key",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            let model = context.get::<String>(0)?;
            Ok(model_strength_sort_key(&model))
        },
    )?;
    connection.create_scalar_function(
        "model_vendor",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            let model = context.get::<String>(0)?;
            Ok(model_vendor(&model))
        },
    )?;
    connection.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -20000;
         PRAGMA wal_autocheckpoint = 1000;",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_flash_alias_and_reprices_retained_history_from_v6_and_v7() {
        for previous_version in [6, 7] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("flash.sqlite3");
            let mut connection = Connection::open(&path).unwrap();
            configure_connection(&mut connection).unwrap();
            connection.execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL) STRICT;").unwrap();
            for (version, sql) in MIGRATIONS
                .iter()
                .filter(|(version, _)| *version <= previous_version)
            {
                connection.execute_batch(sql).unwrap();
                connection
                    .execute(
                        "INSERT INTO schema_migrations VALUES (?1,'previous',0)",
                        [version],
                    )
                    .unwrap();
            }
            connection.execute_batch("INSERT INTO workspaces(id,normalized_path,display_name,created_at_ms,updated_at_ms) VALUES ('w','C:/work/shared','shared',0,0);
                INSERT INTO sessions(id,workspace_id,synthetic_title,latest_model_raw,primary_model_raw,parser_version,updated_at_ms,total_tokens) VALUES ('opencode:mixed','w','Session','deepseek-v4.1-flash-free','gpt-5',11,0,5500000),('opencode:base','w','Session','deepseek-v4.1-flash','deepseek-v4.1-flash',11,0,3000000);
                INSERT INTO source_files(source_key,relative_path,source_kind,parser_version,current_model_raw,current_pricing_model_id,first_token_context_json) VALUES ('opencode:flash','flash','session',11,'deepseek-v4.1-flash-free','deepseek-v4.1-flash-free','{\"model_raw\":\"deepseek-v4.1-flash-free\"}');").unwrap();
            for (session, model, tokens, cost, index) in [
                (
                    "opencode:mixed",
                    "deepseek-v4.1-flash",
                    1_000_000,
                    300_000,
                    0,
                ),
                (
                    "opencode:mixed",
                    "deepseek-v4.1-flash-free",
                    2_000_000,
                    0,
                    1,
                ),
                ("opencode:mixed", "gpt-5", 2_500_000, 3_125_000, 2),
                (
                    "opencode:base",
                    "deepseek-v4.1-flash",
                    3_000_000,
                    900_000,
                    0,
                ),
            ] {
                connection.execute("INSERT INTO session_model_segments(session_id,segment_index,started_at_ms,ended_at_ms,model_provider,model_raw,pricing_model_id,input_tokens,estimated_cost_microusd) VALUES (?1,?5,0,1,'opencode',?2,?2,?3,?4)",rusqlite::params![session,model,tokens,cost,index]).unwrap();
                connection.execute("INSERT INTO session_daily_usage(session_id,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,model_provider,model_raw,pricing_model_id,archived,total_tokens,input_tokens,fresh_input_tokens,active_ms,priced_cost_microusd,priced_event_count,reported_cost_microusd,last_activity_at_ms) VALUES (?1,'2026-10-01','UTC',0,1,'w','opencode',?2,?2,0,?3,?3,?3,100,?4,1,0,0)",rusqlite::params![session,model,tokens,cost]).unwrap();
            }
            connection.execute_batch("INSERT INTO daily_usage_rollups(agent,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,model_provider,model_raw,pricing_model_id,archived,session_count,total_tokens,active_ms,priced_cost_microusd) SELECT 'opencode',local_date,timezone_id,0,1,'w','opencode',model_raw,pricing_model_id,0,COUNT(DISTINCT session_id),SUM(total_tokens),SUM(active_ms),SUM(priced_cost_microusd) FROM session_daily_usage GROUP BY model_raw,pricing_model_id;
                INSERT INTO app_settings VALUES ('builtin-pricing-revision','2026102700',0);
                INSERT INTO session_turn_latencies(source_file_id,session_id,byte_offset,occurred_at_ms,local_date,timezone_id,model_provider,model_raw,latency_ms) VALUES (1,'opencode:mixed',0,0,'2026-10-01','UTC','opencode','deepseek-v4.1-flash-free',123);").unwrap();
            for (model, input) in [
                ("deepseek-v4.1-flash", "0.3"),
                ("deepseek-v4.1-flash-free", "0"),
            ] {
                connection.execute("INSERT INTO model_prices(pricing_id,provider,display_name,input_per_million_usd,output_per_million_usd,cache_read_per_million_usd,default_input_per_million_usd,default_output_per_million_usd,default_cache_read_per_million_usd,is_builtin,is_overridden,is_deleted,revision,created_at_ms,updated_at_ms) VALUES (?1,'opencode',?1,?2,'1.2','0.006',?2,'1.2','0.006',1,0,0,1,0,0)",rusqlite::params![model,input]).unwrap();
            }
            drop(connection);
            let store = UsageStore::open(&path).unwrap();
            assert_eq!(store.schema_version().unwrap(), 19);
            assert_eq!(store.app_setting("builtin-pricing-revision").unwrap(), None);
            store.with_reader(|connection| {
                let summary:(i64,i64,i64,i64)=connection.query_row("SELECT total_tokens,active_ms,priced_cost_microusd,session_count FROM daily_usage_rollups WHERE model_raw='deepseek-v4.1-flash'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
                assert_eq!(summary,(6_000_000,300,1_200_000,2));
                assert_eq!(connection.query_row("SELECT primary_model_raw FROM sessions WHERE id='opencode:mixed'",[],|r|r.get::<_,String>(0))?,"deepseek-v4.1-flash");
                let cursor:(String,String)=connection.query_row("SELECT current_model_raw,json_extract(first_token_context_json,'$.model_raw') FROM source_files",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
                assert_eq!(cursor,("deepseek-v4.1-flash".into(),"deepseek-v4.1-flash".into()));
                let latency:(String,i64)=connection.query_row("SELECT model_raw,latency_ms FROM session_turn_latencies",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
                assert_eq!(latency,("deepseek-v4.1-flash".into(),123));
                Ok(())
            }).unwrap();
            store.seed_builtin_prices().unwrap();
            assert!(!store.model_prices(true).unwrap().iter().any(|p| {
                p.pricing_id.ends_with("flash-free")
                    && p.provider == "opencode"
                    && p.pricing_id.starts_with("deepseek-")
            }));
            store.reprice_all(chrono_tz::UTC).unwrap();
            store.with_reader(|connection| {
                let summary:(i64,i64,i64,i64)=connection.query_row("SELECT total_tokens,active_ms,priced_cost_microusd,session_count FROM daily_usage_rollups WHERE model_raw='deepseek-v4.1-flash'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
                assert_eq!(summary,(6_000_000,300,1_800_000,2));
                let mixed_cost:i64=connection.query_row("SELECT estimated_cost_microusd FROM session_model_segments WHERE session_id='opencode:mixed' AND segment_index=1",[],|r|r.get(0))?;
                assert_eq!(mixed_cost,600_000);
                assert_eq!(connection.query_row("SELECT COUNT(*) FROM usage_events",[],|r|r.get::<_,i64>(0))?,0);
                Ok(())
            }).unwrap();
        }
    }

    #[test]
    fn migrates_v6_merging_model_identity_without_losing_retained_usage_or_session_counts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v6.sqlite3");
        let mut connection = Connection::open(&path).unwrap();
        configure_connection(&mut connection).unwrap();
        connection.execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL) STRICT;").unwrap();
        for (version, sql) in MIGRATIONS.iter().filter(|(version, _)| *version <= 6) {
            connection.execute_batch(sql).unwrap();
            connection
                .execute(
                    "INSERT INTO schema_migrations VALUES (?1,'previous',0)",
                    [version],
                )
                .unwrap();
        }
        connection.execute_batch("INSERT INTO workspaces(id,normalized_path,display_name,created_at_ms,updated_at_ms) VALUES ('w','C:/work/shared','shared',0,0);
            INSERT INTO sessions(id,workspace_id,synthetic_title,latest_model_raw,primary_model_raw,parser_version,updated_at_ms,total_tokens) VALUES ('mixed','w','Session','gpt-6.1-sol-fast','gpt-5',11,0,130),('base','w','Session','gpt-6.1-sol','gpt-6.1-sol',11,0,20);").unwrap();
        for (session, model, tokens, index) in [
            ("mixed", "gpt-6.1-sol", 40, 0),
            ("mixed", "gpt-6.1-sol-fast", 30, 1),
            ("mixed", "gpt-5", 60, 2),
            ("base", "gpt-6.1-sol", 20, 0),
        ] {
            connection.execute("INSERT INTO session_model_segments(session_id,segment_index,started_at_ms,ended_at_ms,model_provider,model_raw,pricing_model_id,input_tokens,estimated_cost_microusd) VALUES (?1,?4,0,1,'openai',?2,?2,?3,?3)",rusqlite::params![session,model,tokens,index]).unwrap();
            connection.execute("INSERT INTO session_daily_usage(session_id,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,model_provider,model_raw,pricing_model_id,archived,total_tokens,input_tokens,fresh_input_tokens,active_ms,priced_cost_microusd,priced_event_count,cache_write_tokens,reported_cost_microusd) VALUES (?1,'2026-10-01','UTC',0,1,'w','openai',?2,?2,0,?3,?3,?3,?3,?3,1,1,?3)",rusqlite::params![session,model,tokens]).unwrap();
        }
        connection.execute_batch("INSERT INTO daily_usage_rollups(agent,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,model_provider,model_raw,pricing_model_id,archived,session_count,total_tokens,active_ms,priced_cost_microusd) SELECT 'codex',local_date,timezone_id,0,1,'w','openai',model_raw,pricing_model_id,0,COUNT(DISTINCT session_id),SUM(total_tokens),SUM(active_ms),SUM(priced_cost_microusd) FROM session_daily_usage GROUP BY model_raw,pricing_model_id;
            INSERT INTO app_settings VALUES ('activity','{\"idleGapMinutes\":45}',0);").unwrap();
        for (provider, model, builtin, price) in [
            ("openai", "gpt-6.1-sol", 1, "2"),
            ("openai", "gpt-6.1-sol-fast", 0, "9"),
            ("gateway", "gpt-6.1-sol", 0, "3"),
            ("gateway", "gpt-6.1-sol-fast", 0, "4"),
        ] {
            connection.execute("INSERT INTO model_prices(pricing_id,provider,display_name,input_per_million_usd,output_per_million_usd,cache_read_per_million_usd,default_input_per_million_usd,default_output_per_million_usd,default_cache_read_per_million_usd,is_builtin,is_overridden,is_deleted,revision,created_at_ms,updated_at_ms) VALUES (?1,?2,?1,?3,'10','0.1',?3,'10','0.1',?4,0,0,1,0,0)",rusqlite::params![model,provider,price,builtin]).unwrap();
        }
        drop(connection);
        let store = UsageStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), 19);
        store.with_reader(|connection| {
            assert_eq!(connection.query_row("SELECT primary_model_raw FROM sessions WHERE id='mixed'",[],|r|r.get::<_,String>(0))?,"gpt-6.1-sol");
            let daily:(i64,i64,i64,i64,i64)=connection.query_row("SELECT total_tokens,active_ms,priced_cost_microusd,cache_write_tokens,reported_cost_microusd FROM session_daily_usage WHERE session_id='mixed' AND model_raw='gpt-6.1-sol'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
            assert_eq!(daily,(70,70,70,2,70));
            assert_eq!(connection.query_row("SELECT input_per_million_usd FROM model_prices WHERE pricing_id='gpt-6.1-sol'",[],|r|r.get::<_,String>(0))?,"3");
            assert_eq!(connection.query_row("SELECT COUNT(*) FROM model_prices",[],|r|r.get::<_,i64>(0))?,1);
            let rollup:(i64,i64,i64)=connection.query_row("SELECT total_tokens,session_count,priced_cost_microusd FROM daily_usage_rollups WHERE model_raw='gpt-6.1-sol'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            assert_eq!(rollup,(90,2,90));
            assert_eq!(connection.query_row("SELECT SUM(total_tokens) FROM session_daily_usage",[],|r|r.get::<_,i64>(0))?,150);
            for table in ["session_model_segments","session_daily_usage","daily_usage_rollups"] {
                assert_eq!(connection.query_row(&format!("SELECT COUNT(*) FROM {table} WHERE model_raw LIKE '%-fast%' OR pricing_model_id LIKE '%-fast%'"),[],|r|r.get::<_,i64>(0))?,0);
            }
            Ok(())
        }).unwrap();
        store.seed_builtin_prices().unwrap();
        let prices = store.model_prices(false).unwrap();
        let price = prices
            .iter()
            .find(|price| price.pricing_id == "gpt-6.1-sol")
            .unwrap();
        assert_eq!(price.provider, "openai");
        assert_eq!(price.input_per_million_usd, "3");
        assert!(price.is_overridden);
        assert!(store.integrity_check().unwrap());
        assert_eq!(
            store.app_setting("activity").unwrap().as_deref(),
            Some("{\"idleGapMinutes\":45}")
        );
    }

    #[test]
    fn creates_required_schema_and_passes_integrity_check() {
        let store = UsageStore::open_in_memory().expect("open test database");

        assert_eq!(store.schema_version().expect("schema version"), 19);
        assert!(store.integrity_check().expect("integrity check"));

        let required = [
            "source_files",
            "sync_runs",
            "workspaces",
            "sessions",
            "usage_events",
            "session_model_segments",
            "activity_segments",
            "tool_events",
            "daily_usage_rollups",
            "daily_tool_rollups",
            "model_prices",
            "app_settings",
        ];
        store
            .with_reader(|connection| {
                for table in required {
                    let count: i64 = connection.query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                        [table],
                        |row| row.get(0),
                    )?;
                    assert_eq!(count, 1, "missing table {table}");
                }
                Ok(())
            })
            .expect("inspect schema");
    }

    #[test]
    fn merges_retained_effort_variants_and_preserves_edited_prices() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.sqlite");
        let mut connection = database_at_version(&path, 12);
        {
            let tx = connection.transaction().unwrap();
            tx.execute_batch("INSERT INTO workspaces(id,normalized_path,display_name,created_at_ms,updated_at_ms)
                VALUES ('w','project','project',0,0);
                INSERT INTO sessions(id,workspace_id,synthetic_title,parser_version,updated_at_ms,latest_model_raw)
                VALUES ('antigravity:s','w','s',0,0,'gemini-4-neon-medium');").unwrap();
            for (id, input, cached) in [("gemini-4-neon", 100, 50), ("gemini-4-neon-medium", 10, 0)]
            {
                tx.execute("INSERT INTO session_daily_usage(session_id,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,
                    workspace_id,model_provider,model_raw,pricing_model_id,archived,input_tokens,cached_input_tokens,total_tokens)
                    VALUES ('antigravity:s','2026-11-20','UTC',0,1,'w','unknown',?1,?1,0,?2,?3,?2)", rusqlite::params![id,input,cached]).unwrap();
                tx.execute("INSERT INTO daily_usage_rollups(agent,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,
                    workspace_id,model_provider,model_raw,pricing_model_id,archived,session_count,input_tokens,cached_input_tokens,total_tokens)
                    VALUES ('antigravity','2026-11-20','UTC',0,1,'w','unknown',?1,?1,0,1,?2,?3,?2)", rusqlite::params![id,input,cached]).unwrap();
            }
            tx.execute_batch("INSERT INTO model_prices(pricing_id,provider,display_name,input_per_million_usd,output_per_million_usd,
                cache_read_per_million_usd,default_input_per_million_usd,default_output_per_million_usd,default_cache_read_per_million_usd,
                is_builtin,is_overridden,revision,created_at_ms,updated_at_ms)
                VALUES ('gemini-4-neon','google','gemini-4-neon','3','15','0.15','3','15','0.15',1,0,1,0,2),
                       ('gemini-4-neon-medium','google','My Neon','8','20','1','8','20','1',0,0,1,0,1);").unwrap();
            tx.commit().unwrap();
        }
        drop(connection);
        let store = UsageStore::open(path).unwrap();
        store.with_reader(|db| {
            assert_eq!(db.query_row("SELECT COUNT(*),SUM(input_tokens),SUM(cached_input_tokens) FROM session_daily_usage WHERE model_raw='gemini-4-neon'", [], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?)))?, (1,110,50));
            assert_eq!(db.query_row("SELECT session_count FROM daily_usage_rollups WHERE model_raw='gemini-4-neon'", [], |r| r.get::<_,i64>(0))?, 1);
            assert_eq!(db.query_row("SELECT latest_model_raw FROM sessions",[],|r|r.get::<_,String>(0))?, "gemini-4-neon");
            assert_eq!(db.query_row("SELECT input_per_million_usd FROM model_prices WHERE pricing_id='gemini-4-neon'",[],|r|r.get::<_,String>(0))?, "8");
            Ok(())
        }).unwrap();
    }

    #[test]
    fn migrates_v10_and_v11_preserving_all_agent_rollups() {
        for version in [10, 11] {
            check_agent_rollup_migration(version);
        }
    }

    fn database_at_version(path: &Path, previous_version: i64) -> Connection {
        let mut connection = Connection::open(path).unwrap();
        configure_connection(&mut connection).unwrap();
        connection.execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL) STRICT;").unwrap();
        for (version, sql) in MIGRATIONS
            .iter()
            .filter(|(version, _)| *version <= previous_version)
        {
            connection.execute_batch(sql).unwrap();
            connection
                .execute(
                    "INSERT INTO schema_migrations VALUES (?1,'previous',0)",
                    [version],
                )
                .unwrap();
        }
        connection
    }

    fn check_agent_rollup_migration(previous_version: i64) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("previous.sqlite3");
        let connection = database_at_version(&path, previous_version);
        connection.execute_batch("INSERT INTO workspaces(id,normalized_path,display_name,created_at_ms,updated_at_ms) VALUES ('w','C:/work/shared','shared',0,0)").unwrap();
        let mut agents = vec!["codex", "claude", "opencode", "dsh", "workbuddy"];
        if previous_version == 11 {
            agents.push("zcode");
        }
        for &agent in &agents {
            let id = if agent == "codex" {
                "existing".into()
            } else {
                format!("{agent}:existing")
            };
            connection.execute("INSERT INTO sessions(id,workspace_id,synthetic_title,parser_version,updated_at_ms,total_tokens) VALUES (?1,'w','Session',11,0,123)",[id]).unwrap();
            connection.execute("INSERT INTO daily_usage_rollups(agent,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,model_provider,model_raw,archived,total_tokens,cache_write_tokens,reported_cost_microusd) VALUES (?1,'2026-11-06','UTC',0,1,'w','provider','model',0,123,17,456)",[agent]).unwrap();
            connection.execute("INSERT INTO daily_tool_rollups(agent,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,archived,tool_name,category,operation_kind,call_count) VALUES (?1,'2026-11-06','UTC',0,1,'w',0,'bash','execute','unknown',7)",[agent]).unwrap();
        }
        drop(connection);
        let store = UsageStore::open(path).unwrap();
        store.with_reader(|connection| {
            for &agent in &agents {
                assert_eq!(connection.query_row("SELECT total_tokens FROM sessions WHERE agent=?1",[agent],|r|r.get::<_,i64>(0))?,123);
                let totals = connection.query_row("SELECT total_tokens,cache_write_tokens,reported_cost_microusd FROM daily_usage_rollups WHERE agent=?1",[agent],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?)))?;
                assert_eq!(totals,(123,17,456));
                assert_eq!(connection.query_row("SELECT call_count FROM daily_tool_rollups WHERE agent=?1",[agent],|r|r.get::<_,i64>(0))?,7);
            }
            Ok(())
        }).unwrap();
        assert!(store.integrity_check().unwrap());
    }

    #[test]
    fn catalog_upgrade_merges_alias_timing_and_preserves_custom_prices() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.sqlite3");
        let db = database_at_version(&path, 15);
        db.execute_batch(
            "INSERT INTO workspaces(id,normalized_path,display_name,created_at_ms,updated_at_ms)
                 VALUES ('w','C:/demo','demo',0,0);
             INSERT INTO sessions(id,workspace_id,synthetic_title,parser_version,updated_at_ms)
                 VALUES ('antigravity:s','w','Test',1,0), ('long','w','Long',1,0);
             INSERT INTO source_files(source_key,relative_path,source_kind,session_id,parser_version)
                 VALUES ('a','a','session','antigravity:s',11), ('b','b','session','long',11);
             INSERT INTO session_model_segments(session_id,segment_index,started_at_ms,ended_at_ms,
                 model_provider,model_raw,pricing_model_id,input_tokens)
                 VALUES ('long',0,0,1,'openai','gpt-6.3-astra','gpt-6.3-astra',272001);
             INSERT INTO session_daily_usage(session_id,local_date,timezone_id,day_start_utc_ms,
                 day_end_utc_ms,workspace_id,model_provider,model_raw,pricing_model_id,archived,
                 active_ms,output_tokens,total_tokens,timed_output_tokens,tps_excluded_ms)
                 VALUES ('antigravity:s','2026-12-10','UTC',0,1,'w','custom','glm5.4','glm5.4',0,400,13,13,11,7),
                        ('antigravity:s','2026-12-10','UTC',0,1,'w','custom','glm-5.4','glm-5.4',0,500,17,17,15,5);
             INSERT INTO model_prices(pricing_id,provider,display_name,input_per_million_usd,
                 output_per_million_usd,cache_read_per_million_usd,default_input_per_million_usd,
                 default_output_per_million_usd,default_cache_read_per_million_usd,
                 is_builtin,is_overridden,is_deleted,revision,created_at_ms,updated_at_ms)
                 VALUES ('glm5.4','custom','My GLM','1','3','0.1','1','3','0.1',0,0,0,1,0,1);",
        ).unwrap();
        drop(db);
        let store = UsageStore::open(path).unwrap();
        store.seed_builtin_prices().unwrap();
        store.reprice_all(chrono_tz::UTC).unwrap();
        store
            .with_reader(|db| {
                let totals: (i64, i64, i64, i64, i64) = db.query_row(
                    "SELECT COUNT(*), SUM(total_tokens), SUM(timed_output_tokens),
                        SUM(tps_excluded_ms), SUM(priced_cost_microusd)
                 FROM session_daily_usage WHERE model_raw = 'glm-5.4'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )?;
                assert_eq!(totals, (1, 30, 26, 12, 90));
                let replay: String = db.query_row(
                    "SELECT group_concat(session_id) FROM source_files WHERE parser_version = 0",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(replay, "long");
                Ok(())
            })
            .unwrap();
        let prices = store.model_prices(false).unwrap();
        let price = prices.iter().find(|p| p.pricing_id == "glm-5.4").unwrap();
        assert!(price.is_overridden && price.is_builtin);
        assert_eq!(price.display_name, "My GLM");
        assert_eq!(price.provider, "zai");
    }

    #[test]
    fn v18_merges_hydrogen_in_one_retained_session_without_replaying_sources() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hydrogen.sqlite3");
        let db = database_at_version(&path, 17);
        db.execute_batch(
            "INSERT INTO workspaces(id,normalized_path,display_name,created_at_ms,updated_at_ms)
                 VALUES ('w','C:/demo','demo',0,0);
             INSERT INTO sessions(id,workspace_id,synthetic_title,parser_version,updated_at_ms)
                 VALUES ('antigravity:s','w','Test',1,0);
             INSERT INTO source_files(source_key,relative_path,source_kind,session_id,parser_version,current_model_raw)
                 VALUES ('a','a','session','antigravity:s',11,'gemini-4-hydrogen-tiered');
             INSERT INTO session_daily_usage(session_id,local_date,timezone_id,day_start_utc_ms,
                 day_end_utc_ms,workspace_id,model_provider,model_raw,pricing_model_id,archived,
                 active_ms,output_tokens,total_tokens,timed_output_tokens,tps_excluded_ms,
                 priced_cost_microusd,priced_event_count)
                 VALUES ('antigravity:s','2026-12-10','UTC',0,1,'w','google','gemini-4-hydrogen',
                         'gemini-4-hydrogen',1,400,13,13,11,7,98,1),
                        ('antigravity:s','2026-12-10','UTC',0,1,'w','google','gemini-4-hydrogen-tiered',
                         'gemini-4-hydrogen-tiered',1,500,17,17,15,5,128,2);
             INSERT INTO daily_usage_rollups(agent,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,
                 workspace_id,model_provider,model_raw,pricing_model_id,archived,session_count,total_tokens,priced_cost_microusd)
                 SELECT agent,local_date,timezone_id,0,1,workspace_id,model_provider,model_raw,pricing_model_id,
                        archived,1,total_tokens,priced_cost_microusd FROM session_daily_usage;
             INSERT INTO model_prices(pricing_id,provider,display_name,input_per_million_usd,
                 output_per_million_usd,cache_read_per_million_usd,default_input_per_million_usd,
                 default_output_per_million_usd,default_cache_read_per_million_usd,
                 is_builtin,is_overridden,is_deleted,revision,created_at_ms,updated_at_ms)
                 VALUES ('gemini-4-hydrogen','google','gemini-4-hydrogen','1.5','7.5','0.075','1.5','7.5','0.075',1,0,0,1,0,2),
                        ('gemini-4-hydrogen-tiered','google','Custom Hydrogen','2','8','0.1','1.5','7.5','0.075',1,1,0,1,0,1);",
        ).unwrap();
        drop(db);
        for _ in 0..2 {
            let store = UsageStore::open(&path).unwrap();
            store.seed_builtin_prices().unwrap();
            store.with_reader(|db| {
                let matches: i64 = db.query_row(
                    "SELECT COUNT(*) FROM session_daily_usage AS d
                     JOIN daily_usage_rollups AS r USING (agent, local_date, model_raw, pricing_model_id, archived)
                     JOIN source_files AS f USING (session_id)
                     WHERE d.archived = 1 AND d.model_raw = 'gemini-4-hydrogen'
                       AND d.pricing_model_id = d.model_raw AND f.current_model_raw = d.model_raw
                       AND f.parser_version = 11 AND d.total_tokens = 30 AND d.priced_event_count = 3
                       AND d.priced_cost_microusd = 226 AND d.active_ms = 900
                       AND d.timed_output_tokens = 26 AND d.tps_excluded_ms = 12
                       AND r.total_tokens = 30 AND r.priced_cost_microusd = 226 AND r.session_count = 1",
                    [], |r| r.get(0),
                )?;
                assert_eq!(matches, 1);
                Ok(())
            }).unwrap();
            let prices = store.model_prices(true).unwrap();
            assert!(
                !prices
                    .iter()
                    .any(|p| p.pricing_id.starts_with("gemini-4-hydrogen-tiered"))
            );
            let price = prices
                .iter()
                .find(|p| p.pricing_id == "gemini-4-hydrogen")
                .unwrap();
            assert!(price.is_overridden);
            assert_eq!(price.display_name, "Custom Hydrogen");
        }
    }

    #[test]
    fn splits_v13_workspace_history_and_preferences_by_agent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v13.sqlite3");
        let connection = database_at_version(&path, 13);
        connection.execute_batch(r#"
            INSERT INTO workspaces VALUES ('w','C:/work/Gaos','My project','My project',1,0,0);
            INSERT INTO app_settings VALUES ('activity','{"idleGapMinutes":45,"visibleWorkspaceIds":["w"]}',0);
            INSERT INTO sessions(id,workspace_id,synthetic_title,parser_version,updated_at_ms)
                VALUES ('s','w','Session',1,0), ('claude:s','w','Session',1,0);
            INSERT INTO session_daily_usage(session_id,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,model_provider,model_raw,archived,total_tokens)
                VALUES ('s','2026-01-01','UTC',0,1,'w','p','m',0,17), ('claude:s','2026-01-01','UTC',0,1,'w','p','m',0,23);
            INSERT INTO session_daily_tool(session_id,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,archived,tool_name,category,operation_kind,call_count)
                VALUES ('claude:s','2026-01-01','UTC',0,1,'w',0,'Read','read','read_only',3);
            INSERT INTO daily_usage_rollups(agent,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,model_provider,model_raw,archived,total_tokens)
                SELECT agent,local_date,timezone_id,0,1,workspace_id,model_provider,model_raw,archived,total_tokens FROM session_daily_usage;
            INSERT INTO daily_tool_rollups(agent,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,archived,tool_name,category,operation_kind,call_count)
                SELECT agent,local_date,timezone_id,0,1,workspace_id,archived,tool_name,category,operation_kind,call_count FROM session_daily_tool;
        "#).unwrap();
        drop(connection);
        let store = UsageStore::open(path).unwrap();
        let prefs: serde_json::Value =
            serde_json::from_str(&store.app_setting("activity").unwrap().unwrap()).unwrap();
        assert_eq!(
            prefs,
            serde_json::json!({"idleGapMinutes":45, "visibleWorkspaceIds":["claude:w","w"]})
        );
        store.with_reader(|db| {
            assert_eq!(db.query_row("SELECT COUNT(*) FROM workspaces WHERE ignored=1 AND alias='My project'", [], |r| r.get::<_, i64>(0))?, 2);
            for table in ["sessions", "session_daily_usage", "session_daily_tool", "daily_usage_rollups", "daily_tool_rollups"] {
                let sql = format!("SELECT COUNT(*) FROM {table} d JOIN workspaces w ON w.id=d.workspace_id WHERE d.agent <> w.agent");
                assert_eq!(db.query_row(&sql, [], |r| r.get::<_, i64>(0))?, 0, "{table}");
            }
            assert_eq!(db.query_row("SELECT total_tokens FROM daily_usage_rollups WHERE workspace_id='claude:w'", [], |r| r.get::<_, i64>(0))?, 23);
            assert_eq!(db.query_row("SELECT call_count FROM daily_tool_rollups WHERE workspace_id='claude:w'", [], |r| r.get::<_, i64>(0))?, 3);
            assert_eq!(db.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get::<_, i64>(0))?, 0);
            Ok(())
        }).unwrap();
        store
            .update_workspace_settings("claude:w", None, false)
            .unwrap();
        store
            .with_reader(|db| {
                let labels = db
                    .prepare("SELECT label, ignored FROM named_workspaces ORDER BY agent")?
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                assert_eq!(
                    labels,
                    [
                        ("Claude Code-Gaos".into(), false),
                        ("Codex-My project".into(), true)
                    ]
                );
                Ok(())
            })
            .unwrap();
    }
    #[test]
    fn migrates_v5_preserving_each_agent_rollup_and_cache_summary() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v5.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL) STRICT;").unwrap();
        for (version, sql) in MIGRATIONS.iter().filter(|(version, _)| *version <= 5) {
            connection.execute_batch(sql).unwrap();
            connection
                .execute(
                    "INSERT INTO schema_migrations VALUES (?1, 'previous', 0)",
                    [version],
                )
                .unwrap();
        }
        connection.execute_batch("INSERT INTO workspaces(id,normalized_path,display_name,alias,created_at_ms,updated_at_ms) VALUES ('workspace','C:/work/shared','shared','My project',0,0)").unwrap();
        for (id, agent) in [
            ("existing-codex", "codex"),
            ("claude:existing", "claude"),
            ("opencode:existing", "opencode"),
        ] {
            connection.execute("INSERT INTO sessions(id,workspace_id,synthetic_title,parser_version,updated_at_ms,total_tokens,cache_write_tokens,reported_cost_microusd) VALUES (?1,'workspace','Session',11,0,123,17,456)",[id]).unwrap();
            connection.execute("INSERT INTO daily_usage_rollups(agent,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,model_provider,model_raw,archived,total_tokens,cache_write_tokens,reported_cost_microusd) VALUES (?1,'2026-10-26','UTC',0,1,'workspace','provider','model',0,123,17,456)",[agent]).unwrap();
            connection.execute("INSERT INTO daily_tool_rollups(agent,local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,archived,tool_name,category,operation_kind,call_count,session_count) VALUES (?1,'2026-10-26','UTC',0,1,'workspace',0,'bash','execute','unknown',7,1)",[agent]).unwrap();
        }
        drop(connection);
        let store = UsageStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), 19);
        store.with_reader(|connection| {
            for agent in ["codex","claude","opencode"] {
                let session:(i64,i64,i64) = connection.query_row("SELECT total_tokens,cache_write_tokens,reported_cost_microusd FROM sessions WHERE agent=?1",[agent],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
                assert_eq!(session,(123,17,456));
                let rollup:(i64,i64,i64) = connection.query_row("SELECT total_tokens,cache_write_tokens,reported_cost_microusd FROM daily_usage_rollups WHERE agent=?1",[agent],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
                assert_eq!(rollup,session);
                assert_eq!(connection.query_row("SELECT call_count FROM daily_tool_rollups WHERE agent=?1",[agent],|row|row.get::<_,i64>(0))?,7);
            }
            Ok(())
        }).unwrap();
        assert!(store.integrity_check().unwrap());
    }

    #[test]
    fn migrates_v4_preserving_codex_ids_rollups_aliases_prices_and_settings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v4.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL) STRICT;").unwrap();
        for (version, sql) in MIGRATIONS.iter().filter(|(version, _)| *version <= 4) {
            connection.execute_batch(sql).unwrap();
            connection
                .execute(
                    "INSERT INTO schema_migrations VALUES (?1, 'previous', 0)",
                    [version],
                )
                .unwrap();
        }
        connection.execute_batch("INSERT INTO workspaces(id,normalized_path,display_name,alias,created_at_ms,updated_at_ms) VALUES ('workspace','C:/work/shared','shared','My project',0,0);
            INSERT INTO sessions(id,workspace_id,synthetic_title,parser_version,updated_at_ms,total_tokens) VALUES ('existing-codex','workspace','Session existing',11,0,123);
            INSERT INTO daily_usage_rollups(local_date,timezone_id,day_start_utc_ms,day_end_utc_ms,workspace_id,model_provider,model_raw,archived,total_tokens,priced_cost_microusd) VALUES ('2026-07-10','UTC',0,1,'workspace','openai','gpt-5',0,123,456);
            INSERT INTO model_prices(pricing_id,provider,display_name,input_per_million_usd,output_per_million_usd,cache_read_per_million_usd,default_input_per_million_usd,default_output_per_million_usd,default_cache_read_per_million_usd,is_builtin,is_overridden,is_deleted,revision,created_at_ms,updated_at_ms) VALUES ('gpt-5','openai','GPT-5','99','100','1','1','2','0.1',1,1,0,1,0,0);
            INSERT INTO app_settings(key,value_json,updated_at_ms) VALUES ('activity','{\"idleGapMinutes\":45}',0);").unwrap();
        drop(connection);
        let store = UsageStore::open(&path).unwrap();
        store.seed_builtin_prices().unwrap();
        store
            .with_reader(|connection| {
                let session: (String, String) =
                    connection.query_row("SELECT id,agent FROM sessions", [], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?;
                assert_eq!(session, ("existing-codex".into(), "codex".into()));
                let rollup: (i64, i64, String) = connection.query_row(
                    "SELECT total_tokens,priced_cost_microusd,agent FROM daily_usage_rollups",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                assert_eq!(rollup, (123, 456, "codex".into()));
                assert_eq!(
                    connection.query_row("SELECT alias FROM workspaces", [], |row| row
                        .get::<_, String>(0))?,
                    "My project"
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(
            store
                .model_prices(false)
                .unwrap()
                .iter()
                .find(|price| price.provider == "openai" && price.pricing_id == "gpt-5")
                .unwrap()
                .input_per_million_usd,
            "99"
        );
        assert_eq!(
            store.app_setting("activity").unwrap().as_deref(),
            Some("{\"idleGapMinutes\":45}")
        );
        assert!(store.integrity_check().unwrap());
    }

    #[test]
    fn opens_file_database_in_wal_mode() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let store = UsageStore::open(directory.path().join("usage.sqlite3")).expect("open store");

        store
            .with_reader(|connection| {
                let mode: String =
                    connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
                assert_eq!(mode, "wal");
                Ok(())
            })
            .expect("read journal mode");
    }

    #[test]
    fn migrates_v3_first_token_latency_without_losing_checkpoints() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v3.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL) STRICT;").unwrap();
        for (version, sql) in MIGRATIONS.iter().filter(|(version, _)| *version <= 3) {
            connection.execute_batch(sql).unwrap();
            connection
                .execute(
                    "INSERT INTO schema_migrations VALUES (?1, 'previous', 0)",
                    [version],
                )
                .unwrap();
        }
        connection.execute_batch("INSERT INTO source_files (source_key, relative_path, source_kind, file_size, mtime_ns, prefix_hash, parser_version, safe_offset, complete_line_offset, open_task_turn_id, open_task_started_at_ms) VALUES ('jsonl:existing', 'sessions/existing.jsonl', 'session', 1000, 1, 'hash', 10, 123, 123, 'existing-turn', 1000);").unwrap();
        drop(connection);
        let store = UsageStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), 19);
        let checkpoint = store.source_checkpoints().unwrap().remove(0);
        assert_eq!(checkpoint.cursor.safe_offset, 123);
        assert_eq!(checkpoint.parser_version, 10);
        assert_eq!(
            checkpoint.cursor.open_task_turn_id.as_deref(),
            Some("existing-turn")
        );
        assert!(checkpoint.cursor.first_token_context.model_raw.is_none());
        assert!(store.integrity_check().unwrap());
    }

    #[test]
    fn migrates_v2_user_timing_without_losing_existing_source_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v2.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(include_str!("../../migrations/0001_initial.sql"))
            .unwrap();
        connection
            .execute_batch(include_str!(
                "../../migrations/0002_embedded_transcript.sql"
            ))
            .unwrap();
        connection.execute_batch("CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at_ms INTEGER NOT NULL) STRICT; INSERT INTO schema_migrations VALUES (2, 'migration_0002', 0); INSERT INTO source_files (source_key, relative_path, source_kind, file_size, mtime_ns, prefix_hash, parser_version, safe_offset, complete_line_offset, open_task_turn_id, open_task_started_at_ms, contains_embedded_history) VALUES ('jsonl:existing', 'sessions/existing.jsonl', 'session', 1000, 1, 'hash', 8, 123, 123, 'existing-turn', 1000, 1);").unwrap();
        drop(connection);
        let store = UsageStore::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), 19);
        let checkpoint = store.source_checkpoints().unwrap().remove(0);
        assert_eq!(checkpoint.cursor.safe_offset, 123);
        assert_eq!(
            checkpoint.cursor.open_task_turn_id.as_deref(),
            Some("existing-turn")
        );
        assert_eq!(checkpoint.cursor.open_task_started_at_ms, Some(1000));
        assert!(checkpoint.cursor.contains_embedded_history);
        assert!(
            checkpoint
                .cursor
                .user_wait_timing
                .excluded_intervals()
                .is_empty()
        );
        assert!(store.integrity_check().unwrap());
    }

    #[test]
    fn migrates_v1_database_with_embedded_transcript_checkpoint() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("usage.sqlite3");
        let connection = Connection::open(&path).expect("open v1 database");
        connection
            .execute_batch(include_str!("../../migrations/0001_initial.sql"))
            .expect("create v1 schema");
        connection
            .execute_batch(
                "CREATE TABLE schema_migrations (
                    version INTEGER PRIMARY KEY,
                    name TEXT NOT NULL,
                    applied_at_ms INTEGER NOT NULL
                 ) STRICT;
                 INSERT INTO schema_migrations(version, name, applied_at_ms)
                 VALUES (1, 'migration_0001', 0);",
            )
            .expect("mark v1 migration");
        drop(connection);

        let store = UsageStore::open(&path).expect("migrate store");
        assert_eq!(store.schema_version().expect("schema version"), 19);
        store
            .with_reader(|connection| {
                let column_exists: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('source_files')
                     WHERE name = 'contains_embedded_history'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(column_exists, 1);
                let timing_column: i64 = connection.query_row("SELECT COUNT(*) FROM pragma_table_info('source_files') WHERE name = 'user_wait_timing_json'", [], |row| row.get(0))?;
                assert_eq!(timing_column, 1);
                Ok(())
            })
            .expect("inspect migrated source schema");
    }
}
