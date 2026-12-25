//! Timing projections of the client's CortexStepMetadata and CortexStepGeneratorMetadata.
//! Prost skips every other field, including prompt text, tool arguments and model responses.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use prost::Message;
use rusqlite::{Connection, types::ValueRef};

use super::{Snapshot, check_cancel, modified_ns, open_readonly};
use crate::error::AppResult;
use crate::source::FirstTokenLatency;
use crate::source::user_wait::{TimeInterval, merge_intervals, subtract_intervals};

// SQLite may recycle a live WAL without changing its size. The first 48 bytes
// of its shared-memory index identify the committed frames (excluding reader marks).
pub(super) fn fingerprint(path: &Path, hash: &mut blake3::Hasher) -> AppResult<()> {
    // Replay existing native timing once when the accounting for user waits changes.
    hash.update(b"antigravity-timing-v2");
    for file in [path.to_owned(), path.with_extension("db-wal")] {
        match fs::metadata(&file) {
            Ok(meta) => {
                hash.update(file.as_os_str().as_encoded_bytes());
                hash.update(&meta.len().to_le_bytes());
                hash.update(&modified_ns(&meta).to_le_bytes());
                if file != path && meta.len() > 0 {
                    let shm = file.with_extension("db-shm");
                    if shm.try_exists()? {
                        let mut header = Vec::new();
                        File::open(shm)?.take(48).read_to_end(&mut header)?;
                        hash.update(&header);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

// Timestamp and Duration share this wire layout. Only nonnegative values
// within their respective protobuf ranges enter the analytics database.
#[derive(Clone, Message)]
struct Time {
    #[prost(int64, tag = "1")]
    seconds: i64,
    #[prost(int32, tag = "2")]
    nanos: i32,
}
impl Time {
    fn millis(&self, max_seconds: i64) -> Option<i64> {
        ((0..=max_seconds).contains(&self.seconds) && (0..1_000_000_000).contains(&self.nanos))
            .then(|| self.seconds * 1000 + i64::from(self.nanos) / 1_000_000)
    }
}

#[derive(Clone, Message)]
struct ToolCall {
    #[prost(string, tag = "2")]
    name: String,
}
#[derive(Clone, Message)]
struct StepTiming {
    #[prost(message, optional, tag = "1")]
    created: Option<Time>,
    #[prost(message, optional, tag = "4")]
    tool_call: Option<ToolCall>,
    #[prost(message, optional, tag = "7")]
    finished_generating: Option<Time>,
    #[prost(message, optional, tag = "8")]
    completed: Option<Time>,
    #[prost(message, optional, tag = "32")]
    started: Option<Time>,
}

#[derive(Clone, Message)]
struct Generation {
    #[prost(message, optional, tag = "1")]
    chat_model: Option<ChatModel>,
    #[prost(uint32, repeated, tag = "2")]
    step_indices: Vec<u32>,
}
#[derive(Clone, Message)]
struct ChatModel {
    #[prost(message, optional, tag = "11")]
    time_to_first_token: Option<Time>,
}

#[derive(Default)]
pub(super) struct Ledger {
    steps: BTreeMap<u64, StepTiming>,
    generations: BTreeMap<u64, Generation>,
}

fn load_rows<M: Message + Default>(
    db: &Connection,
    table: &str,
    column: &str,
    records: &mut BTreeMap<u64, M>,
    snapshot: &mut Snapshot,
    cancel: &AtomicBool,
) -> AppResult<()> {
    let supported: bool = db.query_row(
        "SELECT COUNT(*) = 2 FROM pragma_table_info(?1) WHERE name IN ('idx', ?2)",
        [table, column],
        |r| r.get(0),
    )?;
    if !supported {
        return Ok(());
    }
    let mut statement = db.prepare(&format!("SELECT idx, {column} FROM {table}"))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        check_cancel(cancel)?;
        let index = u64::from(row.get::<_, u32>(0)?);
        let blob = row.get_ref(1)?;
        if let ValueRef::Blob(bytes) = blob {
            snapshot.bytes_read += bytes.len() as u64;
            if let Ok(record) = M::decode(bytes) {
                records.insert(index, record);
                continue;
            }
        } else if blob == ValueRef::Null {
            continue;
        }
        snapshot.parse_failures += 1;
    }
    Ok(())
}

const LAST_TIMESTAMP_SECOND: i64 = 253_402_300_799;
fn timestamp(value: &Option<Time>) -> Option<i64> {
    value.as_ref()?.millis(LAST_TIMESTAMP_SECOND)
}

impl Ledger {
    pub(super) fn read(
        &mut self,
        path: &Path,
        snapshot: &mut Snapshot,
        cancel: &AtomicBool,
    ) -> AppResult<()> {
        let mut db = open_readonly(path)?;
        let tx = db.transaction()?;
        load_rows(&tx, "steps", "metadata", &mut self.steps, snapshot, cancel)?;
        load_rows(
            &tx,
            "gen_metadata",
            "data",
            &mut self.generations,
            snapshot,
            cancel,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn apply(
        self,
        id: &str,
        planners: &BTreeMap<u64, Option<u64>>,
        snapshot: &mut Snapshot,
    ) -> Vec<FirstTokenLatency> {
        let mut intervals = Vec::new();
        let mut question_waits = Vec::new();
        let mut mismatched = BTreeSet::new();
        for (&index, &output) in planners {
            let Some(step) = self.steps.get(&index) else {
                continue;
            };
            let Some(start) = timestamp(&step.created) else {
                continue;
            };
            let key = format!("{id}:{index}");
            // Transcripts usually truncate their timestamp to whole seconds.
            let Some(message) = snapshot.messages.get_mut(&key) else {
                continue;
            };
            if start / 1000 != message.timestamp / 1000 || step.tool_call.is_some() {
                mismatched.insert(index);
                continue;
            }
            let finished = timestamp(&step.finished_generating);
            let completed = timestamp(&step.completed);
            let end = finished.or(completed);
            if let Some(end) = end.filter(|&end| end > start) {
                // Tool spans below are for activity only. A completion timestamp
                // without a generation end cannot isolate the model response.
                if finished.is_some() && completed.is_none_or(|completed| end <= completed) {
                    message.response = crate::source::ResponseTiming::new(start, end, false);
                }
                intervals.push((start, end, index));
                snapshot.timing.entry(key).or_default().timed_output_tokens = output;
            }
        }
        let mut samples = Vec::new();
        for (generation_id, generation) in self.generations {
            let mut owners = generation
                .step_indices
                .iter()
                .map(|&v| u64::from(v))
                .filter(|n| planners.contains_key(n) && !mismatched.contains(n));
            let Some(owner) = owners.next() else {
                continue;
            };
            if owners.any(|n| n != owner) {
                continue;
            }
            let key = format!("{id}:{owner}");
            for index in generation.step_indices {
                let Some(tool) = self.steps.get(&u64::from(index)) else {
                    continue;
                };
                let (Some(call), Some(start), Some(end)) = (
                    &tool.tool_call,
                    timestamp(&tool.started),
                    timestamp(&tool.completed),
                ) else {
                    continue;
                };
                if end <= start {
                    continue;
                }
                if call.name == "ask_question" {
                    question_waits.push((start, end, owner));
                } else {
                    intervals.push((start, end, owner));
                }
            }
            if let Some(latency_ms) = generation
                .chat_model
                .and_then(|m| m.time_to_first_token)
                .and_then(|d| d.millis(315_576_000_000))
            {
                let message = &snapshot.messages[&key];
                samples.push(FirstTokenLatency {
                    byte_offset: generation_id,
                    turn_id: Some(format!("antigravity:{id}:generation:{generation_id}")),
                    occurred_at_ms: message.timestamp,
                    model_raw: message.model.clone(),
                    model_provider: message.provider.clone(),
                    latency_ms,
                });
            }
        }
        // Attribute simultaneous work once across the whole session. Emit each
        // resulting interval alongside its planner to preserve model attribution.
        intervals.sort_unstable();
        // Give concurrent work precedence over a blocking question, even if the
        // question started first or belongs to a different model.
        let work = if question_waits.is_empty() {
            Vec::new()
        } else {
            merge_intervals(
                intervals
                    .iter()
                    .map(|&(start, end, _)| TimeInterval { start, end })
                    .collect(),
            )
        };
        let mut covered_until = i64::MIN;
        for (start, end, owner) in intervals {
            let start = start.max(covered_until);
            if end > start {
                snapshot
                    .timing
                    .entry(format!("{id}:{owner}"))
                    .or_default()
                    .intervals
                    .push((start, end));
                covered_until = end;
            }
        }
        question_waits.sort_unstable();
        let mut wait_end = i64::MIN;
        for (start, end, owner) in question_waits {
            let start = start.max(wait_end);
            if start >= end {
                continue;
            }
            wait_end = end;
            let first = work.partition_point(|span| span.end <= start);
            let waits = subtract_intervals(&[TimeInterval { start, end }], &work[first..]);
            snapshot
                .timing
                .entry(format!("{id}:{owner}"))
                .or_default()
                .user_waits
                .extend(waits);
        }
        samples
    }
}
