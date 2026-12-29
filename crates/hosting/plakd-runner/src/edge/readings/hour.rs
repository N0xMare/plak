//! The last hour of a machine, minute by minute, and the plain state it
//! gives (spec 01 §8.4). The state describes the past: a command about to
//! start is not in it.

use std::collections::VecDeque;
use std::time::Duration;

use plakd_wire_types::machines::{
    HISTORY_MINUTES, IDLE_PERIOD_MS, MemoryPressure, Minute, Readings, State, StateKind,
};

/// A minute at or over this average CPU use is heavy.
const HEAVY_PERCENT: f32 = 70.0;
/// An hour whose busiest minute stays under this is little use.
const LITTLE_PERCENT: f32 = 30.0;
/// This many heavy minutes in a row until now make a machine busy.
const BUSY_MINUTES: usize = 5;
/// Load per hardware thread that strains a machine without pressure
/// readings: as many tasks wait as run.
const STRAINED_LOAD: f64 = 2.0;
/// The share of the last minute, in percent, that waiting for each resource
/// strains a machine at, worst resource first. Waiting for memory means the
/// machine is out of it. Any full CPU makes some task wait, so only near
/// constant waiting counts there.
const STRAINED_MEMORY: f32 = 10.0;
const STRAINED_DISK: f32 = 30.0;
const STRAINED_CPU: f32 = 80.0;

const MINUTE_MS: u64 = IDLE_PERIOD_MS;
const MINUTE: Duration = Duration::from_millis(MINUTE_MS);

/// The closed minutes, oldest first, and the one still open.
#[derive(Default)]
pub(super) struct Hour {
    closed: VecDeque<Minute>,
    open: Open,
}

/// Readings weighted by the time each covers.
#[derive(Default)]
struct Open {
    elapsed: Duration,
    cpu: Average,
    gpu: Average,
    last: Minute,
}

#[derive(Default)]
struct Average {
    sum: f64,
    seconds: f64,
}

impl Average {
    fn add(&mut self, value: Option<f32>, covered: Duration) {
        if let Some(value) = value {
            self.sum += f64::from(value) * covered.as_secs_f64();
            self.seconds += covered.as_secs_f64();
        }
    }

    fn get(&self) -> Option<f32> {
        #[allow(clippy::cast_possible_truncation, reason = "a percentage")]
        (self.seconds > 0.0).then(|| super::tenth((self.sum / self.seconds) as f32))
    }
}

impl Hour {
    /// Adds readings that cover the time since the previous ones, and
    /// answers whether they closed a minute.
    pub(super) fn add(&mut self, readings: &Readings, covered: Duration) -> bool {
        let gpus = readings.gpus.as_deref().unwrap_or_default();
        self.open.elapsed += covered;
        self.open.cpu.add(readings.cpu_percent, covered);
        self.open.gpu.add(
            gpus.iter().filter_map(|gpu| gpu.percent).reduce(f32::max),
            covered,
        );
        self.open.last = Minute {
            at: readings.sampled_at,
            cpu_percent: self.open.cpu.get(),
            memory_used: readings.memory_used,
            gpu_percent: self.open.gpu.get(),
            gpu_memory_used: gpus
                .iter()
                .filter_map(|gpu| gpu.memory_used)
                .reduce(u64::saturating_add),
            temperature_c: readings.temperature_c,
        };
        // A timer may fire a little early; that must not cost a period.
        let closes = self.open.elapsed + Duration::from_secs(1) >= MINUTE;
        if closes {
            self.closed.push_back(std::mem::take(&mut self.open).last);
        }
        // A machine that slept has a gap, so age counts as well as number.
        let hour = MINUTE_MS.saturating_mul(u64::try_from(HISTORY_MINUTES).unwrap_or(u64::MAX));
        self.closed
            .retain(|minute| minute.at.saturating_add(hour) > readings.sampled_at);
        while self.closed.len() > HISTORY_MINUTES {
            self.closed.pop_front();
        }
        closes
    }

    /// How long until the open minute closes.
    pub(super) fn closes_in(&self) -> Duration {
        MINUTE.saturating_sub(self.open.elapsed)
    }

    pub(super) fn minutes(&self) -> Vec<Minute> {
        self.closed.iter().cloned().collect()
    }

    /// The machine's state now, or none before its first CPU reading.
    pub(super) fn state(&self, readings: &Readings) -> Option<State> {
        if let Some(reason) = strained(readings) {
            return Some(State {
                kind: StateKind::Strained,
                reason,
            });
        }
        // Until a minute closes, the open one is all there is.
        let open = self.closed.is_empty().then_some(&self.open.last);
        let minutes: Vec<(u64, f32)> = self
            .closed
            .iter()
            .chain(open)
            .filter_map(|minute| Some((minute.at, minute.cpu_percent?)))
            .collect();
        let newest = minutes.last()?.0;
        let heavy = |percent: f32| percent >= HEAVY_PERCENT;

        // The heavy minutes in a row until now, without a gap in time.
        let mut run = Vec::new();
        let mut next = newest;
        for &(at, percent) in minutes.iter().rev() {
            if !heavy(percent) || next.saturating_sub(at) > 2 * MINUTE_MS {
                break;
            }
            run.push(percent);
            next = at;
        }
        if run.len() >= BUSY_MINUTES {
            #[allow(clippy::cast_precision_loss, reason = "at most 60 minutes")]
            let average = run.iter().sum::<f32>() / run.len() as f32;
            return Some(State {
                kind: StateKind::Busy,
                reason: format!("{average:.0}% CPU for {} minutes", run.len()),
            });
        }

        // A runner that started lately says how far back it can see.
        let span = match minutes.len() {
            0 | 1 => "minute".to_owned(),
            seen if seen + 1 < HISTORY_MINUTES => format!("{seen} minutes"),
            _ => "hour".to_owned(),
        };
        let bursts = minutes
            .iter()
            .filter(|(_, percent)| heavy(*percent))
            .count();
        if bursts > 0 {
            let plural = if bursts == 1 { "" } else { "s" };
            return Some(State {
                kind: StateKind::Bursts,
                reason: format!("{bursts} heavy minute{plural} in the last {span}"),
            });
        }
        let peak = minutes
            .iter()
            .map(|(_, percent)| *percent)
            .fold(0.0, f32::max);
        Some(State {
            kind: StateKind::Free,
            reason: if peak < LITTLE_PERCENT {
                format!("Little CPU use in the last {span}")
            } else {
                format!("At most {peak:.0}% CPU in the last {span}")
            },
        })
    }
}

/// Why work waits, when it does. Linux measures the waiting; a machine that
/// does not is judged by macOS's memory pressure level and by its load.
fn strained(readings: &Readings) -> Option<String> {
    if let Some(pressure) = &readings.pressure {
        return [
            ("memory", pressure.memory, STRAINED_MEMORY),
            ("a disk", pressure.disk, STRAINED_DISK),
            ("a CPU", pressure.cpu, STRAINED_CPU),
        ]
        .into_iter()
        .find_map(|(resource, waiting, limit)| {
            let share = waiting?.one_minute;
            (share >= limit)
                .then(|| format!("Commands waited for {resource} {share:.0}% of the last minute"))
        });
    }
    match readings.memory_pressure {
        Some(MemoryPressure::Critical) => return Some("Memory is critically low".to_owned()),
        Some(MemoryPressure::Warning) => return Some("Memory is running low".to_owned()),
        Some(MemoryPressure::Normal) | None => {}
    }
    let per_thread = readings.load?[0] / f64::from(readings.system.threads.filter(|n| *n > 0)?);
    (per_thread >= STRAINED_LOAD)
        .then(|| format!("Load of {per_thread:.1} per CPU thread over the last minute"))
}

#[cfg(test)]
mod tests;
