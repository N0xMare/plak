//! The runner end: answers host connections from a local execution
//! environment, with the owner and op tables, the per-line process sessions
//! and the services of this instance.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::protocol::frame::FrameError;
use crate::protocol::{
    Bind, HeldProcess, Hello, HostFrame, LineOwner, LineStatus, Refusal, Request, RequestClass,
    RunnerFrame, StreamFrame, VersionTriple, WireError, capabilities,
};
use plakous::model::{AttemptId, BranchId, CallId, CancellationToken, LineId, Timestamp};
use plakous::tools::runner::{
    RunnerExtension, RunnerSecretResolver, RunnerVerb, RunnerVerbFamily, ServeFailure, ServeFuture,
    check_workspace, decode_preempt, environment_failure, job_capacity, line_sessions,
    requested_workspace, runner_descriptor, serve, serve_failure, serve_probe, serve_service_spawn,
    serve_service_terminate, serve_sessions, service_spawned, terminated_service,
};
use plakous::tools::{
    ExecutionEnvironment, ExecutionEnvironmentError, JoinedProcessHostCapacity,
    JoinedProcessSessions, OperationClass, OperationContext, RunnerId, ServiceHandle,
    ServiceProcess, ToolPreempt,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};

use crate::connection::{FrameStream, fits, write_frames};
use crate::state::{Admission, OpKey, Tables};
use crate::streams::{
    Credit, INITIAL_CREDIT, Outbound, StreamEnds, Window, receive_stream, send_stream,
};

mod foreground;
mod job_terminals;
mod link_activity;
#[cfg(test)]
pub(crate) mod native_job_ack_tests;
pub(crate) mod qualification;
#[cfg(test)]
mod quiet_workspace_tests;
#[cfg(test)]
mod startup_tests;
#[cfg(test)]
mod workspace_restart_tests;

/// A test program found on `PATH`, as the host backend resolves a bare
/// name, since a literal joined command must name an absolute executable.
#[cfg(test)]
pub(crate) fn test_program(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("{name} is not on PATH"))
}

#[derive(Clone, Copy)]
enum ReadOnly<'a> {
    Inspection(Option<&'a str>),
    Qualification,
}

/// One runner process: its identity, its environment and the state every
/// connection to it shares. A new service is a new instance.
#[derive(Clone)]
pub struct RunnerService {
    inner: Arc<Inner>,
}

struct Inner {
    environment: ExecutionEnvironment,
    policy: Policy,
    /// Environments registered for workspaces other than the default one,
    /// by root and cwd as requests name them.
    registered: Mutex<HashMap<(PathBuf, PathBuf), ExecutionEnvironment>>,
    extension: Option<Arc<dyn RunnerExtension>>,
    secrets: Option<Arc<RunnerSecretResolver>>,
    hello: Hello,
    dead: Duration,
    owner_lease: Duration,
    capacity: JoinedProcessHostCapacity,
    tables: Mutex<Tables>,
    /// Each host instance's current connection: a key's answer goes to the
    /// instance that last sent the key, so an answer that outlives its
    /// connection reaches that instance's reconnection.
    hosts: Mutex<HashMap<(String, String), Connection>>,
    /// Last lease grant or renewal, measured on the suspend-excluding clock.
    leases: Mutex<HashMap<(String, String), Instant>>,
    foreground: foreground::Authority,
    workspace_catalog: Option<Arc<crate::WorkspaceCatalog>>,
    next_connection: AtomicU64,
    links: Mutex<Vec<Weak<link_activity::Calls>>>,
    closing: AtomicBool,
    next_stream: AtomicU64,
    /// Each running request's cancellation and yield, by its op key when it
    /// is keyed, so a replay that moved the key's request id still reaches
    /// it.
    running: Mutex<HashMap<(String, RunKey), Running>>,
    admission: Arc<tokio::sync::Semaphore>,
    controls: Arc<tokio::sync::Semaphore>,
    /// Each line's process sessions, per host. They outlive connections and
    /// owner changes: a newer owner of the line finds its jobs here.
    lines: Mutex<HashMap<(String, String), (JoinedProcessSessions, ExecutionEnvironment)>>,
    /// Each service, per host and stream. A service lives as long as the
    /// connection that spawned it.
    services: Mutex<HashMap<(String, u64), Hosted>>,
}

struct Connection {
    sender: crate::connection::Sender,
    closer: CancellationToken,
    id: u64,
    calls: Arc<link_activity::Calls>,
}

struct Running {
    cancellation: CancellationToken,
    preempt: watch::Sender<ToolPreempt>,
}

struct Hosted {
    stopped: CancellationToken,
    ends: StreamEnds,
    handle: Option<ServiceHandle>,
    connection: u64,
}
impl Drop for Hosted {
    fn drop(&mut self) {
        self.stopped.cancel();
    }
}

/// What a runner says about itself in its hello.
#[derive(Clone, Debug)]
pub struct RunnerIdentity {
    /// The runner's stable identity; never `local`.
    pub runner_id: RunnerId,
    /// The version triple it binds.
    pub version: VersionTriple,
    /// The machine boot it runs in.
    pub boot_id: String,
    /// Its build's binary id, as evidence.
    pub binary_id: Option<String>,
}

/// A runner's bounds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunnerLimits {
    /// How many processes run at once across every line and host (128).
    pub job_bound: u32,
    /// How long a connection with active work may stay silent (15 s).
    pub dead: Duration,
    /// How long a host's lines stay held without renewal (300 s).
    pub owner_lease: Duration,
}

impl Default for RunnerLimits {
    fn default() -> Self {
        Self {
            job_bound: 128,
            dead: Duration::from_secs(15),
            owner_lease: Duration::from_secs(300),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
use crate::fixture::RunnerOptions;

pub(crate) enum Policy {
    Machine {
        home: crate::home::RunnerHome,
        scope: plakous::tools::ExecutionEnvironmentScope,
        roots: Vec<PathBuf>,
        protected: Vec<PathBuf>,
        local_host: String,
    },
    #[cfg(any(test, feature = "test-support"))]
    Fixture(RunnerOptions),
}

impl Policy {
    fn paired(&self, host: &str) -> bool {
        match self {
            // Pairings made while the daemon runs take effect at the next bind.
            Self::Machine { home, .. } => home
                .config()
                .is_ok_and(|config| config.hosts.iter().any(|allowed| allowed == host)),
            #[cfg(any(test, feature = "test-support"))]
            Self::Fixture(options) => options
                .paired_host
                .as_ref()
                .is_none_or(|allowed| allowed == host),
        }
    }

    fn probe(&self, payload: Value) -> ServeFuture {
        match self {
            Self::Machine {
                roots, protected, ..
            } => serve_probe(payload, &|path| {
                crate::home::admitted(roots, protected, path)
            }),
            #[cfg(any(test, feature = "test-support"))]
            Self::Fixture(options) => serve_probe(payload, &|path| {
                options
                    .probe_root
                    .as_ref()
                    .is_none_or(|root| path.starts_with(root))
            }),
        }
    }

    fn workspace(&self, root: &Path, cwd: &Path) -> Result<ExecutionEnvironment, ServeFailure> {
        match self {
            Self::Machine {
                scope,
                roots,
                protected,
                ..
            } => crate::machine::admitted_environment(*scope, roots, protected, root, cwd),
            #[cfg(any(test, feature = "test-support"))]
            Self::Fixture(options) => options
                .workspaces
                .as_ref()
                .ok_or(ServeFailure::Unsupported)?(root, cwd),
        }
        .map_err(|error| environment_failure(&error))
    }
}

impl RunnerService {
    pub(crate) fn reload_owner_floors(&self) -> std::io::Result<()> {
        lock(&self.inner.tables).reload_floors()
    }

    pub(crate) fn start(
        environment: ExecutionEnvironment,
        identity: RunnerIdentity,
        policy: Policy,
        workspace_catalog: Option<Arc<crate::WorkspaceCatalog>>,
        extension: Option<Arc<dyn RunnerExtension>>,
        secrets: Option<Arc<RunnerSecretResolver>>,
        tables: Tables,
    ) -> Result<Self, ExecutionEnvironmentError> {
        let (limits, machine_id, path, home) = match &policy {
            Policy::Machine { .. } => (
                RunnerLimits::default(),
                crate::machine_id().ok(),
                crate::inherited_path(),
                crate::inherited_home(),
            ),
            #[cfg(any(test, feature = "test-support"))]
            Policy::Fixture(options) => (options.limits, options.machine_id.clone(), None, None),
        };
        let descriptor = runner_descriptor(&environment, identity.runner_id.clone())?;
        let mut hello = Hello {
            version: identity.version,
            binary_id: identity.binary_id,
            runner_id: identity.runner_id.as_str().to_owned(),
            instance: uuid::Uuid::new_v4().to_string(),
            boot_id: identity.boot_id,
            machine_id,
            descriptor,
            capabilities: vec![
                capabilities::WORKSPACE_VERBS.to_owned(),
                capabilities::STREAMS.to_owned(),
            ],
            path,
            home,
            job_bound: limits.job_bound,
        };
        if workspace_catalog.is_some() {
            hello.capabilities.extend([
                capabilities::WORKSPACE_DIRECTORIES.to_owned(),
                capabilities::WORKSPACE_PROJECTS.to_owned(),
            ]);
        }
        Ok(Self {
            inner: Arc::new(Inner {
                environment,
                policy,
                registered: Mutex::default(),
                extension,
                secrets,
                hello,
                dead: limits.dead,
                owner_lease: limits.owner_lease,
                capacity: job_capacity(usize::try_from(limits.job_bound).unwrap_or(usize::MAX)),
                tables: Mutex::new(tables),
                hosts: Mutex::default(),
                leases: Mutex::default(),
                foreground: foreground::Authority::default(),
                workspace_catalog,
                next_connection: AtomicU64::new(0),
                links: Mutex::default(),
                closing: AtomicBool::new(false),
                next_stream: AtomicU64::new(0),
                running: Mutex::default(),
                admission: Arc::new(tokio::sync::Semaphore::new(256)),
                controls: Arc::new(tokio::sync::Semaphore::new(16)),
                lines: Mutex::default(),
                services: Mutex::default(),
            }),
        })
    }

    /// This instance's native identity and capabilities.
    #[must_use]
    pub fn hello(&self) -> &Hello {
        &self.inner.hello
    }

    /// Answers one connection until it ends, goes silent during active work,
    /// or a newer connection of the same host instance binds.
    /// Requests it admitted keep running after that and answer on the
    /// instance's next connection; jobs keep running; its services end.
    pub async fn serve_connection<S>(&self, stream: S)
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (reader, writer) = tokio::io::split(stream);
        let calls = Arc::new(link_activity::Calls::default());
        let closer = calls.closer.clone();
        let (sender, frames) = crate::connection::outgoing(closer.clone());
        {
            let mut links = lock(&self.inner.links);
            links.retain(|link| link.strong_count() != 0);
            links.push(Arc::downgrade(&calls));
        }
        let written = Arc::clone(&calls);
        tokio::spawn(write_frames(writer, frames, closer.clone(), move |frame| {
            written.answered(frame);
        }));
        let mut reader = FrameStream::new(reader);
        let _ = sender.send(RunnerFrame::Hello(self.hello().clone()));
        let bind = tokio::time::timeout(self.inner.dead, reader.next::<HostFrame>()).await;
        let bind = match bind {
            Ok(Some(Ok(HostFrame::Bind(bind)))) => bind,
            Ok(Some(Ok(HostFrame::Qualify { host_id, version }))) => {
                if let Some(refusal) = self.qualification_refusal(&host_id, &version) {
                    let _ = sender.send(refused(None, refusal));
                } else {
                    self.serve_read_only(
                        &mut reader,
                        &sender,
                        &closer,
                        &calls,
                        ReadOnly::Qualification,
                    )
                    .await;
                }
                closer.cancel();
                return;
            }
            _ => {
                let _ = sender.send(refused(None, Refusal::Unbound));
                closer.cancel();
                return;
            }
        };
        if let Some(refusal) = self.bind_refusal(&bind) {
            let _ = sender.send(refused(None, refusal));
            closer.cancel();
            return;
        }
        if bind.inspect {
            let everyone = matches!(&self.inner.policy, Policy::Machine { local_host, .. } if local_host == &bind.host_id);
            self.serve_read_only(
                &mut reader,
                &sender,
                &closer,
                &calls,
                ReadOnly::Inspection((!everyone).then_some(bind.host_id.as_str())),
            )
            .await;
            closer.cancel();
            return;
        }
        if !self.inner.policy.paired(&bind.host_id) {
            let _ = sender.send(refused(
                None,
                Refusal::NotPaired {
                    host_id: bind.host_id,
                },
            ));
            closer.cancel();
            return;
        }
        self.serve_bound_connection(&bind, &mut reader, sender, closer, calls)
            .await;
    }

    async fn serve_bound_connection<R: AsyncRead + Unpin>(
        &self,
        bind: &Bind,
        reader: &mut FrameStream<R>,
        sender: crate::connection::Sender,
        closer: CancellationToken,
        calls: Arc<link_activity::Calls>,
    ) {
        let host = bind.host_id.as_str();
        let instance = bind.host_instance.as_str();
        let connection = self.enter(host, instance, &sender, &closer, Arc::clone(&calls));
        let mut read_deadline = tokio::time::Instant::now() + self.inner.dead;
        loop {
            let active = || calls.active() || self.active_stream(connection);
            let frame = tokio::select! {
                frame = reader.next::<HostFrame>() => frame,
                () = tokio::time::sleep_until(read_deadline), if active() => {
                    if active() { break; }
                    continue;
                }
                () = closer.cancelled() => break,
            };
            let frame = match frame {
                None => break,
                Some(Ok(frame)) => frame,
                Some(Err(error)) => {
                    let _ = sender.send(refused(
                        None,
                        Refusal::Malformed {
                            detail: error.to_string(),
                        },
                    ));
                    // An oversized prefix leaves the stream unframed: the
                    // connection ends.
                    if error == FrameError::TooLarge {
                        break;
                    }
                    continue;
                }
            };
            read_deadline = tokio::time::Instant::now() + self.inner.dead;
            calls.received(&frame);
            self.receive(host, instance, connection, frame, &sender);
        }
        self.leave(host, instance, connection);
        closer.cancel();
    }

    /// A runner admits any build of its own protocol; the revision and
    /// flavor are evidence, like the binary id (spec 01 §8.4).
    fn bind_refusal(&self, bind: &Bind) -> Option<Refusal> {
        let ours = &self.inner.hello.version;
        if bind.version.protocol != ours.protocol {
            return Some(Refusal::VersionMismatch {
                runner: ours.clone(),
            });
        }
        None
    }

    /// Makes a bound connection its host instance's current one, draining
    /// the older one without changing the instance's owner lease.
    fn enter(
        &self,
        host: &str,
        instance: &str,
        sender: &crate::connection::Sender,
        closer: &CancellationToken,
        calls: Arc<link_activity::Calls>,
    ) -> u64 {
        // A late reconnect cannot revive authority before the idle tick runs.
        self.expire_leases(self.lease_now());
        let connection = self.inner.next_connection.fetch_add(1, Ordering::Relaxed);
        let previous = lock(&self.inner.hosts).insert(
            (host.to_owned(), instance.to_owned()),
            Connection {
                sender: sender.clone(),
                closer: closer.clone(),
                id: connection,
                calls,
            },
        );
        // A host instance binds again only once its older connection is
        // dead to it: that connection is drained, and its answers come here.
        if let Some(previous) = previous {
            previous.closer.cancel();
        }
        connection
    }

    /// The connection is over: answers no longer go to it and its services end.
    fn leave(&self, host: &str, instance: &str, connection: u64) {
        {
            let mut hosts = lock(&self.inner.hosts);
            let key = (host.to_owned(), instance.to_owned());
            if hosts
                .get(&key)
                .is_some_and(|current| current.id == connection)
            {
                hosts.remove(&key);
            }
        }
        self.end_services(host, connection);
    }

    async fn serve_read_only<R: AsyncRead + Unpin>(
        &self,
        reader: &mut FrameStream<R>,
        sender: &crate::connection::Sender,
        closer: &CancellationToken,
        calls: &link_activity::Calls,
        mode: ReadOnly<'_>,
    ) {
        let mut tasks = tokio::task::JoinSet::new();
        let mut read_deadline = tokio::time::Instant::now() + self.inner.dead;
        loop {
            let frame = tokio::select! {
                frame = reader.next::<HostFrame>(), if tasks.len() < 16 => frame,
                () = closer.cancelled() => return,
                () = tokio::time::sleep_until(read_deadline), if calls.active() => {
                    if calls.active() { return; }
                    continue;
                }
                _ = tasks.join_next(), if !tasks.is_empty() => continue,
            };
            let frame = match frame {
                None => return,
                Some(Ok(frame)) => frame,
                Some(Err(error)) => {
                    let _ = sender.send(refused(
                        None,
                        Refusal::Malformed {
                            detail: error.to_string(),
                        },
                    ));
                    return;
                }
            };
            read_deadline = tokio::time::Instant::now() + self.inner.dead;
            calls.received(&frame);
            match (mode, frame) {
                (_, HostFrame::Ping { nonce }) => {
                    let _ = sender.send(RunnerFrame::Pong { nonce });
                }
                (ReadOnly::Inspection(host), HostFrame::Lines { request_id }) => {
                    let (host, sender, service) =
                        (host.map(str::to_owned), sender.clone(), self.clone());
                    tasks.spawn(async move {
                        let mut lines = service.lines(host.as_deref()).await;
                        if host.is_some() {
                            lines.iter_mut().for_each(redact);
                        }
                        let _ = sender.send(RunnerFrame::Lines { request_id, lines });
                    });
                }
                (ReadOnly::Inspection(None), HostFrame::Processes { request_id }) => {
                    let _ = sender.send(RunnerFrame::Processes {
                        request_id,
                        processes: self.processes(),
                    });
                }
                (ReadOnly::Qualification, HostFrame::Request(request)) => {
                    let id = request.request_id.clone();
                    if !qualification::request_allowed(&request) {
                        let _ = sender.send(refused(Some(id), Refusal::InspectOnly));
                        return;
                    }
                    let (sender, service) = (sender.clone(), self.clone());
                    let closer = closer.clone();
                    tasks.spawn(async move {
                        if let Ok(answer) = tokio::time::timeout(
                            service.inner.dead,
                            service.qualification_read(request),
                        )
                        .await
                        {
                            let _ = sender.send(answer_frame(id, answer));
                        } else {
                            closer.cancel();
                        }
                    });
                }
                _ => {
                    let _ = sender.send(refused(None, Refusal::InspectOnly));
                    return;
                }
            }
        }
    }

    /// Orphans expired holders even if their connections are still open.
    fn expire_leases(&self, now: Instant) {
        let leases = lock(&self.inner.leases);
        for ((host, instance), renewed) in leases.iter() {
            if !self.lease_live(now, *renewed) {
                self.expire_foreground(host.clone(), instance.clone(), *renewed);
            }
        }
    }

    fn lease_live(&self, now: Instant, renewed: Instant) -> bool {
        now.saturating_duration_since(renewed) < self.inner.owner_lease
    }

    fn renew_owner_lease(&self, host: &str, instance: &str, connection: u64) -> bool {
        let key = (host.to_owned(), instance.to_owned());
        let hosts = lock(&self.inner.hosts);
        if !hosts
            .get(&key)
            .is_some_and(|current| current.id == connection && !current.closer.is_cancelled())
        {
            return false;
        }
        let mut leases = lock(&self.inner.leases);
        let now = self.lease_now();
        let Some(renewed) = leases.get_mut(&key) else {
            return false;
        };
        if !self.lease_live(now, *renewed)
            || !lock(&self.inner.tables).has_adopted_lines(host, instance)
        {
            return false;
        }
        *renewed = now;
        true
    }

    fn lease_now(&self) -> Instant {
        match &self.inner.policy {
            Policy::Machine { .. } => Instant::now(),
            #[cfg(any(test, feature = "test-support"))]
            Policy::Fixture(options) => options
                .lease_clock
                .as_ref()
                .map_or_else(Instant::now, |clock| clock()),
        }
    }

    /// The line table: every line of `host` that holds sessions here, or of
    /// every host, with its owner, whether that owner holds it, and its jobs.
    pub(crate) async fn lines(&self, host: Option<&str>) -> Vec<LineStatus> {
        self.expire_leases(self.lease_now());
        let mut held: Vec<(
            (String, String),
            (JoinedProcessSessions, ExecutionEnvironment),
        )> = lock(&self.inner.lines)
            .iter()
            .filter(|((line_host, _), _)| host.is_none_or(|host| host == line_host))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        held.sort_by(|left, right| left.0.cmp(&right.0));
        let mut lines = Vec::with_capacity(held.len());
        for ((line_host, line), (sessions, environment)) in held {
            let jobs = serve_sessions(
                &environment,
                &sessions,
                &self.inner.hello.instance,
                RunnerVerb::JobsSnapshot.as_str(),
                Value::Null,
                OperationContext::new(CancellationToken::new()),
            )
            .await
            .unwrap_or(Value::Null);
            let owned = lock(&self.inner.tables).owner(&line_host, &line);
            lines.push(LineStatus {
                adopted: owned.as_ref().is_some_and(|(_, adopted)| *adopted),
                owner: owned.map(|(owner, _)| owner),
                host_id: line_host,
                line,
                jobs,
                foreground: sessions.active_session_ids().into_iter().any(|id| {
                    !sessions.is_promoted(id) && sessions.joined_terminal_status(id).is_none()
                }),
            });
        }
        lines
    }

    /// The commands every host's lines run now.
    fn processes(&self) -> Vec<HeldProcess> {
        let mut held: Vec<HeldProcess> = lock(&self.inner.lines)
            .iter()
            .flat_map(|((host, line), (sessions, _))| {
                plakous::tools::live_processes(sessions)
                    .into_iter()
                    .map(|process| HeldProcess {
                        host_id: host.clone(),
                        line: line.clone(),
                        pid: process.pid,
                        command: process.command,
                        job: process.promoted,
                    })
            })
            .collect();
        held.sort_by(|left, right| {
            (&left.host_id, &left.line, left.pid).cmp(&(&right.host_id, &right.line, right.pid))
        });
        held
    }

    /// Whether a line still runs a job. A daemon whose socket is gone
    /// stays until none does (spec 01 §8.4).
    pub(crate) fn runs_jobs(&self) -> bool {
        self.held_lines().iter().any(|sessions| {
            sessions.jobs().iter().any(|job| {
                sessions
                    .session_for_number(job.number)
                    .is_none_or(|id| sessions.joined_terminal_status(id).is_none())
            })
        })
    }

    /// Whether a line holds a job terminal its host has not read: the
    /// daemon keeps it, so a returning host of the same protocol reads every
    /// terminal (spec 01 §8.4).
    fn holds_unread_job_terminals(&self) -> bool {
        self.held_lines()
            .iter()
            .any(JoinedProcessSessions::has_unreported_terminal_job)
    }

    fn held_lines(&self) -> Vec<JoinedProcessSessions> {
        lock(&self.inner.lines)
            .values()
            .map(|(sessions, _)| sessions.clone())
            .collect()
    }

    /// Whether the runner may exit: no active connection or stream, no job
    /// running or orphaned on any line, no job terminal its host has not
    /// read, and no answer or tombstone a host has not acknowledged (spec 01
    /// §8.4).
    #[must_use]
    pub fn is_idle(&self) -> bool {
        let now = Instant::now();
        self.expire_leases(self.lease_now());
        self.inner.foreground.prune();
        let active_link = {
            let mut links = lock(&self.inner.links);
            links.retain(|link| link.strong_count() != 0);
            links
                .iter()
                .filter_map(Weak::upgrade)
                .any(|link| link.active())
        };
        let live_service = lock(&self.inner.services)
            .values()
            .any(|service| service.handle.is_some() || service.ends.active());
        if active_link || live_service {
            return false;
        }
        let running = lock(&self.inner.lines).values().any(|(sessions, _)| {
            sessions
                .active_session_ids()
                .into_iter()
                .any(|id| sessions.joined_terminal_status(id).is_none())
        });
        // Read after `running`: a job that ends in between is then an
        // unread terminal, never neither.
        !running
            && !self.holds_unread_job_terminals()
            && !self.inner.foreground.pending()
            && !lock(&self.inner.tables).holds_unacknowledged(now)
    }

    /// Whether the runner holds a connection, an owner lease or a line for
    /// `host`.
    #[cfg(test)]
    pub(crate) fn holds_host(&self, host: &str) -> bool {
        lock(&self.inner.hosts).keys().any(|(id, _)| id == host)
            || lock(&self.inner.leases).keys().any(|(id, _)| id == host)
            || lock(&self.inner.lines).keys().any(|(id, _)| id == host)
    }

    /// Whether a line whose workspace root is at or under `workspace` has a
    /// process running: a job, or a process session still in flight. A line
    /// rooted above it, as a parent's checkout is above its child's copy,
    /// does not count.
    pub(crate) fn processes_running_under(&self, workspace: &Path) -> bool {
        let workspace = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_owned());
        lock(&self.inner.lines)
            .values()
            .filter(|(_, environment)| environment.root().starts_with(&workspace))
            .any(|(sessions, _)| {
                sessions
                    .active_session_ids()
                    .into_iter()
                    .any(|id| sessions.joined_terminal_status(id).is_none())
            })
    }

    fn active_stream(&self, connection: u64) -> bool {
        lock(&self.inner.services)
            .values()
            .any(|stream| stream.connection == connection && stream.ends.active())
    }

    pub(crate) fn close_links(&self) {
        for link in lock(&self.inner.links).iter().filter_map(Weak::upgrade) {
            link.closer.cancel();
        }
    }

    fn receive(
        &self,
        host: &str,
        instance: &str,
        connection: u64,
        frame: HostFrame,
        sender: &crate::connection::Sender,
    ) {
        self.expire_leases(self.lease_now());
        match frame {
            HostFrame::Request(request) => {
                self.admit(host, instance, connection, request, sender);
            }
            HostFrame::Cancel { request_id } => {
                let tables = lock(&self.inner.tables);
                let run = tables
                    .key_for(host, instance, &request_id)
                    .map_or(RunKey::Request(instance.to_owned(), request_id), RunKey::Op);
                if let Some(running) = lock(&self.inner.running).get(&(host.to_owned(), run)) {
                    running.cancellation.cancel();
                }
            }
            HostFrame::Preempt { request_id, value } => {
                let tables = lock(&self.inner.tables);
                let run = tables
                    .key_for(host, instance, &request_id)
                    .map_or(RunKey::Request(instance.to_owned(), request_id), RunKey::Op);
                if let Some(running) = lock(&self.inner.running).get(&(host.to_owned(), run)) {
                    let _ = running.preempt.send(decode_preempt(&value));
                }
            }
            HostFrame::Ack { request_id } => {
                self.inner
                    .foreground
                    .acknowledge(host, instance, &request_id);
                lock(&self.inner.tables).acknowledge(host, instance, &request_id);
            }
            HostFrame::TransferOwner(transfer) => {
                let service = self.clone();
                let Ok(permit) = self.inner.controls.clone().try_acquire_owned() else {
                    sender.close();
                    return;
                };
                let host = host.to_owned();
                let instance = instance.to_owned();
                let sender = sender.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let answer = service
                        .transfer_foreground(&host, &instance, transfer)
                        .await;
                    let _ = sender.send(answer);
                });
            }
            HostFrame::Lines { request_id } => {
                let service = self.clone();
                let Ok(permit) = self.inner.admission.clone().try_acquire_owned() else {
                    sender.close();
                    return;
                };
                let host = host.to_owned();
                let sender = sender.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let lines = service.lines(Some(&host)).await;
                    let _ = sender.send(RunnerFrame::Lines { request_id, lines });
                });
            }
            HostFrame::Processes { request_id } => {
                let _ = sender.send(refused(
                    Some(request_id),
                    Refusal::Unsupported {
                        what: "processes on a host connection".into(),
                    },
                ));
            }
            HostFrame::JobTerminals {
                request_id,
                owner,
                after,
            } => {
                let _ = sender.send(self.job_terminals(host, request_id, &owner, after));
            }
            HostFrame::Ping { nonce } => {
                let _ = sender.send(RunnerFrame::Pong { nonce });
            }
            HostFrame::RenewOwnerLease { nonce } => {
                let renewed = self.renew_owner_lease(host, instance, connection);
                let _ = sender.send(RunnerFrame::OwnerLeaseRenewed { nonce, renewed });
            }
            HostFrame::Bind(_) | HostFrame::Qualify { .. } => {
                let _ = sender.send(refused(
                    None,
                    Refusal::Malformed {
                        detail: "the connection is already bound".into(),
                    },
                ));
            }
            HostFrame::Stream(frame) => {
                self.stream(host, connection, frame);
            }
        }
    }

    fn serve_extension(&self, verb: RunnerVerb, payload: Value) -> ServeFuture {
        let Some(extension) = &self.inner.extension else {
            return Box::pin(std::future::ready(Err(ServeFailure::Unsupported)));
        };
        if let Some((workspace, busy)) = extension.quiet_workspace(verb, &payload)
            && self.processes_running_under(&workspace)
        {
            return Box::pin(std::future::ready(Ok(busy)));
        }
        extension.serve(verb, payload)
    }

    fn admit(
        &self,
        host: &str,
        instance: &str,
        connection: u64,
        request: Request,
        sender: &crate::connection::Sender,
    ) {
        let id = request.request_id.clone();
        let Some(verb) = RunnerVerb::parse(&request.operation.verb) else {
            let _ = sender.send(refused(
                Some(id),
                Refusal::Unsupported {
                    what: request.operation.verb,
                },
            ));
            return;
        };
        // Changes must never reserve a model/effect key or carry an owner.
        if verb == RunnerVerb::WorkspaceChanges
            && (request.class != RequestClass::BuildRead || request.owner.is_some())
        {
            let _ = sender.send(refused(
                Some(id),
                Refusal::Unsupported {
                    what: request.operation.verb,
                },
            ));
            return;
        }
        if verb.family() == RunnerVerbFamily::Sessions && request.owner.is_none() {
            let _ = sender.send(refused(
                Some(id),
                Refusal::Malformed {
                    detail: "a process-session request names its owner".into(),
                },
            ));
            return;
        }
        let cancellation = CancellationToken::new();
        let (preempt, yields) = watch::channel(ToolPreempt::None);
        let control = match context(&request, cancellation.clone(), yields) {
            Ok(control) => control,
            Err(detail) => {
                let _ = sender.send(refused(Some(id), Refusal::Malformed { detail }));
                return;
            }
        };
        // A full set of long-running calls must still admit stop requests.
        let slots = if matches!(request.class, RequestClass::OwnerControl { .. }) {
            &self.inner.controls
        } else {
            &self.inner.admission
        };
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            sender.close();
            return;
        };
        // Publish the controls before any replay can take over this key.
        let mut tables = lock(&self.inner.tables);
        let previous = tables.waiting_request(host, &request);
        let key = match tables.admit(host, instance, &request, Instant::now()) {
            Admission::Answer(frame) => {
                drop(tables);
                if matches!(frame, RunnerFrame::InProgress { .. })
                    && let Some((previous_instance, previous_id)) = previous
                    && (previous_instance != instance || previous_id != id)
                    && let Some(previous) =
                        lock(&self.inner.hosts).get(&(host.to_owned(), previous_instance))
                {
                    previous.calls.forget_request(&previous_id);
                }
                let _ = sender.send(frame);
                return;
            }
            Admission::Run(key) => key,
        };
        let run = key.clone().map_or_else(
            || RunKey::Request(instance.to_owned(), id.clone()),
            RunKey::Op,
        );
        lock(&self.inner.running).insert(
            (host.to_owned(), run),
            Running {
                cancellation,
                preempt,
            },
        );
        drop(tables);
        let service = self.clone();
        let host = host.to_owned();
        let instance = instance.to_owned();
        let payload = request.operation.payload;
        let served = match verb.family() {
            RunnerVerbFamily::Workspace => {
                crate::catalog::serve(self.inner.workspace_catalog.clone(), verb, payload)
            }
            RunnerVerbFamily::Environment => {
                let line = request.owner.map(|owner| owner.line);
                self.serve_environment(&host, line.as_deref(), verb, payload, control)
            }
            RunnerVerbFamily::Probe => self.inner.policy.probe(payload),
            RunnerVerbFamily::Extension => self.serve_extension(verb, payload),
            RunnerVerbFamily::Sessions if verb == RunnerVerb::JobsWatch => {
                let line = request.owner.map_or_default(|owner| owner.line);
                self.watch_jobs(&host, connection, &line, &payload, control)
            }
            RunnerVerbFamily::Sessions => {
                self.fenced_sessions(&host, &instance, request.owner, verb, payload, control)
            }
            RunnerVerbFamily::Service if verb == RunnerVerb::ServiceSpawn => {
                self.spawn_service(&host, connection, payload, control)
            }
            RunnerVerbFamily::Service => self.terminate_service(&host, payload),
        };
        tokio::spawn(async move {
            let _permit = permit;
            let answer = answer_frame(id.clone(), served.await);
            service.finish(&host, &instance, &id, key.as_ref(), answer);
        });
    }

    /// Records a request's answer and sends it to the host instance waiting
    /// for it: for a key, the instance that last sent it.
    fn finish(
        &self,
        host: &str,
        instance: &str,
        request_id: &str,
        key: Option<&OpKey>,
        answer: RunnerFrame,
    ) {
        let run = key.cloned().map_or_else(
            || RunKey::Request(instance.to_owned(), request_id.to_owned()),
            RunKey::Op,
        );
        lock(&self.inner.running).remove(&(host.to_owned(), run));
        let (answer, waiting) = match key {
            Some(key) => lock(&self.inner.tables).answer(host, key, answer, Instant::now()),
            None => (answer, None),
        };
        let waiting = waiting.unwrap_or_else(|| instance.to_owned());
        if let Some(connection) = lock(&self.inner.hosts).get(&(host.to_owned(), waiting)) {
            let _ = connection.sender.send(answer);
        }
    }

    /// Answers a session verb from the line's sessions, made on first use.
    fn sessions(
        &self,
        host: &str,
        line: &str,
        verb: RunnerVerb,
        payload: Value,
        control: OperationContext,
    ) -> ServeFuture {
        let sessions = self.line(host, line, &payload);
        match sessions {
            Ok((sessions, environment)) => serve_sessions(
                &environment,
                &sessions,
                &self.inner.hello.instance,
                verb.as_str(),
                payload,
                control,
            ),
            Err(failure) => Box::pin(std::future::ready(Err(failure))),
        }
    }

    /// Only a request that names an admitted workspace establishes a line.
    /// Controls for an absent line act on empty sessions without binding it.
    fn line(
        &self,
        host: &str,
        line: &str,
        payload: &Value,
    ) -> Result<(JoinedProcessSessions, ExecutionEnvironment), ServeFailure> {
        let mut lines = lock(&self.inner.lines);
        let key = (host.to_owned(), line.to_owned());
        let workspace = requested_workspace(payload);
        if let Some(found) = lines.get(&key) {
            if let Some((root, cwd)) = workspace {
                check_workspace(&found.1, &root, &cwd)?;
            }
            return Ok(found.clone());
        }
        let environment = self.environment_for(payload)?;
        if let Some((root, cwd)) = &workspace {
            check_workspace(&environment, root, cwd)?;
        }
        let sessions = line_sessions(&environment, &self.inner.capacity)
            .map_err(|error| serve_failure(&error))?;
        let found = (sessions, environment);
        if workspace.is_some() {
            lines.insert(key, found.clone());
        }
        Ok(found)
    }

    /// Opens the line's job event stream on this connection. Nothing is sent
    /// on it until the host grants credit.
    fn watch_jobs(
        &self,
        host: &str,
        connection: u64,
        line: &str,
        payload: &Value,
        control: OperationContext,
    ) -> ServeFuture {
        if requested_workspace(payload).is_none() {
            return Box::pin(std::future::ready(Err(ServeFailure::Unsupported)));
        }
        let (sessions, environment) = match self.line(host, line, payload) {
            Ok(found) => found,
            Err(failure) => return Box::pin(std::future::ready(Err(failure))),
        };
        let (events, mut writer) = tokio::io::duplex(64 * 1024);
        let instance = self.inner.hello.instance.clone();
        let payload = payload.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let mut changes = sessions.job_terminal_changes();
            let mut last = None;
            loop {
                let Ok(snapshot) = serve_sessions(
                    &environment,
                    &sessions,
                    &instance,
                    RunnerVerb::JobsSnapshot.as_str(),
                    payload.clone(),
                    control.clone(),
                )
                .await
                else {
                    return;
                };
                if last.as_ref() != Some(&snapshot) {
                    if writer
                        .write_all(format!("{snapshot}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        return;
                    }
                    last = Some(snapshot);
                }
                let mut byte = [0];
                tokio::select! {
                    _ = writer.read(&mut byte) => return,
                    _ = changes.changed() => {},
                    () = tokio::time::sleep(Duration::from_millis(100)) => {},
                }
            }
        });
        let stream = self.inner.next_stream.fetch_add(1, Ordering::Relaxed);
        self.carry(
            host,
            connection,
            stream,
            Box::pin(tokio::io::sink()),
            Box::pin(events),
            None,
        );
        Box::pin(std::future::ready(Ok(service_spawned(stream))))
    }

    fn serve_environment(
        &self,
        host: &str,
        line: Option<&str>,
        verb: RunnerVerb,
        payload: Value,
        control: OperationContext,
    ) -> ServeFuture {
        if verb == RunnerVerb::WorkspaceChanges
            && let Policy::Machine {
                roots, protected, ..
            } = &self.inner.policy
            && !crate::workspace::occupancy_vcs::contained::changes_admitted(
                roots, protected, &payload,
            )
        {
            return Box::pin(std::future::ready(Ok(serde_json::json!({
                "answer": "refused",
                "value": "unsafe_repository",
            }))));
        }
        // A bound line keeps the root it bound, so its effects refuse once
        // that root is replaced while a new line there gets the new one.
        let bound = line.and_then(|line| {
            let (root, cwd) = requested_workspace(&payload)?;
            let lines = lock(&self.inner.lines);
            let (_, environment) = lines.get(&(host.to_owned(), line.to_owned()))?;
            check_workspace(environment, &root, &cwd).ok()?;
            Some(environment.clone())
        });
        match bound.map_or_else(|| self.environment_for(&payload), Ok) {
            Ok(environment) => serve(&environment, verb.as_str(), payload, control),
            Err(failure) => Box::pin(std::future::ready(Err(failure))),
        }
    }

    /// The default environment or the one admitted for this request's workspace.
    fn environment_for(&self, payload: &Value) -> Result<ExecutionEnvironment, ServeFailure> {
        let default = &self.inner.environment;
        let Some((root, cwd)) = requested_workspace(payload) else {
            return Ok(default.clone());
        };
        #[cfg(any(test, feature = "test-support"))]
        if matches!(&self.inner.policy, Policy::Fixture(options) if options.workspaces.is_none()) {
            return Ok(default.clone());
        }
        let mut registered = lock(&self.inner.registered);
        // A root deleted and recreated at the same path is another root:
        // its environment is made again rather than pinning the old one.
        if let Some(environment) = registered.get(&(root.clone(), cwd.clone()))
            && environment.matches_descriptor(environment.descriptor())
        {
            return Ok(environment.clone());
        }
        let environment = self.inner.policy.workspace(&root, &cwd)?;
        registered.insert((root, cwd), environment.clone());
        Ok(environment)
    }

    /// Spawns a service and carries its stdio as a new stream of this
    /// connection. Nothing is sent on it until the host grants credit.
    fn spawn_service(
        &self,
        host: &str,
        connection: u64,
        payload: Value,
        control: OperationContext,
    ) -> ServeFuture {
        let environment = match self.environment_for(&payload) {
            Ok(environment) => environment,
            Err(failure) => return Box::pin(std::future::ready(Err(failure))),
        };
        let spawned = serve_service_spawn(
            &environment,
            payload,
            control,
            self.inner.secrets.as_deref(),
        );
        let service = self.clone();
        let host = host.to_owned();
        Box::pin(async move {
            let process = spawned.await?;
            let stream = service.inner.next_stream.fetch_add(1, Ordering::Relaxed);
            service.carry_service(&host, connection, stream, process);
            Ok(service_spawned(stream))
        })
    }

    fn carry_service(&self, host: &str, connection: u64, stream: u64, process: ServiceProcess) {
        let ServiceProcess {
            stdin,
            stdout,
            handle,
            ..
        } = process;
        self.carry(host, connection, stream, stdin, stdout, Some(handle));
    }

    /// Carries `input` and `output` as `stream` of `connection`, ending
    /// `handle` with it.
    fn carry(
        &self,
        host: &str,
        connection: u64,
        stream: u64,
        stdin: std::pin::Pin<Box<dyn AsyncWrite + Send>>,
        stdout: std::pin::Pin<Box<dyn AsyncRead + Send>>,
        handle: Option<ServiceHandle>,
    ) {
        let sender = self.connection_sender(host, connection);
        // The spawning connection ended while the service started: nothing
        // could carry its stdio, so it ends now.
        let Some(sender) = sender else {
            terminate_later(handle);
            return;
        };
        let out = Outbound::new(stream, move |frame: StreamFrame| {
            sender.send(RunnerFrame::Stream(frame)).is_ok()
        });
        let (chunks, received) = mpsc::unbounded_channel();
        let stopped = CancellationToken::new();
        let credit = Credit::new(0);
        let window = Window::new(INITIAL_CREDIT);
        {
            let mut services = lock(&self.inner.services);
            // Checked again under the services lock, which `end_services`
            // takes too, so a service is either ended with its connection or
            // never carried.
            let current = self.connection_sender(host, connection).is_some();
            if !current {
                drop(services);
                terminate_later(handle);
                return;
            }
            services.insert(
                (host.to_owned(), stream),
                Hosted {
                    stopped: stopped.clone(),
                    ends: StreamEnds::new(
                        chunks,
                        Arc::clone(&credit),
                        Arc::clone(&window),
                        Arc::clone(&out),
                    ),
                    handle,
                    connection,
                },
            );
        }
        tokio::spawn(async move {
            tokio::select! {
                () = stopped.cancelled() => {},
                () = async { tokio::join!(receive_stream(stdin, received, window, Arc::clone(&out)), send_stream(stdout, credit, out)); } => {},
            }
        });
    }

    /// The sender of `host`'s connection `connection`, while it is current.
    fn connection_sender(&self, host: &str, connection: u64) -> Option<crate::connection::Sender> {
        lock(&self.inner.hosts)
            .iter()
            .find(|((owner, _), current)| owner == host && current.id == connection)
            .map(|(_, current)| current.sender.clone())
    }

    fn terminate_service(&self, host: &str, payload: Value) -> ServeFuture {
        let handle = terminated_service(&payload).and_then(|stream| {
            let mut services = lock(&self.inner.services);
            let mut hosted = services.remove(&(host.to_owned(), stream))?;
            hosted.ends.close();
            hosted.handle.take()
        });
        serve_service_terminate(handle, payload)
    }

    fn stream(&self, host: &str, connection: u64, frame: StreamFrame) {
        let mut services = lock(&self.inner.services);
        let key = (host.to_owned(), frame.stream);
        let Some(hosted) = services
            .get_mut(&key)
            .filter(|hosted| hosted.connection == connection)
        else {
            return;
        };
        if !hosted.ends.receive(frame) {
            // A broken stream ends its service.
            if let Some(mut hosted) = services.remove(&key) {
                terminate_later(hosted.handle.take());
            }
        }
    }

    /// Ends the services `connection` spawned: their streams died with it.
    fn end_services(&self, host: &str, connection: u64) {
        let mut services = lock(&self.inner.services);
        let ended: Vec<(String, u64)> = services
            .iter()
            .filter(|((owner, _), hosted)| owner == host && hosted.connection == connection)
            .map(|(key, _)| key.clone())
            .collect();
        for key in ended {
            if let Some(mut hosted) = services.remove(&key) {
                hosted.ends.close();
                terminate_later(hosted.handle.take());
            }
        }
    }

    /// Losing the endpoint ends the daemon, not merely a host's link lease.
    pub(crate) async fn shutdown(&self) {
        self.inner.closing.store(true, Ordering::Release);
        for (_, connection) in std::mem::take(&mut *lock(&self.inner.hosts)) {
            connection.closer.cancel();
        }
        for running in lock(&self.inner.running).values() {
            running.cancellation.cancel();
        }
        self.stop_owned().await;
        // A start may have passed its fence before closing was set. Let its
        // cancellation/answer settle, then collect processes published late.
        if tokio::time::timeout(Duration::from_secs(5), async {
            while !lock(&self.inner.running).is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_err()
        {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "runner shutdown still has in-flight calls after its cleanup bound"
            );
        }
        self.stop_owned().await;
    }

    async fn stop_owned(&self) {
        let mut cleanup = tokio::task::JoinSet::new();
        for (_, mut service) in std::mem::take(&mut *lock(&self.inner.services)) {
            service.ends.close();
            if let Some(handle) = service.handle.take() {
                cleanup.spawn(async move {
                    let _ = handle.terminate(Duration::from_secs(1)).await;
                });
            }
        }
        for (_, (sessions, _)) in std::mem::take(&mut *lock(&self.inner.lines)) {
            cleanup.spawn_blocking(move || {
                let _ = sessions.stop_foreground();
                let _ = sessions.stop_jobs(
                    plakous::tools::JobStopReason::SessionExit,
                    Duration::from_secs(1),
                );
            });
        }
        while cleanup.join_next().await.is_some() {}
    }
}

fn terminate_later(handle: Option<ServiceHandle>) {
    if let Some(handle) = handle {
        tokio::spawn(async move {
            let _ = handle.terminate(Duration::from_secs(1)).await;
        });
    }
}

/// How a running request is found again for cancellation and yields.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum RunKey {
    Op(OpKey),
    Request(String, String),
}

/// Clears what a line's jobs ran and printed, for an inspector that is not
/// the runner machine's own.
fn redact(line: &mut LineStatus) {
    let Some(jobs) = line.jobs.get_mut("jobs").and_then(Value::as_array_mut) else {
        return;
    };
    for job in jobs {
        for field in ["command", "output"] {
            if let Some(value) = job.get_mut(field) {
                *value = Value::String(String::new());
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

const fn refused(request_id: Option<String>, refusal: Refusal) -> RunnerFrame {
    RunnerFrame::Refused {
        request_id,
        refusal,
    }
}

fn answer_frame(request_id: String, served: Result<Value, ServeFailure>) -> RunnerFrame {
    let frame = match served {
        Ok(payload) => RunnerFrame::Result {
            request_id: request_id.clone(),
            payload,
        },
        Err(ServeFailure::Unsupported) => refused(
            Some(request_id.clone()),
            Refusal::Unsupported {
                what: "verb".into(),
            },
        ),
        Err(ServeFailure::Backend {
            error,
            proven_no_effect,
        }) => RunnerFrame::Error {
            request_id: request_id.clone(),
            error: WireError {
                error,
                proven_no_effect,
            },
        },
    };
    if fits(&frame) {
        return frame;
    }
    RunnerFrame::Error {
        request_id,
        error: WireError {
            error: plakous::tools::runner::answer_too_large(),
            proven_no_effect: false,
        },
    }
}

/// The operation context the request names, as the runner's own clock,
/// cancellation and yield signal carry it.
fn context(
    request: &Request,
    cancellation: CancellationToken,
    yields: watch::Receiver<ToolPreempt>,
) -> Result<OperationContext, String> {
    let mut control = OperationContext::new(cancellation).with_preempt(yields);
    if let Some(owner) = &request.owner {
        control = control.with_owner(line_owner(owner)?);
    }
    if let RequestClass::EffectCall {
        call_id,
        attempt_id,
    } = &request.class
    {
        control = control.with_class(OperationClass::EffectCall {
            call_id: CallId::from_str(call_id).map_err(|error| error.to_string())?,
            attempt_id: AttemptId::from_str(attempt_id).map_err(|error| error.to_string())?,
        });
    }
    if let Some(remaining) = request.deadline_ms {
        let deadline = plakous::model::now_unix_millis().saturating_add(remaining);
        control = control.with_budget(
            Timestamp::new(
                deadline / 1000,
                u32::try_from((deadline % 1000) * 1_000_000).unwrap_or(0),
            )
            .map_err(|error| error.to_string())?,
        );
    }
    Ok(control)
}

pub(crate) fn line_owner(owner: &LineOwner) -> Result<plakous::tools::LineOwner, String> {
    Ok(plakous::tools::LineOwner::new(
        LineId::from_str(&owner.line).map_err(|error| error.to_string())?,
        owner.generation,
        BranchId::from_str(&owner.branch).map_err(|error| error.to_string())?,
        owner.fence,
    ))
}
