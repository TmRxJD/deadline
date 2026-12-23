use crate::forecast::replay;
use crate::planning::Graph;
use crate::{budget, invalid, telemetry, Assignment, Plan, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const SCHEMA: u32 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Stamp {
    pub wall_unix_ms: u64,
    pub elapsed_ms: u64,
    /// Projection frontier used to avoid crediting a wall interval twice after a rollback.
    pub wall_high_water_unix_ms: u64,
    pub bridge: bool,
}

/// A clock anchored when an observer starts. Monotonic time is process-local.
pub trait Clock {
    fn anchor_wall_unix_ms(&self) -> u64;
    fn wall_unix_ms(&self) -> u64;
    fn monotonic_ms(&self) -> u64;
}

pub struct SystemClock {
    wall_anchor_ms: u64,
    monotonic_anchor: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            wall_anchor_ms: system_wall_ms(),
            monotonic_anchor: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn anchor_wall_unix_ms(&self) -> u64 {
        self.wall_anchor_ms
    }

    fn wall_unix_ms(&self) -> u64 {
        system_wall_ms()
    }

    fn monotonic_ms(&self) -> u64 {
        self.monotonic_anchor
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    }
}

fn system_wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub seq: u64,
    pub stamp: Stamp,
    pub event: Event,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    Started {
        task_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reservation: Option<String>,
    },
    Estimate {
        task_id: String,
        remaining_ms: u64,
        evidence: String,
    },
    Assignment {
        task_id: String,
        assignment: Assignment,
        reason: String,
    },
    Milestone {
        task_id: String,
        milestone_id: String,
        evidence: String,
    },
    Attempt {
        task_id: String,
        check: String,
        input: String,
        outcome: AttemptOutcome,
        changed: bool,
        evidence: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reservation: Option<String>,
    },
    Blocked {
        task_id: String,
        hard: bool,
        evidence: String,
    },
    Resumed {
        task_id: String,
        evidence: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reservation: Option<String>,
    },
    Finished {
        task_id: String,
        evidence: String,
    },
    Telemetry {
        receipt: telemetry::Receipt,
    },
    Budget {
        transaction: budget::Transaction,
    },
}

impl Event {
    pub(crate) fn task_id(&self) -> Option<&str> {
        match self {
            Self::Started { task_id, .. }
            | Self::Estimate { task_id, .. }
            | Self::Assignment { task_id, .. }
            | Self::Milestone { task_id, .. }
            | Self::Attempt { task_id, .. }
            | Self::Blocked { task_id, .. }
            | Self::Resumed { task_id, .. }
            | Self::Finished { task_id, .. } => Some(task_id),
            Self::Telemetry { .. } | Self::Budget { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    Passed,
    Failed,
    Interrupted,
}

#[derive(Clone, Debug)]
pub struct Journal {
    pub plan: Plan,
    pub opened: Stamp,
    pub entries: Vec<Entry>,
}

impl Journal {
    pub fn last_stamp(&self) -> Stamp {
        self.entries.last().map_or(self.opened, |entry| entry.stamp)
    }

    /// Estimate time since the last stored event with a wall-clock bridge.
    /// Use the clock's monotonic duration for time spent in the current process.
    pub fn reading(&self, clock: &dyn Clock) -> Stamp {
        let last = self.last_stamp();
        let anchor = clock.anchor_wall_unix_ms();
        let wall = clock.wall_unix_ms();
        let monotonic = clock.monotonic_ms();
        let offline_ms = anchor.saturating_sub(last.wall_high_water_unix_ms);
        Stamp {
            wall_unix_ms: wall,
            elapsed_ms: last
                .elapsed_ms
                .saturating_add(offline_ms)
                .saturating_add(monotonic),
            wall_high_water_unix_ms: last
                .wall_high_water_unix_ms
                .max(anchor)
                .saturating_add(monotonic)
                .max(wall),
            bridge: offline_ms > 0,
        }
    }
}

pub fn system_reading(journal: &Journal) -> Stamp {
    journal.reading(&SystemClock::new())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Header {
    schema: u32,
    opened: Stamp,
    plan: Plan,
}

/// Create a fresh journal using an atomic create-new open. Existing files are preserved.
pub fn create(path: &Path, plan: Plan, clock: &dyn Clock) -> Result<()> {
    Graph::new(&plan)?;
    if let Some(policy) = &plan.budget {
        budget::evaluate_with_telemetry(policy, []).map_err(invalid)?;
    }
    let wall = clock.wall_unix_ms();
    let header = Header {
        schema: SCHEMA,
        opened: Stamp {
            wall_unix_ms: wall,
            elapsed_ms: 0,
            wall_high_water_unix_ms: wall,
            bridge: false,
        },
        plan,
    };
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.lock()?;
    write_line(&mut file, &header)
}

/// Read a consistent snapshot. A crash may leave a partial final event,
/// which is ignored until the next successful append repairs the tail.
pub fn load(path: &Path) -> Result<Journal> {
    let file = File::open(path)?;
    file.lock_shared()?;
    let (journal, _) = read_journal(&file)?;
    let graph = Graph::new(&journal.plan)?;
    replay(&journal, &graph)?;
    Ok(journal)
}

/// Validate and append one event with an exclusive OS lock and a synchronous flush.
pub fn record(path: &Path, event: Event, clock: &dyn Clock) -> Result<Entry> {
    record_with(path, event, |journal| journal.reading(clock))
}

/// Sample the clock once the exclusive writer lock is held.
pub fn record_system(path: &Path, event: Event) -> Result<Entry> {
    record_with(path, event, system_reading)
}

fn record_with(path: &Path, event: Event, stamp: impl FnOnce(&Journal) -> Stamp) -> Result<Entry> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    file.lock()?;
    let (mut journal, last_complete_byte) = read_journal(&file)?;
    let entry = Entry {
        seq: journal.entries.last().map_or(Ok(1), |entry| {
            entry
                .seq
                .checked_add(1)
                .ok_or_else(|| invalid("journal sequence exhausted"))
        })?,
        stamp: stamp(&journal),
        event,
    };
    journal.entries.push(entry);
    let graph = Graph::new(&journal.plan)?;
    replay(&journal, &graph)?;
    let entry = journal
        .entries
        .last()
        .ok_or_else(|| invalid("journal append lost its entry"))?;
    let entry_bytes = line_bytes(entry)?;
    if file.metadata()?.len() != last_complete_byte {
        file.set_len(last_complete_byte)?;
    }
    file.seek(SeekFrom::Start(last_complete_byte))?;
    file.write_all(&entry_bytes)?;
    file.sync_all()?;
    Ok(entry.clone())
}

fn read_journal(file: &File) -> Result<(Journal, u64)> {
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let first_len = reader.read_until(b'\n', &mut line)?;
    if !line.ends_with(b"\n") {
        return Err(invalid("journal header is missing or incomplete"));
    }
    let header: Header = serde_json::from_slice(&line)
        .map_err(|error| invalid(format!("invalid journal header: {error}")))?;
    if header.schema != SCHEMA {
        return Err(invalid(format!(
            "unsupported journal schema {}",
            header.schema
        )));
    }
    if header.opened.elapsed_ms != 0
        || header.opened.bridge
        || header.opened.wall_high_water_unix_ms != header.opened.wall_unix_ms
    {
        return Err(invalid("invalid initial elapsed clock"));
    }
    let mut complete_bytes = first_len as u64;
    let mut entries: Vec<Entry> = Vec::new();
    let mut previous = header.opened;
    loop {
        line.clear();
        let count = reader.read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            break;
        }
        let expected = entries.len() as u64 + 1;
        let entry: Entry = serde_json::from_slice(&line)
            .map_err(|error| invalid(format!("invalid journal entry {expected}: {error}")))?;
        if entry.seq != expected
            || entry.stamp.elapsed_ms < previous.elapsed_ms
            || entry.stamp.wall_high_water_unix_ms < previous.wall_high_water_unix_ms
            || entry.stamp.wall_high_water_unix_ms < entry.stamp.wall_unix_ms
        {
            return Err(invalid(format!(
                "invalid sequence or elapsed clock at entry {expected}"
            )));
        }
        previous = entry.stamp;
        entries.push(entry);
        complete_bytes += count as u64;
    }
    Ok((
        Journal {
            plan: header.plan,
            opened: header.opened,
            entries,
        },
        complete_bytes,
    ))
}

fn line_bytes(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_line(file: &mut File, value: &impl Serialize) -> Result<()> {
    file.write_all(&line_bytes(value)?)?;
    file.sync_all()?;
    Ok(())
}
