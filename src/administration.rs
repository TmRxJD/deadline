use crate::{load, report, system_reading, Journal, Notice, NoticeKind, Report};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const SCHEMA: &str = "deadline-admin/v1";

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Header {
    schema: String,
    journal: PathBuf,
    plan_id: String,
    opened_unix_ms: u64,
}

impl Header {
    fn new(journal_path: &Path, journal: &Journal) -> Self {
        Self {
            schema: SCHEMA.into(),
            journal: journal_path.into(),
            plan_id: journal.plan.id.clone(),
            opened_unix_ms: journal.opened.wall_unix_ms,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Issue {
    kind: String,
    task_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Route {
    Administration,
    Worker,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Proposal {
    id: String,
    sequence: u64,
    route: Route,
    kind: String,
    task_id: Option<String>,
    message: String,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Transition {
    revision: u64,
    sequence: u64,
    active: Vec<Issue>,
    proposals: Vec<Proposal>,
}

struct Queue {
    file: File,
    header: Header,
    state: Transition,
}

impl Queue {
    fn open(path: &Path, header: Header) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock()?;

        let (state, valid_bytes) = read_queue(BufReader::new(&file), &header)?;
        file.set_len(valid_bytes)?;
        file.seek(SeekFrom::Start(valid_bytes))?;
        if valid_bytes == 0 {
            append_line(&mut file, &header)?;
        }
        Ok(Self {
            file,
            header,
            state,
        })
    }

    fn observe(&mut self, journal: &Journal, report: &Report) -> Result<()> {
        if self.header.plan_id != journal.plan.id
            || self.header.opened_unix_ms != journal.opened.wall_unix_ms
        {
            return Err(invalid("journal identity changed; use a new queue"));
        }
        if report.sequence < self.state.sequence {
            return Err(invalid("journal sequence moved behind the admin queue"));
        }
        if let Some(next) = transition(
            &self.state,
            &report.notices,
            report.sequence,
            self.header.opened_unix_ms,
        ) {
            append_line(&mut self.file, &next)?;
            self.state = next;
        }
        Ok(())
    }
}

fn invalid(message: &str) -> Box<dyn Error> {
    io::Error::new(io::ErrorKind::InvalidData, message).into()
}

fn encode_line(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    Ok(line)
}

fn append_line(file: &mut File, value: &impl Serialize) -> Result<()> {
    file.write_all(&encode_line(value)?)?;
    file.sync_data()?;
    Ok(())
}

fn read_queue(mut reader: impl BufRead, expected: &Header) -> Result<(Transition, u64)> {
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line)?;
    if !line.ends_with(b"\n") {
        if encode_line(expected)?.starts_with(&line) {
            return Ok((Transition::default(), 0));
        }
        return Err(invalid(
            "admin queue header is incomplete or belongs to another journal",
        ));
    }
    let header = serde_json::from_slice::<Header>(&line)?;
    if &header != expected {
        return Err(invalid("admin queue belongs to another journal or schema"));
    }
    let mut valid_bytes = line.len() as u64;
    let mut state = Transition::default();
    loop {
        line.clear();
        reader.read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            return Ok((state, valid_bytes));
        }
        let next = serde_json::from_slice::<Transition>(&line)?;
        if next.revision.checked_sub(1) != Some(state.revision) || next.sequence < state.sequence {
            return Err(invalid(
                "admin queue revision or journal sequence is invalid",
            ));
        }
        state = next;
        valid_bytes += line.len() as u64;
    }
}

fn route(kind: &NoticeKind) -> (&'static str, Route) {
    match kind {
        NoticeKind::DeadlineInfeasible => ("deadline_infeasible", Route::Administration),
        NoticeKind::BudgetWarning => ("budget_warning", Route::Administration),
        NoticeKind::UnchangedVerification => ("unchanged_verification", Route::Administration),
        NoticeKind::MilestoneDue => ("milestone_due", Route::Administration),
        NoticeKind::ModelUnverified => ("model_unverified", Route::Administration),
        NoticeKind::Retry => ("retry", Route::Worker),
        NoticeKind::HardBlocked => ("hard_blocked", Route::Worker),
    }
}

fn transition(
    previous: &Transition,
    notices: &[Notice],
    sequence: u64,
    opened_unix_ms: u64,
) -> Option<Transition> {
    let mut current = BTreeMap::new();
    for notice in notices {
        let (kind, route) = route(&notice.kind);
        let issue = Issue {
            kind: kind.into(),
            task_id: notice.task_id.clone(),
        };
        current.entry(issue).or_insert((route, &notice.message));
    }
    let active: Vec<_> = current.keys().cloned().collect();
    if active == previous.active {
        return None;
    }
    let revision = previous.revision + 1;
    let proposals = current
        .into_iter()
        .filter(|(issue, _)| previous.active.binary_search(issue).is_err())
        .enumerate()
        .map(|(index, (issue, (route, message)))| Proposal {
            id: format!("{opened_unix_ms}:{revision}:{}", index + 1),
            sequence,
            route,
            kind: issue.kind,
            task_id: issue.task_id,
            message: message.clone(),
        })
        .collect();

    Some(Transition {
        revision,
        sequence,
        active,
        proposals,
    })
}

fn observe(queue: &mut Queue, journal: &Journal) -> Result<Option<Duration>> {
    let status = report(journal, system_reading(journal))?;
    queue.observe(journal, &status)?;
    Ok(status
        .next_checkpoint_in_ms
        .filter(|delay| *delay > 0)
        .map(Duration::from_millis))
}

fn watch_journal(queue: &mut Queue, path: &Path, mut wait: Option<Duration>) -> Result<()> {
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("deadline-admin-wake".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            let mut buffer = [0; 4096];
            while let Ok(count @ 1..) = input.read(&mut buffer) {
                if buffer[..count].contains(&b'\n') {
                    let _ = sender.try_send(());
                }
            }
        })?;

    loop {
        let wake = match wait {
            Some(duration) => receiver.recv_timeout(duration),
            None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let journal = load(path)?;
        wait = observe(queue, &journal)?;
        if wake == Err(RecvTimeoutError::Disconnected) {
            return Ok(());
        }
    }
}

/// Evaluate the journal once or keep its queue current until the wake stream closes.
pub fn run(journal_path: &Path, queue_path: &Path, watch: bool) -> Result<()> {
    let journal_path = fs::canonicalize(journal_path)?;
    let journal = load(&journal_path)?;
    let mut queue = Queue::open(queue_path, Header::new(&journal_path, &journal))?;
    let wait = observe(&mut queue, &journal)?;
    if watch {
        watch_journal(&mut queue, &journal_path, wait)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn notice(kind: NoticeKind, task_id: Option<&str>, message: &str) -> Notice {
        Notice {
            kind,
            task_id: task_id.map(str::to_owned),
            message: message.into(),
        }
    }

    fn header() -> Header {
        Header {
            schema: SCHEMA.into(),
            journal: "owned.jsonl".into(),
            plan_id: "test-plan".into(),
            opened_unix_ms: 3000,
        }
    }

    #[test]
    fn routes_only_administrative_notices_to_administration() {
        let notices = [
            notice(
                NoticeKind::ModelUnverified,
                Some("build"),
                "model identity unverified",
            ),
            notice(
                NoticeKind::HardBlocked,
                Some("build"),
                "build input missing",
            ),
            notice(NoticeKind::DeadlineInfeasible, None, "budget cannot fit"),
        ];
        let state = transition(&Transition::default(), &notices, 3, 3000).unwrap();
        assert_eq!(state.proposals.len(), 3);
        assert_eq!(state.proposals[0].route, Route::Administration);
        assert_eq!(state.proposals[1].route, Route::Worker);
        assert_eq!(state.proposals[2].route, Route::Administration);
        assert_eq!(state.proposals[2].message, "model identity unverified");
        assert_eq!(state.proposals[2].sequence, 3);
    }

    #[test]
    fn survives_restart_and_coalesces_an_active_issue() {
        let first = notice(NoticeKind::MilestoneDue, None, "milestone due");
        let initial = transition(&Transition::default(), &[first], 3, 3000).unwrap();
        let mut raw = encode_line(&header()).unwrap();
        raw.extend(encode_line(&initial).unwrap());
        let complete_bytes = raw.len();
        raw.extend_from_slice(b"{\"revision\":");
        let (reopened, bytes) = read_queue(Cursor::new(raw), &header()).unwrap();
        assert_eq!(bytes as usize, complete_bytes);
        assert_eq!(reopened, initial);
        let repeated = notice(NoticeKind::MilestoneDue, None, "milestone still due");
        assert!(transition(&reopened, &[repeated], 9, 3000).is_none());

        let cleared = transition(&reopened, &[], 10, 3000).unwrap();
        assert!(cleared.proposals.is_empty());
        let again = notice(NoticeKind::MilestoneDue, None, "milestone returned");
        let next = transition(&cleared, &[again], 12, 3000).unwrap();
        assert_ne!(initial.proposals[0].id, next.proposals[0].id);
        assert_eq!(next.proposals[0].sequence, 12);
    }

    #[test]
    fn refuses_foreign_queues_and_complete_corruption() {
        let mut wrong_run = header();
        wrong_run.opened_unix_ms += 1;
        let mut raw = encode_line(&header()).unwrap();
        assert!(read_queue(Cursor::new(&raw), &wrong_run).is_err());
        raw.extend_from_slice(b"not json\n");
        assert!(read_queue(Cursor::new(&raw), &header()).is_err());
    }
}
