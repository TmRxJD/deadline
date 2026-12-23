//! Binding four-resource accounting for the shared journal.

use crate::telemetry::{self, Metric, Observation, Receipt};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Hard allocations and reservations use whole units.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    pub actor_time_ms: u64,
    pub tokens: u64,
    pub cost_micros: u64,
    pub iterations: u64,
}

/// One ISO-style currency code applies to all monetary entries.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub currency: String,
    pub project: Resources,
    pub completion_reserve: Resources,
    pub tasks: BTreeMap<String, Resources>,
    pub completion_tasks: BTreeSet<String>,
}

/// A null field means the actual use is unknown. Zero requires evidence like
/// any other value. Time is actor/job elapsed time, summed across actors.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Actual {
    pub actor_time_ms: Option<u64>,
    pub tokens: Option<u64>,
    pub cost_micros: Option<u64>,
    pub iterations: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Orchestration,
    Worker,
    Tool,
    Check,
    Retry,
    Integration,
    Verification,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Meter {
    pub stream_id: String,
    pub epoch: u64,
    pub receipt_id: String,
}

impl From<&Receipt> for Meter {
    fn from(receipt: &Receipt) -> Self {
        Self {
            stream_id: receipt.stream_id.clone(),
            epoch: receipt.epoch,
            receipt_id: receipt.receipt_id.clone(),
        }
    }
}

/// Use a stable operation ID for retries of a journal write. A real rerun
/// requires a new reservation and operation ID.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Transaction {
    pub id: String,
    pub action: Action,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Reserve {
        task_id: String,
        actor: String,
        activity: Activity,
        maximum: Resources,
        evidence: String,
    },
    Settle {
        reservation: String,
        actual: Actual,
        #[serde(default)]
        meters: Vec<Meter>,
        evidence: String,
    },
    Reconcile {
        reservation: String,
        actual: Actual,
        #[serde(default)]
        meters: Vec<Meter>,
        evidence: String,
    },
    Cancel {
        reservation: String,
        evidence: String,
    },
    Transfer {
        from: Option<String>,
        to: Option<String>,
        amount: Resources,
        authority: String,
        evidence: String,
    },
    Progress {
        task_id: String,
        basis_points: u16,
        evidence: String,
    },
}

impl Action {
    fn evidence(&self) -> &str {
        match self {
            Self::Reserve { evidence, .. }
            | Self::Settle { evidence, .. }
            | Self::Reconcile { evidence, .. }
            | Self::Cancel { evidence, .. }
            | Self::Transfer { evidence, .. }
            | Self::Progress { evidence, .. } => evidence,
        }
    }
}

/// Feed observations in journal order. A meter must be observed before it can
/// be claimed. A pending meter blocks new holds until assigned to a settlement.
#[derive(Clone, Copy)]
pub enum Input<'a> {
    Transaction(&'a Transaction),
    Telemetry(&'a Receipt),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct Totals {
    pub actor_time_ms: u128,
    pub tokens: u128,
    pub cost_micros: u128,
    pub iterations: u128,
}

impl Totals {
    const ZERO: Self = Self::new([0; 4]);

    const fn new([actor_time_ms, tokens, cost_micros, iterations]: [u128; 4]) -> Self {
        Self {
            actor_time_ms,
            tokens,
            cost_micros,
            iterations,
        }
    }

    const fn values(self) -> [u128; 4] {
        [
            self.actor_time_ms,
            self.tokens,
            self.cost_micros,
            self.iterations,
        ]
    }

    fn combine(self, other: Self, f: impl Fn(u128, u128) -> u128) -> Self {
        let other = other.values();
        let mut index = 0;
        Self::new(self.values().map(|left| {
            let value = f(left, other[index]);
            index += 1;
            value
        }))
    }

    fn add(self, other: Self) -> Self {
        self.combine(other, |left, right| left + right)
    }

    fn minus(self, other: Self) -> Self {
        self.combine(other, u128::saturating_sub)
    }

    fn fits(self, limit: Self) -> bool {
        self.values()
            .into_iter()
            .zip(limit.values())
            .all(|(x, bound)| x <= bound)
    }
}

impl From<Resources> for Totals {
    fn from(value: Resources) -> Self {
        Self::new([
            value.actor_time_ms.into(),
            value.tokens.into(),
            value.cost_micros.into(),
            value.iterations.into(),
        ])
    }
}

impl Actual {
    fn values(self) -> [Option<u64>; 4] {
        [
            self.actor_time_ms,
            self.tokens,
            self.cost_micros,
            self.iterations,
        ]
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Balance {
    pub allocation: Totals,
    pub spent: Totals,
    pub held: Totals,
    pub available: Totals,
    pub overrun: Totals,
    pub unsettled: usize,
    pub unknown: usize,
}

impl Balance {
    fn used(&self) -> Totals {
        self.spent.add(self.held)
    }

    fn finalize(&mut self) {
        self.available = self.allocation.minus(self.used());
        self.overrun = self.spent.minus(self.allocation);
    }

    fn record(&mut self, maximum: Resources, state: &State) {
        match state {
            State::Open => {
                self.held = self.held.add(maximum.into());
                self.unsettled += 1;
            }
            State::Settled { actual, .. } => {
                let maxima = Totals::from(maximum).values();
                let actuals = actual.values();
                let mut known = [0; 4];
                let mut held = [0; 4];
                for (index, actual) in actuals.into_iter().enumerate() {
                    if let Some(value) = actual {
                        known[index] = value.into();
                    } else {
                        held[index] = maxima[index];
                    }
                }
                self.spent = self.spent.add(Totals::new(known));
                self.held = self.held.add(Totals::new(held));
                self.unknown += usize::from(actuals.contains(&None));
            }
            State::Cancelled => {}
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TaskStatus {
    pub balance: Balance,
    pub completion: bool,
    pub progress_basis_points: Option<u16>,
    /// Extrapolation from measured spend and reported work progress.
    pub estimated_remaining: Option<Totals>,
}

#[derive(Debug, Serialize)]
pub struct ReservationStatus {
    pub task_id: String,
    pub actor: String,
    pub activity: Activity,
    pub maximum: Resources,
    pub actual: Option<Actual>,
    pub cancelled: bool,
    pub reservation_overrun: Totals,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub currency: String,
    pub project: Balance,
    pub unallocated: Totals,
    pub completion_reserve_remaining: Totals,
    pub completion_reserve_available: Totals,
    pub ordinary_capacity_available: Totals,
    pub tasks: BTreeMap<String, TaskStatus>,
    pub reservations: BTreeMap<String, ReservationStatus>,
    pub unassigned_meters: BTreeSet<Meter>,
    pub warnings: Vec<String>,
    pub forecast_caveat: &'static str,
}

enum State {
    Open,
    Settled {
        actual: Actual,
        meters: BTreeSet<Meter>,
    },
    Cancelled,
}

struct Hold<'a> {
    task_id: &'a str,
    actor: &'a str,
    activity: Activity,
    maximum: Resources,
    state: State,
}

struct Ledger<'a> {
    policy: &'a Policy,
    caps: BTreeMap<&'a str, Totals>,
    holds: BTreeMap<&'a str, Hold<'a>>,
    receipts: BTreeMap<Meter, &'a Receipt>,
    unassigned: BTreeSet<Meter>,
    progress: BTreeMap<&'a str, u16>,
}

fn sum(values: impl IntoIterator<Item = Totals>) -> Totals {
    values.into_iter().fold(Totals::ZERO, Totals::add)
}

fn required(value: &str, field: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} must be nonempty"));
    }
    Ok(())
}

impl Policy {
    fn validate_caps(&self, caps: &BTreeMap<&str, Totals>) -> Result<(), String> {
        let project = self.project.into();
        let combined = sum(caps.values().copied());
        let ordinary = sum(caps
            .iter()
            .filter_map(|(&id, cap)| (!self.completion_tasks.contains(id)).then_some(*cap)));
        if !combined.fits(project) {
            return Err("task allocations exceed the project allocation".into());
        }
        if !ordinary.add(self.completion_reserve.into()).fits(project) {
            return Err("ordinary task allocations encroach on the completion reserve".into());
        }
        Ok(())
    }

    /// Structural validation. The journal additionally links phases and task IDs.
    pub fn validate(&self) -> Result<(), String> {
        if self.currency.len() != 3 || !self.currency.bytes().all(|c| c.is_ascii_uppercase()) {
            return Err("currency must use three uppercase letters".into());
        }
        if self.tasks.is_empty() {
            return Err("budget must contain at least one task allocation".into());
        }
        for id in self.tasks.keys() {
            required(id, "budget task ID")?;
        }
        for id in &self.completion_tasks {
            if !self.tasks.contains_key(id) {
                return Err(format!("completion task {id} has no allocation"));
            }
        }
        if self.completion_tasks.is_empty() && Totals::from(self.completion_reserve) != Totals::ZERO
        {
            return Err("completion reserve requires a completion task".into());
        }
        self.validate_caps(&self.initial_caps())
    }

    fn initial_caps(&self) -> BTreeMap<&str, Totals> {
        self.tasks
            .iter()
            .map(|(id, cap)| (id.as_str(), (*cap).into()))
            .collect()
    }
}

impl<'a> Ledger<'a> {
    fn task_cap(&self, id: &str) -> Result<Totals, String> {
        self.caps
            .get(id)
            .copied()
            .ok_or_else(|| format!("unknown budget task {id}"))
    }

    fn balances(&self) -> (Balance, Balance, Balance, BTreeMap<&'a str, Balance>) {
        let mut project = Balance {
            allocation: self.policy.project.into(),
            ..Balance::default()
        };
        let mut completion = Balance::default();
        let mut ordinary = Balance::default();
        let mut tasks: BTreeMap<_, _> = self
            .caps
            .iter()
            .map(|(&id, &allocation)| {
                (
                    id,
                    Balance {
                        allocation,
                        ..Balance::default()
                    },
                )
            })
            .collect();
        for hold in self.holds.values() {
            project.record(hold.maximum, &hold.state);
            if self.policy.completion_tasks.contains(hold.task_id) {
                completion.record(hold.maximum, &hold.state);
            } else {
                ordinary.record(hold.maximum, &hold.state);
            }
            if let Some(task) = tasks.get_mut(hold.task_id) {
                task.record(hold.maximum, &hold.state);
            }
        }
        project.finalize();
        for balance in tasks.values_mut() {
            balance.finalize();
        }
        (project, completion, ordinary, tasks)
    }

    fn observe(&mut self, receipt: &'a Receipt) -> Result<(), String> {
        let meter = Meter::from(receipt);
        if let Some(previous) = self.receipts.get(&meter) {
            if *previous != receipt {
                return Err(format!("conflicting budget meter {}", meter.receipt_id));
            }
            return Ok(());
        }
        if !matches!(receipt.observation, Observation::Activity { .. }) {
            if let Some(attribution) = receipt.attribution() {
                self.task_cap(&attribution.task_id)?;
                self.unassigned.insert(meter.clone());
            }
        }
        self.receipts.insert(meter, receipt);
        Ok(())
    }

    fn reserve(
        &mut self,
        id: &'a str,
        task_id: &'a str,
        actor: &'a str,
        activity: Activity,
        maximum: Resources,
    ) -> Result<(), String> {
        self.task_cap(task_id)?;
        required(actor, "budget actor")?;
        if maximum.iterations == 0 || maximum.actor_time_ms == 0 {
            return Err("reservation requires positive iterations and actor time".into());
        }
        let (project, _, ordinary, tasks) = self.balances();
        if project.unknown != 0 || !self.unassigned.is_empty() {
            return Err("unresolved usage blocks new budget reservations".into());
        }
        let requested = Totals::from(maximum);
        if !requested.fits(tasks[task_id].available) {
            return Err(format!(
                "reservation {id} exceeds available task allocation for {task_id}"
            ));
        }
        if !requested.fits(project.available) {
            return Err(format!(
                "reservation {id} exceeds available project allocation"
            ));
        }
        if !self.policy.completion_tasks.contains(task_id)
            && !ordinary
                .used()
                .add(requested)
                .add(self.policy.completion_reserve.into())
                .fits(project.allocation)
        {
            return Err(format!(
                "reservation {id} encroaches on the protected completion reserve"
            ));
        }
        self.holds.insert(
            id,
            Hold {
                task_id,
                actor,
                activity,
                maximum,
                state: State::Open,
            },
        );
        Ok(())
    }

    fn measured_tokens(&self, task: &str, meters: &BTreeSet<Meter>) -> Result<Option<u64>, String> {
        let mut selected = Vec::new();
        for (key, receipt) in &self.receipts {
            if meters.contains(key) {
                if receipt.attribution().map(|value| value.task_id.as_str()) != Some(task)
                    || matches!(receipt.observation, Observation::Activity { .. })
                {
                    return Err(format!(
                        "meter {} cannot account for task {task}",
                        key.receipt_id
                    ));
                }
                selected.push((*receipt).clone());
            } else if let Observation::Snapshot {
                previous_sequence,
                counters,
                ..
            } = &receipt.observation
            {
                let mut baseline = (*receipt).clone();
                baseline.observation = Observation::Snapshot {
                    attribution: None,
                    previous_sequence: *previous_sequence,
                    counters: counters.clone(),
                };
                selected.push(baseline);
            }
        }
        let metrics = telemetry::summarize(task, &selected)
            .map_err(|error| error.to_string())?
            .metrics;
        let value = |metric| {
            metrics
                .get(&metric)
                .filter(|coverage| coverage.measured_receipts as u128 == meters.len() as u128)
                .and_then(|coverage| coverage.known)
        };
        match value(Metric::InputTokens).zip(value(Metric::OutputTokens)) {
            Some((input, output)) => input
                .checked_add(output)
                .map(Some)
                .ok_or_else(|| "metered token count overflow".into()),
            None => Ok(None),
        }
    }

    fn settle(
        &mut self,
        id: &str,
        mut actual: Actual,
        new_meters: &[Meter],
        reconcile: bool,
    ) -> Result<(), String> {
        let hold = self
            .holds
            .get(id)
            .ok_or_else(|| format!("unknown reservation {id}"))?;
        let (previous, mut meters) = match (&hold.state, reconcile) {
            (State::Open, false) => (None, BTreeSet::new()),
            (State::Settled { actual, meters }, true) => (Some(*actual), meters.clone()),
            _ => {
                return Err(format!(
                    "invalid settlement transition for reservation {id}"
                ))
            }
        };
        for meter in new_meters {
            if !self.unassigned.contains(meter) || !meters.insert(meter.clone()) {
                return Err(format!(
                    "meter {} is absent or already charged",
                    meter.receipt_id
                ));
            }
        }
        if !meters.is_empty() {
            let measured = self.measured_tokens(hold.task_id, &meters)?;
            if actual.tokens.is_some() && actual.tokens != measured {
                return Err(format!(
                    "manual token amount disagrees with metered total for {id}"
                ));
            }
            actual.tokens = measured;
        }
        if actual.iterations == Some(0) {
            return Err("settlement requires at least one iteration for started activity".into());
        }
        if let Some(previous) = previous {
            let changed_known = previous
                .values()
                .into_iter()
                .zip(actual.values())
                .any(|(old, new)| old.is_some() && old != new);
            if changed_known {
                return Err(format!(
                    "reconciliation cannot rewrite known usage for {id}"
                ));
            }
        }
        for meter in new_meters {
            self.unassigned.remove(meter);
        }
        let hold = self
            .holds
            .get_mut(id)
            .ok_or_else(|| format!("unknown reservation {id}"))?;
        hold.state = State::Settled { actual, meters };
        Ok(())
    }

    fn transfer(
        &mut self,
        from: Option<&'a str>,
        to: Option<&'a str>,
        amount: Resources,
        authority: &str,
    ) -> Result<(), String> {
        required(authority, "transfer authority")?;
        let amount = Totals::from(amount);
        if from == to || amount == Totals::ZERO {
            return Err("transfer requires distinct endpoints and a positive amount".into());
        }
        let (project, _, _, tasks) = self.balances();
        if project.unknown != 0 || !self.unassigned.is_empty() {
            return Err("unresolved usage blocks budget transfers".into());
        }
        let mut caps = self.caps.clone();
        if let Some(id) = from {
            let current = self.task_cap(id)?;
            if !amount.fits(tasks[id].available) {
                return Err(format!("transfer exceeds unused allocation for {id}"));
            }
            caps.insert(id, current.minus(amount));
        }
        if let Some(id) = to {
            let current = self.task_cap(id)?;
            caps.insert(id, current.add(amount));
        }
        self.policy.validate_caps(&caps)?;
        self.caps = caps;
        Ok(())
    }

    fn record(&mut self, transaction: &'a Transaction) -> Result<(), String> {
        required(&transaction.id, "transaction ID")?;
        required(transaction.action.evidence(), "budget evidence")?;
        match &transaction.action {
            Action::Reserve {
                task_id,
                actor,
                activity,
                maximum,
                ..
            } => self.reserve(&transaction.id, task_id, actor, *activity, *maximum),
            Action::Settle {
                reservation,
                actual,
                meters,
                ..
            } => self.settle(reservation, *actual, meters, false),
            Action::Reconcile {
                reservation,
                actual,
                meters,
                ..
            } => self.settle(reservation, *actual, meters, true),
            Action::Cancel { reservation, .. } => {
                let hold = self
                    .holds
                    .get_mut(reservation.as_str())
                    .ok_or_else(|| format!("unknown reservation {reservation}"))?;
                if !matches!(hold.state, State::Open) {
                    return Err(format!(
                        "only a never-started open reservation can be cancelled: {reservation}"
                    ));
                }
                hold.state = State::Cancelled;
                Ok(())
            }
            Action::Transfer {
                from,
                to,
                amount,
                authority,
                ..
            } => self.transfer(from.as_deref(), to.as_deref(), *amount, authority),
            Action::Progress {
                task_id,
                basis_points,
                ..
            } => {
                self.task_cap(task_id)?;
                if *basis_points > 10_000 {
                    return Err(format!("progress for {task_id} exceeds 100 percent"));
                }
                self.progress.insert(task_id, *basis_points);
                Ok(())
            }
        }
    }

    fn status(self) -> Status {
        let (project, completion, ordinary, task_balances) = self.balances();
        let mut warnings = Vec::new();
        if project.unknown != 0 || !self.unassigned.is_empty() {
            warnings.push("Unresolved usage blocks new reservations and transfers.".into());
        }
        if project.overrun != Totals::ZERO {
            warnings.push("Known project usage exceeded one or more hard allocations.".into());
        }
        if !ordinary
            .spent
            .add(self.policy.completion_reserve.into())
            .fits(project.allocation)
        {
            warnings.push("Ordinary work overran protected completion capacity.".into());
        }
        let tasks = task_balances
            .into_iter()
            .map(|(id, balance)| {
                let progress = self.progress.get(id).copied();
                let estimate = remaining(progress, balance, !self.unassigned.is_empty());
                if balance.overrun != Totals::ZERO {
                    warnings.push(format!("Task {id} exceeded one or more hard allocations."));
                }
                if estimate
                    .is_some_and(|estimate| !estimate.fits(balance.allocation.minus(balance.spent)))
                {
                    warnings.push(format!(
                        "Task {id} is spending faster than its reported progress can sustain."
                    ));
                }
                (
                    id.to_owned(),
                    TaskStatus {
                        balance,
                        completion: self.policy.completion_tasks.contains(id),
                        progress_basis_points: progress,
                        estimated_remaining: estimate,
                    },
                )
            })
            .collect();
        let reservations = self
            .holds
            .into_iter()
            .map(|(id, hold)| {
                let actual = match &hold.state {
                    State::Settled { actual, .. } => Some(*actual),
                    _ => None,
                };
                let reservation_overrun = actual.map_or(Totals::ZERO, |actual| {
                    Totals::new(actual.values().map(|value| value.unwrap_or(0).into()))
                        .minus(hold.maximum.into())
                });
                if reservation_overrun != Totals::ZERO {
                    warnings.push(format!("Reservation {id} exceeded its preflight maximum."));
                }
                (
                    id.to_owned(),
                    ReservationStatus {
                        task_id: hold.task_id.to_owned(),
                        actor: hold.actor.to_owned(),
                        activity: hold.activity,
                        maximum: hold.maximum,
                        actual,
                        cancelled: matches!(hold.state, State::Cancelled),
                        reservation_overrun,
                    },
                )
            })
            .collect();
        let reserve = Totals::from(self.policy.completion_reserve);
        let ordinary_limit = project.allocation.minus(reserve);
        let reserve_remaining = reserve.minus(completion.spent);
        let reserve_available = reserve
            .minus(completion.used())
            .combine(project.available, u128::min);
        Status {
            currency: self.policy.currency.clone(),
            project,
            unallocated: project.allocation.minus(sum(self.caps.into_values())),
            completion_reserve_remaining: reserve_remaining,
            completion_reserve_available: reserve_available,
            ordinary_capacity_available: ordinary_limit.minus(ordinary.used())
                .combine(project.available, u128::min),
            tasks,
            reservations,
            unassigned_meters: self.unassigned,
            warnings,
            forecast_caveat: "Estimates extrapolate reported task progress at the observed spend rate. Parallel actor time is additive. Active, missing or unattributed usage and changes in remaining work can affect the forecast.",
        }
    }
}

fn remaining(progress: Option<u16>, balance: Balance, unassigned: bool) -> Option<Totals> {
    let progress = u128::from(progress?);
    if progress == 0 || balance.unknown != 0 || balance.unsettled != 0 || unassigned {
        return None;
    }
    let estimate = balance
        .spent
        .values()
        .map(|value| value.saturating_mul(10_000 - progress).div_ceil(progress));
    Some(Totals::new(estimate))
}

/// Replay a journal containing manually evidenced usage.
pub fn evaluate<'a>(
    policy: &'a Policy,
    transactions: impl IntoIterator<Item = &'a Transaction>,
) -> Result<Status, String> {
    evaluate_with_telemetry(policy, transactions.into_iter().map(Input::Transaction))
}

/// Replay in journal order to enforce historical admission without retroactively
/// applying later evidence. The journal writer holds its exclusive lock across
/// reading, prospective replay, and append.
pub fn evaluate_with_telemetry<'a>(
    policy: &'a Policy,
    entries: impl IntoIterator<Item = Input<'a>>,
) -> Result<Status, String> {
    policy.validate()?;
    let mut ledger = Ledger {
        policy,
        caps: policy.initial_caps(),
        holds: BTreeMap::new(),
        receipts: BTreeMap::new(),
        unassigned: BTreeSet::new(),
        progress: BTreeMap::new(),
    };
    let mut transactions = BTreeMap::new();
    for entry in entries {
        match entry {
            Input::Telemetry(receipt) => ledger.observe(receipt)?,
            Input::Transaction(transaction) => {
                if let Some(previous) = transactions.insert(transaction.id.as_str(), transaction) {
                    if previous != transaction {
                        return Err(format!(
                            "conflicting budget transaction ID {}",
                            transaction.id
                        ));
                    }
                } else {
                    ledger.record(transaction)?;
                }
            }
        }
    }
    Ok(ledger.status())
}
