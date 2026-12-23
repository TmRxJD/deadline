use super::Pool;
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

const RESPONSE_LIMIT: usize = 256 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CODEX: &[Pool] = &[Pool::CodexCli];
const AGY: &[Pool] = &[Pool::AgyGemini, Pool::AgyCodexClaude];

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Window {
    pub id: String,
    pub remaining_basis_points: u16,
    pub reset_at_unix_seconds: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Source {
    CodexAppServer,
    ClaudeStatusline,
    AgyUsage,
}

impl Source {
    pub fn pools(self) -> &'static [Pool] {
        match self {
            Self::CodexAppServer => CODEX,
            Self::ClaudeStatusline => &[Pool::ClaudeCli],
            Self::AgyUsage => AGY,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ProbeStatus {
    Observed,
    NoWindows,
    MissingExecutable,
    CommandFailed,
    Timeout,
    InvalidResponse,
    NotObserved,
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub ordinary_usage_blocked: bool,
    pub windows: Vec<Window>,
}

type Snapshots = BTreeMap<Pool, Snapshot>;

fn fraction(value: f64) -> Option<u16> {
    (0.0..=1.0).contains(&value).then(|| {
        // Preserve the distinction between a positive balance and exhaustion.
        if value == 0.0 {
            0
        } else {
            (value * 10_000.0).round().max(1.0) as u16
        }
    })
}

fn deduplicated(windows: impl IntoIterator<Item = Window>) -> Result<Vec<Window>, ProbeStatus> {
    let mut by_id = BTreeMap::new();
    for window in windows {
        match by_id.get(&window.id) {
            Some(existing) if *existing != window => return Err(ProbeStatus::InvalidResponse),
            Some(_) => {}
            None => {
                by_id.insert(window.id.clone(), window);
            }
        }
    }
    Ok(by_id.into_values().collect())
}

fn codex_snapshot(result: &Value) -> Result<Snapshots, ProbeStatus> {
    if !result.is_object() {
        return Err(ProbeStatus::InvalidResponse);
    }
    let bucket = match result.get("rateLimitsByLimitId") {
        Some(Value::Object(buckets)) => buckets.get("codex"),
        Some(Value::Null) | None => result
            .get("rateLimits")
            .filter(|value| value.get("limitId").and_then(Value::as_str) == Some("codex")),
        Some(_) => return Err(ProbeStatus::InvalidResponse),
    };
    let mut snapshot = Snapshot {
        ordinary_usage_blocked: bucket.is_some_and(Value::is_object)
            && result["ordinaryUsageAllowed"].as_bool() == Some(false),
        ..Snapshot::default()
    };
    if let Some(bucket) = bucket.filter(|value| !value.is_null()) {
        if !bucket.is_object() {
            return Err(ProbeStatus::InvalidResponse);
        }
        for id in ["primary", "secondary"] {
            if let Some(value) = bucket.get(id).filter(|value| !value.is_null()) {
                let used = value["usedPercent"]
                    .as_f64()
                    .ok_or(ProbeStatus::InvalidResponse)?;
                let remaining = fraction(1.0 - used / 100.0).ok_or(ProbeStatus::InvalidResponse)?;
                let reset_at_unix_seconds = match value.get("resetsAt") {
                    Some(Value::Null) | None => None,
                    Some(value) => Some(value.as_u64().ok_or(ProbeStatus::InvalidResponse)?),
                };
                snapshot.windows.push(Window {
                    id: id.to_owned(),
                    remaining_basis_points: remaining,
                    reset_at_unix_seconds,
                });
            }
        }
    }
    Ok(BTreeMap::from([(Pool::CodexCli, snapshot)]))
}

fn agy_snapshots(result: &Value) -> Result<Snapshots, ProbeStatus> {
    if result["status"] != "SUCCESS" || result["command"]["name"] != "usage" {
        return Err(ProbeStatus::CommandFailed);
    }
    let groups = result["command"]["data"]["groups"]
        .as_array()
        .ok_or(ProbeStatus::InvalidResponse)?;
    let mut routed = BTreeMap::<Pool, Snapshot>::new();
    for group in groups {
        let Some(buckets) = group["buckets"].as_array() else {
            continue;
        };
        for bucket in buckets {
            let Some(id) = bucket["id"].as_str() else {
                continue;
            };
            let (pool, expected) = match id {
                "gemini-weekly" => (Pool::AgyGemini, "weekly"),
                "gemini-5h" => (Pool::AgyGemini, "5h"),
                "3p-weekly" => (Pool::AgyCodexClaude, "weekly"),
                "3p-5h" => (Pool::AgyCodexClaude, "5h"),
                _ => continue,
            };
            if bucket["window"] != expected {
                return Err(ProbeStatus::InvalidResponse);
            }
            let remaining_basis_points = bucket["remaining_fraction"]
                .as_f64()
                .and_then(fraction)
                .ok_or(ProbeStatus::InvalidResponse)?;
            let reset_at_unix_seconds = match bucket.get("reset_time") {
                Some(Value::Null) | None => None,
                Some(value) => Some(
                    value
                        .as_str()
                        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                        .and_then(|date| u64::try_from(date.timestamp()).ok())
                        .ok_or(ProbeStatus::InvalidResponse)?,
                ),
            };
            routed.entry(pool).or_default().windows.push(Window {
                id: id.to_owned(),
                remaining_basis_points,
                reset_at_unix_seconds,
            });
        }
    }
    for snapshot in routed.values_mut() {
        snapshot.windows = deduplicated(std::mem::take(&mut snapshot.windows))?;
    }
    Ok(routed)
}

pub(super) fn claude_statusline(reader: impl Read) -> Result<Snapshot, String> {
    let mut bounded = Vec::new();
    reader
        .take(RESPONSE_LIMIT as u64 + 1)
        .read_to_end(&mut bounded)
        .map_err(|error| error.to_string())?;
    if bounded.len() > RESPONSE_LIMIT {
        return Err("Claude statusline input exceeds 256 KiB".into());
    }
    let value: Value =
        serde_json::from_slice(&bounded).map_err(|_| "invalid Claude statusline JSON")?;
    let mut snapshot = Snapshot::default();
    for id in ["five_hour", "seven_day"] {
        if let Some(window) = value["rate_limits"]
            .get(id)
            .filter(|window| !window.is_null())
        {
            let used = window["used_percentage"]
                .as_f64()
                .ok_or("invalid Claude used_percentage")?;
            let remaining = fraction(1.0 - used / 100.0).ok_or("invalid Claude used_percentage")?;
            let reset_at_unix_seconds = match window.get("resets_at") {
                Some(Value::Null) | None => None,
                Some(value) => Some(value.as_u64().ok_or("invalid Claude resets_at")?),
            };
            snapshot.windows.push(Window {
                id: id.to_owned(),
                remaining_basis_points: remaining,
                reset_at_unix_seconds,
            });
        }
    }
    Ok(snapshot)
}

struct Probe(Child);

impl Drop for Probe {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn native(executable: &Path) -> bool {
    // Windows shell shims can start a second process outside the timeout boundary.
    !cfg!(windows)
        || executable
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
}

impl Probe {
    fn spawn(executable: &Path, args: &[&str], stdin: Stdio) -> Result<Self, ProbeStatus> {
        if !native(executable) {
            return Err(ProbeStatus::CommandFailed);
        }
        let mut command = Command::new(executable);
        command
            .args(args)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        command
            .spawn()
            .map(Self)
            .map_err(|_| ProbeStatus::CommandFailed)
    }

    fn wait(&mut self, deadline: Instant) -> Result<(), ProbeStatus> {
        loop {
            match self.0.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(_)) | Err(_) => return Err(ProbeStatus::CommandFailed),
                Ok(None) if Instant::now() >= deadline => return Err(ProbeStatus::Timeout),
                Ok(None) => thread::sleep(Duration::from_millis(10)),
            }
        }
    }
}

fn receive<T>(
    receiver: &Receiver<Result<T, ProbeStatus>>,
    deadline: Instant,
) -> Result<T, ProbeStatus> {
    match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(ProbeStatus::Timeout),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(ProbeStatus::CommandFailed),
    }
}

fn write_rpc(stdin: &mut impl Write, value: Value) -> Result<(), ProbeStatus> {
    serde_json::to_writer(&mut *stdin, &value).map_err(|_| ProbeStatus::CommandFailed)?;
    stdin
        .write_all(b"\n")
        .map_err(|_| ProbeStatus::CommandFailed)?;
    stdin.flush().map_err(|_| ProbeStatus::CommandFailed)
}

fn response(
    receiver: &Receiver<Result<Value, ProbeStatus>>,
    deadline: Instant,
    id: u64,
) -> Result<Value, ProbeStatus> {
    loop {
        let mut value = receive(receiver, deadline)?;
        if value["id"] == id {
            return value
                .as_object_mut()
                .and_then(|object| object.remove("result"))
                .ok_or(ProbeStatus::CommandFailed);
        }
        if Instant::now() >= deadline {
            return Err(ProbeStatus::Timeout);
        }
    }
}

fn query_codex(executable: &Path, deadline: Instant) -> Result<Snapshots, ProbeStatus> {
    let mut process = Probe::spawn(executable, &["app-server"], Stdio::piped())?;
    let mut stdin = process.0.stdin.take().ok_or(ProbeStatus::CommandFailed)?;
    let stdout = process.0.stdout.take().ok_or(ProbeStatus::CommandFailed)?;
    let (tx, rx) = mpsc::sync_channel(8);
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout.take(RESPONSE_LIMIT as u64 + 1));
        let mut size = 0;
        loop {
            let mut line = Vec::new();
            let Ok(bytes) = reader.read_until(b'\n', &mut line) else {
                break;
            };
            if bytes == 0 {
                break;
            }
            size += bytes;
            let value = if size > RESPONSE_LIMIT {
                Err(ProbeStatus::InvalidResponse)
            } else {
                serde_json::from_slice(&line).map_err(|_| ProbeStatus::InvalidResponse)
            };
            if tx.send(value).is_err() || size > RESPONSE_LIMIT {
                break;
            }
        }
    });
    write_rpc(
        &mut stdin,
        json!({"id": 1, "method": "initialize", "params": {
            "clientInfo": {"name": "deadline-route", "version": env!("CARGO_PKG_VERSION")}
        }}),
    )?;
    response(&rx, deadline, 1)?;
    write_rpc(&mut stdin, json!({"method": "initialized"}))?;
    write_rpc(
        &mut stdin,
        json!({"id": 2, "method": "account/rateLimits/read"}),
    )?;
    codex_snapshot(&response(&rx, deadline, 2)?)
}

fn query_agy(executable: &Path, deadline: Instant) -> Result<Snapshots, ProbeStatus> {
    let mut process = Probe::spawn(executable, &["usage", "--json"], Stdio::null())?;
    let stdout = process.0.stdout.take().ok_or(ProbeStatus::CommandFailed)?;
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let value = match stdout
            .take(RESPONSE_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
        {
            Ok(size) if size <= RESPONSE_LIMIT => {
                serde_json::from_slice(&bytes).map_err(|_| ProbeStatus::InvalidResponse)
            }
            Ok(_) => Err(ProbeStatus::InvalidResponse),
            Err(_) => Err(ProbeStatus::CommandFailed),
        };
        let _ = tx.send(value);
    });
    let value = receive(&rx, deadline)?;
    process.wait(deadline)?;
    agy_snapshots(&value)
}

pub(super) fn probe(source: Source, executable: Option<&Path>) -> Result<Snapshots, ProbeStatus> {
    let executable = executable.ok_or(ProbeStatus::MissingExecutable)?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    match source {
        Source::CodexAppServer => query_codex(executable, deadline),
        Source::AgyUsage => query_agy(executable, deadline),
        Source::ClaudeStatusline => Err(ProbeStatus::NotObserved),
    }
}

#[cfg(windows)]
pub(super) fn windows_codex_path() -> Option<std::path::PathBuf> {
    use std::{env, path::PathBuf};

    let system = PathBuf::from(env::var_os("SystemRoot")?);
    if !system.is_absolute() {
        return None;
    }
    let powershell = system.join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut process = Probe::spawn(
        &powershell,
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
        Get-AppxPackage -Name OpenAI.Codex | ForEach-Object { \
        Join-Path $_.InstallLocation 'app/resources/codex.exe' }",
        ],
        Stdio::null(),
    )
    .ok()?;
    let stdout = process.0.stdout.take()?;
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut text = String::new();
        let result = stdout
            .take(4097)
            .read_to_string(&mut text)
            .ok()
            .filter(|&size| size <= 4096)
            .map(|_| text);
        let _ = tx.send(result.ok_or(ProbeStatus::InvalidResponse));
    });
    let text = receive(&rx, deadline).ok()?;
    process.wait(deadline).ok()?;
    text.lines()
        .map(str::trim)
        .map(PathBuf::from)
        .find(|path| path.is_absolute() && super::super::is_executable(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_ignores_other_buckets_and_keeps_only_measured_windows() {
        let result = json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {"primary": {"usedPercent": 100}},
            "rateLimitsByLimitId": {
              "codex": {"primary": {"usedPercent": 60, "resetsAt": 1_798_000_003}},
              "other": {"secondary": {"usedPercent": 100}}
            }
        });
        let pools = codex_snapshot(&result).unwrap();
        let codex = &pools[&Pool::CodexCli];
        assert_eq!(codex.windows.len(), 1);
        assert_eq!(codex.windows[0].remaining_basis_points, 4_000);
        assert_eq!(codex.windows[0].reset_at_unix_seconds, Some(1_798_000_003));
    }

    #[test]
    fn agy_matches_exact_ids_and_does_not_fill_absent_resets() {
        let result = json!({"status":"SUCCESS", "command":{"name":"usage","data":{"groups":[{
            "buckets":[
                {"id":"gemini-weekly", "window":"weekly","remaining_fraction":0.44,
                  "reset_time":"2026-12-23T22:00:00Z"},
                {"id":"3p-5h", "window":"5h","remaining_fraction":0.00001},
                {"id":"future-weekly", "window":"weekly","remaining_fraction":0}
            ]
        }]}}});
        let pools = agy_snapshots(&result).unwrap();
        assert_eq!(pools.len(), 2);
        assert_eq!(
            pools[&Pool::AgyGemini].windows[0].remaining_basis_points,
            4_400
        );
        assert!(pools[&Pool::AgyGemini].windows[0]
            .reset_at_unix_seconds
            .is_some());
        assert_eq!(
            pools[&Pool::AgyCodexClaude].windows[0].reset_at_unix_seconds,
            None
        );
        assert_eq!(
            pools[&Pool::AgyCodexClaude].windows[0].remaining_basis_points,
            1
        );
    }

    #[test]
    fn agy_rejects_ambiguous_duplicates() {
        let result = json!({"status":"SUCCESS", "command":{"name":"usage","data":{"groups":[{
            "buckets":[
                {"id":"gemini-weekly", "window":"weekly","remaining_fraction":0.4},
                {"id":"gemini-weekly", "window":"weekly","remaining_fraction":0.8}
            ]
        }]}}});
        assert_eq!(
            agy_snapshots(&result).err(),
            Some(ProbeStatus::InvalidResponse)
        );
    }

    #[test]
    fn claude_uses_optional_rate_limits_only() {
        let absent = br#"{"context_window":{"used_percentage":30}}"#;
        let snapshot = claude_statusline(&absent[..]).unwrap();
        assert!(snapshot.windows.is_empty());
        let valid =
            br#"{"rate_limits":{"seven_day":{"used_percentage":50.5,"resets_at":1798000003}}}"#;
        let snapshot = claude_statusline(&valid[..]).unwrap();
        assert_eq!(snapshot.windows[0].remaining_basis_points, 4_950);
        assert_eq!(
            snapshot.windows[0].reset_at_unix_seconds,
            Some(1_798_000_003)
        );
    }
}
