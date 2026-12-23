mod route_live;

use serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs::File,
    io::{self, BufReader},
    num::{NonZeroU32, NonZeroU64},
    path::{Path, PathBuf},
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};

const USAGE: &str = "Usage: deadline-route [--policy PATH] REQUEST.json\n\
    Manual mode ranks subscriptions from supplied usage and quota snapshots.\n\
    Manual mode defaults to ~/.config/deadline/routing.json and makes no provider calls.";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum Pool {
    CodexCli,
    ClaudeCli,
    AgyGemini,
    AgyCodexClaude,
    Suno,
}

const CLI_POOLS: [Pool; 4] = [
    Pool::CodexCli,
    Pool::ClaudeCli,
    Pool::AgyGemini,
    Pool::AgyCodexClaude,
];

impl Pool {
    fn executable(self) -> Option<&'static str> {
        match self {
            Self::CodexCli => Some("codex"),
            Self::ClaudeCli => Some("claude"),
            Self::AgyGemini | Self::AgyCodexClaude => Some("agy"),
            Self::Suno => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    shares: BTreeMap<Pool, NonZeroU32>,
    quota_max_age_seconds: NonZeroU64,
    #[serde(default)]
    executables: BTreeMap<String, PathBuf>,
}

impl Policy {
    fn validate(&self) -> Result<(), String> {
        if self.shares.len() != CLI_POOLS.len()
            || !CLI_POOLS.iter().all(|pool| self.shares.contains_key(pool))
        {
            return Err("policy must assign shares to each of the four CLI pools".into());
        }
        for (program, path) in &self.executables {
            if !CLI_POOLS
                .iter()
                .any(|pool| pool.executable() == Some(program.as_str()))
            {
                return Err(format!("unknown policy executable {program:?}"));
            }
            if !path.is_absolute() {
                return Err(format!(
                    "policy executable {program:?} must be an absolute path"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TaskKind {
    General,
    Code,
    MusicGeneration,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    task_kind: TaskKind,
    estimated_units: NonZeroU64,
    usage: BTreeMap<Pool, PoolUsage>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Availability {
    Ready,
    Unavailable,
    Exhausted,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolUsage {
    availability: Availability,
    settled_units: u64,
    pending_units: u64,
    #[serde(default)]
    quotas: Vec<QuotaReport>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuotaReport {
    observed_at_unix_seconds: u64,
    remaining_units: Option<u64>,
    remaining_basis_points: Option<u16>,
}

#[derive(Default, Serialize)]
struct FreshQuotas {
    fresh_reports: usize,
    minimum_remaining_units: Option<u64>,
    minimum_remaining_basis_points: Option<u16>,
}

impl FreshQuotas {
    fn read(reports: &[QuotaReport], now: u64, max_age: u64) -> Result<Self, String> {
        let mut summary = Self::default();
        for report in reports {
            if report.remaining_units.is_none() && report.remaining_basis_points.is_none() {
                return Err("quota report must give remaining units or basis points".into());
            }
            if report
                .remaining_basis_points
                .is_some_and(|value| value > 10_000)
            {
                return Err("remaining basis points must be between 0 and 10000".into());
            }
            let age = now
                .checked_sub(report.observed_at_unix_seconds)
                .ok_or("quota observation is in the future")?;
            if age > max_age {
                continue;
            }

            summary.fresh_reports += 1;
            if let Some(units) = report.remaining_units {
                let minimum = summary.minimum_remaining_units.get_or_insert(units);
                *minimum = (*minimum).min(units);
            }
            if let Some(basis_points) = report.remaining_basis_points {
                let minimum = summary
                    .minimum_remaining_basis_points
                    .get_or_insert(basis_points);
                *minimum = (*minimum).min(basis_points);
            }
        }
        Ok(summary)
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Route {
    Cli { executable: PathBuf },
    Manual,
}

#[derive(Serialize)]
struct Recommendation {
    pool: Pool,
    route: Route,
    shares: Option<NonZeroU32>,
    projected_usage_units: u64,
    quotas: FreshQuotas,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Exclusion {
    Ineligible,
    MissingUsage,
    Unavailable,
    Exhausted,
    InsufficientRemainingQuota,
    ExecutableNotFound,
}

#[derive(Serialize)]
struct Report {
    evaluated_at_unix_seconds: u64,
    budget_admission_required: bool,
    recommendations: Vec<Recommendation>,
    excluded: BTreeMap<Pool, Exclusion>,
}

fn recommendation(
    pool: Pool,
    policy: &Policy,
    request: &Request,
    now: u64,
    locate: &impl Fn(&str) -> Option<PathBuf>,
) -> Result<Result<Recommendation, Exclusion>, String> {
    let eligible = match request.task_kind {
        TaskKind::General | TaskKind::Code => pool != Pool::Suno,
        TaskKind::MusicGeneration => pool == Pool::Suno,
    };
    if !eligible {
        return Ok(Err(Exclusion::Ineligible));
    }
    let Some(usage) = request.usage.get(&pool) else {
        return Ok(Err(Exclusion::MissingUsage));
    };
    match usage.availability {
        Availability::Unavailable => return Ok(Err(Exclusion::Unavailable)),
        Availability::Exhausted => return Ok(Err(Exclusion::Exhausted)),
        Availability::Ready => {}
    }

    let outstanding = usage
        .pending_units
        .checked_add(request.estimated_units.get())
        .ok_or_else(|| format!("{pool:?} outstanding usage overflows u64"))?;
    let projected_usage_units = usage
        .settled_units
        .checked_add(outstanding)
        .ok_or_else(|| format!("{pool:?} projected usage overflows u64"))?;
    let quotas = FreshQuotas::read(&usage.quotas, now, policy.quota_max_age_seconds.get())
        .map_err(|error| format!("{pool:?}: {error}"))?;
    if quotas.minimum_remaining_basis_points == Some(0)
        || quotas
            .minimum_remaining_units
            .is_some_and(|units| units < outstanding)
    {
        return Ok(Err(Exclusion::InsufficientRemainingQuota));
    }

    let route = match pool.executable() {
        Some(program) => {
            let executable = match policy.executables.get(program) {
                Some(path) => is_executable(path).then(|| path.clone()),
                None => locate(program),
            };
            let Some(executable) = executable else {
                return Ok(Err(Exclusion::ExecutableNotFound));
            };
            Route::Cli { executable }
        }
        None => Route::Manual,
    };
    Ok(Ok(Recommendation {
        pool,
        route,
        shares: policy.shares.get(&pool).copied(),
        projected_usage_units,
        quotas,
    }))
}

fn compare(left: &Recommendation, right: &Recommendation) -> Ordering {
    let left_shares = u128::from(left.shares.map_or(1, NonZeroU32::get));
    let right_shares = u128::from(right.shares.map_or(1, NonZeroU32::get));
    let left_pressure = u128::from(left.projected_usage_units) * right_shares;
    let right_pressure = u128::from(right.projected_usage_units) * left_shares;

    left_pressure
        .cmp(&right_pressure)
        .then_with(|| {
            right
                .quotas
                .minimum_remaining_basis_points
                .cmp(&left.quotas.minimum_remaining_basis_points)
        })
        .then_with(|| {
            right
                .quotas
                .minimum_remaining_units
                .cmp(&left.quotas.minimum_remaining_units)
        })
        .then_with(|| left.pool.cmp(&right.pool))
}

fn recommend(
    policy: &Policy,
    request: &Request,
    now: u64,
    locate: impl Fn(&str) -> Option<PathBuf>,
) -> Result<Report, String> {
    policy.validate()?;
    let mut report = Report {
        evaluated_at_unix_seconds: now,
        budget_admission_required: true,
        recommendations: Vec::new(),
        excluded: BTreeMap::new(),
    };
    for pool in CLI_POOLS.into_iter().chain([Pool::Suno]) {
        match recommendation(pool, policy, request, now, &locate)? {
            Ok(candidate) => report.recommendations.push(candidate),
            Err(reason) => {
                report.excluded.insert(pool, reason);
            }
        }
    }
    report.recommendations.sort_by(compare);
    Ok(report)
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    true
}

fn discover(program: &str) -> Option<PathBuf> {
    let search_path = env::var_os("PATH").unwrap_or_default();
    let user_bin = home_directory().map(|home| home.join(".local/bin"));
    #[cfg(windows)]
    let names = [".exe", ".com", ".cmd", ".bat"].map(|suffix| format!("{program}{suffix}"));
    #[cfg(not(windows))]
    let names = [program.to_owned()];

    env::split_paths(&search_path)
        .chain(user_bin)
        .filter(|directory| directory.is_absolute())
        .flat_map(|directory| names.iter().map(move |name| directory.join(name)))
        .find(|candidate| is_executable(candidate))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let result = File::open(path)
        .map_err(|error| error.to_string())
        .and_then(|file| {
            serde_json::from_reader(BufReader::new(file)).map_err(|error| error.to_string())
        });
    result.map_err(|error| format!("{}: {error}", path.display()))
}

fn home_directory() -> Option<PathBuf> {
    let home_variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env::var_os(home_variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn personal_policy_path() -> Result<PathBuf, String> {
    home_directory()
        .map(|home| home.join(".config/deadline/routing.json"))
        .ok_or_else(|| "home directory is unavailable, supply --policy PATH".into())
}

fn run(args: Vec<OsString>) -> Result<(), String> {
    if let Some(result) = route_live::run(&args) {
        return result;
    }
    let (policy_path, request_path) = match args.as_slice() {
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{USAGE}\n\n{}", route_live::help());
            return Ok(());
        }
        [request] if !request.to_string_lossy().starts_with('-') => {
            (personal_policy_path()?, Path::new(request))
        }
        [flag, policy, request] if flag == "--policy" => {
            (PathBuf::from(policy), Path::new(request))
        }
        _ => return Err(USAGE.into()),
    };
    let policy = read_json(&policy_path)?;
    let request = read_json(request_path)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_secs();
    let report = recommend(&policy, &request, now, discover)?;
    let stdout = io::stdout();
    serde_json::to_writer_pretty(stdout.lock(), &report).map_err(|error| error.to_string())?;
    println!();
    Ok(())
}

fn main() -> ExitCode {
    match run(env::args_os().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("deadline-route: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        serde_json::from_str(include_str!("../../examples/route-policy.json")).unwrap()
    }

    fn sample_request() -> Request {
        serde_json::from_str(include_str!("../../examples/route-request.json")).unwrap()
    }

    fn all_executables(program: &str) -> Option<PathBuf> {
        Some(PathBuf::from(program))
    }

    fn ordered_pools(report: &Report) -> Vec<Pool> {
        report.recommendations.iter().map(|row| row.pool).collect()
    }

    #[test]
    fn repeated_equal_work_converges_on_policy_shares() {
        let mut request = sample_request();
        for usage in request.usage.values_mut() {
            usage.settled_units = 0;
            usage.pending_units = 0;
        }
        request.estimated_units = NonZeroU64::new(1).unwrap();

        let policy = policy();
        for _ in 0..70 {
            let report = recommend(&policy, &request, 100, all_executables).unwrap();
            let chosen = report.recommendations[0].pool;
            request.usage.get_mut(&chosen).unwrap().settled_units += 1;
        }
        assert_eq!(request.usage[&Pool::CodexCli].settled_units, 40);
        for pool in [Pool::ClaudeCli, Pool::AgyGemini, Pool::AgyCodexClaude] {
            assert_eq!(request.usage[&pool].settled_units, 10);
        }
    }

    #[test]
    fn includes_pending_units_and_keeps_antigravity_pools_independent() {
        let mut request = sample_request();
        let original = recommend(&policy(), &request, 100, all_executables).unwrap();
        assert_eq!(ordered_pools(&original), CLI_POOLS);
        request
            .usage
            .get_mut(&Pool::CodexCli)
            .unwrap()
            .pending_units += 100;
        request
            .usage
            .get_mut(&Pool::AgyGemini)
            .unwrap()
            .pending_units += 100;
        let revised = recommend(&policy(), &request, 100, all_executables).unwrap();
        assert_eq!(
            ordered_pools(&revised),
            [
                Pool::ClaudeCli,
                Pool::AgyCodexClaude,
                Pool::CodexCli,
                Pool::AgyGemini
            ]
        );
    }

    #[test]
    fn excludes_unavailable_exhausted_and_quota_limited_pools() {
        let mut request = sample_request();
        request.usage.get_mut(&Pool::CodexCli).unwrap().availability = Availability::Unavailable;
        request
            .usage
            .get_mut(&Pool::ClaudeCli)
            .unwrap()
            .availability = Availability::Exhausted;
        request.usage.get_mut(&Pool::AgyGemini).unwrap().quotas = vec![
            QuotaReport {
                observed_at_unix_seconds: 9_950,
                remaining_units: Some(100),
                remaining_basis_points: None,
            },
            QuotaReport {
                observed_at_unix_seconds: 9_900,
                remaining_units: Some(3),
                remaining_basis_points: None,
            },
        ];
        request.usage.get_mut(&Pool::AgyCodexClaude).unwrap().quotas = vec![QuotaReport {
            observed_at_unix_seconds: 1,
            remaining_units: None,
            remaining_basis_points: Some(0),
        }];
        let report = recommend(&policy(), &request, 10_000, all_executables).unwrap();
        assert_eq!(ordered_pools(&report), [Pool::AgyCodexClaude]);
        assert_eq!(report.excluded[&Pool::CodexCli], Exclusion::Unavailable);
        assert_eq!(report.excluded[&Pool::ClaudeCli], Exclusion::Exhausted);
        assert_eq!(
            report.excluded[&Pool::AgyGemini],
            Exclusion::InsufficientRemainingQuota
        );
        assert_eq!(report.recommendations[0].quotas.fresh_reports, 0);
        assert!(report.budget_admission_required);
    }

    #[test]
    fn fresh_fraction_breaks_equal_share_pressure_without_inventing_units() {
        let mut request = sample_request();
        for (pool, remaining) in [(Pool::AgyGemini, 3_000), (Pool::AgyCodexClaude, 8_000)] {
            let row = request.usage.get_mut(&pool).unwrap();
            row.settled_units = 30;
            row.pending_units = 0;
            row.quotas = vec![QuotaReport {
                observed_at_unix_seconds: 100,
                remaining_units: None,
                remaining_basis_points: Some(remaining),
            }];
        }
        let report = recommend(&policy(), &request, 100, all_executables).unwrap();
        let agy: Vec<_> = report
            .recommendations
            .iter()
            .filter(|row| matches!(row.pool, Pool::AgyGemini | Pool::AgyCodexClaude))
            .collect();
        assert_eq!(agy[0].pool, Pool::AgyCodexClaude);
        assert_eq!(agy[0].quotas.minimum_remaining_units, None);
    }

    #[test]
    fn requires_cli_discovery_and_qualifies_suno_for_manual_music_generation_only() {
        let policy = policy();
        let mut request = sample_request();
        let general = recommend(&policy, &request, 100, |_| None).unwrap();
        assert!(general.recommendations.is_empty());
        assert_eq!(general.excluded[&Pool::Suno], Exclusion::Ineligible);
        assert_eq!(
            general.excluded[&Pool::CodexCli],
            Exclusion::ExecutableNotFound
        );

        request.task_kind = TaskKind::MusicGeneration;
        let music = recommend(&policy, &request, 100, |_| panic!("unexpected discovery")).unwrap();
        assert_eq!(ordered_pools(&music), [Pool::Suno]);
        assert!(matches!(music.recommendations[0].route, Route::Manual));
        assert!(music.budget_admission_required);
    }

    #[test]
    fn uses_explicit_executable_and_excludes_stale_override() {
        let mut policy = policy();
        let executable = env::current_exe().unwrap();
        policy
            .executables
            .insert("codex".into(), executable.clone());
        let request = sample_request();
        let discover_other_executables = |program: &str| {
            assert_ne!(program, "codex");
            all_executables(program)
        };

        let report = recommend(&policy, &request, 100, discover_other_executables).unwrap();
        assert_eq!(ordered_pools(&report), CLI_POOLS);
        assert!(matches!(
            &report.recommendations[0].route,
            Route::Cli { executable: found } if *found == executable
        ));

        policy
            .executables
            .insert("codex".into(), executable.join("missing"));
        let report = recommend(&policy, &request, 100, discover_other_executables).unwrap();
        assert_eq!(
            report.excluded[&Pool::CodexCli],
            Exclusion::ExecutableNotFound
        );
        assert_eq!(ordered_pools(&report), CLI_POOLS[1..]);
    }

    #[test]
    fn rejects_relative_paths_and_unknown_programs_in_policy() {
        let mut policy = policy();
        policy
            .executables
            .insert("codex".into(), PathBuf::from("bin/codex"));
        assert_eq!(
            policy.validate().unwrap_err(),
            "policy executable \"codex\" must be an absolute path"
        );
        policy.executables.clear();
        policy
            .executables
            .insert("suno".into(), env::current_exe().unwrap());
        assert_eq!(
            policy.validate().unwrap_err(),
            "unknown policy executable \"suno\""
        );
    }

    #[test]
    fn fails_on_future_observations_and_impossible_usage_overflow() {
        let mut request = sample_request();
        request.usage.get_mut(&Pool::CodexCli).unwrap().quotas = vec![QuotaReport {
            observed_at_unix_seconds: 101,
            remaining_units: Some(10),
            remaining_basis_points: None,
        }];
        let policy = policy();
        assert!(recommend(&policy, &request, 100, all_executables).is_err());

        request
            .usage
            .get_mut(&Pool::CodexCli)
            .unwrap()
            .pending_units = u64::MAX;
        assert!(recommend(&policy, &request, 101, all_executables).is_err());
    }
}
