//! The last hour of a machine, minute by minute, and the plain state it
//! gives (spec 01 §8.4). The state describes the past: a command about to
//! start is not in it.

use std::collections::VecDeque;
use std::time::Duration;

use plakd_wire_types::machines::{
    Gpu, HISTORY_MINUTES, IDLE_PERIOD_MS, MemoryPressure, Minute, Readings, State, StateKind,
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

/// How much of the open minute must be seen before it counts as one. A
/// moment's use says nothing of a minute.
const ENOUGH: Duration = Duration::from_secs(30);

/// More time than this that no reading covers is a gap: the machine slept, or
/// its clock was set. A look at a daemon that hangs takes up to ten seconds.
const GAP_MS: u64 = 15_000;

const MINUTE_MS: u64 = IDLE_PERIOD_MS;
const MINUTE: Duration = Duration::from_millis(MINUTE_MS);

/// The closed minutes, oldest first, and the one still open.
#[derive(Default)]
pub(super) struct Hour {
    closed: VecDeque<Closed>,
    open: Open,
    /// When the last readings were taken.
    last: Option<u64>,
}

struct Closed {
    minute: Minute,
    /// Whether it follows the minute before it without a gap.
    follows: bool,
}

/// Readings weighted by the time each covers.
#[derive(Default)]
struct Open {
    /// Whether a gap comes before it.
    after_gap: bool,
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
        self.follow_clock(readings.sampled_at, covered);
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
            gpu_memory_used: gpu_memory(gpus),
            temperature_c: readings.temperature_c,
        };
        // A timer may fire a little early; that must not cost a period.
        let closes = self.open.elapsed + Duration::from_secs(1) >= MINUTE;
        if closes {
            let open = std::mem::take(&mut self.open);
            self.closed.push_back(Closed {
                minute: open.last,
                follows: !open.after_gap,
            });
        }
        // A machine that slept has a gap, so age counts as well as number.
        let hour = MINUTE_MS.saturating_mul(u64::try_from(HISTORY_MINUTES).unwrap_or(u64::MAX));
        self.closed
            .retain(|closed| closed.minute.at.saturating_add(hour) > readings.sampled_at);
        while self.closed.len() > HISTORY_MINUTES {
            self.closed.pop_front();
        }
        closes
    }

    /// Compares the machine's clock with the time the readings cover, which
    /// neither a clock change nor sleep adds to.
    fn follow_clock(&mut self, now: u64, covered: Duration) {
        let covered = u64::try_from(covered.as_millis()).unwrap_or(u64::MAX);
        let Some(last) = self.last.replace(now) else {
            return;
        };
        let expected = last.saturating_add(covered);
        let back = expected.saturating_sub(now);
        if back > MINUTE_MS / 2 {
            // The clock was set back. The minutes happened as long ago as
            // before, so they move with it.
            for closed in &mut self.closed {
                closed.minute.at = closed.minute.at.saturating_sub(back);
            }
        }
        if now.saturating_sub(expected) > GAP_MS {
            // A minute from before cannot go on after it.
            self.open = Open {
                after_gap: true,
                ..Open::default()
            };
        }
    }

    /// How long until the open minute closes.
    pub(super) fn closes_in(&self) -> Duration {
        MINUTE.saturating_sub(self.open.elapsed)
    }

    pub(super) fn minutes(&self) -> Vec<Minute> {
        self.closed
            .iter()
            .map(|closed| closed.minute.clone())
            .collect()
    }

    /// The machine's state now, or none before there is enough to judge by.
    pub(super) fn state(&self, readings: &Readings) -> Option<State> {
        if let Some(reason) = strained(readings) {
            return Some(State {
                kind: StateKind::Strained,
                reason,
            });
        }
        let heavy = |percent: f32| percent >= HEAVY_PERCENT;
        // Until a minute closes, at the start or after a gap, the open one is
        // all that says how the machine is now.
        let alone = self.closed.is_empty() || self.open.after_gap;
        let enough = self.open.elapsed >= ENOUGH;
        let open = (enough || alone).then_some(self.open.last.cpu_percent);
        // Without a CPU reading of the latest minute nothing says how the
        // machine is now.
        let latest = open.or_else(|| Some(self.closed.back()?.minute.cpu_percent))??;
        if alone && !enough && heavy(latest) {
            // The start of a build and a moment's spike look the same.
            return None;
        }

        // The heavy minutes in a row until now. A minute without a reading
        // ends them, and so does a gap.
        let mut run = Vec::new();
        let mut follows = heavy(latest) && !self.open.after_gap;
        for closed in self.closed.iter().rev() {
            let percent = closed.minute.cpu_percent.filter(|percent| heavy(*percent));
            let Some(percent) = percent.filter(|_| follows) else {
                break;
            };
            run.push(percent);
            follows = closed.follows;
        }
        if run.len() >= BUSY_MINUTES {
            #[allow(clippy::cast_precision_loss, reason = "at most 60 minutes")]
            let average = run.iter().sum::<f32>() / run.len() as f32;
            return Some(State {
                kind: StateKind::Busy,
                reason: format!("{average:.0}% CPU for {} minutes", run.len()),
            });
        }

        let known = |closed: &Closed| Some((closed.minute.at, closed.minute.cpu_percent?));
        // How far back the minutes reach, time asleep included. A runner that
        // started lately cannot see a whole hour.
        let span = |oldest: Option<&(u64, f32)>| {
            let oldest = oldest.map_or(readings.sampled_at, |minute| minute.0);
            let reach =
                (readings.sampled_at.saturating_sub(oldest) + MINUTE_MS / 2) / MINUTE_MS + 1;
            match usize::try_from(reach).unwrap_or(HISTORY_MINUTES) {
                0 | 1 => "minute".to_owned(),
                minutes if minutes + 1 < HISTORY_MINUTES => format!("{minutes} minutes"),
                _ => "hour".to_owned(),
            }
        };
        let open = open.flatten();
        let minutes: Vec<_> = self.closed.iter().filter_map(known).collect();
        let used = minutes.iter().map(|minute| minute.1).chain(open);
        let bursts = used.filter(|percent| heavy(*percent)).count();
        if bursts > 0 {
            let plural = if bursts == 1 { "" } else { "s" };
            let span = span(minutes.first());
            return Some(State {
                kind: StateKind::Bursts,
                reason: format!("{bursts} heavy minute{plural} in the last {span}"),
            });
        }
        // Nobody can say that a minute without a reading or a gap was quiet,
        // so this speaks of the minutes since then.
        let mut follows = !self.open.after_gap;
        let since: Vec<_> = (self.closed.iter().rev())
            .map_while(|closed| {
                let minute = known(closed).filter(|_| follows)?;
                follows = closed.follows;
                Some(minute)
            })
            .collect();
        let peak = since
            .iter()
            .map(|minute| minute.1)
            .chain(open)
            .fold(0.0, f32::max);
        let span = span(since.last());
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

/// The memory in use on all GPUs that have their own. One that did not say
/// how much leaves no total.
fn gpu_memory(gpus: &[Gpu]) -> Option<u64> {
    let mut own = gpus
        .iter()
        .filter(|gpu| gpu.memory_total.is_some() || gpu.memory_used.is_some())
        .peekable();
    own.peek()?;
    own.map(|gpu| gpu.memory_used).sum()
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
