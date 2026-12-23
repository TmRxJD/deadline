use crate::planning::Graph;
use crate::{
    budget, invalid, nonempty, telemetry, Alternative, Assignment, AttemptOutcome, Event, Journal,
    Phase, Result, Stamp, Target,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Pending,
    Running,
    Blocked,
    Finished,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    DeadlineInfeasible,
    BudgetWarning,
    Retry,
    UnchangedVerification,
    MilestoneDue,
    HardBlocked,
    ModelUnverified,
}

#[derive(Debug, Serialize)]
pub struct Notice {
    pub task_id: Option<String>,
    pub kind: NoticeKind,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct TaskReport {
    pub id: String,
    pub phase: Phase,
    pub state: State,
    pub remaining_ms: u64,
    pub assignment: Option<Assignment>,
    pub telemetry: telemetry::Summary,
}

#[derive(Debug, Serialize)]
pub struct Rebalance {
    pub task_id: String,
    pub alternative: Alternative,
    pub critical_path_saved_ms: u64,
    pub new_critical_path_ms: u64,
    pub fits_target: bool,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub plan_id: String,
    pub sequence: u64,
    pub target: Target,
    pub elapsed_ms: u64,
    pub wall_unix_ms: u64,
    pub wall_bridge_used: bool,
    pub budget_remaining_ms: u64,
    pub critical_path_ms: u64,
    pub critical_path: Vec<String>,
    pub protected_remaining_ms: u64,
    pub infeasible: bool,
    pub all_finished: bool,
    pub tasks: Vec<TaskReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<budget::Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordinator_telemetry: Option<telemetry::Summary>,
    pub notices: Vec<Notice>,
    pub rebalances: Vec<Rebalance>,
    pub next_checkpoint_in_ms: Option<u64>,
}

pub(crate) struct Progress<'a> {
    state: State,
    remaining_ms: u64,
    assignment: Option<&'a Assignment>,
    milestones: BTreeSet<&'a str>,
    attempts: BTreeMap<&'a str, Attempt<'a>>,
    attempt_reservations: BTreeSet<&'a str>,
    hard_block: Option<&'a str>,
}

struct Attempt<'a> {
    input: &'a str,
    outcome: AttemptOutcome,
    repeated: bool,
    evidence: &'a str,
}

pub(crate) struct Replay<'a> {
    progress: Vec<Progress<'a>>,
    budget: Option<budget::Status>,
}

pub(crate) fn replay<'a>(journal: &'a Journal, graph: &Graph<'a>) -> Result<Replay<'a>> {
    let mut progress: Vec<_> = journal
        .plan
        .tasks
        .iter()
        .map(|task| Progress {
            state: State::Pending,
            remaining_ms: task.estimate_ms,
            assignment: task.assignment.as_ref(),
            milestones: BTreeSet::new(),
            attempts: BTreeMap::new(),
            attempt_reservations: BTreeSet::new(),
            hard_block: None,
        })
        .collect();
    let mut receipts = Vec::new();
    let mut budget_inputs = Vec::new();
    let mut activated_reservations = BTreeSet::new();
    let coordinator_budgeted = journal
        .plan
        .budget
        .as_ref()
        .is_some_and(|policy| policy.tasks.contains_key("_coordinator"));
    for entry in &journal.entries {
        let event = &entry.event;
        let Some(task_id) = event.task_id() else {
            if let Event::Telemetry { receipt } = event {
                if let Some(attribution) = receipt.attribution() {
                    if !(graph.ids.contains_key(attribution.task_id.as_str())
                        || attribution.task_id == "_coordinator" && coordinator_budgeted)
                    {
                        return Err(invalid(format!(
                            "telemetry references unknown task {}",
                            attribution.task_id
                        )));
                    }
                }
                receipts.push(receipt);
                budget_inputs.push(budget::Input::Telemetry(receipt));
            } else if let Event::Budget { transaction } = event {
                if journal.plan.budget.is_none() {
                    return Err(invalid("budget transactions require a plan budget"));
                }
                if let budget::Action::Cancel { reservation, .. } = &transaction.action {
                    if activated_reservations.contains(reservation.as_str()) {
                        return Err(invalid(format!(
                            "already activated reservation {reservation} must be settled"
                        )));
                    }
                }
                budget_inputs.push(budget::Input::Transaction(transaction));
            }
            continue;
        };
        let Some(&index) = graph.ids.get(task_id) else {
            return Err(invalid(format!(
                "unknown task {task_id} at entry {}",
                entry.seq
            )));
        };
        if matches!(event, Event::Started { .. })
            && graph
                .predecessors(index)
                .iter()
                .any(|&before| progress[before].state != State::Finished)
        {
            return Err(invalid(format!(
                "task {task_id} has unfinished dependencies"
            )));
        }
        if let Some(policy) = &journal.plan.budget {
            validate_enrollment(policy, &budget_inputs, &receipts, task_id, event)?;
            if let Event::Started {
                reservation: Some(reservation),
                ..
            }
            | Event::Resumed {
                reservation: Some(reservation),
                ..
            } = event
            {
                if !activated_reservations.insert(reservation.as_str()) {
                    return Err(invalid(format!(
                        "reservation {reservation} already authorized a start or resume"
                    )));
                }
            }
        }
        let task = &journal.plan.tasks[index];
        let state = &mut progress[index];
        if state.state == State::Finished {
            return Err(invalid(format!("task {task_id} is already finished")));
        }
        match event {
            Event::Started { .. } if state.state == State::Pending => state.state = State::Running,
            Event::Estimate {
                remaining_ms,
                evidence,
                ..
            } => {
                nonempty(evidence, "estimate evidence")?;
                if *remaining_ms == 0 {
                    return Err(invalid("use a finish receipt instead of a zero estimate"));
                }
                state.remaining_ms = *remaining_ms;
            }
            Event::Assignment {
                assignment, reason, ..
            } => {
                nonempty(reason, "assignment reason")?;
                assignment.validate()?;
                state.assignment = Some(assignment);
            }
            Event::Milestone {
                milestone_id,
                evidence,
                ..
            } if state.state != State::Pending => {
                nonempty(evidence, "milestone evidence")?;
                if !task
                    .milestones
                    .iter()
                    .any(|milestone| milestone.id == *milestone_id)
                {
                    return Err(invalid(format!(
                        "unknown milestone {milestone_id} for {task_id}"
                    )));
                }
                if !state.milestones.insert(milestone_id) {
                    return Err(invalid(format!(
                        "milestone {milestone_id} was already recorded"
                    )));
                }
            }
            Event::Attempt {
                check,
                input,
                outcome,
                changed,
                evidence,
                reservation,
                ..
            } if state.state != State::Pending => {
                if reservation
                    .as_deref()
                    .is_some_and(|id| !state.attempt_reservations.insert(id))
                {
                    return Err(invalid(format!(
                        "task {task_id} already reported a check for this budget reservation"
                    )));
                }
                nonempty(check, "check name")?;
                nonempty(input, "attempt input identity")?;
                nonempty(evidence, "attempt evidence")?;
                let repeated = !changed
                    && state
                        .attempts
                        .get(check.as_str())
                        .is_some_and(|prior| prior.input == input);
                state.attempts.insert(
                    check,
                    Attempt {
                        input,
                        outcome: *outcome,
                        repeated,
                        evidence,
                    },
                );
            }
            Event::Blocked { hard, evidence, .. } if state.state == State::Running => {
                nonempty(evidence, "blocker evidence")?;
                state.state = State::Blocked;
                state.hard_block = hard.then_some(evidence);
            }
            Event::Resumed { evidence, .. } if state.state == State::Blocked => {
                nonempty(evidence, "resume evidence")?;
                state.state = State::Running;
                state.hard_block = None;
            }
            Event::Finished { evidence, .. } if state.state == State::Running => {
                nonempty(evidence, "finish evidence")?;
                if state.milestones.len() != task.milestones.len() {
                    return Err(invalid(format!("task {task_id} has unrecorded milestones")));
                }
                if task.phase != Phase::Work
                    && state
                        .attempts
                        .values()
                        .any(|attempt| attempt.outcome != AttemptOutcome::Passed)
                {
                    return Err(invalid(format!(
                        "protected phase {task_id} has an unresolved attempt"
                    )));
                }
                state.state = State::Finished;
                state.remaining_ms = 0;
            }
            _ => {
                return Err(invalid(format!(
                    "invalid state transition for {task_id} at entry {}",
                    entry.seq
                )));
            }
        }
    }
    // Validate stream continuity even when the latest receipt is unattributed.
    if !receipts.is_empty() {
        telemetry::summarize(&journal.plan.tasks[0].id, receipts)?;
    }
    let budget = journal
        .plan
        .budget
        .as_ref()
        .map(|policy| budget::evaluate_with_telemetry(policy, budget_inputs).map_err(invalid))
        .transpose()?;
    Ok(Replay { progress, budget })
}

fn validate_enrollment(
    policy: &budget::Policy,
    inputs: &[budget::Input<'_>],
    receipts: &[&telemetry::Receipt],
    task_id: &str,
    event: &Event,
) -> Result<()> {
    let (reference, settled) = match event {
        Event::Started { reservation, .. } | Event::Resumed { reservation, .. } => {
            (reservation.as_deref(), false)
        }
        Event::Attempt { reservation, .. } => (reservation.as_deref(), true),
        Event::Finished { .. } => (None, true),
        _ => return Ok(()),
    };
    let status = budget::evaluate_with_telemetry(
        policy,
        inputs.iter().map(|input| match input {
            budget::Input::Transaction(transaction) => budget::Input::Transaction(transaction),
            budget::Input::Telemetry(receipt) => budget::Input::Telemetry(receipt),
        }),
    )
    .map_err(invalid)?;
    if matches!(event, Event::Finished { .. }) {
        let task = &status.tasks[task_id].balance;
        let unassigned = receipts.iter().any(|receipt| {
            receipt
                .attribution()
                .is_some_and(|attribution| attribution.task_id == task_id)
                && status
                    .unassigned_meters
                    .contains(&budget::Meter::from(*receipt))
        });
        if task.unsettled > 0
            || task.unknown > 0
            || unassigned
            || !status
                .reservations
                .values()
                .any(|hold| hold.task_id == task_id && hold.actual.is_some())
        {
            return Err(invalid(format!(
                "task {task_id} has incomplete budget settlement"
            )));
        }
    } else {
        let valid = reference
            .and_then(|id| status.reservations.get(id))
            .is_some_and(|hold| {
                let valid_activity = !settled
                    || matches!(
                        hold.activity,
                        budget::Activity::Check
                            | budget::Activity::Retry
                            | budget::Activity::Integration
                            | budget::Activity::Verification
                    );
                hold.task_id == task_id
                    && !hold.cancelled
                    && hold.actual.is_some() == settled
                    && valid_activity
            });
        if !valid {
            let state = if settled { "settled" } else { "open" };
            return Err(invalid(format!(
                "task {task_id} requires a matching {state} budget reservation"
            )));
        }
    }
    Ok(())
}

pub fn report(journal: &Journal, now: Stamp) -> Result<Report> {
    if now.elapsed_ms < journal.last_stamp().elapsed_ms {
        return Err(invalid("report elapsed clock predates the latest event"));
    }
    let graph = Graph::new(&journal.plan)?;
    let Replay { progress, budget } = replay(journal, &graph)?;
    let receipts: Vec<_> = journal
        .entries
        .iter()
        .filter_map(|entry| match &entry.event {
            Event::Telemetry { receipt } => Some(receipt),
            _ => None,
        })
        .collect();
    let durations: Vec<_> = progress.iter().map(|state| state.remaining_ms).collect();
    let (critical_path_ms, path) = graph.critical_path(&durations);
    let budget_remaining_ms = remaining_budget(journal, now);
    let infeasible = critical_path_ms > budget_remaining_ms;
    let all_finished = progress.iter().all(|task| task.state == State::Finished);
    let rebalances = if infeasible {
        rebalances(
            journal,
            &graph,
            &durations,
            critical_path_ms,
            budget_remaining_ms,
        )
    } else {
        Vec::new()
    };
    let mut notices = Vec::new();
    if let Some(status) = &budget {
        if let Some(first) = status.warnings.first() {
            notices.push(Notice {
                task_id: None,
                kind: NoticeKind::BudgetWarning,
                message: format!("{} budget warning(s). {first}", status.warnings.len()),
            });
        }
    }
    if infeasible {
        notices.push(Notice {
            task_id: None,
            kind: NoticeKind::DeadlineInfeasible,
            message: format!(
                "Dependency path needs {critical_path_ms} ms with {budget_remaining_ms} ms remaining"
            ),
        });
    }
    let mut next_checkpoint =
        (!all_finished && budget_remaining_ms > 0).then_some(budget_remaining_ms);
    if !infeasible && !all_finished {
        let risk = budget_remaining_ms
            .saturating_sub(critical_path_ms)
            .saturating_add(1);
        next_checkpoint = Some(next_checkpoint.map_or(risk, |next| next.min(risk)));
    }
    let mut tasks = Vec::with_capacity(progress.len());
    let mut protected_remaining_ms = 0u64;
    for (task, state) in journal.plan.tasks.iter().zip(progress) {
        if task.phase != Phase::Work {
            protected_remaining_ms = protected_remaining_ms.saturating_add(state.remaining_ms);
        }
        if state.state != State::Finished {
            for milestone in &task.milestones {
                if state.milestones.contains(milestone.id.as_str()) {
                    continue;
                }
                if let Some(wait) = milestone
                    .due_elapsed_ms
                    .checked_sub(now.elapsed_ms)
                    .filter(|&wait| wait > 0)
                {
                    next_checkpoint = Some(next_checkpoint.map_or(wait, |next| next.min(wait)));
                } else {
                    task_notice(
                        &mut notices,
                        &task.id,
                        NoticeKind::MilestoneDue,
                        format!(
                            "{} requires evidence: {}",
                            milestone.id, milestone.acceptance
                        ),
                    );
                }
            }
            for (check, attempt) in &state.attempts {
                if attempt.outcome != AttemptOutcome::Passed && !attempt.repeated {
                    task_notice(
                        &mut notices,
                        &task.id,
                        NoticeKind::Retry,
                        format!("Review {check} before retrying: {}", attempt.evidence),
                    );
                }
                if attempt.repeated {
                    task_notice(
                        &mut notices,
                        &task.id,
                        NoticeKind::UnchangedVerification,
                        format!("{check} repeated on unchanged input: {}", attempt.input),
                    );
                }
            }
            if let Some(reason) = state.hard_block {
                task_notice(
                    &mut notices,
                    &task.id,
                    NoticeKind::HardBlocked,
                    reason.to_owned(),
                );
            }
            if let Some(assignment) = state
                .assignment
                .filter(|model| model.verified_model.is_none())
            {
                task_notice(
                    &mut notices,
                    &task.id,
                    NoticeKind::ModelUnverified,
                    format!(
                        "Requested model {} has no native identity receipt",
                        assignment.requested_model
                    ),
                );
            }
        }
        tasks.push(TaskReport {
            id: task.id.clone(),
            phase: task.phase,
            state: state.state,
            remaining_ms: state.remaining_ms,
            assignment: state.assignment.cloned(),
            telemetry: telemetry::summarize(&task.id, receipts.iter().copied())?,
        });
    }
    Ok(Report {
        plan_id: journal.plan.id.clone(),
        sequence: journal.entries.last().map_or(0, |entry| entry.seq),
        target: journal.plan.target,
        elapsed_ms: now.elapsed_ms,
        wall_unix_ms: now.wall_unix_ms,
        wall_bridge_used: now.bridge || journal.entries.iter().any(|entry| entry.stamp.bridge),
        budget_remaining_ms,
        critical_path_ms,
        critical_path: path
            .into_iter()
            .map(|index| journal.plan.tasks[index].id.clone())
            .collect(),
        protected_remaining_ms,
        infeasible,
        all_finished,
        tasks,
        budget,
        coordinator_telemetry: (journal
            .plan
            .budget
            .as_ref()
            .is_some_and(|policy| policy.tasks.contains_key("_coordinator"))
            && !graph.ids.contains_key("_coordinator"))
        .then(|| telemetry::summarize("_coordinator", receipts.iter().copied()))
        .transpose()?,
        notices,
        rebalances,
        next_checkpoint_in_ms: next_checkpoint,
    })
}

fn remaining_budget(journal: &Journal, now: Stamp) -> u64 {
    match journal.plan.target {
        Target::Soft { budget_ms } => budget_ms.saturating_sub(now.elapsed_ms),
        Target::Explicit { deadline_unix_ms } => {
            let elapsed_budget = deadline_unix_ms.saturating_sub(journal.opened.wall_unix_ms);
            let wall_remaining = deadline_unix_ms.saturating_sub(now.wall_unix_ms);
            wall_remaining.min(elapsed_budget.saturating_sub(now.elapsed_ms))
        }
    }
}

fn task_notice(notices: &mut Vec<Notice>, task_id: &str, kind: NoticeKind, message: String) {
    notices.push(Notice {
        task_id: Some(task_id.to_owned()),
        kind,
        message,
    });
}

fn rebalances(
    journal: &Journal,
    graph: &Graph<'_>,
    durations: &[u64],
    current_path: u64,
    budget: u64,
) -> Vec<Rebalance> {
    let mut result = Vec::new();
    let mut projected = durations.to_vec();
    for (index, task) in journal.plan.tasks.iter().enumerate() {
        for alternative in &task.alternatives {
            let estimate = alternative
                .estimate_ms
                .saturating_add(alternative.costs.transition_ms);
            if estimate >= durations[index] {
                continue;
            }
            projected[index] = estimate;
            let (new_path, _) = graph.critical_path(&projected);
            if new_path < current_path {
                result.push(Rebalance {
                    task_id: task.id.clone(),
                    alternative: alternative.clone(),
                    critical_path_saved_ms: current_path - new_path,
                    new_critical_path_ms: new_path,
                    fits_target: new_path <= budget,
                });
            }
        }
        projected[index] = durations[index];
    }
    result.sort_by(|a, b| {
        a.new_critical_path_ms
            .cmp(&b.new_critical_path_ms)
            .then_with(|| a.task_id.cmp(&b.task_id))
            .then_with(|| a.alternative.id.cmp(&b.alternative.id))
    });
    result
}
