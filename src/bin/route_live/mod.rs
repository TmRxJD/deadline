mod providers;

use self::providers::{ProbeStatus, Snapshot, Source, Window};
use super::*;
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{Read, Write},
    sync::atomic::{AtomicU64, Ordering as AtomicOrdering},
    thread,
    time::{Duration, Instant},
};

const STATE_LIMIT: u64 = 4 * 1024 * 1024;
const USAGE_WINDOW: u64 = 7 * 24 * 60 * 60;
const RETAIN_CLOSED: u64 = 4 * USAGE_WINDOW;
const REFRESH: u64 = 60;
const LOCK_TIMEOUT: Duration = Duration::from_secs(15);
const LIVE_HELP: &str = "\
    deadline-route [--policy PATH] auto [--state PATH] --units N (--id ID | --preview)\n\
    deadline-route settle [--state PATH] --id ID --actual N\n\
    deadline-route cancel [--state PATH] --id ID\n\
    deadline-route ingest-claude [--state PATH]  # statusline JSON on stdin";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ObservedWindow {
    observed_at_unix_seconds: u64,
    #[serde(flatten)]
    window: Window,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Observation {
    at: u64,
    ordinary_usage_blocked: bool,
    windows: Vec<ObservedWindow>,
}

impl Observation {
    fn new(snapshot: Snapshot, now: u64) -> Option<Self> {
        (snapshot.ordinary_usage_blocked || !snapshot.windows.is_empty()).then_some(Self {
            at: now,
            ordinary_usage_blocked: snapshot.ordinary_usage_blocked,
            windows: snapshot
                .windows
                .into_iter()
                .map(|window| ObservedWindow {
                    observed_at_unix_seconds: now,
                    window,
                })
                .collect(),
        })
    }

    fn active(&self, now: u64, max_age: u64) -> bool {
        now.checked_sub(self.at).is_some_and(|age| age <= max_age)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SourceRead {
    attempted_at: u64,
    #[serde(default)]
    executable: Option<PathBuf>,
    status: ProbeStatus,
    observation: Option<Observation>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum JobStatus {
    Pending,
    Settled { at: u64, actual: u64 },
    Canceled { at: u64 },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Reservation {
    pool: Pool,
    units: NonZeroU64,
    reserved_at: u64,
    #[serde(flatten)]
    status: JobStatus,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct State {
    reads: BTreeMap<Pool, SourceRead>,
    reservations: BTreeMap<String, Reservation>,
}

impl State {
    fn prune(&mut self, now: u64) {
        self.reservations.retain(|_, job| match job.status {
            JobStatus::Pending => true,
            JobStatus::Settled { at, .. } | JobStatus::Canceled { at } => {
                now.saturating_sub(at) <= RETAIN_CLOSED
            }
        });
    }

    fn usage(&self, now: u64) -> Result<BTreeMap<Pool, PoolUsage>, String> {
        let mut usage = BTreeMap::new();
        for pool in CLI_POOLS {
            usage.insert(
                pool,
                PoolUsage {
                    availability: Availability::Ready,
                    settled_units: 0,
                    pending_units: 0,
                    quotas: Vec::new(),
                },
            );
        }
        for job in self.reservations.values() {
            let pool = usage
                .get_mut(&job.pool)
                .ok_or("invalid pool in routing state")?;
            let (counter, units) = match job.status {
                JobStatus::Pending => (&mut pool.pending_units, job.units.get()),
                JobStatus::Settled { at, actual } if now.saturating_sub(at) < USAGE_WINDOW => {
                    (&mut pool.settled_units, actual)
                }
                _ => continue,
            };
            *counter = counter
                .checked_add(units)
                .ok_or("recorded usage exceeds u64")?;
        }
        Ok(usage)
    }

    fn finalize(
        &mut self,
        id: &str,
        now: u64,
        actual: Option<u64>,
    ) -> Result<(Reservation, bool), String> {
        let job = self
            .reservations
            .get_mut(id)
            .ok_or("unknown reservation ID")?;
        let next = match actual {
            Some(actual) => JobStatus::Settled { at: now, actual },
            None => JobStatus::Canceled { at: now },
        };
        match (&job.status, actual) {
            (JobStatus::Pending, _) => {
                job.status = next;
                Ok((job.clone(), true))
            }
            (
                JobStatus::Settled {
                    actual: previous, ..
                },
                Some(units),
            ) if *previous == units => Ok((job.clone(), false)),
            (JobStatus::Canceled { .. }, None) => Ok((job.clone(), false)),
            _ => Err("reservation already closed with a different outcome".into()),
        }
    }
}

#[derive(Serialize)]
struct QuotaStatus {
    source: Source,
    status: ProbeStatus,
    attempted_at_unix_seconds: Option<u64>,
    observed_at_unix_seconds: Option<u64>,
    age_seconds: Option<u64>,
    ordinary_usage_blocked: bool,
    windows: Vec<ObservedWindow>,
}

impl QuotaStatus {
    fn for_pool(read: Option<&SourceRead>, source: Source, now: u64, max_age: u64) -> Self {
        let observation = read.and_then(|read| read.observation.as_ref());
        let mut status = Self {
            source,
            status: read.map_or(ProbeStatus::NotObserved, |read| read.status),
            attempted_at_unix_seconds: read.map(|read| read.attempted_at),
            observed_at_unix_seconds: observation.map(|obs| obs.at),
            age_seconds: observation.and_then(|obs| now.checked_sub(obs.at)),
            ordinary_usage_blocked: false,
            windows: Vec::new(),
        };
        if let Some(obs) = observation.filter(|obs| obs.active(now, max_age)) {
            status.windows = obs
                .windows
                .iter()
                .filter(|window| {
                    now.checked_sub(window.observed_at_unix_seconds)
                        .is_some_and(|age| age <= max_age)
                        && window
                            .window
                            .reset_at_unix_seconds
                            .is_none_or(|reset| reset > now)
                })
                .cloned()
                .collect();
            status.ordinary_usage_blocked = obs.ordinary_usage_blocked
                && (obs.windows.is_empty() || status.windows.len() == obs.windows.len());
        }
        status
    }

    fn headroom(&self) -> Option<(u16, Option<u64>)> {
        let remaining = self
            .windows
            .iter()
            .map(|window| window.window.remaining_basis_points)
            .min()?;
        let earliest_reset = self
            .windows
            .iter()
            .filter(|window| window.window.remaining_basis_points == remaining)
            .filter_map(|window| window.window.reset_at_unix_seconds)
            .min();
        Some((remaining, earliest_reset))
    }
}

#[derive(Serialize)]
struct Selection {
    id: String,
    #[serde(flatten)]
    reservation: Reservation,
}

#[derive(Serialize)]
struct AutoReport {
    #[serde(flatten)]
    routes: Report,
    live_quota: BTreeMap<Pool, QuotaStatus>,
    accounting_window_seconds: u64,
    reservation: Option<Selection>,
}

fn compare_headroom(left: (u16, Option<u64>), right: (u16, Option<u64>)) -> Ordering {
    right.0.cmp(&left.0).then_with(|| match (left.1, right.1) {
        (Some(left), Some(right)) => left.cmp(&right),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    })
}

fn rank_live(
    candidates: &mut [Recommendation],
    quota: &BTreeMap<Pool, QuotaStatus>,
    request: &Request,
) {
    struct Measured {
        index: usize,
        pool: Pool,
        remaining: u16,
        reset: Option<u64>,
        workload: u128,
    }
    // Unknown quota keeps its position in the weighted order. Measured
    // pools share their slots using window headroom and already held work.
    let mut measured: Vec<_> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            let (remaining, reset) = quota[&candidate.pool].headroom()?;
            let shares = u128::from(candidate.shares.map_or(1, NonZeroU32::get));
            let pending = u128::from(request.usage[&candidate.pool].pending_units);
            let proposed = u128::from(request.estimated_units.get());
            let workload = pending * 10_000 / shares + proposed * 10_000;
            Some(Measured {
                index,
                pool: candidate.pool,
                remaining,
                reset,
                workload,
            })
        })
        .collect();
    let positions: Vec<_> = measured.iter().map(|entry| entry.index).collect();
    measured.sort_by(|left, right| {
        (u128::from(right.remaining) * left.workload)
            .cmp(&(u128::from(left.remaining) * right.workload))
            .then_with(|| {
                compare_headroom((left.remaining, left.reset), (right.remaining, right.reset))
            })
    });
    for (&target, measured) in positions.iter().zip(measured) {
        let source = positions
            .iter()
            .copied()
            .find(|&index| candidates[index].pool == measured.pool)
            .expect("target pool came from the same candidate slice");
        candidates.swap(target, source);
    }
}

fn plan(
    policy: &Policy,
    state: &State,
    claude_read: Option<&SourceRead>,
    estimated_units: NonZeroU64,
    now: u64,
    locate: impl Fn(&str) -> Option<PathBuf>,
) -> Result<AutoReport, String> {
    let mut live_quota = BTreeMap::new();
    let mut usage = state.usage(now)?;
    for source in [
        Source::CodexAppServer,
        Source::ClaudeStatusline,
        Source::AgyUsage,
    ] {
        for &pool in source.pools() {
            let read = if pool == Pool::ClaudeCli {
                claude_read
            } else {
                state.reads.get(&pool)
            };
            let status =
                QuotaStatus::for_pool(read, source, now, policy.quota_max_age_seconds.get());
            let entry = usage
                .get_mut(&pool)
                .expect("usage covers the four CLI pools");
            if status.ordinary_usage_blocked {
                entry.availability = Availability::Exhausted;
            }
            // Percentages report provider pressure, never task-unit capacity.
            for window in &status.windows {
                entry.quotas.push(QuotaReport {
                    observed_at_unix_seconds: window.observed_at_unix_seconds,
                    remaining_units: None,
                    remaining_basis_points: Some(window.window.remaining_basis_points),
                });
            }
            live_quota.insert(pool, status);
        }
    }
    let request = Request {
        task_kind: TaskKind::General,
        estimated_units,
        usage,
    };
    let mut routes = recommend(policy, &request, now, locate)?;
    // Rebuild the fallback order independently of quota tie-breaks used by manual mode.
    routes.recommendations.sort_by(|left, right| {
        let left_shares = u128::from(left.shares.map_or(1, NonZeroU32::get));
        let right_shares = u128::from(right.shares.map_or(1, NonZeroU32::get));
        (u128::from(left.projected_usage_units) * right_shares)
            .cmp(&(u128::from(right.projected_usage_units) * left_shares))
            .then_with(|| left.pool.cmp(&right.pool))
    });
    rank_live(&mut routes.recommendations, &live_quota, &request);
    Ok(AutoReport {
        routes,
        live_quota,
        accounting_window_seconds: USAGE_WINDOW,
        reservation: None,
    })
}

fn due(state: &State, source: Source, path: Option<&Path>, now: u64, max_age: u64) -> bool {
    source
        .pools()
        .iter()
        .any(|pool| match state.reads.get(pool) {
            Some(read) => {
                read.executable.as_deref() != path
                    || now
                        .checked_sub(read.attempted_at)
                        .is_none_or(|age| age >= REFRESH.min(max_age))
                    || read.observation.as_ref().is_some_and(|obs| {
                        obs.windows.iter().any(|window| {
                            window
                                .window
                                .reset_at_unix_seconds
                                .is_some_and(|reset| reset > read.attempted_at && reset <= now)
                        })
                    })
            }
            None => true,
        })
}

fn update(
    state: &mut State,
    source: Source,
    now: u64,
    executable: Option<&Path>,
    fetched: Result<BTreeMap<Pool, Snapshot>, ProbeStatus>,
) {
    let mut fetched = fetched;
    for &pool in source.pools() {
        let (status, observation) = match &mut fetched {
            Ok(pools) => {
                let observation = pools
                    .remove(&pool)
                    .and_then(|value| Observation::new(value, now));
                let status = if observation.is_some() {
                    ProbeStatus::Observed
                } else {
                    ProbeStatus::NoWindows
                };
                (status, observation)
            }
            Err(status) => (
                *status,
                state
                    .reads
                    .remove(&pool)
                    .filter(|read| read.executable.as_deref() == executable)
                    .and_then(|read| read.observation),
            ),
        };
        state.reads.insert(
            pool,
            SourceRead {
                attempted_at: now,
                executable: executable.map(Path::to_path_buf),
                status,
                observation,
            },
        );
    }
}

fn now() -> Result<u64, String> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_secs())
}

fn append_to_path(path: &Path, suffix: impl AsRef<std::ffi::OsStr>) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn read_private<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take(STATE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() as u64 > STATE_LIMIT {
        return Err("routing state exceeds 4 MiB".into());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("invalid routing state {}: {error}", path.display()))
}

fn private_file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn lock(path: &Path) -> Result<File, String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or("invalid absolute routing state path")?;
    fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    let path = append_to_path(path, ".lock");
    let file = private_file_options()
        .read(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err("routing state lock timed out".into())
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.to_string()),
        }
    }
}

fn write_private(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > STATE_LIMIT {
        return Err("routing state exceeds 4 MiB; reconcile outstanding reservations".into());
    }
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let temporary = append_to_path(
        path,
        format!(
            ".tmp-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| error.to_string())?
                .as_nanos(),
            NEXT_TEMP.fetch_add(1, AtomicOrdering::Relaxed)
        ),
    );
    let mut file = private_file_options()
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("{}: {error}", temporary.display()))?;
    let prepared = file.write_all(&bytes).and_then(|_| file.sync_all());
    drop(file);
    let result = prepared.and_then(|_| fs::rename(&temporary, path));
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(format!(
            "cannot commit routing state {}: {error}",
            path.display()
        ));
    }
    Ok(())
}

fn built_in_policy() -> Policy {
    let shares = CLI_POOLS
        .into_iter()
        .zip([4, 1, 1, 1])
        .map(|(pool, shares)| (pool, NonZeroU32::new(shares).expect("positive constant")))
        .collect();
    Policy {
        shares,
        quota_max_age_seconds: NonZeroU64::new(300).expect("positive constant"),
        executables: BTreeMap::new(),
    }
}

fn automatic_policy(path: Option<&Path>) -> Result<Policy, String> {
    let policy = match path {
        Some(path) => read_json(path)?,
        None => match personal_policy_path() {
            Ok(path) if path.try_exists().map_err(|error| error.to_string())? => read_json(&path)?,
            _ => built_in_policy(),
        },
    };
    policy.validate()?;
    Ok(policy)
}

fn state_path(flag: Option<&OsString>) -> Result<PathBuf, String> {
    let path = match flag {
        Some(path) => PathBuf::from(path),
        None => home_directory()
            .ok_or("home directory is unavailable, supply --state PATH")?
            .join(".config/deadline/routing-state.json"),
    };
    std::path::absolute(path).map_err(|error| error.to_string())
}

fn installed(policy: &Policy) -> BTreeMap<&'static str, PathBuf> {
    let mut programs = BTreeMap::new();
    for program in ["codex", "claude", "agy"] {
        let executable = match policy.executables.get(program) {
            Some(path) => is_executable(path).then(|| path.clone()),
            None => discover(program),
        };
        if let Some(path) = executable {
            programs.insert(program, path);
        }
    }
    programs
}

#[cfg(windows)]
fn native_codex_fallback() -> Option<PathBuf> {
    // The desktop app installs in a protected package directory and injects
    // its executable onto its own PATH. Use only the registered package.
    providers::windows_codex_path()
}

#[cfg(not(windows))]
fn native_codex_fallback() -> Option<PathBuf> {
    None
}

fn auto(
    policy: Policy,
    path: &Path,
    id: Option<&str>,
    units: NonZeroU64,
) -> Result<AutoReport, String> {
    let _lock = lock(path)?;
    let mut state: State = read_private(path)?.unwrap_or_default();
    let existing = id.and_then(|id| state.reservations.get(id).cloned());
    if let Some(job) = &existing {
        if job.units != units {
            return Err("reservation ID already exists with different units".into());
        }
    }
    let mut programs = installed(&policy);
    if !programs.contains_key("codex") && !policy.executables.contains_key("codex") {
        let cached = state.reads.get(&Pool::CodexCli).filter(|read| {
            now()
                .ok()
                .and_then(|now| now.checked_sub(read.attempted_at))
                .is_some_and(|age| age < REFRESH)
        });
        let path = match cached {
            Some(read) => read.executable.clone().filter(|path| is_executable(path)),
            None => native_codex_fallback(),
        };
        if let Some(path) = path {
            programs.insert("codex", path);
        }
    }

    let mut changed = false;
    for (source, name) in [(Source::CodexAppServer, "codex"), (Source::AgyUsage, "agy")] {
        let executable = programs.get(name).map(PathBuf::as_path);
        if due(
            &state,
            source,
            executable,
            now()?,
            policy.quota_max_age_seconds.get(),
        ) {
            let result = providers::probe(source, executable);
            update(&mut state, source, now()?, executable, result);
            changed = true;
        }
    }
    let timestamp = now()?;
    let claude: Option<SourceRead> = read_private(&append_to_path(path, ".claude.json"))?;
    let mut report = plan(
        &policy,
        &state,
        claude.as_ref(),
        units,
        timestamp,
        |program| programs.get(program).cloned(),
    )?;
    if let Some(id) = id {
        if let Some(job) = existing {
            report.reservation = Some(Selection {
                id: id.to_owned(),
                reservation: job,
            });
        } else if let Some(best) = report.routes.recommendations.first() {
            let job = Reservation {
                pool: best.pool,
                units,
                reserved_at: timestamp,
                status: JobStatus::Pending,
            };
            state.reservations.insert(id.to_owned(), job.clone());
            report.reservation = Some(Selection {
                id: id.to_owned(),
                reservation: job,
            });
            changed = true;
        }
    }
    if changed {
        state.prune(timestamp);
        write_private(path, &state)?;
    }
    Ok(report)
}

fn update_claude(prior: Option<Observation>, incoming: Observation) -> Option<Observation> {
    let Some(prior) = prior else {
        return Some(incoming);
    };
    if prior.at > incoming.at {
        return None;
    }
    let mut windows: BTreeMap<_, _> = prior
        .windows
        .into_iter()
        .map(|observed| (observed.window.id.clone(), observed))
        .collect();
    let mut changed = false;
    for observed in incoming.windows {
        let current = &observed.window;
        let apply = match windows.get(&current.id) {
            None => true,
            Some(previous) => match (
                previous.window.reset_at_unix_seconds,
                current.reset_at_unix_seconds,
            ) {
                (Some(prior_reset), Some(reset)) if prior_reset != reset => reset > prior_reset,
                (Some(_), None) => false,
                _ => current.remaining_basis_points < previous.window.remaining_basis_points,
            },
        };
        if apply {
            windows.insert(current.id.clone(), observed);
            changed = true;
        }
    }
    changed.then(|| Observation {
        at: incoming.at,
        windows: windows.into_values().collect(),
        ordinary_usage_blocked: false,
    })
}

fn ingest_claude(path: &Path) -> Result<(), String> {
    let Some(incoming) =
        Observation::new(providers::claude_statusline(io::stdin().lock())?, now()?)
    else {
        return Ok(());
    };
    let path = append_to_path(path, ".claude.json");
    let _lock = lock(&path)?;
    let previous: Option<SourceRead> = read_private(&path)?;
    let Some(observation) = update_claude(previous.and_then(|read| read.observation), incoming)
    else {
        return Ok(());
    };
    write_private(
        &path,
        &SourceRead {
            attempted_at: observation.at,
            executable: None,
            observation: Some(observation),
            status: ProbeStatus::Observed,
        },
    )
}

fn show(value: &impl Serialize) -> Result<(), String> {
    let stdout = io::stdout();
    serde_json::to_writer_pretty(stdout.lock(), value).map_err(|error| error.to_string())?;
    println!();
    Ok(())
}

fn id(value: &OsString) -> Result<&str, String> {
    value
        .to_str()
        .filter(|text| {
            !text.is_empty()
                && text.len() <= 128
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        })
        .ok_or_else(|| "reservation ID must be 1–128 ASCII letters, digits, '.', '_' or '-'".into())
}

fn number<T: std::str::FromStr>(value: &OsString, flag: &str) -> Result<T, String> {
    value
        .to_str()
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| format!("invalid value for {flag}"))
}

fn flags(
    args: &[OsString],
    allowed: &[&str],
) -> Result<(BTreeMap<String, OsString>, bool), String> {
    let mut output = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut preview = false;
    let mut arguments = args.iter();
    while let Some(flag) = arguments.next() {
        let flag = flag
            .to_str()
            .filter(|flag| allowed.contains(flag))
            .ok_or("unexpected routing argument")?;
        if !seen.insert(flag) {
            return Err(format!("duplicate argument {flag}"));
        }
        if flag == "--preview" {
            preview = true;
        } else {
            let value = arguments
                .next()
                .ok_or_else(|| format!("missing value for {flag}"))?;
            output.insert(flag.to_owned(), value.clone());
        }
    }
    Ok((output, preview))
}

pub(super) fn run(args: &[OsString]) -> Option<Result<(), String>> {
    let (policy, args) = match args {
        [flag, path, rest @ ..] if flag == "--policy" => (Some(Path::new(path)), rest),
        _ => (None, args),
    };
    let (command, flags) = args.split_first()?;
    match command.to_str()? {
        "auto" | "settle" | "cancel" | "ingest-claude" => {
            Some(run_command(command.to_str()?, flags, policy))
        }
        _ => None,
    }
}

fn run_command(command: &str, args: &[OsString], policy: Option<&Path>) -> Result<(), String> {
    let allowed = match command {
        "auto" => &["--state", "--units", "--id", "--preview"][..],
        "settle" => &["--state", "--id", "--actual"],
        "cancel" => &["--state", "--id"],
        "ingest-claude" => &["--state"],
        _ => unreachable!("dispatch checks command"),
    };
    if args.len() == 1 && (args[0] == "--help" || args[0] == "-h") {
        println!("{}", LIVE_HELP);
        return Ok(());
    }
    if policy.is_some() && command != "auto" {
        return Err("--policy is supported only for auto or a manual request".into());
    }
    let (options, preview) = flags(args, allowed)?;
    let path = state_path(options.get("--state"))?;
    if command == "ingest-claude" {
        return ingest_claude(&path);
    }
    let id = options.get("--id").map(id).transpose()?;
    if command == "auto" {
        if preview == id.is_some() {
            return Err("supply either --id ID to reserve or --preview".into());
        }
        let units = number(options.get("--units").ok_or("supply --units N")?, "--units")?;
        return show(&auto(automatic_policy(policy)?, &path, id, units)?);
    }
    let id = id.ok_or("supply --id ID")?;
    let actual = if command == "settle" {
        Some(number(
            options.get("--actual").ok_or("supply --actual N")?,
            "--actual",
        )?)
    } else {
        None
    };
    let _lock = lock(&path)?;
    let mut state: State = read_private(&path)?.unwrap_or_default();
    let timestamp = now()?;
    let (reservation, changed) = state.finalize(id, timestamp, actual)?;
    if changed {
        state.prune(timestamp);
        write_private(&path, &state)?;
    }
    show(&Selection {
        id: id.to_owned(),
        reservation,
    })
}

pub(super) fn help() -> &'static str {
    LIVE_HELP
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate_order(report: &AutoReport) -> Vec<Pool> {
        report
            .routes
            .recommendations
            .iter()
            .map(|row| row.pool)
            .collect()
    }

    fn fake_executable(name: &str) -> Option<PathBuf> {
        Some(PathBuf::from(name))
    }

    fn read(now: u64, basis_points: u16, reset: Option<u64>) -> SourceRead {
        SourceRead {
            attempted_at: now,
            executable: None,
            status: ProbeStatus::Observed,
            observation: Some(Observation {
                at: now,
                ordinary_usage_blocked: false,
                windows: vec![ObservedWindow {
                    observed_at_unix_seconds: now,
                    window: Window {
                        id: "fixture".into(),
                        remaining_basis_points: basis_points,
                        reset_at_unix_seconds: reset,
                    },
                }],
            }),
        }
    }

    #[test]
    fn no_quota_rotates_four_one_one_one_including_pending_work() {
        let policy = built_in_policy();
        let unit = NonZeroU64::MIN;
        let mut state = State::default();
        let mut counts = BTreeMap::<Pool, usize>::new();
        for i in 0..70 {
            let routes = plan(&policy, &state, None, unit, i, fake_executable).unwrap();
            let pool = routes.routes.recommendations[0].pool;
            *counts.entry(pool).or_default() += 1;
            state.reservations.insert(
                i.to_string(),
                Reservation {
                    pool,
                    units: unit,
                    reserved_at: i,
                    status: JobStatus::Pending,
                },
            );
        }
        assert_eq!(CLI_POOLS.map(|pool| counts[&pool]), [40, 10, 10, 10]);
    }

    #[test]
    fn live_pressure_and_resets_reorder_measured_slots_without_hiding_unknowns() {
        let policy = built_in_policy();
        let mut state = State::default();
        state
            .reads
            .insert(Pool::CodexCli, read(100, 3_000, Some(200)));
        state
            .reads
            .insert(Pool::AgyGemini, read(100, 8_000, Some(400)));
        state
            .reads
            .insert(Pool::AgyCodexClaude, read(100, 8_000, Some(300)));

        let report = plan(&policy, &state, None, NonZeroU64::MIN, 125, fake_executable).unwrap();
        assert_eq!(
            candidate_order(&report),
            [
                Pool::AgyCodexClaude,
                Pool::ClaudeCli,
                Pool::AgyGemini,
                Pool::CodexCli,
            ]
        );
        assert_eq!(report.live_quota[&Pool::CodexCli].age_seconds, Some(25));
    }

    #[test]
    fn marginal_live_headroom_lead_cannot_take_every_concurrent_hold() {
        let policy = built_in_policy();
        let mut state = State::default();
        state
            .reads
            .insert(Pool::CodexCli, read(100, 9_900, Some(400)));
        state
            .reads
            .insert(Pool::AgyGemini, read(100, 9_800, Some(400)));
        let mut counts = BTreeMap::<Pool, usize>::new();
        for i in 0..15 {
            let result = plan(&policy, &state, None, NonZeroU64::MIN, 100, |name| {
                if name == "claude" {
                    None
                } else {
                    fake_executable(name)
                }
            })
            .unwrap();
            let pool = result.routes.recommendations[0].pool;
            if i == 0 {
                assert_eq!(pool, Pool::CodexCli);
            }
            *counts.entry(pool).or_default() += 1;
            state.reservations.insert(
                i.to_string(),
                Reservation {
                    pool,
                    units: NonZeroU64::MIN,
                    reserved_at: 100,
                    status: JobStatus::Pending,
                },
            );
        }
        assert!(counts.contains_key(&Pool::AgyGemini));
        assert!(counts[&Pool::CodexCli] < 15);
    }

    #[test]
    fn expired_report_or_failed_refresh_cannot_reassert_exhaustion() {
        let policy = built_in_policy();
        let mut state = State::default();
        state.reads.insert(Pool::CodexCli, read(100, 0, Some(150)));
        let result = plan(&policy, &state, None, NonZeroU64::MIN, 125, fake_executable).unwrap();
        assert_eq!(
            result.routes.excluded[&Pool::CodexCli],
            Exclusion::InsufficientRemainingQuota
        );
        assert!(due(&state, Source::CodexAppServer, None, 150, 300));
        update(
            &mut state,
            Source::CodexAppServer,
            150,
            None,
            Err(ProbeStatus::Timeout),
        );
        let result = plan(&policy, &state, None, NonZeroU64::MIN, 151, fake_executable).unwrap();
        assert_eq!(candidate_order(&result)[0], Pool::CodexCli);
        assert_eq!(
            result.live_quota[&Pool::CodexCli].status,
            ProbeStatus::Timeout
        );
        assert!(result.live_quota[&Pool::CodexCli].windows.is_empty());
        assert!(!due(&state, Source::CodexAppServer, None, 151, 300));

        state.reads.insert(Pool::CodexCli, read(10, 0, None));
        let result = plan(&policy, &state, None, NonZeroU64::MIN, 311, fake_executable).unwrap();
        assert_eq!(candidate_order(&result)[0], Pool::CodexCli);
    }

    #[test]
    fn claude_repeated_and_out_of_order_status_does_not_renew_prior_windows() {
        let prior = read(100, 7_000, Some(900)).observation.unwrap();
        let identical = read(250, 7_000, Some(900)).observation.unwrap();
        assert_eq!(update_claude(Some(prior.clone()), identical), None);

        let old = read(300, 9_000, Some(900)).observation.unwrap();
        assert_eq!(update_claude(Some(prior.clone()), old), None);

        let mut weekly = read(305, 5_000, Some(10_000)).observation.unwrap();
        weekly.windows[0].window.id = "weekly".into();
        let combined = update_claude(Some(prior), weekly).unwrap();
        let read = SourceRead {
            attempted_at: 305,
            executable: None,
            status: ProbeStatus::Observed,
            observation: Some(combined),
        };
        let fresh = QuotaStatus::for_pool(Some(&read), Source::ClaudeStatusline, 401, 300);
        assert_eq!(fresh.windows.len(), 1);
        assert_eq!(fresh.windows[0].window.id, "weekly");
        assert_eq!(fresh.windows[0].observed_at_unix_seconds, 305);
    }

    #[test]
    fn settlement_is_idempotent_and_pending_has_no_implicit_expiration() {
        let mut state = State::default();
        state.reservations.insert(
            "task".into(),
            Reservation {
                pool: Pool::CodexCli,
                units: NonZeroU64::new(9).unwrap(),
                reserved_at: 0,
                status: JobStatus::Pending,
            },
        );
        let end = RETAIN_CLOSED + 1;
        state.prune(end);
        assert_eq!(state.usage(end).unwrap()[&Pool::CodexCli].pending_units, 9);
        assert!(state.finalize("task", end, Some(11)).unwrap().1);
        assert!(!state.finalize("task", end + 1, Some(11)).unwrap().1);
        assert!(state.finalize("task", end + 1, Some(0)).is_err());
        assert!(state.finalize("task", end + 1, None).is_err());
        let usage = state.usage(end).unwrap();
        assert_eq!(usage[&Pool::CodexCli].pending_units, 0);
        assert_eq!(usage[&Pool::CodexCli].settled_units, 11);
        assert_eq!(
            state.usage(end + USAGE_WINDOW).unwrap()[&Pool::CodexCli].settled_units,
            0
        );
    }
}
