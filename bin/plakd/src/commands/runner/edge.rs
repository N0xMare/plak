//! The runner edge carrier and uplink, shared with `plak-runner`.

pub(crate) use plakd_runner::edge::*;

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
