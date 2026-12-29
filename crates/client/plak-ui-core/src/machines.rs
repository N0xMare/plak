//! The machines that the host is paired with, and what they do while a UI
//! watches them.

use std::time::Duration;

use plak_client::{Body, Call};
use plakd_wire_types::machines::{self as wire, Detail, LIVE_PERIOD_MS, Process, Readings};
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

/// What a UI has in sight of the machines.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Watch {
    All,
    /// The machine with this name, with its [`Last::detail`].
    One(String),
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
            last,
        }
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
    pub(crate) fn ask(&mut self, out: &mut Out) {
        let watch = match &self.watch {
            Some(watch) => watch,
            None if self.once => &Watch::All,
            None => return,
        };
        if self.asked.is_some() || self.wait.is_some() {
            return;
        }
        let known = self.machines.is_some() && !self.recheck;
        let (route, call) = match watch {
            _ if self.older && !self.recheck => (Route::Status, Call::get("/api/runners/status")),
            Watch::One(name) if known => (Route::One, Call::get(format!("/api/machines/{name}"))),
            _ => (Route::All, Call::get("/api/machines")),
        };
        self.asked = Some((out.call(call), route));
        self.wait = Some(out.wait(if self.older { OLDER } else { LIVE }));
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
            changed |= self.take(route, machines);
        }
        changed
    }

    fn take(&mut self, route: Route, mut machines: Vec<Monitored>) -> bool {
        let older = route == Route::Status;
        let was_older = std::mem::replace(&mut self.older, older);
        self.recheck = false;
        let held = self.machines.get_or_insert_default();
        for new in &mut machines {
            let old = held.iter_mut().find(|old| old.runner_id == new.runner_id);
            let Some(old) = old.and_then(|old| old.last.as_ref()) else {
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
