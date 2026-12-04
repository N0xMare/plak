//! The host's admission hold for a planned same-key upgrade (spec 02 §4.6).
//!
//! `plakd host hold --for-upgrade` writes a request beside this key's stores
//! and `plakd host release` removes it. The serving host alone writes the
//! verdict file: it holds admission while a live request names an unexpired
//! deadline, and a planned stop marks the hold handed off with the queue
//! items it kept back, so the next host on this key keeps holding them and
//! admits them in order at the release. A host that stopped any other way
//! leaves no handoff, and the next host releases at its start.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::home::paths::PlakPaths;
use crate::hosted::host_service::wire::SessionHost;
use crate::hosted::runtime::AdmissionHold;
use crate::surface_protocol::PlakExtension;
use crate::{CliFailure, CliResult, ProcessOutcome};

const VERSION: u32 = 1;
/// The longest hold an operator may request.
pub(crate) const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the host reads the request.
const POLL: Duration = Duration::from_millis(250);
/// How long the CLI waits for the serving host's verdict.
const ANSWER: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    id: String,
    deadline_unix_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// The serving host holds admission.
    Holding,
    /// A planned stop carried the hold to the next host on this key.
    HandedOff,
    /// The request was withdrawn.
    Released,
    /// The deadline passed.
    Expired,
    /// The holding host stopped without a planned handoff.
    Abandoned,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Verdict {
    version: u32,
    id: String,
    phase: Phase,
    deadline_unix_ms: u64,
    /// Queue item ids, per session, the hold kept from starting.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    sessions: BTreeMap<String, Vec<String>>,
}

fn request_path(paths: &PlakPaths) -> PathBuf {
    paths.state_dir().join("upgrade-hold.request.json")
}

fn verdict_path(paths: &PlakPaths) -> PathBuf {
    paths.state_dir().join("upgrade-hold.json")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// A missing file is `None`; an unreadable or foreign one is an error.
fn read<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{} could not be read: {error}", path.display())),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("{} is not an upgrade hold file: {error}", path.display()))
}

/// Files of another version are unreadable, never reinterpreted.
fn read_request(paths: &PlakPaths) -> Result<Option<Request>, String> {
    let path = request_path(paths);
    let request = read::<Request>(&path)?;
    match request {
        Some(request) if request.version != VERSION => Err(format!(
            "{} has version {}, not {VERSION}",
            path.display(),
            request.version
        )),
        request => Ok(request),
    }
}

fn read_verdict(paths: &PlakPaths) -> Result<Option<Verdict>, String> {
    let path = verdict_path(paths);
    let verdict = read::<Verdict>(&path)?;
    match verdict {
        Some(verdict) if verdict.version != VERSION => Err(format!(
            "{} has version {}, not {VERSION}",
            path.display(),
            verdict.version
        )),
        verdict => Ok(verdict),
    }
}

fn write(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let failed =
        |error: &dyn std::fmt::Display| format!("{} could not be written: {error}", path.display());
    let bytes = serde_json::to_vec(value).map_err(|error| failed(&error))?;
    let directory = path.parent().ok_or_else(|| failed(&"no directory"))?;
    let mut file = crate::home::private_temp::stage(directory, ".upgrade-hold-stage.")
        .map_err(|error| failed(&error))?;
    file.write_all(&bytes)
        .and_then(|()| file.as_file().sync_all())
        .map_err(|error| failed(&error))?;
    file.persist(path).map_err(|error| failed(&error.error))?;
    std::fs::File::open(directory)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| failed(&error))
}

fn remove(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{} could not be removed: {error}", path.display())),
    }
}

/// The serving host's side of the hold.
pub(super) struct HostHold {
    paths: PlakPaths,
    hold: AdmissionHold,
    /// The request this host holds for, and its deadline.
    current: Option<Request>,
    /// Sessions whose carried items a release at start left to reopen.
    reopen: Vec<String>,
    /// Whether the unreadable request was already logged.
    unreadable: bool,
}

impl HostHold {
    /// Reads what the last host on this key left, before any session opens.
    /// A handed-off hold whose request still stands keeps holding the items
    /// it carried. One withdrawn or timed out meanwhile releases them: they
    /// are carried unheld and their sessions reopen on the first poll. Any
    /// other unfinished hold is released and recorded.
    pub(super) fn start(paths: PlakPaths, hold: AdmissionHold) -> Self {
        let mut host = Self {
            paths,
            hold,
            current: None,
            reopen: Vec::new(),
            unreadable: false,
        };
        let verdict = read_verdict(&host.paths).unwrap_or_else(|error| {
            eprintln!("plakd host: upgrade hold verdict ignored: {error}");
            None
        });
        let request = read_request(&host.paths).unwrap_or_else(|error| {
            eprintln!("plakd host: upgrade hold request ignored: {error}");
            None
        });
        if let Some(verdict) = verdict
            .clone()
            .filter(|verdict| verdict.phase == Phase::HandedOff)
        {
            let count = verdict.sessions.values().map(Vec::len).sum::<usize>();
            let standing = request
                .as_ref()
                .filter(|request| request.id == verdict.id)
                .cloned();
            let carried = Request {
                version: VERSION,
                id: verdict.id.clone(),
                deadline_unix_ms: verdict.deadline_unix_ms,
            };
            host.hold.carry(verdict.sessions.clone());
            match standing {
                Some(request) if request.deadline_unix_ms > now_ms() => {
                    host.hold.hold();
                    host.record(&request, Phase::Holding);
                    eprintln!(
                        "plakd host: upgrade hold {} carried across a planned restart with {count} held prompt(s)",
                        request.id
                    );
                    host.current = Some(request);
                }
                Some(request) => {
                    host.finish(&request, Phase::Expired, BTreeMap::new());
                    host.reopen = verdict.sessions.into_keys().collect();
                    eprintln!(
                        "plakd host: upgrade hold {} expired across the restart; admission released and {count} held prompt(s) start",
                        request.id
                    );
                }
                None => {
                    host.finish(&carried, Phase::Released, BTreeMap::new());
                    host.reopen = verdict.sessions.into_keys().collect();
                    eprintln!(
                        "plakd host: upgrade hold {} was released while no host served; {count} held prompt(s) start",
                        carried.id
                    );
                }
            }
            return host;
        }
        let Some(request) = request else {
            return host;
        };
        let decided = verdict
            .as_ref()
            .is_some_and(|verdict| verdict.id == request.id && verdict.phase != Phase::Holding);
        if !decided {
            host.finish(&request, Phase::Abandoned, BTreeMap::new());
            eprintln!(
                "plakd host: upgrade hold {} released: its host stopped without a planned handoff",
                request.id
            );
        }
        host
    }

    /// Applies the current request: holds for a new one, releases when it
    /// is withdrawn or the held deadline passes, even while the request
    /// cannot be read. Returns the sessions to reopen so their held prompts
    /// start.
    pub(super) fn poll(&mut self) -> Vec<String> {
        let mut reopen = std::mem::take(&mut self.reopen);
        let request = match read_request(&self.paths) {
            Ok(request) => {
                self.unreadable = false;
                Some(request)
            }
            Err(error) => {
                if !std::mem::replace(&mut self.unreadable, true) {
                    eprintln!("plakd host: upgrade hold request unreadable: {error}");
                }
                None
            }
        };
        if let Some(current) = self.current.clone()
            && current.deadline_unix_ms <= now_ms()
        {
            eprintln!(
                "plakd host: upgrade hold {} timed out; admission released",
                current.id
            );
            reopen.extend(self.release(&current, Phase::Expired));
            return reopen;
        }
        // An unreadable request changes nothing but the deadline above.
        let Some(request) = request else {
            return reopen;
        };
        match (self.current.clone(), request) {
            (Some(current), Some(request)) if current.id == request.id => {}
            // A newer request takes over the hold without a release between.
            (Some(current), Some(request)) => {
                eprintln!(
                    "plakd host: upgrade hold {} replaced by {}",
                    current.id, request.id
                );
                self.record(&request, Phase::Holding);
                self.current = Some(request);
            }
            (Some(current), None) => {
                eprintln!(
                    "plakd host: upgrade hold {} released by the operator",
                    current.id
                );
                reopen.extend(self.release(&current, Phase::Released));
            }
            (None, Some(request)) => self.begin(request),
            (None, None) => {}
        }
        reopen
    }

    fn begin(&mut self, request: Request) {
        let decided = read_verdict(&self.paths)
            .ok()
            .flatten()
            .is_some_and(|verdict| verdict.id == request.id && verdict.phase != Phase::Holding);
        if decided {
            return;
        }
        if request.deadline_unix_ms <= now_ms() {
            self.finish(&request, Phase::Expired, BTreeMap::new());
            return;
        }
        self.hold.hold();
        self.record(&request, Phase::Holding);
        eprintln!(
            "plakd host: holding admission for upgrade {}; running turns finish, new prompts stay queued",
            request.id
        );
        self.current = Some(request);
    }

    fn release(&mut self, request: &Request, phase: Phase) -> Vec<String> {
        self.current = None;
        self.hold.release();
        self.finish(request, phase, BTreeMap::new());
        self.hold.recorded().into_keys().collect()
    }

    /// At a planned stop, after every session handed off: the next host on
    /// this key keeps holding the recorded items.
    pub(super) fn hand_off(&mut self) {
        let Some(request) = self.current.take() else {
            return;
        };
        let sessions = self.hold.recorded();
        let count = sessions.values().map(Vec::len).sum::<usize>();
        self.finish(&request, Phase::HandedOff, sessions);
        eprintln!(
            "plakd host: upgrade hold {} handed off with {count} held prompt(s)",
            request.id
        );
    }

    fn record(&self, request: &Request, phase: Phase) {
        self.finish(request, phase, BTreeMap::new());
    }

    fn finish(&self, request: &Request, phase: Phase, sessions: BTreeMap<String, Vec<String>>) {
        let verdict = Verdict {
            version: VERSION,
            id: request.id.clone(),
            phase,
            deadline_unix_ms: request.deadline_unix_ms,
            sessions,
        };
        if let Err(error) = write(&verdict_path(&self.paths), &verdict) {
            eprintln!("plakd host: upgrade hold verdict not recorded: {error}");
        }
    }
}

/// Polls the request until the host stops, reopening released sessions so
/// their held prompts start.
pub(super) async fn serve(
    state: Arc<std::sync::Mutex<HostHold>>,
    host: Arc<SessionHost<PlakExtension>>,
) {
    let mut tick = tokio::time::interval(POLL);
    loop {
        tick.tick().await;
        let (reopen, holding) = tokio::task::block_in_place(|| {
            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (state.poll(), state.hold.held())
        });
        if holding {
            super::lifecycle::holding(&host);
        } else {
            super::lifecycle::released(&host);
        }
        if !reopen.is_empty() {
            reopen_released(&host, reopen);
        }
    }
}

/// Opens each released session on a thread of its own; its root takes its
/// held items back and starts them in order.
pub(super) fn reopen_released(host: &Arc<SessionHost<PlakExtension>>, sessions: Vec<String>) {
    let host = Arc::clone(host);
    std::thread::spawn(move || {
        for session in sessions {
            if let Err(failure) = host.slot(&session).resident() {
                eprintln!(
                    "plakd host: session {session} held for the upgrade did not reopen: {}",
                    failure.message()
                );
            }
            host.changed();
        }
    });
}

/// `plakd host hold --for-upgrade --timeout SECONDS`.
pub(crate) fn request_hold(
    services: &crate::shell::services::Services,
    timeout: Duration,
) -> CliResult<ProcessOutcome> {
    if timeout.is_zero() || timeout > MAX_TIMEOUT {
        return Err(CliFailure::new(
            "host hold: --timeout must be between 1 and 86400 seconds",
        ));
    }
    let paths = services.paths()?;
    live_host(paths, "host hold")?;
    let request = Request {
        version: VERSION,
        id: uuid::Uuid::new_v4().to_string(),
        deadline_unix_ms: now_ms()
            .saturating_add(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
    };
    write(&request_path(paths), &request).map_err(CliFailure::new)?;
    match await_verdict(paths, &request.id, |phase| phase != Phase::HandedOff) {
        Some(Phase::Holding) => {
            writeln!(
                std::io::stdout().lock(),
                "holding admission for upgrade {} for {} s",
                request.id,
                timeout.as_secs()
            )
            .map_err(|_| CliFailure::new("stdout failed"))?;
            Ok(ProcessOutcome::Success)
        }
        answer => {
            // Withdraw only our own request; a newer one is someone else's.
            if read::<Request>(&request_path(paths))
                .ok()
                .flatten()
                .as_ref()
                == Some(&request)
            {
                let _ = remove(&request_path(paths));
            }
            Err(CliFailure::new(match answer {
                None => "host hold: the running host did not acknowledge the hold; it may predate upgrade holds".to_owned(),
                Some(phase) => format!("host hold: the running host did not hold ({phase:?})"),
            }))
        }
    }
}

/// `plakd host release`: withdraws the request. A running host releases at
/// once and admits what it held; with no host running, the next one starts
/// without a hold.
pub(crate) fn release(services: &crate::shell::services::Services) -> CliResult<ProcessOutcome> {
    let paths = services.paths()?;
    // Withdrawal never depends on reading what it withdraws.
    let request = read_request(paths);
    remove(&request_path(paths)).map_err(CliFailure::new)?;
    let line = match request {
        Err(error) => format!("removed an unreadable upgrade hold request ({error})"),
        Ok(None) => "no upgrade hold was requested".to_owned(),
        Ok(Some(request)) => {
            let live = live_host(paths, "host release").is_ok();
            let phase = if live {
                await_verdict(paths, &request.id, |phase| phase != Phase::Holding)
            } else {
                read_verdict(paths)
                    .ok()
                    .flatten()
                    .filter(|verdict| verdict.id == request.id)
                    .map(|verdict| verdict.phase)
            };
            match phase {
                Some(Phase::Expired) => {
                    format!("upgrade hold {} had already timed out", request.id)
                }
                Some(Phase::Abandoned) => format!(
                    "upgrade hold {} had already ended with its host",
                    request.id
                ),
                _ if live => format!("released upgrade hold {}", request.id),
                _ => format!(
                    "released upgrade hold {}; the next host on this key starts without it",
                    request.id
                ),
            }
        }
    };
    writeln!(std::io::stdout().lock(), "{line}").map_err(|_| CliFailure::new("stdout failed"))?;
    Ok(ProcessOutcome::Success)
}

fn live_host(paths: &PlakPaths, verb: &str) -> CliResult<()> {
    std::os::unix::net::UnixStream::connect(paths.host_socket())
        .map(drop)
        .map_err(|error| {
            CliFailure::new(format!(
                "{verb}: no host serves this home's state key ({error})"
            ))
        })
}

/// The serving host's verdict on `id` once `done` accepts it, within the
/// answer bound.
fn await_verdict(paths: &PlakPaths, id: &str, done: impl Fn(Phase) -> bool) -> Option<Phase> {
    let deadline = std::time::Instant::now() + ANSWER;
    loop {
        let phase = read_verdict(paths)
            .ok()
            .flatten()
            .filter(|verdict| verdict.id == id)
            .map(|verdict| verdict.phase);
        if phase.is_some_and(&done) {
            return phase;
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(POLL / 2);
    }
}

#[cfg(test)]
#[path = "upgrade_hold_tests.rs"]
mod tests;
