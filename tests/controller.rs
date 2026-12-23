use deadline::{
    create, load, record, report, Alternative, AlternativeAction, AlternativeCosts, AttemptOutcome,
    Clock, Entry, Event, Journal, Milestone, NoticeKind, Phase, Plan, Stamp, State, Target, Task,
};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::{SystemTime, UNIX_EPOCH};

const OPEN: u64 = 1_800_000_000_000;

struct FixedClock {
    anchor: u64,
    wall: u64,
    monotonic: u64,
}

impl Clock for FixedClock {
    fn anchor_wall_unix_ms(&self) -> u64 {
        self.anchor
    }

    fn wall_unix_ms(&self) -> u64 {
        self.wall
    }

    fn monotonic_ms(&self) -> u64 {
        self.monotonic
    }
}

fn fixed(wall: u64) -> FixedClock {
    FixedClock {
        anchor: wall,
        wall,
        monotonic: 0,
    }
}

fn stamp(elapsed_ms: u64) -> Stamp {
    Stamp {
        elapsed_ms,
        wall_unix_ms: OPEN + elapsed_ms,
        wall_high_water_unix_ms: OPEN + elapsed_ms,
        bridge: false,
    }
}

fn task(id: &str, phase: Phase, estimate_ms: u64, depends_on: &[&str]) -> Task {
    Task {
        id: id.into(),
        phase,
        estimate_ms,
        depends_on: depends_on.iter().map(|id| (*id).into()).collect(),
        assignment: None,
        milestones: Vec::new(),
        alternatives: Vec::new(),
    }
}

fn plan(tasks: Vec<Task>, target: Target) -> Plan {
    Plan {
        id: "controller-check".into(),
        target,
        tasks,
        budget: None,
    }
}

fn journal(plan: Plan) -> Journal {
    Journal {
        plan,
        opened: stamp(0),
        entries: Vec::new(),
    }
}

fn add(journal: &mut Journal, elapsed_ms: u64, event: Event) {
    journal.entries.push(Entry {
        seq: journal.entries.len() as u64 + 1,
        stamp: stamp(elapsed_ms),
        event,
    });
}

fn started(task_id: &str) -> Event {
    Event::Started {
        task_id: task_id.into(),
        reservation: None,
    }
}

#[test]
fn recomputes_the_whole_path_for_rebalance_and_protects_completion() {
    let mut build = task("build", Phase::Work, 500, &[]);
    build.alternatives.push(Alternative {
        id: "approved-optional-cut".into(),
        action: AlternativeAction::ReduceScope {
            omitted: "optional display".into(),
        },
        estimate_ms: 100,
        costs: AlternativeCosts {
            transition_ms: 50,
            incremental_money_micros: None,
            tradeoff: "optional display deferred".into(),
        },
    });
    let mut journal = journal(plan(
        vec![
            build,
            task("prepare", Phase::Work, 300, &[]),
            task("integrate", Phase::Integration, 200, &["build", "prepare"]),
            task("verify", Phase::Verification, 100, &["integrate"]),
        ],
        Target::Soft { budget_ms: 650 },
    ));
    let result = report(&journal, stamp(0)).unwrap();
    assert_eq!(result.critical_path, ["build", "integrate", "verify"]);
    assert_eq!(result.critical_path_ms, 800);
    assert_eq!(result.protected_remaining_ms, 300);
    assert!(result.infeasible);
    assert_eq!(result.rebalances[0].critical_path_saved_ms, 200);
    assert_eq!(result.rebalances[0].new_critical_path_ms, 600);
    assert!(result.rebalances[0].fits_target);
    assert_eq!(result.tasks[0].remaining_ms, 500);

    journal.plan.tasks[2].alternatives = journal.plan.tasks[0].alternatives.clone();
    assert_eq!(
        report(&journal, stamp(0)).unwrap_err().to_string(),
        "integration and verification tasks are protected"
    );
}

#[test]
fn milestone_verification_and_blockers_require_evidence() {
    let mut verify = task("verify", Phase::Verification, 100, &[]);
    verify.milestones.push(Milestone {
        id: "checks".into(),
        due_elapsed_ms: 20,
        acceptance: "retained check output".into(),
    });
    let mut journal = journal(plan(vec![verify], Target::Soft { budget_ms: 200 }));
    assert_eq!(
        report(&journal, stamp(0)).unwrap().next_checkpoint_in_ms,
        Some(20)
    );
    add(&mut journal, 5, started("verify"));
    let attempt = |outcome, changed| Event::Attempt {
        task_id: "verify".into(),
        check: "test".into(),
        input: "artifact-v1".into(),
        outcome,
        changed,
        evidence: "check output".into(),
        reservation: None,
    };
    add(&mut journal, 10, attempt(AttemptOutcome::Failed, true));
    let result = report(&journal, stamp(11)).unwrap();
    assert!(matches!(result.notices[0].kind, NoticeKind::Retry));
    add(&mut journal, 20, attempt(AttemptOutcome::Failed, false));
    let result = report(&journal, stamp(21)).unwrap();
    assert_eq!(result.notices.len(), 2);
    assert!(matches!(result.notices[0].kind, NoticeKind::MilestoneDue));
    assert!(matches!(
        result.notices[1].kind,
        NoticeKind::UnchangedVerification
    ));
    add(
        &mut journal,
        22,
        Event::Milestone {
            task_id: "verify".into(),
            milestone_id: "checks".into(),
            evidence: "test log".into(),
        },
    );
    let finish = Event::Finished {
        task_id: "verify".into(),
        evidence: "final check report".into(),
    };
    add(&mut journal, 23, finish.clone());
    assert!(report(&journal, stamp(23))
        .unwrap_err()
        .to_string()
        .contains("unresolved attempt"));
    journal.entries.pop();
    add(
        &mut journal,
        23,
        Event::Blocked {
            task_id: "verify".into(),
            hard: true,
            evidence: "runner unavailable".into(),
        },
    );
    assert!(report(&journal, stamp(23))
        .unwrap()
        .notices
        .iter()
        .any(|notice| notice.kind == NoticeKind::HardBlocked));
    add(
        &mut journal,
        24,
        Event::Resumed {
            task_id: "verify".into(),
            evidence: "runner active".into(),
            reservation: None,
        },
    );
    add(&mut journal, 25, attempt(AttemptOutcome::Passed, true));
    add(&mut journal, 26, finish);
    assert!(report(&journal, stamp(26)).unwrap().all_finished);
}

#[test]
fn bad_dependencies_fail_closed() {
    let target = Target::Soft { budget_ms: 100 };
    let invalid = journal(plan(vec![task("loop", Phase::Work, 10, &["loop"])], target));
    assert!(report(&invalid, stamp(0))
        .unwrap_err()
        .to_string()
        .contains("cycle"));

    let mut blocked = journal(plan(
        vec![
            task("build", Phase::Work, 10, &[]),
            task("verify", Phase::Verification, 10, &["build"]),
        ],
        target,
    ));
    add(&mut blocked, 1, started("verify"));
    assert!(report(&blocked, stamp(1))
        .unwrap_err()
        .to_string()
        .contains("unfinished dependencies"));
}

#[test]
fn clock_rollback_does_not_extend_explicit_budget_or_double_count() {
    let mut journal = journal(plan(
        vec![task("worker", Phase::Work, 120, &[])],
        Target::Explicit {
            deadline_unix_ms: OPEN + 300,
        },
    ));
    let first = journal.reading(&FixedClock {
        anchor: OPEN + 90,
        wall: OPEN + 10,
        monotonic: 30,
    });
    assert_eq!(first.elapsed_ms, 120);
    assert!(first.bridge);
    assert_eq!(first.wall_high_water_unix_ms, OPEN + 120);
    journal.entries.push(Entry {
        seq: 1,
        stamp: first,
        event: started("worker"),
    });
    let rollback = journal.reading(&fixed(OPEN + 100));
    assert_eq!(rollback.elapsed_ms, 120);
    assert_eq!(report(&journal, rollback).unwrap().budget_remaining_ms, 180);
    let restarted = journal.reading(&fixed(OPEN + 150));
    assert_eq!(restarted.elapsed_ms, 150);
    assert_eq!(
        report(&journal, restarted).unwrap().budget_remaining_ms,
        150
    );
}

#[test]
fn elapsed_and_remaining_work_are_different_observations() {
    let mut journal = journal(plan(
        vec![
            task("worker", Phase::Work, 60_000, &[]),
            task("verify", Phase::Verification, 90_000, &["worker"]),
        ],
        Target::Soft { budget_ms: 600_000 },
    ));
    add(&mut journal, 0, started("worker"));
    add(
        &mut journal,
        480_000,
        Event::Estimate {
            task_id: "worker".into(),
            remaining_ms: 45_000,
            evidence: "worker update with two remaining checks".into(),
        },
    );
    let result = report(&journal, stamp(480_000)).unwrap();
    assert_eq!(result.elapsed_ms, 480_000);
    assert_eq!(result.budget_remaining_ms, 120_000);
    assert_eq!(result.critical_path_ms, 135_000);
    assert_eq!(result.protected_remaining_ms, 90_000);
    assert!(result.infeasible);
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let parent = std::env::var_os("DEADLINE_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self(parent.join(format!("deadline-{}-{nonce}.ndjson", std::process::id())))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[test]
fn restarted_writer_repairs_only_partial_tail_and_serializes_appends() {
    let fixture = Fixture::new();
    let path = &fixture.0;
    let plan = plan(
        vec![task("worker", Phase::Work, 800, &[])],
        Target::Soft { budget_ms: 1000 },
    );
    create(path, plan.clone(), &fixed(OPEN)).unwrap();
    assert!(create(path, plan, &fixed(OPEN)).is_err());
    assert_eq!(
        record(path, started("worker"), &fixed(OPEN + 10))
            .unwrap()
            .seq,
        1
    );
    {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"{\"seq\":2,").unwrap();
        file.sync_all().unwrap();
    }
    assert_eq!(load(path).unwrap().entries.len(), 1);
    let barrier = Arc::new(Barrier::new(2));
    let appends: Vec<_> = [750, 700]
        .into_iter()
        .map(|remaining_ms| {
            let path = path.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                record(
                    &path,
                    Event::Estimate {
                        task_id: "worker".into(),
                        remaining_ms,
                        evidence: "revised work breakdown".into(),
                    },
                    &fixed(OPEN + 30),
                )
                .unwrap()
                .seq
            })
        })
        .collect();
    let mut sequences: Vec<_> = appends
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect();
    sequences.sort_unstable();
    assert_eq!(sequences, [2, 3]);
    let recovered = load(path).unwrap();
    assert_eq!(recovered.entries.len(), 3);
    assert_eq!(
        report(&recovered, stamp(40)).unwrap().tasks[0].state,
        State::Running
    );
    {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"{bad}\n").unwrap();
        file.sync_all().unwrap();
    }
    let prior = fs::read(path).unwrap();
    assert!(load(path)
        .unwrap_err()
        .to_string()
        .contains("invalid journal entry 4"));
    assert!(record(path, started("worker"), &fixed(OPEN + 40)).is_err());
    assert_eq!(fs::read(path).unwrap(), prior);
}

#[test]
fn budget_gates_share_the_durable_journal_with_measured_token_receipts() {
    use deadline::budget::{Action, Activity, Actual, Meter, Policy, Resources, Transaction};
    use deadline::telemetry::{Attribution, Metric, Observation, Receipt, Source};

    let fixture = Fixture::new();
    let path = &fixture.0;
    let units = |amount| Resources {
        actor_time_ms: amount,
        tokens: amount,
        cost_micros: amount,
        iterations: amount,
    };
    let mut plan = plan(
        vec![
            task("worker", Phase::Work, 100, &[]),
            task("verify", Phase::Verification, 50, &["worker"]),
        ],
        Target::Soft { budget_ms: 600 },
    );
    let mut policy = Policy {
        currency: "USD".into(),
        project: units(300),
        completion_reserve: units(100),
        tasks: [
            ("worker".into(), units(150)),
            ("verify".into(), units(100)),
            ("_coordinator".into(), units(50)),
        ]
        .into(),
        completion_tasks: ["worker".into()].into(),
    };
    plan.budget = Some(policy.clone());
    assert!(create(path, plan.clone(), &fixed(OPEN))
        .unwrap_err()
        .to_string()
        .contains("protected phases"));
    policy.completion_tasks = ["verify".into()].into();
    plan.budget = Some(policy);
    create(path, plan, &fixed(OPEN)).unwrap();

    assert!(record(path, started("worker"), &fixed(OPEN))
        .unwrap_err()
        .to_string()
        .contains("matching open budget reservation"));
    let transaction = |id: &str, action| Event::Budget {
        transaction: Transaction {
            id: id.into(),
            action,
        },
    };
    let worker_hold = transaction(
        "worker-1",
        Action::Reserve {
            task_id: "worker".into(),
            actor: "worker/one".into(),
            activity: Activity::Worker,
            maximum: units(120),
            evidence: "approved worker envelope".into(),
        },
    );
    assert_eq!(record(path, worker_hold, &fixed(OPEN + 1)).unwrap().seq, 1);
    let budgeted_start = Event::Started {
        task_id: "worker".into(),
        reservation: Some("worker-1".into()),
    };
    assert_eq!(
        record(path, budgeted_start, &fixed(OPEN + 2)).unwrap().seq,
        2
    );
    let cancel = transaction(
        "cancel-active",
        Action::Cancel {
            reservation: "worker-1".into(),
            evidence: "test active hold protection".into(),
        },
    );
    assert!(record(path, cancel, &fixed(OPEN + 2))
        .unwrap_err()
        .to_string()
        .contains("must be settled"));

    let receipt = Receipt {
        source: Source::Normalized,
        stream_id: "worker/one".into(),
        epoch: 0,
        receipt_id: "bounded-call".into(),
        sequence: 1,
        observation: Observation::Usage {
            attribution: Attribution {
                task_id: "worker".into(),
                model: Some("worker-model".into()),
            },
            counters: [
                (Metric::InputTokens, Some(60)),
                (Metric::CachedInputTokens, Some(40)),
                (Metric::OutputTokens, Some(40)),
                (Metric::ReasoningOutputTokens, Some(10)),
            ]
            .into(),
        },
    };
    let meter = Meter::from(&receipt);
    assert_eq!(
        record(path, Event::Telemetry { receipt }, &fixed(OPEN + 3))
            .unwrap()
            .seq,
        3
    );
    let parent_hold = || {
        transaction(
            "parent-1",
            Action::Reserve {
                task_id: "_coordinator".into(),
                actor: "parent".into(),
                activity: Activity::Orchestration,
                maximum: units(10),
                evidence: "bounded parent follow-up".into(),
            },
        )
    };
    assert!(record(path, parent_hold(), &fixed(OPEN + 3))
        .unwrap_err()
        .to_string()
        .contains("unresolved usage"));
    let finish = || Event::Finished {
        task_id: "worker".into(),
        evidence: "checked deliverable".into(),
    };
    assert!(record(path, finish(), &fixed(OPEN + 3))
        .unwrap_err()
        .to_string()
        .contains("incomplete budget settlement"));
    let status = report(&load(path).unwrap(), stamp(3)).unwrap();
    assert_eq!(status.sequence, 3);
    assert!(status
        .notices
        .iter()
        .any(|notice| notice.kind == NoticeKind::BudgetWarning));

    let settle = transaction(
        "settle-worker-1",
        Action::Settle {
            reservation: "worker-1".into(),
            actual: Actual {
                actor_time_ms: Some(115),
                tokens: None,
                cost_micros: Some(5),
                iterations: Some(1),
            },
            meters: vec![meter],
            evidence: "provider usage and observed execution report".into(),
        },
    );
    assert_eq!(record(path, settle, &fixed(OPEN + 4)).unwrap().seq, 4);
    assert_eq!(
        record(path, parent_hold(), &fixed(OPEN + 5)).unwrap().seq,
        5
    );
    assert_eq!(record(path, finish(), &fixed(OPEN + 6)).unwrap().seq, 6);

    let status = report(&load(path).unwrap(), stamp(6)).unwrap();
    let budget = status.budget.unwrap();
    assert_eq!(budget.project.spent.tokens, 100);
    assert_eq!(budget.project.held.tokens, 10);
    assert_eq!(budget.completion_reserve_remaining.tokens, 100);
    assert!(budget.unassigned_meters.is_empty());
    assert!(status.coordinator_telemetry.is_some());
    assert_eq!(status.tasks[0].state, State::Finished);
}
