//! A local, advisory deadline journal and deterministic forecast.
use std::io;

pub mod administration;
pub mod budget;
mod forecast;
mod journal;
mod planning;
pub mod telemetry;

pub use forecast::{report, Notice, NoticeKind, Rebalance, Report, State, TaskReport};
pub use journal::{
    create, load, record, record_system, system_reading, AttemptOutcome, Clock, Entry, Event,
    Journal, Stamp, SystemClock,
};
pub use planning::{
    Alternative, AlternativeAction, AlternativeCosts, Assignment, Milestone, Phase, Plan, Target,
    Task, VerifiedModel,
};

pub type Error = Box<dyn std::error::Error>;
pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn invalid(message: impl Into<String>) -> Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into()).into()
}

pub(crate) fn nonempty(value: &str, label: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(invalid(format!("{label} must not be empty")));
    }
    Ok(())
}
