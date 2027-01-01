//! The machines that the host is paired with, and what they do while a UI
//! watches them.

use std::time::Duration;

use plak_client::{Body, Call};
use plakd_wire_types::machines::{
    self as wire, Detail, DirectSnapshot, LIVE_PERIOD_MS, Process, Readings,
};
use serde::Deserialize;

use crate::fetched::UNREADABLE;
use crate::{NoAnswer, Out, Ticket};

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;

/// A machine as an older host tells of it.
#[derive(Deserialize)]
struct Machine {
    name: String,
    runner_id: String,
    online: Option<bool>,
    load: Option<MachineLoad>,
}

/// Each figure is `None` when the machine reports none.
#[derive(Deserialize)]
struct MachineLoad {
    /// Commands that run in the background.
    jobs: Option<u64>,
    /// The average of the last minute.
    load1: Option<f64>,
    /// Bytes.
    mem_used: Option<u64>,
    mem_total: Option<u64>,
    /// Unix milliseconds.
    sampled_at: i64,
}

/// How often a machine takes readings while someone watches it.
const LIVE: Duration = Duration::from_millis(LIVE_PERIOD_MS);
/// How often to ask an older host, whose machines report once a minute.
const OLDER: Duration = Duration::from_secs(10);
/// Seconds that readings count as current: a report a minute, and some more.
const CURRENT: u64 = 90;
/// Seconds without a live direct snapshot before direct suppression expires
/// automatically and host polling resumes.
const DIRECT_STALE: u64 = 10;
/// Milliseconds within which a smaller `sampled_at` is treated as out-of-order
/// rather than a deliberate system clock reset.
const OUT_OF_ORDER_WINDOW_MS: u64 = 60_000;

/// What a UI has in sight of the machines.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Watch {
    All,
    /// The machine with this name, with its [`Last::detail`].
    One(String),
}

/// Where a machine's latest readings came from.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TelemetrySource {
    /// Relayed via the configured Plak Host (`/api/machines*`).
    #[default]
    Host,
    /// Direct authenticated Tailscale/LAN connection to the runner (`[telemetry]`).
    Direct,
}

/// A machine and its last readings, which stay while it is offline.
#[derive(Clone, Debug, PartialEq)]
pub struct Monitored {
    pub name: String,
    pub runner_id: String,
    /// `None` when the host cannot tell.
    pub online: Option<bool>,
    /// `None` from an older host.
    pub(crate) working_sessions: Option<u32>,
    /// Whether the current live feed is direct (Tailscale/LAN) or via the host.
    pub source: TelemetrySource,
    /// Client clock (Unix seconds) when the last live direct snapshot arrived.
    pub(crate) direct_at: Option<u64>,
    pub last: Option<Last>,
}

/// What a machine told last.
#[derive(Clone, Debug, PartialEq)]
pub struct Last {
    /// Unix seconds on this client's clock.
    at: u64,
    live: bool,
    pub readings: Readings,
    /// The load averages of the last 1, 5 and 15 minutes. An older host tells
    /// only the first.
    pub load: Vec<f64>,
    /// How many commands run in the background, which is all that an older
    /// host counts. A newer one counts every command, in [`Readings::jobs`].
    pub background_jobs: Option<u32>,
    /// Only of a machine that was watched alone.
    pub detail: Option<Detail>,
}

impl Monitored {
    /// Takes what the host told at `checked_at`, on its clock, if it said.
    fn new(machine: wire::Machine, checked_at: Option<u64>, now: u64) -> Self {
        let last = machine.readings.map(|readings| {
            let checked_at = checked_at.filter(|_| !machine.live);
            let age = checked_at.map_or(0, |at| at.saturating_sub(readings.sampled_at) / 1000);
            Last {
                at: now.saturating_sub(age),
                live: machine.live,
                load: readings.load.map_or_default(Vec::from),
                background_jobs: None,
                readings,
                detail: machine.detail,
            }
        });
        Self {
            name: machine.name,
            runner_id: machine.runner_id,
            online: machine.online,
            working_sessions: Some(machine.working_sessions),
            source: TelemetrySource::Host,
            direct_at: None,
            last,
        }
    }

    fn older(machine: Machine, checked_at: u64, now: u64) -> Self {
        let last = machine.load.map(|load| {
            let sampled_at = u64::try_from(load.sampled_at).unwrap_or(0);
            Last {
                at: now.saturating_sub(checked_at.saturating_sub(sampled_at) / 1000),
                live: false,
                readings: Readings {
                    sampled_at,
                    memory_used: load.mem_used,
                    memory_total: load.mem_total,
                    ..Readings::default()
                },
                load: load.load1.into_iter().collect(),
                background_jobs: load.jobs.and_then(|jobs| u32::try_from(jobs).ok()),
                detail: None,
            }
        });
        Self {
            name: machine.name,
            runner_id: machine.runner_id,
            online: machine.online,
            working_sessions: None,
            source: TelemetrySource::Host,
            direct_at: None,
            last,
        }
    }

    /// Whether a live direct stream has delivered a fresh reading within [`DIRECT_STALE`].
    fn direct_fresh(&self, now: u64) -> bool {
        self.source == TelemetrySource::Direct
            && self
                .direct_at
                .is_some_and(|at| now.saturating_sub(at) <= DIRECT_STALE)
    }

    /// Bytes, as of its last readings.
    pub fn memory_free(&self) -> Option<u64> {
        let readings = &self.last.as_ref()?.readings;
        Some(readings.memory_total?.saturating_sub(readings.memory_used?))
    }

    /// The seconds since its last readings, once they are no longer current.
    pub fn age(&self, now: u64) -> Option<u64> {
        let age = now.saturating_sub(self.last.as_ref()?.at);
        (self.online == Some(false) || age > CURRENT).then_some(age)
    }
}

/// What was asked last.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Route {
    All,
    One,
    /// What an older host has instead of both.
    Status,
}

/// The machines' readings, as of the last [`Watch`] or [`Monitor::load`].
#[derive(Debug, Default)]
pub struct Monitor {
    watch: Option<Watch>,
    /// Whether to ask for all machines once, though nobody watches.
    once: bool,
    machines: Option<Vec<Monitored>>,
    error: Option<String>,
    older: bool,
    /// Whether to ask for all machines next, whatever is watched: the host may
    /// be another version by now, or no longer know the watched machine.
    recheck: bool,
    asked: Option<(Ticket, Route)>,
    wait: Option<Ticket>,
}

impl Monitor {
    /// The machines by name; `None` until the host told.
    pub fn machines(&self) -> Option<&[Monitored]> {
        self.machines.as_deref()
    }

    pub fn get(&self, name: &str) -> Option<&Monitored> {
        self.machines()?.iter().find(|machine| machine.name == name)
    }

    /// Why the last read failed, until one works.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether the host is too old for more than load, memory and commands.
    pub const fn older(&self) -> bool {
        self.older
    }

    pub(crate) fn watch(&mut self, watch: Option<Watch>) {
        if self.watch != watch {
            self.watch = watch;
            (self.asked, self.wait) = (None, None);
        }
    }

    /// Asks for all machines at the next [`Monitor::ask`].
    pub(crate) const fn load(&mut self) {
        (self.once, self.wait) = (true, None);
    }

    /// Forgets what was asked on the connection before.
    pub(crate) fn detach(&mut self) {
        (self.asked, self.wait) = (None, None);
        self.recheck = true;
    }

    pub(crate) fn waited(&mut self, ticket: Ticket) {
        self.wait.take_if(|wait| *wait == ticket);
    }

    /// Asks for what is watched, when it is time to and nothing is asked.
    /// Returns `true` if a stalled direct source expired back to [`TelemetrySource::Host`].
    pub(crate) fn ask(&mut self, now: u64, out: &mut Out) -> bool {
        let mut expired = false;
        if let Some(held) = &mut self.machines {
            for entry in held.iter_mut() {
                if entry.source == TelemetrySource::Direct && !entry.direct_fresh(now) {
                    entry.source = TelemetrySource::Host;
                    entry.direct_at = None;
                    expired = true;
                }
            }
        }
        let watch = match &self.watch {
            Some(watch) => watch,
            None if self.once => &Watch::All,
            None => return expired,
        };
        if self.asked.is_some() || self.wait.is_some() {
            return expired;
        }
        // When a single watched machine has a fresh, live direct Tailscale/LAN
        // detail stream, skip redundant host detail polling and only schedule a
        // local timer so a silently stalled stream still expires cleanly.
        if let Watch::One(name) = watch
            && self.get(name).is_some_and(|machine| {
                machine.direct_fresh(now)
                    && machine
                        .last
                        .as_ref()
                        .is_some_and(|last| last.live && last.detail.is_some())
            })
        {
            self.wait = Some(out.wait(LIVE));
            return expired;
        }
        let known = self.machines.is_some() && !self.recheck;
        let (route, call) = match watch {
            _ if self.older && !self.recheck => (Route::Status, Call::get("/api/runners/status")),
            Watch::One(name) if known => (Route::One, Call::get(format!("/api/machines/{name}"))),
            _ => (Route::All, Call::get("/api/machines")),
        };
        self.asked = Some((out.call(call), route));
        self.wait = Some(out.wait(if self.older { OLDER } else { LIVE }));
        expired
    }

    /// Takes the answer when `ticket` is for what was asked, and tells whether
    /// it changed anything.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        now: u64,
    ) -> bool {
        let Some((_, route)) = self.asked.take_if(|(asked, _)| *asked == ticket) else {
            return false;
        };
        let read = match answer {
            // Another route tells more, at once.
            Err(NoAnswer::Missing(_)) if route != Route::Status => {
                self.wait = None;
                self.recheck = route == Route::One;
                return route == Route::All && !std::mem::replace(&mut self.older, true);
            }
            Err(error) => Err(error.to_string()),
            Ok(body) => read(route, body, now).ok_or_else(|| UNREADABLE.to_owned()),
        };
        self.once &= route == Route::One;
        let error = read.as_ref().err().cloned();
        let mut changed = self.error != error;
        self.error = error;
        if let Ok(machines) = read {
            changed |= self.take(route, machines, now);
        }
        changed
    }

    /// Merges one authenticated direct Tailscale/LAN telemetry snapshot.
    ///
    /// `snapshot.runner_id` is the authoritative identity: a direct snapshot
    /// never overwrites a host-paired machine with a different `runner_id`,
    /// never overrides host-reported `online` availability, enforces sample
    /// ordering, and never mixes detail from a different sample timestamp.
    pub(crate) fn apply_direct(
        &mut self,
        name: String,
        snapshot: DirectSnapshot,
        now: u64,
    ) -> bool {
        if snapshot.runner_id.trim().is_empty() {
            return false;
        }
        let held = self.machines.get_or_insert_default();
        let existing_idx = held.iter().position(|m| m.runner_id == snapshot.runner_id);
        if existing_idx.is_none()
            && held
                .iter()
                .any(|m| m.name == name && m.runner_id != snapshot.runner_id)
        {
            // Refuse name collision with a different host-paired runner identity.
            return false;
        }
        if let Some(idx) = existing_idx {
            let prev = held[idx].last.as_ref();
            if let Some(prev) = prev {
                let incoming_ts = snapshot.readings.sampled_at;
                let prev_ts = prev.readings.sampled_at;
                // Drop stale/out-of-order samples unless clock jumped back > 60s.
                if incoming_ts < prev_ts
                    && prev_ts.saturating_sub(incoming_ts) <= OUT_OF_ORDER_WINDOW_MS
                {
                    return false;
                }
                // Duplicate summary sample without new detail: keep receipt age intact.
                if incoming_ts == prev_ts && snapshot.detail.is_none() {
                    if snapshot.live {
                        held[idx].direct_at = Some(now);
                        if held[idx].source != TelemetrySource::Direct {
                            held[idx].source = TelemetrySource::Direct;
                            return true;
                        }
                    }
                    return false;
                }
            }
            let prev_at = prev.map(|p| p.at);
            let prev_same_ts_detail = prev.and_then(|p| {
                (p.readings.sampled_at == snapshot.readings.sampled_at)
                    .then(|| p.detail.clone())
                    .flatten()
            });
            let same_ts =
                prev.is_some_and(|p| p.readings.sampled_at == snapshot.readings.sampled_at);
            let detail = snapshot.detail.or(prev_same_ts_detail);
            let at = if same_ts { prev_at.unwrap_or(now) } else { now };
            let last = Last {
                at,
                live: snapshot.live,
                load: snapshot.readings.load.map_or_default(Vec::from),
                background_jobs: None,
                readings: snapshot.readings,
                detail,
            };
            let entry = &mut held[idx];
            let mut changed = self.error.take().is_some();
            let next_direct_at = if snapshot.live {
                Some(now)
            } else {
                entry.direct_at
            };
            let updated = Monitored {
                name: entry.name.clone(),
                runner_id: entry.runner_id.clone(),
                // Preserve host-reported online/offline availability strictly.
                online: entry.online,
                working_sessions: entry.working_sessions,
                source: TelemetrySource::Direct,
                direct_at: next_direct_at,
                last: Some(last),
            };
            if *entry != updated {
                *entry = updated;
                changed = true;
            }
            return changed;
        }
        let last = Last {
            at: now,
            live: snapshot.live,
            load: snapshot.readings.load.map_or_default(Vec::from),
            background_jobs: None,
            readings: snapshot.readings,
            detail: snapshot.detail,
        };
        let _ = self.error.take();
        held.push(Monitored {
            name,
            runner_id: snapshot.runner_id,
            // Direct-only machine not reported by the host: host reachability is unknown.
            online: None,
            working_sessions: None,
            source: TelemetrySource::Direct,
            direct_at: snapshot.live.then_some(now),
            last: Some(last),
        });
        held.sort_by(|a, b| a.name.cmp(&b.name));
        true
    }

    /// Marks the direct Tailscale/LAN telemetry link down (matched by stable
    /// `runner_id`, falling back to `name` only when `runner_id` is empty) so
    /// the monitor cleanly falls back to host `/api/machines*` polling.
    pub(crate) fn direct_disconnected(&mut self, runner_id: &str, name: &str) -> bool {
        let Some(held) = &mut self.machines else {
            return false;
        };
        let Some(entry) = held.iter_mut().find(|m| {
            if runner_id.is_empty() {
                m.name == name
            } else {
                m.runner_id == runner_id
            }
        }) else {
            return false;
        };
        let matched_name = entry.name.clone();
        if entry.source == TelemetrySource::Direct || entry.direct_at.is_some() {
            entry.source = TelemetrySource::Host;
            entry.direct_at = None;
            // Scope ticket invalidation only when this machine is actively watched.
            let affects_watch = match &self.watch {
                Some(Watch::All) => true,
                Some(Watch::One(watched)) => watched == &matched_name,
                None => false,
            };
            if affects_watch {
                self.asked = None;
                self.wait = None;
            }
            return true;
        }
        false
    }

    fn take(&mut self, route: Route, mut machines: Vec<Monitored>, now: u64) -> bool {
        let older = route == Route::Status;
        let was_older = std::mem::replace(&mut self.older, older);
        self.recheck = false;
        let held = self.machines.get_or_insert_default();
        for new in &mut machines {
            let old = held.iter_mut().find(|old| old.runner_id == new.runner_id);
            let Some(old_machine) = old else {
                continue;
            };
            // Keep fresh live direct readings while ALWAYS adopting host-reported
            // `online` availability and `working_sessions`.
            if old_machine.direct_fresh(now)
                && let Some(old_last) = &old_machine.last
                && old_last.live
            {
                let host_newer = new.last.as_ref().is_some_and(|n| {
                    n.live && n.readings.sampled_at > old_last.readings.sampled_at
                });
                if !host_newer {
                    new.source = TelemetrySource::Direct;
                    new.direct_at = old_machine.direct_at;
                    new.last = Some(old_last.clone());
                    continue;
                }
            }
            let Some(old) = old_machine.last.as_ref() else {
                continue;
            };
            match &mut new.last {
                // The last report of a minute does not replace later live
                // readings, nor readings alone those that have a detail.
                Some(last)
                    if old.live && !last.live && last.at < old.at
                        || route == Route::One && last.detail.is_none() && old.detail.is_some() =>
                {
                    *last = old.clone();
                }
                Some(last) if last.readings.sampled_at == old.readings.sampled_at => {
                    last.at = old.at;
                }
                Some(_) => {}
                last @ None => *last = Some(old.clone()),
            }
        }
        if route != Route::One {
            // Preserve active direct-only machines not paired on this host.
            for old in held.iter() {
                if old.direct_fresh(now)
                    && !machines
                        .iter()
                        .any(|m| m.runner_id == old.runner_id || m.name == old.name)
                {
                    machines.push(old.clone());
                }
            }
            machines.sort_by(|a, b| a.name.cmp(&b.name));
            let changed = *held != machines;
            *held = machines;
            return changed || was_older != older;
        }
        let mut changed = false;
        for new in machines {
            match held.iter_mut().find(|old| old.name == new.name) {
                Some(old) if *old == new => {}
                Some(old) => (*old, changed) = (new, true),
                None => {
                    held.push(new);
                    changed = true;
                }
            }
        }
        changed
    }
}

fn read(route: Route, body: &Body, now: u64) -> Option<Vec<Monitored>> {
    Some(match route {
        Route::All => {
            let wire::Machines {
                checked_at,
                machines,
            } = Deserialize::deserialize(&body.value).ok()?;
            let machines = machines.into_iter();
            machines
                .map(|machine| Monitored::new(machine, Some(checked_at), now))
                .collect()
        }
        Route::One => {
            let machine = Deserialize::deserialize(&body.value).ok()?;
            vec![Monitored::new(machine, None, now)]
        }
        Route::Status => {
            let checked_at = body.value.get("checked_at")?.as_u64()?;
            let machines = Vec::<Machine>::deserialize(body.value.get("runners")?).ok()?;
            let machines = machines.into_iter();
            machines
                .map(|machine| Monitored::older(machine, checked_at, now))
                .collect()
        }
    })
}

/// What a list of processes starts with the most of.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum ProcessOrder {
    #[default]
    Cpu,
    Memory,
}

/// The places of `processes` in the order to list them, or with `plak` only of
/// those that a session started. Those with an unknown figure come last.
pub fn listed_processes(processes: &[Process], by: ProcessOrder, plak: bool) -> Vec<usize> {
    let mut listed: Vec<_> = (0..processes.len())
        .filter(|at| !plak || processes[*at].plak.is_some())
        .collect();
    listed.sort_by(|a, b| {
        let (a, b) = (&processes[*a], &processes[*b]);
        let cpu = |process: &Process| process.cpu_percent.unwrap_or(-1.0);
        let cpu = cpu(b).total_cmp(&cpu(a));
        let memory = b.memory.cmp(&a.memory);
        let order = match by {
            ProcessOrder::Cpu => cpu.then(memory),
            ProcessOrder::Memory => memory.then(cpu),
        };
        order.then(a.pid.cmp(&b.pid))
    });
    listed
}

/// Whether less than a quarter of `total` is free.
pub const fn tight(used: u64, total: u64) -> bool {
    total.saturating_sub(used) < total / 4
}
