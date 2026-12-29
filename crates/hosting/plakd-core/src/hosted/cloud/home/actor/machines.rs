//! What each paired machine is doing, for `GET /api/machines` and the
//! `list_machines` tool (chapter 02 §4.5). Home keeps no readings of its
//! own: it shows the relay's last minute report, or the live reports of a
//! runner somebody watches.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use futures_util::future::join_all;
use plakd_wire_types::machines::{Detail, Machine, Readings, Report, StateKind, WATCH_MS};
use serde_json::{Value, json};

use super::super::settings::MachineSession;
use super::{HomeActor, HomePlatform, Result};
use crate::hosted::cloud::runner::readings;

/// Sessions asked at once for the lines of a machine's processes.
const WIDTH: usize = 6;
/// Most sessions asked for one report, those at work there first. The next
/// report asks the following ones.
const ASKED: usize = 60;
/// How long a line that no session has is not asked about again, twice as long
/// each time. A new session reaches the directory a moment after its first
/// command can start.
const RETRY_MS: i64 = 5_000;

/// The machines somebody watches, by machine id.
#[derive(Default)]
pub(super) struct Watches(Rc<RefCell<HashMap<String, Rc<Watch>>>>);

/// One watched machine: a single channel, however many views ask.
#[derive(Default)]
pub(super) struct Watch {
    /// When the watch ends unless another request extends it.
    until: Cell<i64>,
    /// The last live report, once one arrived.
    latest: RefCell<Option<Report>>,
    /// The session and agent of each runner line seen.
    lines: RefCell<HashMap<String, (String, String)>>,
    /// The lines of the last report whose session is not known yet.
    searches: RefCell<HashMap<String, Search>>,
}

/// The search for the session of one line.
#[derive(Default)]
struct Search {
    /// The trees that do not have it.
    asked: HashSet<String>,
    /// When to start again once every tree was asked, and after how long.
    again: i64,
    wait: i64,
}

impl<P: HomePlatform> HomeActor<P> {
    /// Every paired machine by name, and with `watch` keeps its readings
    /// live for [`WATCH_MS`] more.
    pub(super) async fn machine_rows(&self, watch: bool) -> Result<Vec<Machine>> {
        let pins = self.run(|tx| tx.runner_pins())?;
        let rows = pins
            .into_iter()
            .map(|(name, pin)| self.machine_row(name, pin.machine, watch, false));
        join_all(rows).await.into_iter().collect()
    }

    /// The machine paired as `name`, watched and with its detail.
    pub(super) async fn machine(&self, name: &str) -> Result<Option<Machine>> {
        let Some(pin) = self.run(|tx| tx.runner_pin(name))? else {
            return Ok(None);
        };
        self.machine_row(name.to_owned(), pin.machine, true, true)
            .await
            .map(Some)
    }

    async fn machine_row(
        &self,
        name: String,
        machine: String,
        watch: bool,
        detailed: bool,
    ) -> Result<Machine> {
        let sessions = self.run(|tx| tx.machine_sessions(&machine))?;
        let working = sessions.iter().filter(|session| session.working).count();
        let mut row = Machine {
            name,
            runner_id: machine,
            online: Some(true),
            live: false,
            working_sessions: u32::try_from(working).unwrap_or(u32::MAX),
            readings: None,
            detail: None,
        };
        let watched = self.machines.0.borrow().get(&row.runner_id).cloned();
        if let Some(watched) = &watched
            && watch
        {
            watched.until.set(self.watch_end());
        }
        // Every request reads the readings, and only one machine's own view
        // the rest.
        let live = watched.as_ref().and_then(|watched| {
            let latest = watched.latest.borrow();
            let report = latest.as_ref()?;
            let detail = detailed.then(|| report.detail.clone());
            Some((watched, report.readings.clone(), detail))
        });
        if let Some((watched, readings, detail)) = live {
            row.live = true;
            row.readings = Some(readings);
            if let Some(detail) = detail {
                row.detail = Some(self.name_sessions(watched, &sessions, detail).await);
            }
        } else {
            let status = self.presence(&row.name, &row.runner_id).await;
            row.online = status.as_ref().map(|status| status.online);
            row.readings = status.and_then(|status| status.load?.readings);
            // A runner without readings would only close the channel.
            if watch && row.readings.is_some() {
                self.watch(&row.name, &row.runner_id);
            }
        }
        if let Some(readings) = &mut row.readings {
            name_working(readings, working);
        }
        Ok(row)
    }

    fn watch_end(&self) -> i64 {
        self.now()
            .saturating_add(i64::try_from(WATCH_MS).unwrap_or(i64::MAX))
    }

    /// Opens the machine's readings channel unless it is open.
    fn watch(&self, name: &str, machine: &str) {
        let watches = Rc::clone(&self.machines.0);
        if watches.borrow().contains_key(machine) {
            return;
        }
        let Some(route) = self.route(name, machine) else {
            return;
        };
        let watch = Rc::new(Watch::default());
        watch.until.set(self.watch_end());
        let (this, machine) = (self.this.clone(), machine.to_owned());
        watches
            .borrow_mut()
            .insert(machine.clone(), Rc::clone(&watch));
        let host = Rc::clone(&route.host);
        host.spawn(Box::pin(async move {
            let wanted = || {
                this.upgrade()
                    .is_some_and(|actor| actor.now() < watch.until.get())
            };
            // A relay ends a channel after a while, so one that carried
            // readings is opened again. Otherwise the next request does it.
            let mut heard = true;
            while heard && wanted() {
                heard = false;
                let _ = readings::watch(route.host.as_ref(), |report| {
                    heard = true;
                    watch.latest.replace(Some(report));
                    wanted()
                })
                .await;
                // What it last said is no longer live.
                watch.latest.take();
            }
            watches.borrow_mut().remove(&machine);
        }));
    }

    /// Names the session and agent of each process Plak started.
    pub(super) async fn name_sessions(
        &self,
        watch: &Watch,
        sessions: &[MachineSession],
        mut detail: Detail,
    ) -> Detail {
        let now = self.now();
        let mut unknown: BTreeSet<String> = detail
            .processes
            .iter()
            .flatten()
            .filter_map(|process| Some(process.plak.as_ref()?.line.clone()))
            .filter(|line| !watch.lines.borrow().contains_key(line))
            .collect();
        let page: Vec<&MachineSession> = {
            let mut searches = watch.searches.borrow_mut();
            searches.retain(|line, _| unknown.contains(line));
            unknown.retain(|line| now >= searches.entry(line.clone()).or_default().again);
            let unasked = |session: &&MachineSession| {
                let mut lines = unknown.iter();
                lines.any(|line| !searches[line].asked.contains(&session.tree))
            };
            sessions.iter().filter(unasked).take(ASKED).collect()
        };
        for batch in page.chunks(WIDTH) {
            if unknown.is_empty() {
                break;
            }
            let trees = batch
                .iter()
                .map(|session| self.host().tree_process_targets(&session.tree, None));
            for (session, targets) in batch.iter().zip(join_all(trees).await) {
                // One that did not answer is asked again in the next search.
                for target in targets.unwrap_or_default() {
                    let Some(line) = target.line_id.filter(|line| unknown.remove(line)) else {
                        continue;
                    };
                    let agent = if target.parent_agent_id.is_none() {
                        "root".to_owned()
                    } else {
                        target.agent_id
                    };
                    let known = (session.session.clone(), agent);
                    watch.lines.borrow_mut().insert(line, known);
                }
            }
        }
        for line in unknown {
            let mut searches = watch.searches.borrow_mut();
            let search = searches.entry(line).or_default();
            search
                .asked
                .extend(page.iter().map(|session| session.tree.clone()));
            let all = |session: &MachineSession| search.asked.contains(&session.tree);
            if sessions.iter().all(all) {
                search.asked.clear();
                search.wait = search.wait.saturating_mul(2).max(RETRY_MS);
                search.again = now.saturating_add(search.wait);
            }
        }
        let lines = watch.lines.borrow();
        for plak in detail
            .processes
            .iter_mut()
            .flatten()
            .filter_map(|process| process.plak.as_mut())
        {
            if let Some((session, agent)) = lines.get(&plak.line) {
                plak.session = Some(session.clone());
                plak.agent = Some(agent.clone());
            }
        }
        detail
    }

    /// The machines as the `list_machines` tool answers them: the last
    /// readings there are. It keeps no machine's readings live.
    pub(super) async fn machines_tool(&self) -> Result<Value> {
        let now = u64::try_from(self.now()).unwrap_or_default();
        let rows = self.machine_rows(false).await?;
        let machines: Vec<_> = rows.iter().map(|row| tool_row(row, now)).collect();
        Ok(json!({ "machines": machines }))
    }
}

/// Adds this host's working sessions to the reason of a machine at rest,
/// which its runner cannot know.
fn name_working(readings: &mut Readings, working: usize) {
    let Some(state) = &mut readings.state else {
        return;
    };
    if matches!(state.kind, StateKind::Free | StateKind::Bursts) {
        let sessions = match working {
            0 => "no sessions".to_owned(),
            1 => "1 session".to_owned(),
            more => format!("{more} sessions"),
        };
        state.reason = format!("{}, {sessions} working", state.reason);
    }
}

fn gib(bytes: u64) -> f64 {
    #[allow(clippy::cast_precision_loss, reason = "shown with one decimal")]
    let gib = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    (gib * 10.0).round() / 10.0
}

/// A percentage as the runner rounded it, without the digits a wider float
/// adds.
fn percent(value: Option<f32>) -> Option<f64> {
    value.map(|value| (f64::from(value) * 10.0).round() / 10.0)
}

/// One machine for the model: what it is, its state and what is free. A
/// reading it cannot give is null.
fn tool_row(row: &Machine, now: u64) -> Value {
    let mut value = json!({
        "machine": row.name,
        "online": row.online,
        "working_sessions": row.working_sessions,
    });
    let Some(readings) = &row.readings else {
        value["state"] = Value::Null;
        return value;
    };
    let free = |used: Option<u64>, total: Option<u64>| Some(gib(total?.saturating_sub(used?)));
    let gpus = readings.gpus.as_ref().map(|gpus| {
        gpus.iter()
            .map(|gpu| {
                json!({
                    "name": gpu.name,
                    "busy_percent": percent(gpu.percent),
                    "memory_free_gib": free(gpu.memory_used, gpu.memory_total),
                    "memory_total_gib": gpu.memory_total.map(gib),
                })
            })
            .collect::<Vec<_>>()
    });
    value["state"] = json!(readings.state.as_ref().map(|state| state.kind));
    value["reason"] = json!(readings.state.as_ref().map(|state| &state.reason));
    value["os"] = json!(readings.system.os);
    value["arch"] = json!(readings.system.arch);
    value["cpu_threads"] = json!(readings.system.threads);
    value["cpu_busy_percent"] = json!(percent(readings.cpu_percent));
    value["load_1m"] = json!(readings.load.map(|load| (load[0] * 100.0).round() / 100.0));
    value["memory_free_gib"] = json!(free(readings.memory_used, readings.memory_total));
    value["memory_total_gib"] = json!(readings.memory_total.map(gib));
    value["gpus"] = json!(gpus);
    value["commands_running"] = json!(readings.jobs);
    // The two clocks may differ a little.
    value["seconds_ago"] = json!(now.saturating_sub(readings.sampled_at) / 1000);
    value
}
