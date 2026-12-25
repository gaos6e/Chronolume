use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use walkdir::WalkDir;

use super::normalized::{Message, Snapshot, Tokens, check_cancel, cost, number, timestamp};
use super::{
    ChangeAction, ParsedRecord, SourceChange, SourceCursor, SourceKind, StreamOutcome, modified_ns,
};
use crate::error::{AppError, AppResult};

pub(super) fn databases(root: &Path) -> AppResult<Vec<PathBuf>> {
    if root.is_file() {
        return Ok(vec![root.to_path_buf()]);
    }
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if path.is_file() && name.starts_with("opencode") && name.ends_with(".db") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

fn open(path: &Path) -> AppResult<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| {
        AppError::new(
            "opencode_database_unavailable",
            "无法只读打开 OpenCode 数据库",
        )
    })?;
    connection.busy_timeout(std::time::Duration::from_secs(2))?;
    connection.pragma_update(None, "query_only", true)?;
    Ok(connection)
}

fn table_exists(connection: &Connection, table: &str) -> AppResult<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )?)
}

fn column(connection: &Connection, table: &str, name: &str, fallback: &str) -> AppResult<String> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
        [table, name],
        |row| row.get(0),
    )?;
    Ok(if exists {
        name.to_string()
    } else {
        fallback.to_string()
    })
}

fn session_tables(connection: &Connection) -> AppResult<Vec<&'static str>> {
    let mut tables = Vec::new();
    for table in ["session", "session_v2"] {
        if table_exists(connection, table)? {
            tables.push(table);
        }
    }
    if tables.is_empty() {
        return Err(AppError::new(
            "unsupported_opencode_schema",
            "不支持的 OpenCode 数据结构",
        ));
    }
    Ok(tables)
}

fn parent_column(connection: &Connection, table: &str) -> AppResult<String> {
    // New OpenCode forks leave parent_id NULL. They copy the parent's messages
    // with new IDs but original timestamps, so they need the same history cut.
    let parent = column(connection, table, "parent_id", "NULL")?;
    let fork = column(connection, table, "fork_session_id", "NULL")?;
    Ok(format!(
        "COALESCE(NULLIF({parent}, ''), NULLIF({fork}, ''))"
    ))
}

// Recent v2 builds split assistant content into session_part. Only project the
// three fields used by the tool counter. Never read tool input or result text.
fn split_tools(
    connection: &Connection,
    session: &str,
    mut visit: impl FnMut(String, String, String) -> AppResult<()>,
) -> AppResult<()> {
    let call = column(connection, "session_part", "call_id", "NULL")?;
    let mut statement = connection.prepare(&format!(
        "SELECT message_id,
                COALESCE(NULLIF({call}, ''), NULLIF(json_extract(data, '$.id'), ''),
                         'split:' || message_id || ':' || ordinal),
                json_extract(data, '$.name')
         FROM session_part
         WHERE session_id=?1 AND type='tool'
         ORDER BY message_id, ordinal"
    ))?;
    let mut rows = statement.query([session])?;
    while let Some(row) = rows.next()? {
        if let Some(name) = row.get::<_, Option<String>>(2)? {
            visit(row.get(0)?, row.get(1)?, name)?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Discovery {
    bytes: u64,
    stamp: u128,
    fingerprint: String,
}

pub(super) fn discover(root: &Path) -> AppResult<Vec<SourceChange>> {
    let mut sessions: BTreeMap<String, Discovery> = BTreeMap::new();
    for path in databases(root)? {
        let mut db = open(&path)?;
        let connection = db.transaction()?;
        let mut sources = Vec::new();
        for table in ["message", "part", "session_message", "session_part"] {
            if !table_exists(&connection, table)? {
                continue;
            }
            let created = column(&connection, table, "time_created", "0")?;
            let time = column(&connection, table, "time_updated", &created)?;
            let sql = format!(
                "SELECT COUNT(*), COALESCE(SUM(length(data)), 0), COALESCE(MAX({time}), 0)
                 FROM {table} WHERE session_id=?1"
            );
            sources.push((table, connection.prepare(&sql)?));
        }
        for session_table in session_tables(&connection)? {
            let parent = parent_column(&connection, session_table)?;
            let archive = column(&connection, session_table, "time_archived", "NULL")?;
            let mut statement = connection.prepare(&format!(
                "SELECT id, directory, time_created, time_updated, {parent}, {archive} FROM {session_table}"
            ))?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                ))
            })?;
            for row in rows {
                let (id, directory, created, updated, parent, archive) = row?;
                let discovery = sessions.entry(id.clone()).or_default();
                discovery.fingerprint.push_str(
                    &json!([
                        path.file_name().and_then(|s| s.to_str()),
                        session_table,
                        directory,
                        created,
                        updated,
                        parent,
                        archive
                    ])
                    .to_string(),
                );
                discovery.stamp = discovery.stamp.max(updated.max(0) as u128);
                for (table, statement) in &mut sources {
                    let (count, size, updated): (i64, i64, i64) = statement
                        .query_row([&id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                    discovery.bytes += size.max(0) as u64;
                    discovery
                        .fingerprint
                        .push_str(&format!("{table}:{count}:{size}:{updated};"));
                    if *table != "session_part" || count == 0 {
                        continue;
                    }
                    // The envelope timestamp can stay fixed when only a tool
                    // changes. Fingerprint the projected calls, even for edits
                    // with the same byte count and unchanged time_updated.
                    let mut hash = blake3::Hasher::new();
                    split_tools(&connection, &id, |message, call, name| {
                        hash.update(json!([message, call, name]).to_string().as_bytes());
                        Ok(())
                    })?;
                    discovery.fingerprint.push_str(&hash.finalize().to_hex());
                }
            }
        }
    }
    let legacy = legacy_root(root);
    let message_root = legacy.join("storage/message");
    if message_root.is_dir() {
        for entry in fs::read_dir(&message_root)? {
            let path = entry?.path();
            if !path.is_dir() {
                continue;
            }
            let Some(id) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let discovery = sessions.entry(id.into()).or_default();
            for path in json_files(&path)? {
                add_file(discovery, &path)?;
                if let Some(message) = path.file_stem() {
                    for part in json_files(&legacy.join("storage/part").join(message))? {
                        add_file(discovery, &part)?;
                    }
                }
            }
        }
    }
    for path in json_files(&legacy.join("storage/session"))? {
        if let Some(id) = path.file_stem().and_then(|s| s.to_str()) {
            if let Some(discovery) = sessions.get_mut(id) {
                add_file(discovery, &path)?;
            }
        }
    }
    Ok(sessions
        .into_iter()
        .map(|(id, discovery)| SourceChange {
            source_key: format!("opencode:{id}"),
            session_id: Some(format!("opencode:{id}")),
            path: root.to_path_buf(),
            relative_path: format!("sessions/{id}"),
            kind: SourceKind::Session,
            action: ChangeAction::Replay,
            file_size: discovery.bytes,
            mtime_ns: discovery.stamp,
            prefix_hash: blake3::hash(discovery.fingerprint.as_bytes())
                .to_hex()
                .to_string(),
            cursor: SourceCursor::default(),
        })
        .collect())
}

fn add_file(discovery: &mut Discovery, path: &Path) -> AppResult<()> {
    let metadata = fs::metadata(path)?;
    discovery.bytes += metadata.len();
    discovery.stamp = discovery.stamp.max(modified_ns(&metadata));
    discovery.fingerprint.push_str(&format!(
        "{}:{}:{};",
        path.file_name().unwrap_or_default().to_string_lossy(),
        metadata.len(),
        modified_ns(&metadata)
    ));
    Ok(())
}

fn legacy_root(root: &Path) -> PathBuf {
    if root.is_file() {
        root.parent().unwrap_or(root).to_path_buf()
    } else {
        root.to_path_buf()
    }
}

fn json_files(root: &Path) -> AppResult<Vec<PathBuf>> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|_| AppError::filesystem())?;
        if entry.file_type().is_file()
            && entry.path().extension().and_then(|s| s.to_str()) == Some("json")
        {
            paths.push(entry.into_path());
        }
    }
    paths.sort();
    Ok(paths)
}

fn message(id: String, data: &Value, fallback: Option<i64>) -> Option<Message> {
    let time = timestamp(data.pointer("/time/created")).or(fallback)?;
    let model = [
        "/modelID",
        "/modelId",
        "/model/id",
        "/model/modelID",
        "/model/modelId",
    ]
    .iter()
    .filter_map(|pointer| data.pointer(pointer).and_then(Value::as_str))
    .find(|model| super::normalized::recorded_model(model))
    .unwrap_or("unknown")
    .to_string();
    let provider = [
        "/providerID",
        "/providerId",
        "/model/providerID",
        "/model/providerId",
    ]
    .iter()
    .filter_map(|pointer| data.pointer(pointer).and_then(Value::as_str))
    .find(|provider| super::normalized::recorded_model(provider))
    .unwrap_or("unknown")
    .trim()
    .to_ascii_lowercase();
    let tokens = data.get("tokens").filter(|v| v.is_object()).map(|tokens| {
        let output = number(tokens.get("output"));
        let reasoning = number(tokens.get("reasoning"));
        // OpenCode separates generated reasoning from text output. An explicit total
        // takes precedence where a provider already includes reasoning in output.
        let fresh = number(tokens.get("input"));
        let cached = number(tokens.pointer("/cache/read"));
        let write = number(tokens.pointer("/cache/write"));
        let known = fresh
            .saturating_add(cached)
            .saturating_add(write)
            .saturating_add(output);
        let reported_total = number(tokens.get("total"));
        let extra = if reported_total > 0 {
            reported_total.saturating_sub(known).min(reasoning)
        } else {
            reasoning
        };
        Tokens {
            fresh,
            cached,
            write,
            write_1h: 0,
            output: output.saturating_add(extra),
            reasoning,
        }
    });
    let completed = timestamp(data.pointer("/time/completed"));
    Some(Message {
        id,
        timestamp: time,
        provider,
        model,
        tokens,
        reported_cost: cost(data.get("cost")),
        tools: BTreeMap::new(),
        response: timestamp(data.pointer("/time/streamed"))
            .filter(|end| completed.is_none_or(|completed| *end <= completed))
            .and_then(|end| super::ResponseTiming::new(time, end, false)),
        interval: completed.filter(|end| *end >= time).map(|end| (time, end)),
    })
}

pub(super) fn stream(
    change: &SourceChange,
    sink: &mut dyn FnMut(ParsedRecord) -> AppResult<()>,
    cancel: &AtomicBool,
) -> AppResult<StreamOutcome> {
    let id = change
        .session_id
        .as_deref()
        .and_then(|id| id.strip_prefix("opencode:"))
        .unwrap_or("");
    let mut snapshot = Snapshot::default();
    let legacy = legacy_root(&change.path);
    for path in json_files(&legacy.join("storage/session"))? {
        if path.file_stem().and_then(|s| s.to_str()) != Some(id) {
            continue;
        }
        let data: Value = serde_json::from_slice(&fs::read(path)?)
            .map_err(|_| AppError::new("opencode_invalid_metadata", "OpenCode 元数据格式无效"))?;
        snapshot.cwd = data
            .get("directory")
            .and_then(Value::as_str)
            .map(str::to_string);
        snapshot.parent = data
            .get("parentID")
            .and_then(Value::as_str)
            .map(|id| format!("opencode:{id}"));
        snapshot.created = timestamp(data.pointer("/time/created"));
        snapshot.archived = data.pointer("/time/archived").is_some_and(|v| !v.is_null());
    }
    for path in json_files(&legacy.join("storage/message").join(id))? {
        check_cancel(cancel)?;
        let bytes = fs::read(&path)?;
        snapshot.bytes_read += bytes.len() as u64;
        let data: Value = match serde_json::from_slice(&bytes) {
            Ok(data) => data,
            Err(_) => {
                snapshot.parse_failures += 1;
                continue;
            }
        };
        if data.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let message_id = data
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| {
                path.file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            });
        if let Some(mut message) = message(message_id.clone(), &data, None) {
            for part in json_files(&legacy.join("storage/part").join(&message_id))? {
                let bytes = fs::read(part)?;
                snapshot.bytes_read += bytes.len() as u64;
                if let Ok(data) = serde_json::from_slice::<Value>(&bytes) {
                    if data.get("type").and_then(Value::as_str) == Some("tool") {
                        if let Some(name) = data.get("tool").and_then(Value::as_str) {
                            let key = data
                                .get("callID")
                                .or_else(|| data.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or(name);
                            message.tools.insert(key.into(), name.into());
                        }
                    }
                } else {
                    snapshot.parse_failures += 1;
                }
            }
            snapshot.insert(message);
        }
    }
    for path in databases(&change.path)? {
        check_cancel(cancel)?;
        let mut db = open(&path)?;
        // Tool rows and their owning messages must come from the same WAL snapshot.
        let connection = db.transaction()?;
        for session_table in session_tables(&connection)? {
            let parent = parent_column(&connection, session_table)?;
            let archive = column(&connection, session_table, "time_archived", "NULL")?;
            let sql = format!(
                "SELECT directory, time_created, {parent}, {archive} FROM {session_table} WHERE id=?1"
            );
            let metadata = connection
                .query_row(&sql, [id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                })
                .optional()?;
            if let Some((directory, created, parent, archive)) = metadata {
                snapshot.cwd = Some(directory);
                snapshot.created = Some(created);
                snapshot.parent = parent.map(|id| format!("opencode:{id}"));
                snapshot.archived = archive.is_some();
            }
        }
        for table in ["message", "session_message"] {
            if !table_exists(&connection, table)? {
                continue;
            }
            let role = if table == "session_message" {
                "type"
            } else {
                "json_extract(data, '$.role')"
            };
            // Extract the whitelist in SQLite. Conversation text and tool inputs never
            // leave the source database, including for the embedded v2 tool parts.
            let sql = format!(
                "SELECT id, time_created, json_object(
                    'modelID', json_extract(data,'$.modelID'), 'modelId', json_extract(data,'$.modelId'),
                    'providerID', json_extract(data,'$.providerID'), 'providerId', json_extract(data,'$.providerId'),
                    'model', json_extract(data,'$.model'), 'tokens', json_extract(data,'$.tokens'),
                    'time', json_extract(data,'$.time'), 'cost', json_extract(data,'$.cost'))
                 FROM {table} WHERE session_id=?1 AND json_valid(data) AND {role}='assistant'"
            );
            let mut statement = connection.prepare(&sql)?;
            let rows = statement.query_map([id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                check_cancel(cancel)?;
                let (message_id, created, data) = row?;
                snapshot.bytes_read += data.len() as u64;
                let data: Value = serde_json::from_str(&data).map_err(|_| AppError::database())?;
                if let Some(message) = message(message_id.clone(), &data, Some(created)) {
                    snapshot.messages.insert(message_id, message);
                }
            }
            if table == "session_message" {
                for content in ["content", "parts"] {
                    let sql = format!(
                        "SELECT m.id, json_extract(p.value, '$.id'), json_extract(p.value, '$.name')
                         FROM session_message m, json_each(m.data, '$.{content}') p
                         WHERE m.session_id=?1 AND m.type='assistant' AND p.type='object'
                           AND json_extract(p.value,'$.type')='tool'"
                    );
                    let mut statement = connection.prepare(&sql)?;
                    let rows = statement.query_map([id], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    })?;
                    for row in rows {
                        let (message, key, name) = row?;
                        if let (Some(message), Some(name)) =
                            (snapshot.messages.get_mut(&message), name)
                        {
                            message
                                .tools
                                .insert(key.unwrap_or_else(|| name.clone()), name);
                        }
                    }
                }
            }
        }
        if table_exists(&connection, "part")? {
            let mut statement = connection.prepare("SELECT message_id, id, json_extract(data,'$.callID'), json_extract(data,'$.tool') FROM part WHERE session_id=?1 AND json_valid(data) AND json_extract(data,'$.type')='tool'")?;
            let rows = statement.query_map([id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?;
            for row in rows {
                let (message, part, call, name) = row?;
                if let (Some(message), Some(name)) = (snapshot.messages.get_mut(&message), name) {
                    message.tools.insert(call.unwrap_or(part), name);
                }
            }
        }
        if table_exists(&connection, "session_part")? {
            split_tools(&connection, id, |message, call, name| {
                check_cancel(cancel)?;
                if let Some(message) = snapshot.messages.get_mut(&message) {
                    // Mixed databases can retain the same id in inline content.
                    message.tools.insert(call, name);
                }
                Ok(())
            })?;
        }
    }
    // Forks copy the parent's transcript. The child's own work starts at creation.
    if snapshot.parent.is_some() {
        if let Some(created) = snapshot.created {
            snapshot
                .messages
                .retain(|_, message| message.timestamp >= created);
        }
    }
    snapshot.emit(change, sink, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v2_database(root: &Path) -> Connection {
        let db = Connection::open(root.join("opencode.db")).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE session_v2(id TEXT PRIMARY KEY, directory TEXT, parent_id TEXT,
                 fork_session_id TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
                 time_created INTEGER, time_updated INTEGER, data TEXT);
             CREATE TABLE session_part(message_id TEXT, session_id TEXT, ordinal INTEGER,
                 type TEXT, call_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT,
                 PRIMARY KEY(message_id, ordinal));
             INSERT INTO session_v2 VALUES ('current', 'C:/project', NULL, NULL, 100, 300);",
        )
        .unwrap();
        db
    }

    fn records(change: &SourceChange) -> Vec<ParsedRecord> {
        let mut records = Vec::new();
        stream(
            change,
            &mut |record| {
                records.push(record);
                Ok(())
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        records
    }

    fn tool_names(records: &[ParsedRecord]) -> Vec<&str> {
        records
            .iter()
            .filter_map(|record| match record {
                ParsedRecord::Tool(tool) => Some(tool.tool_name.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn opencode_split_tools_merge_by_call_and_detect_equal_size_wal_edits() {
        let root = tempfile::tempdir().unwrap();
        let db = v2_database(root.path());
        db.execute_batch(
            r#"INSERT INTO session_message VALUES ('msg', 'current', 'assistant', 150, 300,
               '{"modelId":"claude-sonnet-4-6","providerId":"Anthropic",
                 "tokens":{"input":10,"cache":{"read":6,"write":2},"output":4,"reasoning":1,"total":22},
                 "content":[{"type":"tool","id":"a","name":"read","input":"private-text"}]}');
               INSERT INTO session_part VALUES
                 ('msg','current',0,'tool','a',150,300,'{"type":"tool","id":"a","name":"edit","state":{"output":"private-text"}}'),
                 ('msg','current',1,'tool',NULL,150,300,'{"type":"tool","id":"b","name":"read"}'),
                 ('msg','current',2,'text',NULL,150,300,'{"type":"text","text":"private-text"}');"#,
        )
        .unwrap();
        let discover_one = || discover(root.path()).unwrap().pop().unwrap();
        let first = discover_one();
        assert_eq!(first.prefix_hash, discover_one().prefix_hash);
        let initial = records(&first);
        assert!(!format!("{initial:?}").contains("private-text"));
        assert_eq!(tool_names(&initial), ["edit", "read"]);
        let usages: Vec<_> = initial
            .iter()
            .filter_map(|record| match record {
                ParsedRecord::Usage(usage) => Some(usage),
                _ => None,
            })
            .collect();
        assert_eq!(usages.len(), 1);
        let usage = usages[0];
        assert_eq!(usage.model_raw, "claude-sonnet-4-6");
        assert_eq!(usage.model_provider, "anthropic");
        assert_eq!(
            (usage.input_tokens, usage.output_tokens, usage.total_tokens),
            (18, 4, 22)
        );

        db.execute(
            "UPDATE session_part SET data=replace(data,'read','edit') WHERE ordinal=1",
            [],
        )
        .unwrap();
        let edited = discover_one();
        assert_eq!(first.file_size, edited.file_size);
        assert_eq!(first.mtime_ns, edited.mtime_ns);
        assert_ne!(first.prefix_hash, edited.prefix_hash);
        assert_eq!(tool_names(&records(&edited)), ["edit", "edit"]);
        db.execute("DELETE FROM session_part WHERE ordinal=1", [])
            .unwrap();
        let removed = discover_one();
        assert_ne!(edited.prefix_hash, removed.prefix_hash);
        assert_eq!(tool_names(&records(&removed)), ["edit"]);
    }

    #[test]
    fn opencode_v2_fork_ignores_copied_parent_messages_and_parts() {
        let root = tempfile::tempdir().unwrap();
        let db = v2_database(root.path());
        db.execute_batch(
            r#"UPDATE session_v2 SET fork_session_id='original';
               INSERT INTO session_message VALUES
                 ('copy','current','assistant',50,80,'{"tokens":{"input":900,"output":20}}'),
                 ('new','current','assistant',100,200,'{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":10,"output":3}}');
               INSERT INTO session_part VALUES
                 ('copy','current',0,'tool','old',50,80,'{"type":"tool","id":"old","name":"edit"}'),
                 ('new','current',0,'tool','new',100,200,'{"type":"tool","id":"new","name":"read"}');"#,
        )
        .unwrap();
        let change = discover(root.path()).unwrap().pop().unwrap();
        let parsed = records(&change);
        assert!(parsed.iter().any(|record| matches!(record,
            ParsedRecord::SessionAttributes { parent_session_id: Some(parent), .. }
                if parent == "opencode:original"
        )));
        let totals: Vec<_> = parsed
            .iter()
            .filter_map(|record| match record {
                ParsedRecord::Usage(usage) => Some(usage.total_tokens),
                _ => None,
            })
            .collect();
        assert_eq!(totals, [13]);
        assert_eq!(tool_names(&parsed), ["read"]);
    }
}
