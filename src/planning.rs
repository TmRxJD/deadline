use crate::{budget, invalid, nonempty, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub id: String,
    pub target: Target,
    pub tasks: Vec<Task>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<budget::Policy>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Explicit { deadline_unix_ms: u64 },
    Soft { budget_ms: u64 },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Work,
    Integration,
    Verification,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub id: String,
    pub phase: Phase,
    pub estimate_ms: u64,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub assignment: Option<Assignment>,
    #[serde(default)]
    pub milestones: Vec<Milestone>,
    #[serde(default)]
    pub alternatives: Vec<Alternative>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub requested_model: String,
    #[serde(default)]
    pub fallback_model: Option<String>,
    #[serde(default)]
    pub verified_model: Option<VerifiedModel>,
}

impl Assignment {
    pub(crate) fn validate(&self) -> Result<()> {
        nonempty(&self.requested_model, "requested model")?;
        if let Some(fallback) = &self.fallback_model {
            nonempty(fallback, "fallback model")?;
        }
        if let Some(actual) = &self.verified_model {
            nonempty(&actual.model, "verified model")?;
            nonempty(&actual.evidence, "verified model evidence")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedModel {
    pub model: String,
    pub evidence: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Milestone {
    pub id: String,
    pub due_elapsed_ms: u64,
    pub acceptance: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Alternative {
    pub id: String,
    pub action: AlternativeAction,
    pub estimate_ms: u64,
    pub costs: AlternativeCosts,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AlternativeAction {
    Reassign { model: String },
    ReduceScope { omitted: String },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AlternativeCosts {
    pub transition_ms: u64,
    pub incremental_money_micros: Option<i64>,
    pub tradeoff: String,
}

pub(crate) struct Graph<'a> {
    pub ids: BTreeMap<&'a str, usize>,
    order: Vec<usize>,
    predecessors: Vec<Vec<usize>>,
}

impl<'a> Graph<'a> {
    pub fn new(plan: &'a Plan) -> Result<Self> {
        nonempty(&plan.id, "plan id")?;
        if plan.tasks.is_empty() {
            return Err(invalid("plan must contain at least one task"));
        }
        if matches!(
            plan.target,
            Target::Soft { budget_ms: 0 }
                | Target::Explicit {
                    deadline_unix_ms: 0
                }
        ) {
            return Err(invalid("deadline must be positive"));
        }

        let mut ids = BTreeMap::new();
        for (index, task) in plan.tasks.iter().enumerate() {
            validate_task(task)?;
            if ids.insert(task.id.as_str(), index).is_some() {
                return Err(invalid(format!("duplicate task {}", task.id)));
            }
        }

        if let Some(policy) = &plan.budget {
            if ids.keys().any(|id| !policy.tasks.contains_key(*id))
                || policy
                    .tasks
                    .keys()
                    .any(|id| id != "_coordinator" && !ids.contains_key(id.as_str()))
            {
                return Err(invalid(
                    "budget task IDs must match the plan, with optional _coordinator",
                ));
            }
            let protected: BTreeSet<_> = plan
                .tasks
                .iter()
                .filter(|task| task.phase != Phase::Work)
                .map(|task| &task.id)
                .collect();
            if protected.into_iter().ne(policy.completion_tasks.iter()) {
                return Err(invalid(
                    "budget completion tasks must match the protected phases",
                ));
            }
        }

        let mut predecessors = vec![Vec::new(); plan.tasks.len()];
        let mut successors = vec![Vec::new(); plan.tasks.len()];
        for (index, task) in plan.tasks.iter().enumerate() {
            for dependency in &task.depends_on {
                let Some(&before) = ids.get(dependency.as_str()) else {
                    return Err(invalid(format!(
                        "task {} depends on unknown task {dependency}",
                        task.id
                    )));
                };
                if predecessors[index].contains(&before) {
                    return Err(invalid(format!(
                        "task {} repeats dependency {dependency}",
                        task.id
                    )));
                }
                predecessors[index].push(before);
                successors[before].push(index);
            }
        }

        let mut degrees: Vec<_> = predecessors.iter().map(Vec::len).collect();
        let mut ready: BTreeSet<_> = degrees
            .iter()
            .enumerate()
            .filter_map(|(index, &degree)| (degree == 0).then_some(index))
            .collect();
        let mut order = Vec::with_capacity(degrees.len());
        while let Some(next) = ready.pop_first() {
            order.push(next);
            for &after in &successors[next] {
                degrees[after] -= 1;
                if degrees[after] == 0 {
                    ready.insert(after);
                }
            }
        }
        if order.len() != degrees.len() {
            return Err(invalid("task dependency graph contains a cycle"));
        }
        Ok(Self {
            ids,
            order,
            predecessors,
        })
    }

    pub fn predecessors(&self, index: usize) -> &[usize] {
        &self.predecessors[index]
    }

    pub fn critical_path(&self, durations: &[u64]) -> (u64, Vec<usize>) {
        let mut costs = vec![0u64; durations.len()];
        let mut previous = vec![None; durations.len()];
        let mut endpoint = None;
        let mut maximum = 0;
        for &task in &self.order {
            if let Some(&before) = self.predecessors(task).iter().max_by_key(|&&id| costs[id]) {
                previous[task] = Some(before);
                costs[task] = costs[before];
            }
            costs[task] = costs[task].saturating_add(durations[task]);
            if costs[task] > maximum {
                maximum = costs[task];
                endpoint = Some(task);
            }
        }
        let mut path = Vec::new();
        while let Some(task) = endpoint {
            if durations[task] > 0 {
                path.push(task);
            }
            endpoint = previous[task];
        }
        path.reverse();
        (maximum, path)
    }
}

fn validate_task(task: &Task) -> Result<()> {
    nonempty(&task.id, "task id")?;
    if task.estimate_ms == 0 {
        return Err(invalid(format!("task {} has a zero estimate", task.id)));
    }
    if let Some(assignment) = &task.assignment {
        assignment.validate()?;
    }
    let mut milestone_ids = BTreeSet::new();
    for milestone in &task.milestones {
        nonempty(&milestone.id, "milestone id")?;
        nonempty(&milestone.acceptance, "milestone acceptance")?;
        if !milestone_ids.insert(&milestone.id) {
            return Err(invalid(format!("duplicate milestone {}", milestone.id)));
        }
    }
    if task.phase != Phase::Work && !task.alternatives.is_empty() {
        return Err(invalid("integration and verification tasks are protected"));
    }
    let mut alternative_ids = BTreeSet::new();
    for alternative in &task.alternatives {
        nonempty(&alternative.id, "alternative id")?;
        nonempty(&alternative.costs.tradeoff, "alternative tradeoff")?;
        match &alternative.action {
            AlternativeAction::Reassign { model } => nonempty(model, "alternative model")?,
            AlternativeAction::ReduceScope { omitted } => nonempty(omitted, "omitted scope")?,
        }
        if !alternative_ids.insert(&alternative.id) {
            return Err(invalid(format!("duplicate alternative {}", alternative.id)));
        }
    }
    Ok(())
}
