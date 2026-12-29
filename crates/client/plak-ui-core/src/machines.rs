//! The machines that the host is paired with.

use plak_client::{Body, Call};
use serde::Deserialize;

/// A machine and what it last reported.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Machine {
    pub name: String,
    pub runner_id: String,
    /// `None` when the host cannot tell.
    pub online: Option<bool>,
    pub load: Option<MachineLoad>,
    /// The folders it lets sessions work in, once it has listed any.
    pub roots: Option<Vec<String>>,
}

/// Each figure is `None` when the machine reports none.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct MachineLoad {
    /// Running commands.
    pub jobs: Option<u64>,
    /// The average of the last minute.
    pub load1: Option<f64>,
    /// Bytes.
    pub mem_used: Option<u64>,
    pub mem_total: Option<u64>,
    /// Unix milliseconds.
    pub sampled_at: i64,
}

pub(crate) fn call() -> Call {
    Call::get("/api/runners/status")
}

pub(crate) fn parse(body: &Body) -> Option<Vec<Machine>> {
    Vec::deserialize(body.value.get("runners")?).ok()
}
