//! Offline validation harness. Only use an isolated SQLite backup with a .copy.sqlite3 suffix.
use chronolume_lib::{
    indexer::{SyncMode, UsageIndexer, system_timezone},
    pricing::BUILTIN_PRICING_REVISION,
    query::{ListQuery, UsageFilters, UsageQuery},
    source::{
        ChangeAction, CodexSource, FsCodexSource,
        agents::{MultiAgentSource, SourceSettings},
    },
    store::UsageStore,
};
use std::{
    env, fs,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let db = fs::canonicalize(PathBuf::from(args.next().ok_or("missing database copy")?))?;
    if !db.is_file() || !db.to_string_lossy().ends_with(".copy.sqlite3") {
        return Err("expected a .copy.sqlite3 backup".into());
    }
    let tz = system_timezone();
    let store = Arc::new(UsageStore::open(&db)?);
    let settings: SourceSettings = serde_json::from_str(
        &store
            .app_setting("source-settings")?
            .unwrap_or_else(|| "{}".into()),
    )?;
    let gap = store
        .app_setting("activity")?
        .and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok())
        .and_then(|v| v.get("idleGapMinutes")?.as_u64())
        .unwrap_or(30)
        .clamp(1, 240)
        * 60_000;
    println!("timezone {tz}, idle gap {gap} ms");
    while let Some(mode) = args.next() {
        match mode.as_str() {
            "prices" => {
                store.seed_builtin_prices()?;
                let result = store.reprice_all(tz)?;
                store.save_app_setting(
                    "builtin-pricing-revision",
                    &BUILTIN_PRICING_REVISION.to_string(),
                )?;
                println!("{}", serde_json::to_string(&result)?);
            }
            "model" => {
                let search = args.next().ok_or("missing model name")?;
                let request: ListQuery = serde_json::from_value(serde_json::json!({
                    "filters": {"range": {"preset": "all"}, "archived": "all"},
                    "search": search,
                }))?;
                let models = UsageQuery::new(store.clone(), tz).models(&request)?;
                println!("{}", serde_json::to_string(&models)?);
            }
            "dashboard" => {
                let query = UsageQuery::new(store.clone(), tz);
                for preset in ["all", "last30_days"] {
                    let filters: UsageFilters = serde_json::from_value(
                        serde_json::json!({"range":{"preset":preset},"archived":"all"}),
                    )?;
                    let snapshot = query.dashboard(&filters)?;
                    println!("{preset} {}", serde_json::to_string(&snapshot.hero)?);
                }
            }
            "sync" => {
                let source = Arc::new(MultiAgentSource::new(settings.clone()));
                let indexer =
                    UsageIndexer::new(store.clone(), source, store.pricing_catalog()?, tz, gap);
                let status = indexer.sync(SyncMode::Incremental)?;
                println!("{}", serde_json::to_string(&status)?);
                if status.file_errors > 0 || status.parse_failures > 0 {
                    return Err("sync diagnostics require review".into());
                }
            }
            "overlay" => {
                let root = PathBuf::from(args.next().ok_or("missing supplemental rollout root")?);
                let source = FsCodexSource::new(root);
                let changes = source.plan(&store.source_checkpoints()?)?;
                let pricing = store.pricing_catalog()?;
                let mut processed = 0;
                for change in changes.changes {
                    if change.action() == ChangeAction::Missing
                        || !change.source_key().starts_with("jsonl:")
                    {
                        continue;
                    }
                    let result = store.apply_source_change(
                        &source,
                        &change,
                        &pricing,
                        tz,
                        gap,
                        &AtomicBool::new(false),
                    )?;
                    if result.parse_failures > 0
                        || result.incomplete_tail
                        || result.cancelled
                        || result.displaced_session_id.is_some()
                    {
                        return Err("unsafe or incomplete overlay".into());
                    }
                    processed += 1;
                }
                println!("overlay files {processed}");
            }
            "refresh" => {
                let ids = fs::read_to_string(args.next().ok_or("missing verified session list")?)?;
                for id in ids.lines() {
                    store.rebuild_session_derived(id, tz, 0)?;
                }
                println!("refreshed {} sessions", ids.lines().count());
            }
            _ => return Err("unknown action".into()),
        }
    }
    if !store.integrity_check()? {
        return Err("failed database integrity check".into());
    }
    Ok(())
}
