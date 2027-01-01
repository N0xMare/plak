//! This machine's readings, taken by its edge uplink (spec 01 §8.4): every
//! two seconds while a host watches, and once a minute otherwise. The uplink
//! holds them because it outlives the daemon, which exits when idle.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use plakd_wire_types::machines::{
    DIRECT_MODE_DETAIL, DIRECT_MODE_SUMMARY, DIRECT_TELEMETRY_MAX_FRAME_BYTES, DirectSnapshot,
    LIVE_PERIOD_MS, Readings, Report, SHORT_HISTORY_POINTS, SHORT_PERIOD_MS, ShortPoint,
};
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
/// Timeout for flushing one framed direct telemetry snapshot to a client.
const DIRECT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Minimum spacing between unsolicited mode-switch re-sends on the same sample.
const MODE_SWITCH_COOLDOWN: Duration = Duration::from_millis(250);
/// Total rolling window kept by [`ShortHistory`] (10 minutes).
const SHORT_WINDOW_MS: u64 = SHORT_PERIOD_MS * (SHORT_HISTORY_POINTS as u64);

/// Rolling 10-minute short-history buffer (10s buckets) kept in uplink memory.
#[derive(Default)]
struct ShortHistory {
    points: VecDeque<ShortPoint>,
    last_at: Option<u64>,
}

impl ShortHistory {
    fn add(&mut self, readings: &Readings, detail: Option<&plakd_wire_types::machines::Detail>) {
        let sampled_at = readings.sampled_at;
        if let Some(last) = self.last_at {
            if sampled_at < last {
                // Backward clock jump: reset so subsequent points record cleanly.
                self.points.clear();
                self.last_at = None;
            } else if sampled_at.saturating_sub(last) < SHORT_PERIOD_MS {
                return;
            }
        }
        self.last_at = Some(sampled_at);
        let gpu_percent = readings
            .gpus
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter_map(|gpu| gpu.percent)
            .reduce(f32::max);
        let (net_receive_rate, net_send_rate) = detail
            .and_then(|detail| detail.networks.as_deref())
            .map_or((None, None), |nets| {
                let mut rx: Option<u64> = None;
                let mut tx: Option<u64> = None;
                for net in nets {
                    if let Some(v) = net.receive_rate {
                        rx = Some(rx.unwrap_or(0).saturating_add(v));
                    }
                    if let Some(v) = net.send_rate {
                        tx = Some(tx.unwrap_or(0).saturating_add(v));
                    }
                }
                (rx, tx)
            });
        self.points.push_back(ShortPoint {
            at: sampled_at,
            cpu_percent: readings.cpu_percent,
            memory_used: readings.memory_used,
            gpu_percent,
            net_receive_rate,
            net_send_rate,
            temperature_c: readings.temperature_c,
        });
        let cutoff = sampled_at.saturating_sub(SHORT_WINDOW_MS);
        while self.points.len() > SHORT_HISTORY_POINTS
            || self.points.front().is_some_and(|p| p.at < cutoff)
        {
            self.points.pop_front();
        }
    }

    fn points(&self) -> Vec<ShortPoint> {
        self.points.iter().cloned().collect()
    }
}

/// One live reading, and the host each of Plak's processes belongs to, by
/// process ID.
struct Sample {
    report: Report,
    hosts: Hosts,
}

/// Summary readings published to direct summary clients, tagged with whether
/// the sample was taken at the live cadence.
#[derive(Clone)]
struct SummarySample {
    live: bool,
    readings: Arc<Readings>,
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

/// The uplink's readings, shared by every leg and direct telemetry client it serves.
pub(crate) struct Monitor {
    /// How many watchers need 2s summary readings (edge hosts + direct summary/detail clients).
    watchers: watch::Sender<usize>,
    /// How many watchers need full detail (edge hosts + direct detail clients).
    detail_watchers: watch::Sender<usize>,
    /// Latest summary readings with truthful live flag.
    summary: watch::Sender<Option<SummarySample>>,
    /// The latest live detailed reading, or none while nobody watches detail.
    live: watch::Sender<Option<Arc<Sample>>>,
    load: watch::Sender<Option<Load>>,
}

/// One watching host, counted until it drops.
struct Watcher<'a>(&'a watch::Sender<usize>);

impl Drop for Watcher<'_> {
    fn drop(&mut self) {
        self.0
            .send_modify(|watchers| *watchers = watchers.saturating_sub(1));
    }
}

impl Monitor {
    pub(crate) fn new() -> Self {
        Self {
            watchers: watch::Sender::new(0),
            detail_watchers: watch::Sender::new(0),
            summary: watch::Sender::new(None),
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
    pub(crate) async fn run(&self, runner: &Machine) {
        let sensors = &sensors::start();
        let nvidia = &nvidia::Reader::new();
        let drive = self.drive(|watched, want_detail, need_jobs| async move {
            let held = if want_detail || need_jobs {
                held_processes(runner).await
            } else {
                None
            };
            // Summary-only monitoring skips expensive OS process enumeration
            // (`commands == None`) while preserving daemon job counts when a
            // minute report is due.
            let commands = want_detail.then(|| held.clone().unwrap_or_default());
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

    /// Calls `take` every two seconds while watched and once a minute
    /// otherwise, passing `(watched_summary, watched_detail, need_jobs)`.
    async fn drive<F>(&self, mut take: impl FnMut(bool, bool, bool) -> F)
    where
        F: Future<Output = Option<(Taken, Option<u32>)>>,
    {
        let mut watchers = self.watchers.subscribe();
        let mut detail_watchers = self.detail_watchers.subscribe();
        let mut hour = Hour::default();
        let mut short = ShortHistory::default();
        let mut last = Instant::now();
        tokio::time::sleep(FIRST).await;
        loop {
            let watched = *watchers.borrow_and_update() > 0;
            let want_detail = *detail_watchers.borrow_and_update() > 0;
            let is_live = watched || want_detail;
            let now = Instant::now();
            // Query lightweight daemon job count whenever idle, detail-watched,
            // first load, or within one live tick of closing the current minute.
            let need_jobs = !is_live
                || want_detail
                || self.load.borrow().is_none()
                || hour.closes_in() <= Duration::from_millis(LIVE_PERIOD_MS * 2);
            let Some(((mut readings, detail), jobs)) = take(is_live, want_detail, need_jobs).await
            else {
                // The sensors are gone; the uplink serves without readings.
                self.summary.send_replace(None);
                self.live.send_replace(None);
                return std::future::pending().await;
            };
            let closed = hour.add(&readings, now - last);
            last = now;
            readings.state = hour.state(&readings);
            short.add(&readings, detail.as_ref().map(|(detail, _)| detail));
            if closed || self.load.borrow().is_none() {
                self.load.send_replace(Some(Load::new(&readings, jobs)));
            }
            self.summary.send_replace(Some(SummarySample {
                live: is_live,
                readings: Arc::new(readings.clone()),
            }));
            self.live.send_replace(detail.map(|(mut detail, hosts)| {
                detail.history = hour.minutes();
                detail.short_history = short.points();
                Arc::new(Sample {
                    report: Report { readings, detail },
                    hosts,
                })
            }));
            let period = if is_live {
                Duration::from_millis(LIVE_PERIOD_MS)
            } else {
                hour.closes_in()
            };
            let next = tokio::time::sleep_until(now + period);
            let first_watcher = async {
                // Wake immediately on transition from idle -> watched or summary -> detail.
                loop {
                    tokio::select! {
                        changed = watchers.changed() => {
                            if changed.is_err() {
                                std::future::pending::<()>().await;
                            }
                            if !watched && *watchers.borrow_and_update() > 0 {
                                return;
                            }
                        }
                        changed = detail_watchers.changed() => {
                            if changed.is_err() {
                                std::future::pending::<()>().await;
                            }
                            if !want_detail && *detail_watchers.borrow_and_update() > 0 {
                                return;
                            }
                        }
                    }
                }
            };
            tokio::select! {
                () = next => {}
                // The first watcher (or first detail watcher) gets a reading at once.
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
        self.detail_watchers.send_modify(|watchers| *watchers += 1);
        let _detail = Watcher(&self.detail_watchers);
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

    /// Serves one authenticated direct read-only telemetry client over TLS 1.3.
    ///
    /// The client sends 1-byte mode commands (`DIRECT_MODE_SUMMARY` or
    /// `DIRECT_MODE_DETAIL`). Plak command outlines (`Process::plak`) are ALWAYS
    /// stripped and processes re-ordered independent of Plak affiliation so
    /// direct telemetry confers zero host/session visibility.
    pub(crate) async fn serve_direct(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin,
        runner_id: &str,
        include_processes: bool,
        mut shutdown: watch::Receiver<bool>,
    ) -> std::io::Result<()> {
        let (mut input, mut output) = tokio::io::split(stream);
        let mut mode_byte = [0u8; 1];
        let initial_detail = match tokio::select! {
            res = tokio::time::timeout(DIRECT_WRITE_TIMEOUT, input.read_exact(&mut mode_byte)) => res,
            () = wait_shutdown(&mut shutdown) => return Ok(()),
        } {
            Ok(Ok(_)) if mode_byte[0] == DIRECT_MODE_SUMMARY => false,
            Ok(Ok(_)) if mode_byte[0] == DIRECT_MODE_DETAIL => true,
            _ => return Ok(()),
        };
        let mut summary = self.summary.subscribe();
        summary.mark_changed();
        let mut live = self.live.subscribe();
        live.mark_changed();
        self.watchers.send_modify(|watchers| *watchers += 1);
        let _watcher = Watcher(&self.watchers);
        let mut detail_guard = initial_detail.then(|| {
            self.detail_watchers.send_modify(|watchers| *watchers += 1);
            Watcher(&self.detail_watchers)
        });
        // Anti-amplification guard: remember the last emitted `(sampled_at, detail)`
        // and enforce cooldown on rapid repeated mode-switch resends of the same sample.
        let mut last_sent: Option<(u64, bool, Instant)> = None;
        loop {
            let want_detail = detail_guard.is_some();
            let next_frame = async {
                if want_detail {
                    live.changed().await.map_err(|_| super::failed())?;
                    Ok::<_, std::io::Error>(
                        live.borrow_and_update()
                            .clone()
                            .map(|sample| sample.for_direct(runner_id, include_processes)),
                    )
                } else {
                    summary.changed().await.map_err(|_| super::failed())?;
                    Ok::<_, std::io::Error>(summary.borrow_and_update().clone().map(|sample| {
                        DirectSnapshot {
                            runner_id: runner_id.to_owned(),
                            live: sample.live,
                            readings: (*sample.readings).clone(),
                            detail: None,
                        }
                    }))
                }
            };
            tokio::select! {
                () = wait_shutdown(&mut shutdown) => return Ok(()),
                read = input.read_exact(&mut mode_byte) => match read {
                    Ok(_) if mode_byte[0] == DIRECT_MODE_SUMMARY => {
                        if detail_guard.take().is_some() {
                            summary.mark_changed();
                        }
                    }
                    Ok(_) if mode_byte[0] == DIRECT_MODE_DETAIL => {
                        if detail_guard.is_none() {
                            self.detail_watchers.send_modify(|watchers| *watchers += 1);
                            detail_guard = Some(Watcher(&self.detail_watchers));
                            live.mark_changed();
                        }
                    }
                    // EOF or unknown control byte closes immediately (fail-closed).
                    _ => return Ok(()),
                },
                frame_res = next_frame => {
                    let Some(snapshot) = frame_res? else {
                        continue;
                    };
                    let is_detail = snapshot.detail.is_some();
                    if let Some((prev_ts, prev_detail, prev_at)) = last_sent
                        && prev_ts == snapshot.readings.sampled_at
                    {
                        if prev_detail == is_detail {
                            continue;
                        }
                        if prev_at.elapsed() < MODE_SWITCH_COOLDOWN {
                            tokio::time::sleep(MODE_SWITCH_COOLDOWN.saturating_sub(prev_at.elapsed())).await;
                        }
                    }
                    let bytes = frame::encode(&snapshot).map_err(|_| super::failed())?;
                    // Enforce the shared direct telemetry frame cap on the sender side too.
                    if bytes.len() > DIRECT_TELEMETRY_MAX_FRAME_BYTES + 4 {
                        return Err(super::failed());
                    }
                    let flush = async {
                        output.write_all(&bytes).await?;
                        output.flush().await
                    };
                    match tokio::time::timeout(DIRECT_WRITE_TIMEOUT, flush).await {
                        Ok(Ok(())) => {
                            last_sent = Some((snapshot.readings.sampled_at, is_detail, Instant::now()));
                        }
                        _ => return Err(super::failed()),
                    }
                }
            }
        }
    }
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            return;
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

    fn for_direct(&self, runner_id: &str, include_processes: bool) -> DirectSnapshot {
        let mut detail = self.report.detail.clone();
        if include_processes {
            if let Some(processes) = &mut detail.processes {
                for process in processes.iter_mut() {
                    // Direct telemetry clients authenticate with a read-only telemetry key,
                    // never a home endpoint key: strip all Plak command/session outlines.
                    process.plak = None;
                }
                // Re-sort strictly by resource usage independent of Plak ownership so
                // process ordering does not leak which processes belong to Plak.
                processes.sort_by(|a, b| {
                    let cpu = b
                        .cpu_percent
                        .unwrap_or(-1.0)
                        .total_cmp(&a.cpu_percent.unwrap_or(-1.0));
                    cpu.then(b.memory.cmp(&a.memory)).then(a.pid.cmp(&b.pid))
                });
            }
        } else {
            detail.processes = None;
        }
        DirectSnapshot {
            runner_id: runner_id.to_owned(),
            live: true,
            readings: self.report.readings.clone(),
            detail: Some(detail),
        }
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
