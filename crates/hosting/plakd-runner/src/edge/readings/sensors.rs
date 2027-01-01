//! What this machine's own counters say. `sysinfo` reads them; a counter the
//! machine does not have, or one that needs an earlier reading to compare
//! with, is none.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use plakd_wire_types::machines::{
    Battery, CpuCluster, CpuClusterKind, Detail, Disk, Gpu, MemoryPressure, Network, PROCESS_LIMIT,
    PlakProcess, Pressure, Process, Readings, System,
};
use plakous::runner::protocol::HeldProcess;
use sysinfo::{
    CpuRefreshKind, DiskRefreshKind, MemoryRefreshKind, Pid, ProcessRefreshKind, ProcessesToUpdate,
};

use tokio::io::AsyncReadExt as _;
use tokio::sync::{mpsc, oneshot};

use super::tenth;

/// Most disks and network interfaces one report lists.
const DEVICE_LIMIT: usize = 32;
/// Characters of an agent's command one report passes on.
const COMMAND_CHARS: usize = 200;
/// Most bytes read of a helper program's output.
const OUTPUT_BYTES: usize = 64 * 1024;
/// Two CPU readings closer than this say nothing.
const LEAST_GAP: Duration = sysinfo::MINIMUM_CPU_UPDATE_INTERVAL;

/// The host each listed Plak process belongs to, by process ID.
pub(super) type Hosts = HashMap<u32, String>;
/// The readings, with the detail of a watched machine.
pub(super) type Taken = (Readings, Option<(Detail, Hosts)>);

/// The thread that owns the counters: reading them blocks, and the system
/// handles behind them stay on one thread.
pub(super) struct Reader(mpsc::Sender<(Option<Vec<HeldProcess>>, oneshot::Sender<Taken>)>);

/// Starts the reader. It ends when its handle drops.
pub(super) fn start() -> Reader {
    let (ask, mut asked) = mpsc::channel::<(Option<Vec<HeldProcess>>, oneshot::Sender<Taken>)>(1);
    // Without the thread every read answers none.
    let _ = std::thread::Builder::new()
        .name("machine-readings".to_owned())
        .spawn(move || {
            let mut sensors = Sensors::new();
            while let Some((held, reply)) = asked.blocking_recv() {
                let readings = sensors.readings();
                // An unwatched machine neither reads nor holds the rest.
                let detail = held.map(|held| sensors.detail(&held));
                if detail.is_none() {
                    sensors.detail = None;
                }
                let _ = reply.send((readings, detail));
            }
        });
    Reader(ask)
}

impl Reader {
    /// The readings now, with the detail of a watched machine, whose lines
    /// run the `held` commands.
    pub(super) async fn read(&self, held: Option<Vec<HeldProcess>>) -> Option<Taken> {
        let (reply, taken) = oneshot::channel();
        self.0.send((held, reply)).await.ok()?;
        taken.await.ok()
    }
}

struct Sensors {
    system: Option<sysinfo::System>,
    components: Option<sysinfo::Components>,
    gpus: Option<sysinfo::Gpus>,
    about: System,
    read: Option<Instant>,
    cpu_percent: Option<f32>,
    /// Kept only while someone watches.
    detail: Option<Watched>,
}

/// The counters only a watched machine reads.
struct Watched {
    processes: Option<sysinfo::System>,
    disks: Option<sysinfo::Disks>,
    networks: Option<sysinfo::Networks>,
    read: Option<Instant>,
    seen: HashSet<Pid>,
}

impl Sensors {
    fn new() -> Self {
        let mut system = sysinfo::System::new().ok();
        if let Some(system) = &mut system {
            system.refresh_cpu_list(CpuRefreshKind::nothing());
        }
        let count = |n: usize| u32::try_from(n).ok().filter(|n| *n > 0);
        let about = System {
            // sysinfo names macOS by its kernel, Darwin.
            os: if cfg!(target_os = "macos") {
                Some("macOS".to_owned())
            } else {
                sysinfo::System::name().ok()
            },
            os_version: sysinfo::System::os_version().ok(),
            arch: Some(sysinfo::System::cpu_arch()).filter(|arch| !arch.is_empty()),
            cpu: system
                .as_ref()
                .and_then(|system| system.cpus().first())
                .map(|cpu| cpu.brand().trim().to_owned())
                .filter(|brand| !brand.is_empty()),
            cores: sysinfo::System::physical_core_count().ok().and_then(count),
            threads: system
                .as_ref()
                .and_then(|system| count(system.cpus().len())),
            cpu_clusters: detect_cpu_clusters(),
            unified_memory: cfg!(all(target_os = "macos", target_arch = "aarch64")).then_some(true),
        };
        let mut sensors = Self {
            system,
            components: sysinfo::Components::new().ok(),
            gpus: sysinfo::Gpus::new().ok(),
            about,
            read: None,
            cpu_percent: None,
            detail: None,
        };
        sensors.refresh_cpu();
        sensors
    }

    fn refresh_cpu(&mut self) {
        // Too soon after the last reading, the last one still stands.
        if self.read.is_some_and(|read| read.elapsed() < LEAST_GAP) {
            return;
        }
        if let Some(system) = &mut self.system {
            system.refresh_cpu_usage();
            let compared = self.read.replace(Instant::now()).is_some();
            self.cpu_percent = (compared && !system.cpus().is_empty())
                .then(|| percent(system.global_cpu_usage()))
                .flatten();
        }
    }

    /// The readings every view shows, but for the GPUs `nvidia-smi` reports
    /// and macOS's memory pressure level.
    fn readings(&mut self) -> Readings {
        self.refresh_cpu();
        let (memory, swap) = self.system.as_mut().map_or((None, None), |system| {
            system.refresh_memory_specifics(MemoryRefreshKind::everything());
            let mem_total = system.total_memory();
            let mem = (mem_total > 0).then(|| (system.used_memory(), mem_total));
            let swap_total = system.total_swap();
            let swap = (swap_total > 0).then(|| (system.used_swap(), swap_total));
            (mem, swap)
        });
        let temperature_c = self.components.as_mut().and_then(|components| {
            components.refresh(true);
            components
                .iter()
                .filter(|sensor| is_cpu_sensor(sensor.label()))
                .filter_map(|sensor| celsius(sensor.temperature()?))
                .reduce(f32::max)
        });
        let unified_gpu = cfg!(all(target_os = "macos", target_arch = "aarch64"));
        let gpus = self.gpus.as_mut().map(|gpus| {
            gpus.refresh(true);
            gpus.iter()
                .map(|gpu| {
                    let memory_total = gpu.total_memory().filter(|total| *total > 0);
                    Gpu {
                        name: gpu.model().or_else(|| gpu.vendor()).map(str::to_owned),
                        percent: gpu.usage().and_then(percent),
                        memory_used: memory_total.and_then(|_| gpu.used_memory()),
                        memory_total,
                        temperature_c: None,
                        core_count: None,
                        unified_memory: (unified_gpu && memory_total.is_none()).then_some(true),
                    }
                })
                .collect()
        });
        Readings {
            sampled_at: super::now_ms(),
            system: self.about.clone(),
            cpu_percent: self.cpu_percent,
            load: sysinfo::System::load_average()
                .ok()
                .map(|load| [load.one, load.five, load.fifteen]),
            memory_used: memory.map(|(used, _)| used),
            memory_total: memory.map(|(_, total)| total),
            swap_used: swap.map(|(used, _)| used),
            swap_total: swap.map(|(_, total)| total),
            temperature_c,
            gpus,
            pressure: pressure(),
            battery: battery(),
            ..Readings::default()
        }
    }

    /// The readings one machine's own view adds, and the host each listed
    /// Plak process belongs to. `held` are the commands Plak's lines run here.
    fn detail(&mut self, held: &[HeldProcess]) -> (Detail, Hosts) {
        let mut hosts = HashMap::new();
        let watched = self.detail.get_or_insert_with(|| Watched {
            processes: sysinfo::System::new().ok(),
            disks: sysinfo::Disks::new().ok(),
            networks: sysinfo::Networks::new().ok(),
            read: None,
            seen: HashSet::new(),
        });
        let since = watched
            .read
            .replace(Instant::now())
            .map(|read| read.elapsed().as_secs_f64())
            .filter(|seconds| *seconds > 0.0);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "a byte rate needs no more precision"
        )]
        let rate = |bytes: u64| since.map(|seconds| (bytes as f64 / seconds) as u64);
        let disks = watched.disks.as_mut().map(|disks| {
            disks.refresh_specifics(
                true,
                DiskRefreshKind::nothing().with_storage().with_io_usage(),
            );
            let mut rows: Vec<Disk> = disks
                .iter()
                .filter(|disk| disk.total_space() > 0)
                .map(|disk| {
                    let moved = moved(&disk.usage());
                    let fs = disk.file_system().to_string_lossy().into_owned();
                    Disk {
                        name: disk.name().to_string_lossy().into_owned(),
                        mount: disk.mount_point().to_string_lossy().into_owned(),
                        total: Some(disk.total_space()),
                        available: Some(disk.available_space()),
                        read_rate: moved.and_then(|(read, _)| rate(read)),
                        write_rate: moved.and_then(|(_, written)| rate(written)),
                        fs_type: (!fs.is_empty()).then_some(fs),
                    }
                })
                .collect();
            // One row per device, at its shortest mount.
            rows.sort_by(|left, right| {
                (&left.name, left.mount.len(), &left.mount).cmp(&(
                    &right.name,
                    right.mount.len(),
                    &right.mount,
                ))
            });
            rows.dedup_by(|later, first| later.name == first.name);
            rows.truncate(DEVICE_LIMIT);
            rows
        });
        let networks = watched.networks.as_mut().map(|networks| {
            networks.refresh(true);
            let mut rows: Vec<Network> = networks
                .iter()
                .map(|(name, counters)| Network {
                    name: name.to_string_lossy().into_owned(),
                    receive_rate: rate(counters.received()),
                    send_rate: rate(counters.transmitted()),
                })
                .filter(|row| !matches!(row.name.as_str(), "lo" | "lo0"))
                .collect();
            rows.sort_by(|left, right| left.name.cmp(&right.name));
            rows.truncate(DEVICE_LIMIT);
            rows
        });
        let mut detail = Detail {
            // The per-thread use the last CPU refresh compared.
            cpu_threads: self.cpu_percent.and(self.system.as_ref()).map(|system| {
                system
                    .cpus()
                    .iter()
                    .filter_map(|cpu| percent(cpu.usage()))
                    .collect()
            }),
            disks,
            networks,
            ..Detail::default()
        };
        if let Some(system) = &mut watched.processes {
            // Arguments, environments and paths are never read, so none can
            // be reported.
            system.refresh_processes_specifics(
                ProcessesToUpdate::All,
                true,
                ProcessRefreshKind::nothing()
                    .with_cpu()
                    .with_memory()
                    .without_tasks(),
            );
            let processes = system.processes();
            detail.process_count = u32::try_from(processes.len()).ok();
            let mut rows = listed(processes, held, &watched.seen, &mut hosts);
            name_now(&mut rows);
            detail.processes = Some(rows);
            watched.seen = processes.keys().copied().collect();
        }
        (detail, hosts)
    }
}

/// Bytes read and written since the last look, or none for a disk whose
/// counters were not found, such as Linux's `/dev/root`, which they name
/// otherwise. `sysinfo` calls those zero, but a mounted disk was read once.
fn moved(usage: &sysinfo::DiskUsage) -> Option<(u64, u64)> {
    (usage.total_read_bytes > 0 || usage.total_written_bytes > 0)
        .then_some((usage.read_bytes, usage.written_bytes))
}

/// Every process a held command started, then the others that use the most
/// CPU or memory.
fn listed(
    processes: &HashMap<Pid, sysinfo::Process>,
    held: &[HeldProcess],
    seen: &HashSet<Pid>,
    hosts: &mut Hosts,
) -> Vec<Process> {
    let leaders: HashMap<u32, (&HeldProcess, String)> = held
        .iter()
        .map(|command| {
            let text = command.command.chars().take(COMMAND_CHARS).collect();
            (command.pid, (command, text))
        })
        .collect();
    // A command leads its own process group. A program that left the group
    // is still found through its parents. Each process is asked about once,
    // however many it started.
    let mut owners: HashMap<Pid, Option<u32>> = HashMap::new();
    let mut owner = |pid: Pid| {
        let mut path = Vec::new();
        let mut at = Some(pid);
        let found = loop {
            let Some(pid) = at else { break None };
            if let Some(known) = owners.get(&pid) {
                break *known;
            }
            owners.insert(pid, None);
            path.push(pid);
            let leads = |id: &u32| leaders.contains_key(id);
            let leader = Some(pid.as_u32())
                .filter(leads)
                .or_else(|| process_group(pid).filter(leads));
            if leader.is_some() {
                break leader;
            }
            at = processes.get(&pid).and_then(sysinfo::Process::parent);
        };
        if found.is_some() {
            owners.extend(path.into_iter().map(|pid| (pid, found)));
        }
        leaders.get(&found?)
    };
    let mut rows: Vec<Process> = processes
        .iter()
        .map(|(pid, process)| Process {
            pid: pid.as_u32(),
            name: process.name().to_string_lossy().into_owned(),
            // Its first reading has nothing to compare with.
            cpu_percent: seen
                .contains(pid)
                .then(|| tenth(process.cpu_usage()))
                .filter(|percent| percent.is_finite()),
            memory: Some(process.memory()).filter(|bytes| *bytes > 0),
            started_at: process.start_time().checked_mul(1000).filter(|at| *at > 0),
            plak: (!leaders.is_empty())
                .then(|| owner(*pid))
                .flatten()
                .map(|(command, text)| {
                    hosts.insert(pid.as_u32(), command.host_id.clone());
                    PlakProcess {
                        line: command.line.clone(),
                        command: text.clone(),
                        ..PlakProcess::default()
                    }
                }),
        })
        .collect();
    rows.sort_by(|left, right| {
        right
            .plak
            .is_some()
            .cmp(&left.plak.is_some())
            .then(
                right
                    .cpu_percent
                    .unwrap_or(0.0)
                    .total_cmp(&left.cpu_percent.unwrap_or(0.0)),
            )
            .then(right.memory.cmp(&left.memory))
            .then(left.pid.cmp(&right.pid))
    });
    if rows.len() > PROCESS_LIMIT {
        // Half of the room goes to the largest programs, which may be idle.
        let kept = rows.iter().take_while(|row| row.plak.is_some()).count();
        let room = PROCESS_LIMIT.saturating_sub(kept);
        let mut rest = rows.split_off(kept.min(PROCESS_LIMIT));
        let mut large: Vec<(Option<u64>, u32)> =
            rest.iter().map(|row| (row.memory, row.pid)).collect();
        large.sort_by(|left, right| right.cmp(left));
        let mut chosen: BTreeSet<u32> = large
            .into_iter()
            .take(room / 2)
            .map(|(_, pid)| pid)
            .collect();
        for row in &rest {
            if chosen.len() >= room {
                break;
            }
            chosen.insert(row.pid);
        }
        rest.retain(|row| chosen.contains(&row.pid));
        rows.extend(rest);
    }
    rows
}

/// Names each process by the program it runs now. `sysinfo` keeps the name a
/// process had when it was first seen, and one that a shell just started has
/// the shell's until it runs its own program.
fn name_now(rows: &mut [Process]) {
    let Ok(mut fresh) = sysinfo::System::new() else {
        return;
    };
    let pids: Vec<Pid> = rows.iter().map(|row| Pid::from_u32(row.pid)).collect();
    fresh.refresh_processes_specifics(
        ProcessesToUpdate::Some(&pids),
        false,
        ProcessRefreshKind::nothing().without_tasks(),
    );
    for row in rows {
        let started_at = |process: &&sysinfo::Process| {
            process.start_time().checked_mul(1000).filter(|at| *at > 0) == row.started_at
        };
        // Another process may have its ID by now.
        if let Some(process) = fresh.process(Pid::from_u32(row.pid)).filter(started_at) {
            row.name = process.name().to_string_lossy().into_owned();
        }
    }
}

/// The process group of `pid`, or none for the kernel's own threads and for
/// a group this process cannot see.
fn process_group(pid: Pid) -> Option<u32> {
    // The kernel answers 0 for those, which rustix takes for a broken one.
    let pid = nix::unistd::Pid::from_raw(i32::try_from(pid.as_u32()).ok()?);
    let group = nix::unistd::getpgid(Some(pid)).ok()?;
    u32::try_from(group.as_raw())
        .ok()
        .filter(|group| *group > 0)
}

/// Whether a sensor reads a CPU, by the names Linux drivers and Apple
/// silicon give theirs.
fn is_cpu_sensor(label: &str) -> bool {
    let label = label.to_ascii_lowercase();
    [
        "cpu",
        "coretemp",
        "k10temp",
        "zenpower",
        "package id",
        "x86_pkg",
        "tctl",
        "tdie",
        "acc mtr",
    ]
    .iter()
    .any(|name| label.contains(name))
}

/// A sensor that is off reads zero or nonsense.
pub(super) fn celsius(value: f32) -> Option<f32> {
    (value > 0.0 && value < 150.0).then(|| tenth(value))
}

pub(super) fn percent(value: f32) -> Option<f32> {
    value.is_finite().then(|| tenth(value.clamp(0.0, 100.0)))
}

/// Linux's pressure readings, on a kernel that has them.
#[cfg(target_os = "linux")]
fn pressure() -> Option<Pressure> {
    use plakd_wire_types::machines::Waiting;
    use procfs::Current as _;
    let waiting = |record: procfs::PressureRecord| Waiting {
        ten_seconds: record.avg10,
        one_minute: record.avg60,
        five_minutes: record.avg300,
    };
    let pressure = Pressure {
        cpu: procfs::CpuPressure::current().ok().map(|p| waiting(p.some)),
        memory: procfs::MemoryPressure::current()
            .ok()
            .map(|p| waiting(p.some)),
        disk: procfs::IoPressure::current().ok().map(|p| waiting(p.some)),
    };
    (pressure != Pressure::default()).then_some(pressure)
}

#[cfg(not(target_os = "linux"))]
fn pressure() -> Option<Pressure> {
    None
}

/// Detects Apple Silicon Performance / Efficiency core clusters once at startup.
fn detect_cpu_clusters() -> Option<Vec<CpuCluster>> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let read_u32 = |key: &str| -> Option<u32> {
        let out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", key])
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().parse().ok())?
    };
    let levels = read_u32("hw.nperflevels")?;
    if levels < 2 {
        return None;
    }
    let perf = read_u32("hw.perflevel0.physicalcpu").filter(|&n| n > 0)?;
    let eff = read_u32("hw.perflevel1.physicalcpu").filter(|&n| n > 0)?;
    Some(vec![
        CpuCluster {
            kind: CpuClusterKind::Performance,
            count: perf,
        },
        CpuCluster {
            kind: CpuClusterKind::Efficiency,
            count: eff,
        },
    ])
}

/// Reads Linux battery status from sysfs without spawning a subprocess.
#[cfg(target_os = "linux")]
fn battery() -> Option<Battery> {
    let entries = std::fs::read_dir("/sys/class/power_supply").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("BAT") {
            continue;
        }
        let dir = entry.path();
        let cap: f32 = std::fs::read_to_string(dir.join("capacity"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let status = std::fs::read_to_string(dir.join("status"))
            .ok()
            .unwrap_or_default();
        let charging = matches!(status.trim(), "Charging" | "Full");
        return Some(Battery {
            percent: tenth(cap.clamp(0.0, 100.0)),
            charging,
            minutes_remaining: None,
        });
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn battery() -> Option<Battery> {
    None
}

/// macOS's own judgment of its memory.
pub(super) async fn memory_pressure() -> Option<MemoryPressure> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let text = output(
        Path::new("/usr/sbin/sysctl"),
        &["-n", "kern.memorystatus_vm_pressure_level"],
    )
    .await?;
    match text.trim() {
        "1" => Some(MemoryPressure::Normal),
        "2" => Some(MemoryPressure::Warning),
        "4" => Some(MemoryPressure::Critical),
        _ => None,
    }
}

/// A process group, killed when it drops while its leader may still run.
struct Group(Option<rustix::process::Pid>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
}

/// A command's standard output, or none when it fails, hangs or says too
/// much. What it started ends with it then.
pub(super) async fn output(program: &Path, args: &[&str]) -> Option<String> {
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    // It drops before `child` is reaped, so the group is still this one.
    let mut group = Group(rustix::process::Pid::from_raw(
        i32::try_from(child.id()?).ok()?,
    ));
    let stdout = child.stdout.take()?;
    let run = async {
        let mut text = Vec::new();
        let most = u64::try_from(OUTPUT_BYTES + 1).ok()?;
        stdout.take(most).read_to_end(&mut text).await.ok()?;
        if text.len() > OUTPUT_BYTES {
            return None;
        }
        Some((child.wait().await.ok()?, text))
    };
    let (status, text) = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .ok()??;
    group.0 = None;
    status
        .success()
        .then(|| String::from_utf8_lossy(&text).into_owned())
}

#[cfg(test)]
mod tests;
