use std::{path::Path, sync::Arc};

use parking_lot::Mutex;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::RuntimeState;
use crate::error::{AppError, AppResult};
use crate::export::UsageExporter;
use crate::indexer::{SyncMode, UsageIndexer, system_timezone};
use crate::platform::resolve_analysis_database;
use crate::pricing::BUILTIN_PRICING_REVISION;
use crate::pricing_update::PriceUpdateService;
use crate::query::UsageQuery;
use crate::source::agents::{MultiAgentSource, SourceSettings};
use crate::store::UsageStore;

#[derive(Default)]
pub(crate) struct StartupLock(Mutex<()>);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapStatus {
    app_version: &'static str,
    platform: &'static str,
    data_directory: String,
    database_path: String,
    schema_version: i64,
    database_size_bytes: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct StartupError {
    stage: &'static str,
    #[serde(flatten)]
    cause: AppError,
}

impl StartupError {
    fn at(stage: &'static str, cause: impl Into<AppError>) -> Self {
        Self {
            stage,
            cause: cause.into(),
        }
    }
}

#[tauri::command]
pub(crate) async fn get_bootstrap_status(app: AppHandle) -> Result<BootstrapStatus, StartupError> {
    tauri::async_runtime::spawn_blocking(move || {
        // A reloaded webview can request bootstrap while its previous request is still running.
        let startup = app.state::<StartupLock>();
        let _guard = startup.0.lock();
        if let Some(state) = app.try_state::<RuntimeState>() {
            return bootstrap_status(&state.store);
        }
        let root = app
            .path()
            .local_data_dir()
            .map_err(|_| StartupError::at("打开分析目录", AppError::filesystem()))?;
        let (state, mode) = prepare_runtime(&root)?;
        let status = bootstrap_status(&state.store)?;
        let indexer = Arc::clone(&state.indexer);
        app.manage(state);
        let events = app.clone();
        tauri::async_runtime::spawn_blocking(move || match indexer.sync(mode) {
            Ok(status) => {
                let _ = events.emit("usage-sync-completed", status);
            }
            Err(error) => {
                let _ = events.emit("usage-sync-failed", error);
            }
        });
        Ok(status)
    })
    .await
    .map_err(|_| {
        StartupError::at(
            "初始化应用",
            AppError::new("startup_worker_failed", "后台启动任务异常退出"),
        )
    })?
}

fn bootstrap_status(store: &UsageStore) -> Result<BootstrapStatus, StartupError> {
    let stage = "读取分析库信息";
    Ok(BootstrapStatus {
        app_version: env!("CARGO_PKG_VERSION"),
        platform: crate::platform::platform_id(),
        data_directory: store
            .path()
            .parent()
            .unwrap_or_else(|| store.path())
            .to_string_lossy()
            .into_owned(),
        database_path: store.path().to_string_lossy().into_owned(),
        schema_version: store
            .schema_version()
            .map_err(|e| StartupError::at(stage, e))?,
        database_size_bytes: store
            .database_size_bytes()
            .map_err(|e| StartupError::at(stage, e))?,
    })
}

fn prepare_runtime(root: &Path) -> Result<(RuntimeState, SyncMode), StartupError> {
    let database =
        resolve_analysis_database(root).map_err(|e| StartupError::at("打开分析目录", e))?;
    let store =
        Arc::new(UsageStore::open(database).map_err(|e| StartupError::at("打开分析数据库", e))?);
    let timezone = system_timezone();
    let pricing =
        prepare_pricing(&store, timezone).map_err(|e| StartupError::at("初始化价格目录", e))?;
    let settings_error = |e| StartupError::at("读取索引配置", e);
    let mode = if store
        .source_checkpoints()
        .map_err(settings_error)?
        .is_empty()
    {
        SyncMode::Initial
    } else {
        SyncMode::Incremental
    };
    let settings = store
        .app_setting("source-settings")
        .map_err(settings_error)?
        .map(|value| serde_json::from_str::<SourceSettings>(&value))
        .transpose()
        .map_err(|_| {
            settings_error(AppError::new(
                "invalid_source_settings",
                "数据来源配置格式无效",
            ))
        })?
        .unwrap_or_default();
    let sources = Arc::new(MultiAgentSource::new(settings));
    let idle_gap_ms = store
        .app_setting("activity")
        .map_err(settings_error)?
        .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok())
        .and_then(|value| {
            value
                .get("idleGapMinutes")
                .and_then(serde_json::Value::as_u64)
        })
        .unwrap_or(30)
        .clamp(1, 240)
        * 60
        * 1000;
    let indexer = Arc::new(UsageIndexer::new(
        Arc::clone(&store),
        sources.clone(),
        pricing,
        timezone,
        idle_gap_ms,
    ));
    let query = Arc::new(UsageQuery::new(Arc::clone(&store), timezone));
    let exporter = Arc::new(UsageExporter::new(Arc::clone(&query)));
    Ok((
        RuntimeState {
            sources,
            store,
            indexer,
            query,
            price_updates: Arc::new(PriceUpdateService::default()),
            exporter,
        },
        mode,
    ))
}

fn prepare_pricing(
    store: &UsageStore,
    timezone: chrono_tz::Tz,
) -> AppResult<crate::pricing::PricingCatalog> {
    store.seed_builtin_prices()?;
    let marker = store.app_setting("builtin-pricing-revision")?;
    let expected = BUILTIN_PRICING_REVISION.to_string();
    if marker.as_deref() != Some(expected.as_str()) {
        // Pre-November 17 catalogs lacked request brackets. Schema 16 separately
        // schedules only the sessions affected by the December additions.
        if marker
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0)
            < 2_026_111_701
        {
            store.refresh_official_pricing_sources()?;
        }
        store.reprice_all(timezone)?;
        store.save_app_setting("builtin-pricing-revision", &expected)?;
    }
    store.pricing_catalog()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn locked_database_can_retry_without_losing_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = resolve_analysis_database(dir.path()).unwrap();
        let (state, _) = prepare_runtime(dir.path()).unwrap();
        state.store.save_app_setting("recovery-test", "42").unwrap();
        drop(state);
        let writer = Connection::open(path).unwrap();
        writer
            .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE")
            .unwrap();
        let err = prepare_runtime(dir.path())
            .err()
            .expect("writer holds the database");
        assert_eq!(err.stage, "打开分析数据库");
        assert_eq!(err.cause.code, "database_databasebusy_5");
        writer.execute_batch("ROLLBACK").unwrap();
        drop(writer);
        let (state, _) = prepare_runtime(dir.path()).unwrap();
        assert_eq!(
            state.store.app_setting("recovery-test").unwrap().as_deref(),
            Some("42")
        );
    }
}
