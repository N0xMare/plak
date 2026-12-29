//! What each paired machine is doing: the JSON bodies of the hosted Home's
//! `GET /api/machines` and `GET /api/machines/<name>` (chapter 02 section
//! 4.5), and the readings a runner reports for them (chapter 01 section
//! 8.4).
//!
//! A reading the machine cannot give is `null`, never zero. Readers ignore
//! fields they do not know, so a newer runner, host or client may add one.
//! Times are Unix milliseconds on the machine's own clock, sizes are bytes
//! and rates are bytes per second. Percentages run from 0 to 100, except a
//! process's CPU, where 100 is one full thread.

use serde::{Deserialize, Serialize};

/// How often a runner takes readings while someone watches them.
pub const LIVE_PERIOD_MS: u64 = 2_000;
/// How often it takes them otherwise.
pub const IDLE_PERIOD_MS: u64 = 60_000;
/// How long a Home keeps a machine's readings live after the last request.
/// A view that asks every [`LIVE_PERIOD_MS`] stays live.
pub const WATCH_MS: u64 = 10_000;
/// Most minutes a report's history holds.
pub const HISTORY_MINUTES: usize = 60;
/// Most processes one report lists.
pub const PROCESS_LIMIT: usize = 100;

/// `GET /api/machines`: every paired machine, without [`Machine::detail`].
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Machines {
    /// When the host answered, on the host's clock.
    pub checked_at: u64,
    /// The machines, by name.
    pub machines: Vec<Machine>,
}

/// One paired machine. `GET /api/machines/<name>` answers one, with detail.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Machine {
    /// The name the pairing gave it.
    pub name: String,
    /// The machine's stable identity, as session rows name it.
    pub runner_id: String,
    /// Whether its runner is connected, or `null` when the relay cannot say.
    pub online: Option<bool>,
    /// Whether [`Machine::readings`] are live, taken every two seconds. If
    /// not, they are the runner's last report of once a minute.
    pub live: bool,
    /// This host's sessions with an agent at work on the machine now.
    pub working_sessions: u32,
    /// The latest readings, or `null` when it is offline, has not reported
    /// yet or its runner is too old to report any.
    pub readings: Option<Readings>,
    /// The rest of the readings: only for one machine, and only while live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Detail>,
}

/// What a runner sends its Home for each live reading.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Report {
    /// The readings every view shows.
    pub readings: Readings,
    /// The readings one machine's own view adds.
    pub detail: Detail,
}

/// One set of readings.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Readings {
    /// When they were taken.
    pub sampled_at: u64,
    /// What the machine is.
    pub system: System,
    /// How free the machine is, or `null` while its latest minute has no CPU
    /// reading to judge by.
    pub state: Option<State>,
    /// Plak commands running on it, for every host, whether an agent waits for
    /// them or they are background jobs. `null` when the runner could not find
    /// out, and then no [`Process::plak`] of the same report is known either.
    pub jobs: Option<u32>,
    /// CPU in use across all threads since the previous reading.
    pub cpu_percent: Option<f32>,
    /// Load average over 1, 5 and 15 minutes.
    pub load: Option<[f64; 3]>,
    /// Memory in use: what the system does not count available.
    pub memory_used: Option<u64>,
    /// Memory in total.
    pub memory_total: Option<u64>,
    /// The hottest CPU sensor, in degrees Celsius.
    pub temperature_c: Option<f32>,
    /// The GPUs. An empty list is a machine without one, and `null` one
    /// whose GPUs could not be read.
    pub gpus: Option<Vec<Gpu>>,
    /// Linux only: how much of the time work waited for a resource.
    pub pressure: Option<Pressure>,
    /// macOS only: the system's own memory pressure level.
    pub memory_pressure: Option<MemoryPressure>,
}

/// What a machine is.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct System {
    /// The operating system, such as `Ubuntu` or `macOS`.
    pub os: Option<String>,
    /// Its version, such as `24.04`.
    pub os_version: Option<String>,
    /// The processor architecture, such as `x86_64` or `arm64`.
    pub arch: Option<String>,
    /// The processor's name.
    pub cpu: Option<String>,
    /// Physical cores.
    pub cores: Option<u32>,
    /// Hardware threads.
    pub threads: Option<u32>,
}

/// How free a machine is, always with the reason.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct State {
    /// The state.
    pub kind: StateKind,
    /// Why, in plain words, such as `90% CPU for 12 minutes`.
    pub reason: String,
}

/// The four states, from the best machine to choose to the worst.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StateKind {
    /// No heavy CPU use in the last hour.
    Free,
    /// Heavy minutes in the last hour, but not five in a row until now.
    Bursts,
    /// Heavy CPU use for the last five minutes or longer.
    Busy,
    /// Work waits for CPU, memory or disk.
    Strained,
}

/// One GPU.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Gpu {
    /// Its name.
    pub name: Option<String>,
    /// How busy it is.
    pub percent: Option<f32>,
    /// Its own memory in use; `null` where it shares the machine's.
    pub memory_used: Option<u64>,
    /// Its own memory in total.
    pub memory_total: Option<u64>,
    /// Its temperature in degrees Celsius.
    pub temperature_c: Option<f32>,
}

/// Linux pressure readings per resource.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Pressure {
    /// Waiting for a CPU.
    pub cpu: Option<Waiting>,
    /// Waiting for memory.
    pub memory: Option<Waiting>,
    /// Waiting for a disk.
    pub disk: Option<Waiting>,
}

/// The share of time, in percent, that at least one task waited.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Waiting {
    /// Over the last 10 seconds.
    pub ten_seconds: f32,
    /// Over the last minute.
    pub one_minute: f32,
    /// Over the last 5 minutes.
    pub five_minutes: f32,
}

/// macOS's memory pressure level.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressure {
    /// Enough memory.
    Normal,
    /// The system asks programs to give memory back.
    Warning,
    /// The system is about to stop programs.
    Critical,
}

/// The readings one machine's own view adds.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Detail {
    /// CPU in use per hardware thread, in the system's order.
    pub cpu_threads: Option<Vec<f32>>,
    /// Mounted disks.
    pub disks: Option<Vec<Disk>>,
    /// Network interfaces other than loopback.
    pub networks: Option<Vec<Network>>,
    /// How many processes the machine runs.
    pub process_count: Option<u32>,
    /// Every process Plak started, then the others that use the most CPU or
    /// memory, at most [`PROCESS_LIMIT`] in all.
    pub processes: Option<Vec<Process>>,
    /// The last hour, oldest first, at most [`HISTORY_MINUTES`].
    pub history: Vec<Minute>,
}

/// One mounted disk.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Disk {
    /// The device.
    pub name: String,
    /// Where it is mounted.
    pub mount: String,
    /// Its size.
    pub total: Option<u64>,
    /// What is free for use.
    pub available: Option<u64>,
    /// Bytes read per second.
    pub read_rate: Option<u64>,
    /// Bytes written per second.
    pub write_rate: Option<u64>,
}

/// One network interface.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Network {
    /// The interface.
    pub name: String,
    /// Bytes received per second.
    pub receive_rate: Option<u64>,
    /// Bytes sent per second.
    pub send_rate: Option<u64>,
}

/// One process.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Process {
    /// Its process ID.
    pub pid: u32,
    /// The program's name, never its arguments.
    pub name: String,
    /// CPU in use; 100 is one full thread.
    pub cpu_percent: Option<f32>,
    /// Memory in use.
    pub memory: Option<u64>,
    /// When it started.
    pub started_at: Option<u64>,
    /// What started it, when that was a session of this host. While
    /// [`Readings::jobs`] is `null` nothing is known of that, and this is `null`
    /// for every process.
    pub plak: Option<PlakProcess>,
}

/// The session a process belongs to: the command an agent ran, or a process
/// that command started.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct PlakProcess {
    /// The runner line that holds it.
    pub line: String,
    /// The outline of the agent's command, with `…` for what it leaves out.
    pub command: String,
    /// The session, once the host has matched the line to one.
    pub session: Option<String>,
    /// The agent in that session: `root`, or a child's id such as `c1`.
    pub agent: Option<String>,
}

/// One minute of the last hour. Averages cover the minute.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Minute {
    /// When the minute ended.
    pub at: u64,
    /// Average CPU in use across all threads.
    pub cpu_percent: Option<f32>,
    /// Memory in use at its end.
    pub memory_used: Option<u64>,
    /// Average use of the busiest GPU.
    pub gpu_percent: Option<f32>,
    /// GPU memory in use at its end, over all GPUs that have their own, or
    /// `null` when one of them did not report it.
    pub gpu_memory_used: Option<u64>,
    /// The hottest CPU sensor at its end.
    pub temperature_c: Option<f32>,
}
