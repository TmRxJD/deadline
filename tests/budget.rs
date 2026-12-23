use deadline::budget::{
    evaluate, evaluate_with_telemetry, Action, Activity, Actual, Input, Meter, Policy, Resources,
    Transaction,
};
use deadline::telemetry::{Attribution, Metric, Observation, Receipt, Source};
use deadline::{create, load, record_system, Event, Phase, Plan, SystemClock, Target, Task};
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::{SystemTime, UNIX_EPOCH};

fn resources(value: u64) -> Resources {
    Resources {
        actor_time_ms: value,
        tokens: value,
        cost_micros: value,
        iterations: value,
    }
}

fn policy() -> Policy {
    Policy {
        currency: "USD".into(),
        project: resources(100),
        completion_reserve: resources(30),
        tasks: [
            ("worker".into(), resources(70)),
            ("verify".into(), resources(30)),
        ]
        .into(),
        completion_tasks: ["verify".into()].into(),
    }
}

fn reserve(id: &str, task_id: &str, maximum: u64) -> Transaction {
    Transaction {
        id: id.into(),
        action: Action::Reserve {
            task_id: task_id.into(),
            actor: format!("actor {id}"),
            activity: Activity::Worker,
            maximum: resources(maximum),
            evidence: "fixed preflight estimate".into(),
        },
    }
}

fn actual(value: u64) -> Actual {
    Actual {
        actor_time_ms: Some(value),
        tokens: Some(value),
        cost_micros: Some(value),
        iterations: Some(value),
    }
}

fn settle(id: &str, reservation: &str, actual: Actual, meters: Vec<Meter>) -> Transaction {
    Transaction {
        id: id.into(),
        action: Action::Settle {
            reservation: reservation.into(),
            actual,
            meters,
            evidence: "observed completion including failed attempts".into(),
        },
    }
}

#[test]
fn duplicate_idempotency_and_modified_replay() {
    let reserve = reserve("one", "worker", 50);
    let duplicate = reserve.clone();
    assert_eq!(
        evaluate(&policy(), [&reserve, &duplicate])
            .unwrap()
            .project
            .held
            .actor_time_ms,
        50
    );

    let mut wrong = reserve.clone();
    if let Action::Reserve { actor, .. } = &mut wrong.action {
        *actor = "another worker".into();
    }
    let error = evaluate(&policy(), [&reserve, &wrong]).unwrap_err();
    assert!(error.contains("conflicting budget transaction ID one"));

    let mut value = serde_json::to_value(&reserve).unwrap();
    value["action"]["skip_checks"] = true.into();
    assert!(serde_json::from_value::<Transaction>(value).is_err());
    let mut value = serde_json::to_value(&reserve).unwrap();
    value["skip_checks"] = true.into();
    assert!(serde_json::from_value::<Transaction>(value).is_err());
}

#[test]
fn completion_reserve_and_explicit_transfers() {
    let mut infeasible = policy();
    infeasible.tasks.insert("worker".into(), resources(71));
    infeasible.tasks.insert("verify".into(), resources(29));
    assert!(evaluate(&infeasible, []).unwrap_err().contains("encroach"));

    let work = reserve("work", "worker", 60);
    let check = reserve("check", "verify", 30);
    let status = evaluate(&policy(), [&work, &check]).unwrap();
    assert_eq!(status.ordinary_capacity_available.tokens, 10);
    assert_eq!(status.completion_reserve_available.tokens, 0);
    assert_eq!(status.completion_reserve_remaining.tokens, 30);

    let transfer = |from: &str, to: &str, value| Transaction {
        id: "approved-transfer".into(),
        action: Action::Transfer {
            from: Some(from.into()),
            to: Some(to.into()),
            amount: resources(value),
            authority: "recorded project owner".into(),
            evidence: "scope allocation changed".into(),
        },
    };
    let take_reserve = transfer("verify", "worker", 1);
    assert!(evaluate(&policy(), [&take_reserve]).is_err());
    let from_held = transfer("worker", "verify", 11);
    assert!(evaluate(&policy(), [&work, &from_held]).is_err());
    let forward = transfer("worker", "verify", 10);
    let enlarged = reserve("check", "verify", 40);
    let status = evaluate(&policy(), [&work, &forward, &enlarged]).unwrap();
    assert_eq!(status.tasks["verify"].balance.allocation.tokens, 40);
    assert_eq!(status.project.available.tokens, 0);
}

#[test]
fn overrun_is_recorded_and_forecast_uses_reported_progress() {
    let hold = reserve("one", "worker", 40);
    let settlement = settle("paid", "one", actual(45), vec![]);
    let progress = Transaction {
        id: "checkpoint".into(),
        action: Action::Progress {
            task_id: "worker".into(),
            basis_points: 2500,
            evidence: "one of four comparable milestones accepted".into(),
        },
    };
    let status = evaluate(&policy(), [&hold, &settlement, &progress]).unwrap();
    assert_eq!(status.project.spent.cost_micros, 45);
    assert_eq!(
        status.reservations["one"].reservation_overrun.cost_micros,
        5
    );
    assert_eq!(
        status.tasks["worker"]
            .estimated_remaining
            .unwrap()
            .cost_micros,
        135
    );
    assert!(status
        .warnings
        .iter()
        .any(|item| item.contains("spending faster")));
}

#[test]
fn unknown_holds_block_dispatch_until_evidenced_reconciliation() {
    let first = reserve("one", "worker", 20);
    let unknown = settle(
        "partial",
        "one",
        Actual {
            tokens: None,
            ..actual(19)
        },
        vec![],
    );
    let second = reserve("two", "verify", 10);
    let status = evaluate(&policy(), [&first, &unknown]).unwrap();
    assert_eq!(status.project.held.tokens, 20);
    assert_eq!(status.project.unknown, 1);
    assert!(evaluate(&policy(), [&first, &unknown, &second])
        .unwrap_err()
        .contains("unresolved usage"));
    let reconcile = |measured| Transaction {
        id: "resolved".into(),
        action: Action::Reconcile {
            reservation: "one".into(),
            actual: measured,
            meters: vec![],
            evidence: "verified provider receipt".into(),
        },
    };
    let changed = reconcile(actual(1));
    assert!(evaluate(&policy(), [&first, &unknown, &changed])
        .unwrap_err()
        .contains("rewrite known usage"));
    let measured = reconcile(Actual {
        tokens: Some(33),
        ..actual(19)
    });
    let status = evaluate(&policy(), [&first, &unknown, &measured, &second]).unwrap();
    assert_eq!(status.project.spent.tokens, 33);
    assert_eq!(status.project.held.tokens, 10);
}

#[test]
fn claims_telemetry_once_using_full_parent_counters() {
    let hold = reserve("one", "worker", 70);
    let receipt = |sequence, attribution, input, output, cached, reasoning| Receipt {
        source: Source::Codex,
        stream_id: "codex/session/actor-1".into(),
        epoch: 0,
        receipt_id: format!("turn-{sequence}"),
        sequence,
        observation: Observation::Snapshot {
            attribution,
            previous_sequence: (sequence != 0).then(|| sequence - 1),
            counters: [
                (Metric::InputTokens, Some(input)),
                (Metric::OutputTokens, Some(output)),
                (Metric::CachedInputTokens, Some(cached)),
                (Metric::ReasoningOutputTokens, Some(reasoning)),
            ]
            .into(),
        },
    };
    let baseline = receipt(0, None, 10, 2, 2, 1);
    let turn = receipt(
        1,
        Some(Attribution {
            task_id: "worker".into(),
            model: None,
        }),
        40,
        12,
        20,
        5,
    );
    let meter = Meter::from(&turn);
    let finish = settle(
        "charge-one",
        "one",
        Actual {
            tokens: None,
            ..actual(1)
        },
        vec![meter.clone()],
    );
    let second = reserve("two", "worker", 24);
    let inputs = [
        Input::Telemetry(&baseline),
        Input::Transaction(&hold),
        Input::Telemetry(&turn),
    ];
    let mut blocked = inputs.to_vec();
    blocked.push(Input::Transaction(&second));
    assert!(evaluate_with_telemetry(&policy(), blocked)
        .unwrap_err()
        .contains("unresolved usage"));

    let mut accounted = inputs.to_vec();
    accounted.extend([
        Input::Transaction(&finish),
        Input::Telemetry(&turn),
        Input::Transaction(&second),
    ]);
    let status = evaluate_with_telemetry(&policy(), accounted.clone()).unwrap();
    assert_eq!(status.project.spent.tokens, 40);
    assert_eq!(status.project.held.tokens, 24);
    assert!(status.unassigned_meters.is_empty());
    let charge_twice = settle(
        "charge-two",
        "two",
        Actual {
            tokens: None,
            ..actual(1)
        },
        vec![meter],
    );
    accounted.push(Input::Transaction(&charge_twice));
    assert!(evaluate_with_telemetry(&policy(), accounted)
        .unwrap_err()
        .contains("already charged"));
}

struct JournalFixture(PathBuf);

impl Drop for JournalFixture {
    fn drop(&mut self) {
        let _removed = std::fs::remove_file(&self.0);
    }
}

#[test]
fn competing_journal_writers_cannot_reserve_the_same_remaining_capacity() {
    let root = std::env::var_os("DEADLINE_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture =
        JournalFixture(root.join(format!("budget-{}-{nonce}.ndjson", std::process::id())));
    let task = |id: &str, phase| Task {
        id: id.into(),
        phase,
        estimate_ms: 1,
        depends_on: vec![],
        assignment: None,
        milestones: vec![],
        alternatives: vec![],
    };
    let plan = Plan {
        id: "atomic-budget".into(),
        target: Target::Soft { budget_ms: 100_000 },
        tasks: vec![
            task("worker", Phase::Work),
            task("verify", Phase::Verification),
        ],
        budget: Some(policy()),
    };
    create(&fixture.0, plan, &SystemClock::new()).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let joins = ["one", "two"]
        .into_iter()
        .map(|id| {
            let path = fixture.0.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                record_system(
                    &path,
                    Event::Budget {
                        transaction: reserve(id, "worker", 50),
                    },
                )
                .map(|_| ())
                .map_err(|error| error.to_string())
            })
        })
        .collect::<Vec<_>>();
    let outcomes = joins
        .into_iter()
        .map(|join| join.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
    assert!(outcomes
        .iter()
        .filter_map(|result| result.as_ref().err())
        .all(|message| message.contains("exceeds available task allocation")));
    let journal = load(&fixture.0).unwrap();
    assert_eq!(journal.entries.len(), 1);
}
