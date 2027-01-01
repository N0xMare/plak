//! NVIDIA's GPUs, as the driver's `nvidia-smi` reads them. A static binary
//! cannot load the driver's library itself. The program can take seconds or
//! hang, so it runs beside the other readings and never holds them up.

use std::path::{Path, PathBuf};
use std::time::Duration;

use plakd_wire_types::machines::Gpu;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use super::sensors::{celsius, output, percent};

/// Where the driver installs the program, for a service whose `PATH` does
/// not name it.
const PROGRAM: &[&str] = &[
    "/usr/bin/nvidia-smi",
    "/run/current-system/sw/bin/nvidia-smi",
];
/// How often the program is looked for.
const LOOK: Duration = Duration::from_secs(60);
/// An answer older than this no longer says what the GPUs do.
const STALE: Duration = Duration::from_secs(10);

/// What there is to say of this machine's NVIDIA GPUs.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Nvidia {
    /// It has none.
    Absent,
    /// It has them, or the driver's program, and they could not be read.
    Unread,
    Read(Vec<Gpu>),
}

impl Nvidia {
    /// These with the GPUs the kernel lists. A list that lacks a GPU would
    /// say there is none, so GPUs that could not be read leave no list.
    pub(super) fn join(self, kernel: Option<Vec<Gpu>>) -> Option<Vec<Gpu>> {
        match self {
            Self::Absent => kernel,
            Self::Unread => None,
            Self::Read(rows) => {
                // The driver's own rows replace what the kernel says of them.
                let mut gpus = kernel.unwrap_or_default();
                gpus.retain(|gpu| {
                    !gpu.name
                        .as_deref()
                        .is_some_and(|name| name.to_ascii_lowercase().contains("nvidia"))
                });
                gpus.extend(rows);
                Some(gpus)
            }
        }
    }
}

/// Runs the program when asked, one at a time, and keeps its last answer.
pub(super) struct Reader {
    asked: Notify,
    answer: watch::Sender<Option<(Instant, Nvidia)>>,
}

impl Reader {
    pub(super) fn new() -> Self {
        Self {
            asked: Notify::new(),
            answer: watch::Sender::new(None),
        }
    }

    /// Answers every [`Reader::read`] for as long as it is polled. `find`
    /// names the program, or what to answer without one.
    pub(super) async fn run(&self, find: impl Fn() -> Result<PathBuf, Nvidia>) {
        let mut found = None;
        loop {
            self.asked.notified().await;
            let (_, program) = match found.take() {
                Some((looked, program)) if Instant::now() - looked < LOOK => {
                    found.insert((looked, program))
                }
                _ => found.insert((Instant::now(), find())),
            };
            let answer = match program {
                Ok(program) => query(program).await,
                Err(without) => without.clone(),
            };
            self.answer.send_replace(Some((Instant::now(), answer)));
        }
    }

    /// Asks for a reading and waits for it until `hurry` ends. Then the last
    /// one counts, if it is recent.
    pub(super) async fn read(&self, hurry: impl Future<Output = ()>) -> Nvidia {
        let mut answer = self.answer.subscribe();
        self.asked.notify_one();
        tokio::select! {
            _ = answer.changed() => {}
            () = hurry => {}
        }
        match &*answer.borrow() {
            Some((at, nvidia)) if at.elapsed() < STALE => nvidia.clone(),
            _ => Nvidia::Unread,
        }
    }
}

/// This machine's `nvidia-smi`.
pub(super) fn find() -> Result<PathBuf, Nvidia> {
    if !cfg!(target_os = "linux") {
        return Err(Nvidia::Absent);
    }
    let candidates: Vec<&Path> = PROGRAM.iter().map(Path::new).collect();
    let path = crate::environment::inherited_path();
    crate::machine::find_program(&candidates, path.as_deref().map(AsRef::as_ref)).ok_or_else(|| {
        if has_card(Path::new("/sys/bus/pci/devices")) {
            Nvidia::Unread
        } else {
            Nvidia::Absent
        }
    })
}

/// Whether the kernel lists a display controller of NVIDIA's.
fn has_card(devices: &Path) -> bool {
    let starts = |path: PathBuf, id: &str| {
        std::fs::read_to_string(path).is_ok_and(|text| text.starts_with(id))
    };
    std::fs::read_dir(devices)
        .into_iter()
        .flatten()
        .flatten()
        .map(|device| device.path())
        .any(|device| {
            starts(device.join("vendor"), "0x10de") && starts(device.join("class"), "0x03")
        })
}

async fn query(program: &Path) -> Nvidia {
    output(
        program,
        &[
            "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu",
            "--format=csv,noheader,nounits",
        ],
    )
    .await
    .and_then(|text| parse(&text))
    .map_or(Nvidia::Unread, Nvidia::Read)
}

/// The program's rows: name, percent, MiB used, MiB in total, Celsius. A
/// reading the GPU lacks is in brackets, such as `[N/A]`. Any other text is a
/// message, and none is a GPU that could not be read.
fn parse(text: &str) -> Option<Vec<Gpu>> {
    let field = |field: &str| {
        let lacks = field.starts_with('[') && field.ends_with(']');
        let number = field
            .parse::<f32>()
            .ok()
            .filter(|number| number.is_finite());
        (lacks || number.is_some()).then_some(number)
    };
    let row = |line: &str| {
        let mut fields = line.rsplitn(5, ',').map(str::trim);
        let temperature = field(fields.next()?)?;
        let mib = |text: &str| {
            field(text)?;
            Some(
                text.parse::<u64>()
                    .ok()
                    .and_then(|n| n.checked_mul(1024 * 1024)),
            )
        };
        let (total, used) = (mib(fields.next()?)?, mib(fields.next()?)?);
        let busy = field(fields.next()?)?;
        let name = fields.next().filter(|name| !name.is_empty())?;
        Some(Gpu {
            name: Some(name.to_owned()),
            percent: busy.and_then(percent),
            memory_used: used,
            memory_total: total,
            temperature_c: temperature.and_then(celsius),
            core_count: None,
            unified_memory: Some(false),
        })
    };
    let gpus: Vec<Gpu> = text.lines().map(row).collect::<Option<_>>()?;
    (!gpus.is_empty()).then_some(gpus)
}

#[cfg(test)]
mod tests;
