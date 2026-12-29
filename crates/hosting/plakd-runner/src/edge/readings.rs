//! This machine's readings, taken by its edge uplink (spec 01 §8.4): every
//! two seconds while a host watches, and once a minute otherwise. The uplink
//! holds them because it outlives the daemon, which exits when idle.

use std::sync::Arc;
use std::time::Duration;

use plakd_wire_types::machines::{LIVE_PERIOD_MS, Readings, Report};
use plakous::runner::protocol::frame;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::machine::{Machine, held_processes};

mod hour;
mod nvidia;
mod sensors;

use hour::Hour;
use sensors::{Hosts, Taken};

/// How soon after it starts the uplink first reports.
const FIRST: Duration = Duration::from_secs(1);
/// How long a live reading waits for the GPUs. `nvidia-smi` mostly takes some
/// 20 ms, and seconds where the driver has to load first.
const GPU_WAIT: Duration = Duration::from_millis(250);
/// The most a relay takes in one load message, once it asks for readings.
const MESSAGE_BYTES: usize = 4096;

/// One live reading, and the host each of Plak's processes belongs to, by
/// process ID.
struct Sample {
    report: Report,
    hosts: Hosts,
}

/// The load message the primary leg sends its relay once a minute.
#[derive(Clone)]
pub(super) struct Load {
    /// For a relay that only knows the load.
    pub(super) brief: String,
    /// With the readings, for a relay that asks for them.
    pub(super) full: String,
}

impl Load {
    /// `jobs` counts background jobs alone, as it did before the readings.
    fn new(readings: &Readings, jobs: Option<u32>) -> Self {
        let mut load = json!({
            "jobs": jobs,
            "load1": readings.load.map(|load| load[0]),
            "mem_used": readings.memory_used,
            "mem_total": readings.memory_total,
        });
        let brief = load.to_string();
        load["readings"] = json!(readings);
        let full = Some(load.to_string())
            .filter(|full| full.len() <= MESSAGE_BYTES - 64)
            .unwrap_or_else(|| brief.clone());
        Self { brief, full }
    }
}

/// The uplink's readings, shared by every leg it serves.
pub(super) struct Monitor {
    /// How many hosts watch now.
    watchers: watch::Sender<usize>,
    /// The latest live reading, or none while nobody watches.
    live: watch::Sender<Option<Arc<Sample>>>,
    load: watch::Sender<Option<Load>>,
}

/// One watching host, counted until it drops.
struct Watcher<'a>(&'a watch::Sender<usize>);

impl Drop for Watcher<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|watchers| *watchers -= 1);
    }
}

impl Monitor {
    pub(super) fn new() -> Self {
        Self {
            watchers: watch::Sender::new(0),
            live: watch::Sender::new(None),
            load: watch::Sender::new(None),
        }
    }

    /// The minute reports for a new primary leg, the last one included.
    pub(super) fn load(&self) -> watch::Receiver<Option<Load>> {
        let mut load = self.load.subscribe();
        load.mark_changed();
        load
    }

    /// Takes readings for as long as the uplink runs.
    pub(super) async fn run(&self, runner: &Machine) {
        let sensors = &sensors::start();
        let nvidia = &nvidia::Reader::new();
        let drive = self.drive(|watched| async move {
            let held = held_processes(runner).await;
            let commands = watched.then(|| held.clone().unwrap_or_default());
            let (taken, nvidia, memory_pressure) = tokio::join!(
                sensors.read(commands),
                nvidia.read(self.hurry(watched)),
                sensors::memory_pressure()
            );
            let (mut readings, detail) = taken?;
            let count = |background: bool| {
                let held = held.as_ref()?.iter();
                u32::try_from(held.filter(|process| process.job || !background).count()).ok()
            };
            readings.jobs = count(false);
            readings.memory_pressure = memory_pressure;
            readings.gpus = nvidia.join(readings.gpus);
            Some(((readings, detail), count(true)))
        });
        tokio::select! {
            () = drive => {}
            () = nvidia.run(nvidia::find) => {}
        }
    }

    /// Ends when a reading should go out without its GPUs: soon for a host
    /// that watches, or once one does.
    async fn hurry(&self, watched: bool) {
        if !watched {
            let mut watchers = self.watchers.subscribe();
            let _ = watchers.wait_for(|watchers| *watchers > 0).await;
        }
        tokio::time::sleep(GPU_WAIT).await;
    }

    /// Calls `take` every two seconds while a host watches and once a minute
    /// otherwise, with whether one watches. It answers the readings and how
    /// many background jobs run.
    async fn drive<F>(&self, mut take: impl FnMut(bool) -> F)
    where
        F: Future<Output = Option<(Taken, Option<u32>)>>,
    {
        let mut watchers = self.watchers.subscribe();
        let mut hour = Hour::default();
        let mut last = Instant::now();
        tokio::time::sleep(FIRST).await;
        loop {
            let watched = *watchers.borrow_and_update() > 0;
            let now = Instant::now();
            let Some(((mut readings, detail), jobs)) = take(watched).await else {
                // The sensors are gone; the uplink serves without readings.
                self.live.send_replace(None);
                return std::future::pending().await;
            };
            let closed = hour.add(&readings, now - last);
            last = now;
            readings.state = hour.state(&readings);
            if closed || self.load.borrow().is_none() {
                self.load.send_replace(Some(Load::new(&readings, jobs)));
            }
            self.live.send_replace(detail.map(|(mut detail, hosts)| {
                detail.history = hour.minutes();
                Arc::new(Sample {
                    report: Report { readings, detail },
                    hosts,
                })
            }));
            let period = if watched {
                Duration::from_millis(LIVE_PERIOD_MS)
            } else {
                hour.closes_in()
            };
            let next = tokio::time::sleep_until(now + period);
            let first_watcher = async {
                // A watched machine is read soon anyway.
                while watched || *watchers.borrow_and_update() == 0 {
                    if watchers.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            };
            tokio::select! {
                () = next => {}
                // The first host to watch gets a reading at once.
                () = first_watcher => {}
            }
        }
    }

    /// Sends `home` each live reading until it closes `stream`. The open
    /// stream is what keeps the readings live. Another host's processes
    /// stay in the list by name only.
    pub(super) async fn serve(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin,
        home: &str,
    ) -> std::io::Result<()> {
        let mut live = self.live.subscribe();
        live.mark_changed();
        self.watchers.send_modify(|watchers| *watchers += 1);
        let _watcher = Watcher(&self.watchers);
        let (mut input, mut output) = tokio::io::split(stream);
        let send = async {
            loop {
                live.changed().await.map_err(|_| super::failed())?;
                let Some(sample) = live.borrow_and_update().clone() else {
                    continue;
                };
                let report = sample.for_host(home);
                let bytes = frame::encode(&report).map_err(|_| super::failed())?;
                output.write_all(&bytes).await?;
                output.flush().await?;
            }
        };
        let mut byte = [0];
        tokio::select! {
            result = send => result,
            // A watching host sends nothing more.
            _ = input.read(&mut byte) => Ok(()),
        }
    }
}

impl Sample {
    fn for_host(&self, home: &str) -> Report {
        let mut report = self.report.clone();
        for process in report.detail.processes.iter_mut().flatten() {
            if self.hosts.get(&process.pid).is_none_or(|host| host != home) {
                process.plak = None;
            }
        }
        report
    }
}

/// One decimal is all a percentage or a temperature needs.
fn tenth(value: f32) -> f32 {
    (value * 10.0).round() / 10.0
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
