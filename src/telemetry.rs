//! Task accounting from metadata-only receipts. Pass the entire local receipt log
//! to [summarize] so native counter boundaries from other tasks are visible.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Codex,
    Hermes,
    Normalized,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    Turns,
    ToolCalls,
    ModelCalls,
    TotalTokens,
    InputTokens,
    CachedInputTokens,
    UncachedInputTokens,
    CacheWriteInputTokens,
    OutputTokens,
    ReasoningOutputTokens,
    ModelVisibleBytes,
}

/// Missing keys describe metrics outside this receipt's scope. A null value
/// describes a metric in scope whose value could not be measured.
pub type Counters = BTreeMap<Metric, Option<u64>>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Attribution {
    pub task_id: String,
    /// Only set when the whole counter interval belongs to this model.
    pub model: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Observation {
    /// An independently identified usage delta (e.g. an individual model request).
    Usage {
        attribution: Attribution,
        counters: Counters,
    },
    /// Native cumulative counters. Receipts without attribution are baselines.
    Snapshot {
        attribution: Option<Attribution>,
        /// The preceding snapshot from this same stream and epoch. Required for
        /// attributable intervals. Without the predecessor, usage remains unknown.
        previous_sequence: Option<u64>,
        counters: Counters,
    },
    /// Directly observed activity, with the occurrence's stable ID as receipt_id.
    Activity {
        attribution: Attribution,
        metric: ActivityMetric,
        value: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityMetric {
    Turns,
    ToolCalls,
    ModelVisibleBytes,
}

impl From<ActivityMetric> for Metric {
    fn from(value: ActivityMetric) -> Self {
        match value {
            ActivityMetric::Turns => Self::Turns,
            ActivityMetric::ToolCalls => Self::ToolCalls,
            ActivityMetric::ModelVisibleBytes => Self::ModelVisibleBytes,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub source: Source,
    /// Host-qualified native conversation or counter-scope ID. A fork gets a
    /// distinct stream and its own baseline, even if it inherits parent counters.
    pub stream_id: String,
    /// Advance on verified counter reset. Record a new baseline before work.
    pub epoch: u64,
    pub receipt_id: String,
    /// Stable collector order within the stream and epoch.
    pub sequence: u64,
    pub observation: Observation,
}

impl Receipt {
    pub fn attribution(&self) -> Option<&Attribution> {
        match &self.observation {
            Observation::Usage { attribution, .. } | Observation::Activity { attribution, .. } => {
                Some(attribution)
            }
            Observation::Snapshot { attribution, .. } => attribution.as_ref(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Coverage {
    /// Sum of known values. Null means there was no measured value.
    pub known: Option<u64>,
    pub measured_receipts: u64,
    pub unknown_receipts: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct Summary {
    pub metrics: BTreeMap<Metric, Coverage>,
    pub by_model: Vec<ModelCoverage>,
    pub by_source: BTreeMap<Source, BTreeMap<Metric, Coverage>>,
    /// Attributed snapshot intervals skipped for a missing baseline or reset.
    pub unresolved_intervals: u64,
}

#[derive(Debug, Serialize)]
pub struct ModelCoverage {
    pub model: Option<String>,
    pub metrics: BTreeMap<Metric, Coverage>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum TelemetryError {
    InvalidIdentity,
    ConflictingReceipt(String),
    ConflictingSequence(String, u64, u64),
    MixedUsageStreams(String, u64),
    InvalidPredecessor(String, u64),
    InvalidMetrics,
    InvalidBreakdown,
    Overflow,
}

impl fmt::Display for TelemetryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidIdentity => write!(f, "telemetry IDs must be nonempty"),
            Self::ConflictingReceipt(id) => write!(f, "conflicting telemetry receipt ID {id}"),
            Self::ConflictingSequence(id, epoch, sequence) => {
                write!(
                    f,
                    "multiple receipts at {id} epoch {epoch} sequence {sequence}"
                )
            }
            Self::MixedUsageStreams(id, epoch) => {
                write!(f, "multiple usage sources or modes for {id} epoch {epoch}")
            }
            Self::InvalidPredecessor(id, sequence) => {
                write!(f, "invalid predecessor for {id} sequence {sequence}")
            }
            Self::InvalidMetrics => write!(f, "unexpected telemetry metric for usage receipt"),
            Self::InvalidBreakdown => write!(f, "telemetry subset exceeds its parent counter"),
            Self::Overflow => write!(f, "telemetry counter overflow"),
        }
    }
}

impl std::error::Error for TelemetryError {}

fn add(left: u64, right: u64) -> Result<u64, TelemetryError> {
    left.checked_add(right).ok_or(TelemetryError::Overflow)
}

fn sum(left: Option<u64>, right: Option<u64>) -> Result<Option<u64>, TelemetryError> {
    left.zip(right)
        .map(|(left, right)| add(left, right))
        .transpose()
}

fn counter(counters: &Counters, metric: Metric) -> Option<u64> {
    counters.get(&metric).copied().flatten()
}

fn validate_usage(counters: &Counters) -> Result<(), TelemetryError> {
    use Metric::*;
    if counters.is_empty()
        || counters
            .keys()
            .any(|metric| matches!(metric, Turns | ToolCalls | ModelVisibleBytes))
    {
        return Err(TelemetryError::InvalidMetrics);
    }
    for (subset, total) in [
        (CachedInputTokens, InputTokens),
        (UncachedInputTokens, InputTokens),
        (CacheWriteInputTokens, UncachedInputTokens),
        (ReasoningOutputTokens, OutputTokens),
        (InputTokens, TotalTokens),
        (OutputTokens, TotalTokens),
    ] {
        if matches!(counter(counters, subset).zip(counter(counters, total)), Some((s, t)) if s > t)
        {
            return Err(TelemetryError::InvalidBreakdown);
        }
    }
    Ok(())
}

fn add_coverage(
    target: &mut BTreeMap<Metric, Coverage>,
    counters: &Counters,
) -> Result<(), TelemetryError> {
    for (&metric, &value) in counters {
        let coverage = target.entry(metric).or_default();
        if let Some(value) = value {
            coverage.known = Some(add(coverage.known.unwrap_or(0), value)?);
            coverage.measured_receipts = add(coverage.measured_receipts, 1)?;
        } else {
            coverage.unknown_receipts = add(coverage.unknown_receipts, 1)?;
        }
    }
    Ok(())
}

fn snapshot_delta(current: &Counters, baseline: Option<&Counters>) -> (Counters, bool) {
    let reset = baseline.is_some_and(|baseline| {
        current.iter().any(|(&metric, &end)| {
            matches!(end.zip(counter(baseline, metric)), Some((end, start)) if end < start)
        })
    });
    let baseline = baseline.filter(|_| !reset);
    let delta = current
        .iter()
        .map(|(&metric, &end)| {
            let start = baseline.and_then(|baseline| counter(baseline, metric));
            let value = end.zip(start).map(|(end, start)| end - start);
            (metric, value)
        })
        .collect();
    (delta, baseline.is_none())
}

#[derive(Default)]
struct Stream<'a> {
    usage_mode: Option<(Source, bool)>,
    baseline: Option<(u64, &'a Counters)>,
}

impl Stream<'_> {
    fn require_mode(&mut self, receipt: &Receipt, cumulative: bool) -> Result<(), TelemetryError> {
        let mode = (receipt.source, cumulative);
        if self.usage_mode.is_some_and(|existing| existing != mode) {
            return Err(TelemetryError::MixedUsageStreams(
                receipt.stream_id.clone(),
                receipt.epoch,
            ));
        }
        self.usage_mode = Some(mode);
        Ok(())
    }
}

/// Sort and deduplicate independently of import order. An explicit snapshot
/// predecessor must be the previous recorded snapshot from the same stream and
/// epoch. The collector owns the assertion that its interval belongs to one
/// task and, when known, one model. The summary reports observed coverage only.
pub fn summarize<'a>(
    task_id: &str,
    receipts: impl IntoIterator<Item = &'a Receipt>,
) -> Result<Summary, TelemetryError> {
    if task_id.trim().is_empty() {
        return Err(TelemetryError::InvalidIdentity);
    }
    let mut ids = BTreeMap::new();
    let mut ordered = BTreeMap::new();
    for receipt in receipts {
        let stream = receipt.stream_id.as_str();
        let id = receipt.receipt_id.as_str();
        if stream.trim().is_empty() || id.trim().is_empty() {
            return Err(TelemetryError::InvalidIdentity);
        }
        if let Some(previous) = ids.insert((stream, receipt.epoch, id), receipt) {
            if previous != receipt {
                return Err(TelemetryError::ConflictingReceipt(id.to_owned()));
            }
            continue;
        }
        if ordered
            .insert((stream, receipt.epoch, receipt.sequence), receipt)
            .is_some()
        {
            return Err(TelemetryError::ConflictingSequence(
                stream.to_owned(),
                receipt.epoch,
                receipt.sequence,
            ));
        }
    }

    let mut result = Summary::default();
    let mut models = BTreeMap::new();
    let mut streams = BTreeMap::<_, Stream<'_>>::new();
    for ((id, epoch, sequence), receipt) in ordered {
        let stream = streams.entry((id, epoch)).or_default();
        let (attribution, counters, unresolved) = match &receipt.observation {
            Observation::Usage {
                attribution,
                counters,
            } => {
                stream.require_mode(receipt, false)?;
                validate_usage(counters)?;
                (attribution, counters.clone(), false)
            }
            Observation::Activity {
                attribution,
                metric,
                value,
            } => (
                attribution,
                Counters::from([((*metric).into(), *value)]),
                false,
            ),
            Observation::Snapshot {
                attribution,
                previous_sequence,
                counters,
            } => {
                stream.require_mode(receipt, true)?;
                validate_usage(counters)?;
                if previous_sequence.is_some_and(|previous| previous >= sequence) {
                    return Err(TelemetryError::InvalidPredecessor(id.to_owned(), sequence));
                }
                let baseline = stream.baseline.replace((sequence, counters));
                let Some(attribution) = attribution else {
                    continue;
                };
                let baseline = baseline
                    .filter(|(previous, _)| Some(*previous) == *previous_sequence)
                    .map(|(_, baseline)| baseline);
                let (delta, missing) = snapshot_delta(counters, baseline);
                validate_usage(&delta)?;
                (attribution, delta, missing)
            }
        };
        if attribution.task_id.trim().is_empty()
            || attribution
                .model
                .as_ref()
                .is_some_and(|model| model.trim().is_empty())
        {
            return Err(TelemetryError::InvalidIdentity);
        }
        if attribution.task_id != task_id {
            continue;
        }
        if unresolved {
            result.unresolved_intervals = add(result.unresolved_intervals, 1)?;
        }
        add_coverage(&mut result.metrics, &counters)?;
        add_coverage(
            result.by_source.entry(receipt.source).or_default(),
            &counters,
        )?;
        add_coverage(
            models.entry(attribution.model.clone()).or_default(),
            &counters,
        )?;
    }

    result.by_model = models
        .into_iter()
        .map(|(model, metrics)| ModelCoverage { model, metrics })
        .collect();
    Ok(result)
}

/// Counters in Codex rollout 'total_token_usage'. App-server camelCase names
/// are accepted for the corresponding 'thread/tokenUsage/updated' total.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CodexTotals {
    #[serde(alias = "inputTokens")]
    pub input_tokens: Option<u64>,
    #[serde(alias = "cachedInputTokens")]
    pub cached_input_tokens: Option<u64>,
    #[serde(alias = "cacheWriteInputTokens")]
    pub cache_write_input_tokens: Option<u64>,
    #[serde(alias = "outputTokens")]
    pub output_tokens: Option<u64>,
    #[serde(alias = "reasoningOutputTokens")]
    pub reasoning_output_tokens: Option<u64>,
    #[serde(alias = "totalTokens")]
    pub total_tokens: Option<u64>,
}

impl CodexTotals {
    /// Use cumulative totals only. Rate-limit-only updates can repeat the last
    /// delta and must not add it a second time.
    pub fn counters(self) -> Result<Counters, TelemetryError> {
        use Metric::*;
        let uncached = self
            .input_tokens
            .zip(self.cached_input_tokens)
            .map(|(total, cached)| {
                total
                    .checked_sub(cached)
                    .ok_or(TelemetryError::InvalidBreakdown)
            })
            .transpose()?;
        let total = match self.total_tokens {
            Some(total) => Some(total),
            None => sum(self.input_tokens, self.output_tokens)?,
        };
        let counters = Counters::from([
            (TotalTokens, total),
            (InputTokens, self.input_tokens),
            (CachedInputTokens, self.cached_input_tokens),
            (UncachedInputTokens, uncached),
            (CacheWriteInputTokens, self.cache_write_input_tokens),
            (OutputTokens, self.output_tokens),
            (ReasoningOutputTokens, self.reasoning_output_tokens),
        ]);
        validate_usage(&counters)?;
        Ok(counters)
    }
}

/// Hermes canonical accounting row. These field names match metadata counters
/// from the session log/store. Prompt input includes cache reads and writes.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct HermesTotals {
    pub input_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub api_call_count: Option<u64>,
}

impl HermesTotals {
    pub fn counters(self) -> Result<Counters, TelemetryError> {
        use Metric::*;
        let uncached = sum(self.input_tokens, self.cache_write_tokens)?;
        let input = sum(uncached, self.cache_read_tokens)?;
        let total = match self.total_tokens {
            Some(total) => Some(total),
            None => sum(input, self.output_tokens)?,
        };
        let counters = Counters::from([
            (TotalTokens, total),
            (InputTokens, input),
            (CachedInputTokens, self.cache_read_tokens),
            (UncachedInputTokens, uncached),
            (CacheWriteInputTokens, self.cache_write_tokens),
            (OutputTokens, self.output_tokens),
            (ReasoningOutputTokens, self.reasoning_tokens),
            (ModelCalls, self.api_call_count),
        ]);
        validate_usage(&counters)?;
        Ok(counters)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Metric::*;

    fn attribution(task: &str, model: &str) -> Attribution {
        Attribution {
            task_id: task.to_owned(),
            model: Some(model.to_owned()),
        }
    }

    fn receipt(stream: &str, sequence: u64, observation: Observation) -> Receipt {
        Receipt {
            source: Source::Codex,
            stream_id: stream.to_owned(),
            epoch: 0,
            receipt_id: format!("event-{sequence}"),
            sequence,
            observation,
        }
    }

    fn snapshot(
        stream: &str,
        sequence: u64,
        previous_sequence: Option<u64>,
        attribution: Option<Attribution>,
        total: u64,
    ) -> Receipt {
        receipt(
            stream,
            sequence,
            Observation::Snapshot {
                attribution,
                previous_sequence,
                counters: Counters::from([(TotalTokens, Some(total)), (OutputTokens, None)]),
            },
        )
    }

    #[test]
    fn cumulative_redelivery_and_task_boundary_are_counted_once() {
        let baseline = snapshot("codex/root", 0, None, None, 400);
        let other = snapshot(
            "codex/root",
            1,
            Some(0),
            Some(attribution("other", "old")),
            900,
        );
        let first = snapshot(
            "codex/root",
            4,
            Some(1),
            Some(attribution("task", "old")),
            950,
        );
        let replay = snapshot(
            "codex/root",
            5,
            Some(4),
            Some(attribution("task", "old")),
            950,
        );
        let final_ = snapshot(
            "codex/root",
            6,
            Some(5),
            Some(attribution("task", "new")),
            975,
        );
        let result = summarize(
            "task",
            [&final_, &first, &other, &baseline, &first, &replay],
        )
        .unwrap();

        assert_eq!(result.metrics[&TotalTokens].known, Some(75));
        assert_eq!(result.metrics[&TotalTokens].measured_receipts, 3);
        assert_eq!(result.metrics[&OutputTokens].known, None);
        assert_eq!(result.metrics[&OutputTokens].unknown_receipts, 3);
        assert_eq!(
            result.by_source[&Source::Codex][&TotalTokens].known,
            Some(75)
        );
        assert_eq!(result.by_model[0].model.as_deref(), Some("new"));
        assert_eq!(result.by_model[0].metrics[&TotalTokens].known, Some(25));
        assert_eq!(result.by_model[1].metrics[&TotalTokens].known, Some(50));
    }

    #[test]
    fn fork_reset_and_missing_predecessor_do_not_inherit_usage() {
        let root = snapshot("codex/root", 0, None, None, 200);
        let root_task = snapshot(
            "codex/root",
            1,
            Some(0),
            Some(attribution("task", "a")),
            205,
        );
        let fork = snapshot("codex/fork", 0, None, None, 205);
        let fork_task = snapshot(
            "codex/fork",
            1,
            Some(0),
            Some(attribution("task", "b")),
            210,
        );
        let reset = snapshot("codex/fork", 2, Some(1), Some(attribution("task", "b")), 2);
        let recovered = snapshot("codex/fork", 3, Some(2), Some(attribution("task", "b")), 4);
        let lost = snapshot("codex/fork", 5, Some(4), Some(attribution("task", "b")), 20);
        let mut epoch = snapshot("codex/fork", 0, None, None, 0);
        let mut epoch_task = snapshot("codex/fork", 1, Some(0), Some(attribution("task", "b")), 3);
        epoch.epoch = 1;
        epoch_task.epoch = 1;
        let result = summarize(
            "task",
            [
                &root,
                &root_task,
                &fork,
                &fork_task,
                &reset,
                &recovered,
                &lost,
                &epoch,
                &epoch_task,
            ],
        )
        .unwrap();

        assert_eq!(result.metrics[&TotalTokens].known, Some(15));
        assert_eq!(result.metrics[&TotalTokens].unknown_receipts, 2);
        assert_eq!(result.unresolved_intervals, 2);
        assert_eq!(result.by_model[1].metrics[&TotalTokens].known, Some(10));
    }

    #[test]
    fn activity_distinguishes_observed_zero_and_unknown_bytes() {
        let metric = |sequence, metric, value| {
            receipt(
                "codex/root",
                sequence,
                Observation::Activity {
                    attribution: attribution("task", "a"),
                    metric,
                    value,
                },
            )
        };
        let turn = metric(0, ActivityMetric::Turns, Some(1));
        let no_calls = metric(1, ActivityMetric::ToolCalls, Some(0));
        let bytes = metric(2, ActivityMetric::ModelVisibleBytes, None);
        let result = summarize("task", [&turn, &no_calls, &bytes, &turn]).unwrap();
        assert_eq!(result.metrics[&Turns].known, Some(1));
        assert_eq!(result.metrics[&ToolCalls].known, Some(0));
        assert_eq!(result.metrics[&ModelVisibleBytes].known, None);
        assert_eq!(result.metrics[&ModelVisibleBytes].unknown_receipts, 1);
        assert!(!result.metrics.contains_key(&TotalTokens));
    }

    #[test]
    fn native_inputs_normalize_cache_and_reasoning_without_double_counting() {
        let codex: CodexTotals = serde_json::from_str(
            r#"{"inputTokens":12,"cachedInputTokens":5,"outputTokens":7,"reasoningOutputTokens":3}"#,
        )
        .unwrap();
        let hermes: HermesTotals = serde_json::from_str(
            r#"{"input_tokens":6,"cache_read_tokens":5,"cache_write_tokens":1,"output_tokens":7,"reasoning_tokens":3,"api_call_count":1}"#,
        )
        .unwrap();
        for counters in [codex.counters().unwrap(), hermes.counters().unwrap()] {
            assert_eq!(counters[&InputTokens], Some(12));
            assert_eq!(counters[&CachedInputTokens], Some(5));
            assert_eq!(counters[&UncachedInputTokens], Some(7));
            assert_eq!(counters[&OutputTokens], Some(7));
            assert_eq!(counters[&ReasoningOutputTokens], Some(3));
            assert_eq!(counters[&TotalTokens], Some(19));
        }
        assert_eq!(
            HermesTotals {
                input_tokens: Some(6),
                ..Default::default()
            }
            .counters()
            .unwrap()[&InputTokens],
            None,
        );
    }

    #[test]
    fn overlapping_usage_representations_and_conflicting_receipts_are_rejected() {
        let baseline = snapshot("codex/root", 0, None, None, 20);
        let delta = receipt(
            "codex/root",
            1,
            Observation::Usage {
                attribution: attribution("task", "a"),
                counters: Counters::from([(TotalTokens, Some(8))]),
            },
        );
        assert!(matches!(
            summarize("task", [&baseline, &delta]),
            Err(TelemetryError::MixedUsageStreams(_, _)),
        ));
        let mut conflicting = delta.clone();
        conflicting.sequence = 2;
        assert!(matches!(
            summarize("task", [&delta, &conflicting]),
            Err(TelemetryError::ConflictingReceipt(_)),
        ));
    }

    #[test]
    fn hermes_sessions_from_parallel_workers_stay_separate() {
        let make_snapshot = |stream, sequence, task, input, output| {
            let counters = HermesTotals {
                input_tokens: Some(input),
                cache_read_tokens: Some(0),
                cache_write_tokens: Some(0),
                output_tokens: Some(output),
                reasoning_tokens: Some(0),
                api_call_count: Some(sequence),
                ..Default::default()
            }
            .counters()
            .unwrap();
            Receipt {
                source: Source::Hermes,
                ..receipt(
                    stream,
                    sequence,
                    Observation::Snapshot {
                        attribution: task,
                        previous_sequence: sequence.checked_sub(1),
                        counters,
                    },
                )
            }
        };
        let a = make_snapshot("hermes/a", 0, None, 60, 10);
        let b = make_snapshot("hermes/b", 0, None, 4, 2);
        let a_task = make_snapshot("hermes/a", 1, Some(attribution("task", "a")), 66, 13);
        let b_task = make_snapshot("hermes/b", 1, Some(attribution("other", "a")), 30, 9);
        let result = summarize("task", [&a, &b_task, &b, &a_task]).unwrap();
        assert_eq!(result.metrics[&TotalTokens].known, Some(9));
        assert_eq!(
            result.by_source[&Source::Hermes][&ModelCalls].known,
            Some(1)
        );
        assert!(!result.metrics.contains_key(&Turns));
    }
}
