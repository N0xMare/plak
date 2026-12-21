//! The runner daemon (spec 01 §8.4): one [`RunnerService`] behind a private
//! socket for its machine user, and the stdio bridge a host reaches it
//! through (`ssh … plak runner connect --stdio`).
//!
//! The socket lives in a directory only its owner can enter and carries
//! mode 0600; a connection from another user is closed before the hello.
//! The socket's name is keyed by the protocol version and the build's
//! version triple, so two builds never answer each other's hosts.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::protocol::VersionTriple;
use rustix::fs::{self, AtFlags, Mode, OFlags};
use sha2::{Digest as _, Sha256};
use tokio::net::{UnixSocket, UnixStream};

use crate::service::RunnerService;

/// Why the daemon did not serve.
#[derive(Debug)]
#[non_exhaustive]
pub enum DaemonError {
    /// Another daemon of the same version triple already answers on the
    /// socket.
    AlreadyServing(PathBuf),
    /// The socket or its directory could not be prepared or served.
    Io(io::Error),
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyServing(path) => {
                write!(formatter, "a runner already serves on {}", path.display())
            }
            Self::Io(error) => write!(formatter, "the runner socket failed: {error}"),
        }
    }
}

impl std::error::Error for DaemonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AlreadyServing(_) => None,
            Self::Io(error) => Some(error),
        }
    }
}

impl From<io::Error> for DaemonError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Filesystem key of one protocol version: any build of it binds the same
/// daemon (spec 01 §8.4). Mutable daemon floors, lock, socket and log must all
/// live beneath this same key.
#[must_use]
pub fn protocol_key(version: &VersionTriple) -> String {
    let digest = Sha256::digest(format!("protocol\0{}", version.protocol).as_bytes());
    let mut name = format!("v{}-", version.protocol);
    for byte in &digest[..6] {
        use std::fmt::Write as _;
        let _ = write!(name, "{byte:02x}");
    }
    name
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "isolated daemon-state fixtures")]
mod triple_tests {
    use super::*;
    use crate::protocol::LineOwner;
    use crate::{FileOwnerFloors, Floor};

    #[test]
    fn builds_of_one_protocol_share_a_daemon_key() {
        let current = VersionTriple::current("current", "debug");
        let rebuilt = VersionTriple::current("other", "release");
        assert_eq!(protocol_key(&current), protocol_key(&rebuilt));
    }

    #[test]
    fn each_protocol_isolates_floors_socket_lock_and_log() {
        let home = tempfile::tempdir().unwrap();
        let current = VersionTriple::current("current", "debug");
        let versions = [
            current.clone(),
            VersionTriple {
                protocol: current.protocol + 1,
                ..current.clone()
            },
        ];
        let mut keys = std::collections::BTreeSet::new();
        let mut live = Vec::new();
        private_directory(&home.path().join("builds")).unwrap();
        for (number, version) in versions.iter().enumerate() {
            let directory = home.path().join("builds").join(protocol_key(version));
            assert!(keys.insert(directory.clone()));
            private_directory(&directory).unwrap();
            let floors = FileOwnerFloors::open(directory.join("owners.json")).unwrap();
            let floor = Floor {
                owner: LineOwner {
                    line: "same-line".into(),
                    generation: number as u64 + 1,
                    branch: "branch".into(),
                    fence: 1,
                },
                holder: "same-instance".into(),
            };
            floors.record("same-host", &floor).unwrap();
            let socket = directory.join("run/s.sock");
            private_directory(&directory.join("run")).unwrap();
            let lock = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(socket.with_extension("lock"))
                .unwrap();
            lock.try_lock().unwrap();
            std::fs::write(directory.join("serve.log"), number.to_string()).unwrap();
            live.push((floors, floor, lock, directory));
        }
        for (number, (floors, expected, _lock, directory)) in live.iter().enumerate() {
            assert_eq!(floors.load(), [("same-host".into(), expected.clone())]);
            assert_eq!(
                FileOwnerFloors::open(directory.join("owners.json"))
                    .unwrap()
                    .load(),
                floors.load()
            );
            assert_eq!(
                std::fs::read_to_string(directory.join("serve.log")).unwrap(),
                number.to_string()
            );
        }
    }
}

/// How long a stop signal lets the daemon's cleanup run: it stops the jobs,
/// so a service manager's stop timeout is respected even when a configured
/// cleanup duration is longer (spec 01 §8.4).
pub const STOP_CLEANUP_BOUND: Duration = Duration::from_secs(15);

#[cfg(test)]
pub(crate) async fn serve_socket(
    service: RunnerService,
    socket: &Path,
    idle_grace: Duration,
    stop: tokio::sync::mpsc::Receiver<()>,
) -> Result<(), DaemonError> {
    check_socket_path(socket)?;
    let directory = private_directory(socket.parent().unwrap_or_else(|| Path::new(".")))?;
    serve_socket_at(service, directory, socket, idle_grace, stop).await
}

/// Serves `service` on `socket` until the runner is idle for `idle_grace`:
/// no connection with active work, no job or orphan, no unreported job
/// terminal, no service and no unacknowledged answer (spec 01 §8.4). The
/// socket is removed on the way out.
///
/// Each value on `stop` is one stop signal. The first ends serving at once
/// and runs the same cleanup, which stops every job, bounded by
/// [`STOP_CLEANUP_BOUND`]; a second ends the cleanup without waiting. A
/// closed `stop` never stops the daemon.
///
/// The daemon holds an exclusive lock on the socket's lock file beside it
/// for its whole life, taken before the socket is touched, and writes its
/// process id into it while it holds it: a second daemon
/// of the same version never unlinks or binds a live one's socket, and a
/// socket found while holding the lock is a dead daemon's.
///
/// # Errors
///
/// Another daemon already holds the lock, a path is unsafe, or the socket
/// cannot be prepared.
pub(crate) async fn serve_socket_at(
    service: RunnerService,
    directory: File,
    socket: &Path,
    idle_grace: Duration,
    mut stop: tokio::sync::mpsc::Receiver<()>,
) -> Result<(), DaemonError> {
    let (parent, name) = socket
        .parent()
        .zip(socket.file_name())
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let lock =
        crate::home::open_private_append(&directory, &Path::new(name).with_extension("lock"))?;
    // No probe may observe the old pid between acquisition and publication.
    let publication = crate::home::open_private_append(&directory, Path::new("s.publish"))?;
    take_lock(&publication, socket).await?;
    take_lock(&lock, socket).await?;
    record_lock_holder(&lock)?;
    drop(publication);
    // Construction may predate the incumbent's last durable transfer. Only
    // exclusive native custody makes its final floors safe to cache.
    service.reload_owner_floors()?;
    let held = directory.metadata()?;
    // bind has no directory-relative form. Only serve if its path still
    // names the directory in which we hold the lock.
    let check_parent = || -> io::Result<()> {
        let current = plakous_model::private_fs::open_directory(parent)?.metadata()?;
        if (held.dev(), held.ino()) != (current.dev(), current.ino()) {
            return Err(io::Error::other("runner socket directory changed"));
        }
        Ok(())
    };
    let listener = UnixSocket::new_stream()?;
    let mode = Mode::RUSR | Mode::WUSR;
    // Linux copies the socket's mode to the filesystem inode at bind.
    #[cfg(target_os = "linux")]
    fs::fchmod(&listener, mode).map_err(io::Error::from)?;
    match fs::unlinkat(&directory, name, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(io::Error::from(error).into()),
    }
    check_parent()?;
    listener.bind(socket)?;
    // Declared after the lock, so the socket goes before the lock on every
    // exit: a daemon that takes the lock next finds no socket of this one.
    let mut bound = BoundSocket::new(&directory, name);
    check_parent()?;
    bound.identify()?;
    #[cfg(not(target_os = "linux"))]
    fs::chmodat(&directory, name, mode, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
    // Match the system backlog requested by UnixListener::bind.
    let listener = listener.listen(u32::MAX)?;
    let owner = held.uid();
    let mut connections = tokio::task::JoinSet::new();
    let mut idle_since: Option<tokio::time::Instant> = None;
    let mut reported_unknown = false;
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut signalled = false;
    let result = loop {
        tokio::select! {
            Some(()) = stop.recv() => {
                signalled = true;
                break Ok(());
            }
            accepted = listener.accept(), if connections.len() < 256 => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) if transient_accept(&error) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                    Err(error) => break Err(DaemonError::Io(error)),
                };
                // Only the runner's own user may speak to it.
                if stream.peer_cred().is_ok_and(|peer| peer.uid() == owner) {
                    let service = service.clone();
                    connections.spawn(async move { service.serve_connection(stream).await });
                }
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
            _ = tick.tick() => {
                match bound.same_endpoint(fs::CWD, socket) {
                    // Nobody can reach the daemon any more, but a vanished
                    // socket never stops a running job: it exits once none
                    // runs, leaving its unread terminals.
                    Ok(false) if !service.runs_jobs() => break Ok(()),
                    Err(error) if !reported_unknown => {
                        use std::io::Write as _;
                        let _ = writeln!(io::stderr(), "runner endpoint could not be inspected; keeping it alive: {error}");
                        reported_unknown = true;
                    }
                    Ok(_) | Err(_) => {}
                }
                if !service.is_idle() {
                    idle_since = None;
                } else if idle_since.get_or_insert_with(tokio::time::Instant::now).elapsed() >= idle_grace {
                    break Ok(());
                }
            }
        }
    };
    let cleanup = async {
        service.close_links();
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        service.shutdown().await;
    };
    tokio::pin!(cleanup);
    if !signalled {
        tokio::select! {
            () = &mut cleanup => {},
            Some(()) = stop.recv() => signalled = true,
        }
    }
    if signalled {
        use std::io::Write as _;
        tokio::select! {
            cleaned = tokio::time::timeout(STOP_CLEANUP_BOUND, cleanup) => {
                if cleaned.is_err() {
                    let bound = STOP_CLEANUP_BOUND.as_secs();
                    let _ = writeln!(io::stderr(), "runner stop: the cleanup outlived its {bound} s bound");
                }
            }
            Some(()) = stop.recv() => {
                let _ = writeln!(io::stderr(), "runner stop: a second signal ended the cleanup");
            }
        }
    }
    drop(bound);
    drop(lock);
    result
}

/// A socket this process bound, unlinked when dropped unless another
/// endpoint has replaced it since. Before its identity is read, the path is
/// still the one just bound under the caller's lock, so it is unlinked
/// unconditionally.
struct BoundSocket<'a> {
    directory: &'a File,
    name: &'a OsStr,
    identity: Option<fs::Stat>,
}

impl<'a> BoundSocket<'a> {
    fn new(directory: &'a File, name: &'a OsStr) -> Self {
        Self {
            directory,
            name,
            identity: None,
        }
    }

    fn identify(&mut self) -> io::Result<()> {
        self.identity = Some(fs::statat(
            self.directory,
            self.name,
            AtFlags::SYMLINK_NOFOLLOW,
        )?);
        Ok(())
    }

    fn same_endpoint(&self, directory: impl std::os::fd::AsFd, path: &Path) -> io::Result<bool> {
        let Some(original) = &self.identity else {
            return Ok(true);
        };
        match fs::statat(directory, path, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(current) => {
                Ok((current.st_dev, current.st_ino) == (original.st_dev, original.st_ino))
            }
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

impl Drop for BoundSocket<'_> {
    fn drop(&mut self) {
        if matches!(
            self.same_endpoint(self.directory, Path::new(self.name)),
            Ok(true)
        ) {
            let _ = fs::unlinkat(self.directory, self.name, AtFlags::empty());
        }
    }
}

fn record_lock_holder(lock: &File) -> io::Result<()> {
    use std::io::Write as _;
    let mut holder = lock;
    holder.set_len(0)?;
    write!(holder, "{}", std::process::id())?;
    holder.sync_all()
}

fn transient_accept(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted | io::ErrorKind::WouldBlock
    ) || [rustix::io::Errno::MFILE, rustix::io::Errno::NFILE]
        .iter()
        .any(|code| Some(code.raw_os_error()) == error.raw_os_error())
}

async fn take_lock(lock: &File, socket: &Path) -> Result<(), DaemonError> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(DaemonError::AlreadyServing(socket.to_path_buf()));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(DaemonError::Io(error)),
        }
    }
}

/// Bridges this process's stdin and stdout to the daemon on `socket`
/// until either side closes. When no daemon answers, `start` is called once
/// to start one detached, and the socket is tried again for up to `wait`.
///
/// # Errors
///
/// No daemon answered, `start` failed, or the bridge failed.
pub(crate) async fn bridge_stdio(
    socket: &Path,
    start: impl FnOnce() -> io::Result<()> + Send + 'static,
    wait: Duration,
) -> io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    let mut stream = connect_or_start(socket, start, wait).await?;
    let (mut from_daemon, mut to_daemon) = stream.split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    // Everything the daemon sent reaches the host, flushed, before the
    // bridge ends: a daemon that refuses a host says why and then closes,
    // and the host must read the refusal, not only the closed link.
    let delivered = async {
        let copied = tokio::io::copy(&mut from_daemon, &mut stdout).await;
        let flushed = stdout.flush().await;
        copied.and(flushed.map(|()| 0))
    };
    tokio::pin!(delivered);
    let copied = tokio::select! {
        // The daemon went away: the host sees its last frames, then the end.
        copied = &mut delivered => copied,
        // The host hung up, or the daemon stopped reading. The daemon sees
        // the end of its input and closes; what it sent until then is
        // still delivered.
        sent = tokio::io::copy(&mut stdin, &mut to_daemon) => {
            let _ = to_daemon.shutdown().await;
            match tokio::time::timeout(DRAIN, &mut delivered).await {
                Ok(copied) => copied.and(sent),
                Err(_) => sent,
            }
        }
    };
    match copied {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}
/// Opens the native daemon socket, starting it once on demand if absent.
///
/// # Errors
/// Startup fails, the socket does not answer within the deadline, or the
/// socket peer is not owned by the invoking user.
pub(crate) async fn connect_or_start(
    socket: &Path,
    start: impl FnOnce() -> io::Result<()> + Send + 'static,
    wait: Duration,
) -> io::Result<UnixStream> {
    static START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    check_socket_path(socket)?;
    let _startup = START.lock().await;
    let stream = match UnixStream::connect(socket).await {
        Ok(stream) => stream,
        Err(error) if !absent(&error) => return Err(error),
        Err(_) => {
            tokio::task::spawn_blocking(start)
                .await
                .map_err(io::Error::other)??;
            let deadline = Instant::now() + wait;
            loop {
                match UnixStream::connect(socket).await {
                    Ok(stream) => break stream,
                    Err(error) if !absent(&error) || Instant::now() >= deadline => {
                        return Err(error);
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        }
    };
    if stream.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::Error::other("runner socket has a different owner"));
    }
    Ok(stream)
}

/// How long the bridge still delivers the daemon's output after the host's
/// side ended.
const DRAIN: Duration = Duration::from_secs(5);

/// The longest socket path the platform's `sockaddr_un` holds, with its
/// terminating NUL.
#[cfg(target_os = "macos")]
const SOCKET_PATH_LIMIT: usize = 104;
#[cfg(not(target_os = "macos"))]
const SOCKET_PATH_LIMIT: usize = 108;

/// Refuses a socket path the platform cannot bind or connect to, naming it,
/// rather than failing with an opaque error from the kernel. The daemon and
/// the bridge check it first; a caller checks it before it prepares
/// anything for a daemon.
///
/// # Errors
///
/// The path is too long for this platform's `sockaddr_un`.
pub fn check_socket_path(socket: &Path) -> io::Result<()> {
    let length = socket.as_os_str().len();
    if length < SOCKET_PATH_LIMIT {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "the runner socket path {} is {length} bytes, past this platform's limit of {}; \
             use a shorter product home",
            socket.display(),
            SOCKET_PATH_LIMIT - 1
        ),
    ))
}

#[cfg(test)]
fn private_directory(directory: &Path) -> io::Result<File> {
    private_directory_at(fs::CWD, directory)
}

pub(crate) fn private_directory_at(
    parent: impl std::os::fd::AsFd,
    directory: &Path,
) -> io::Result<File> {
    match fs::mkdirat(&parent, directory, Mode::RWXU) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    open_private_directory_at(parent, directory)
}

pub(crate) fn open_private_directory_at(
    parent: impl std::os::fd::AsFd,
    directory: &Path,
) -> io::Result<File> {
    let handle = File::from(fs::openat(
        parent,
        directory,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let metadata = handle.metadata()?;
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} belongs to another user", directory.display()),
        ));
    }
    if metadata.mode() & 0o7777 != 0o700 {
        fs::fchmod(&handle, Mode::RWXU)?;
    }
    Ok(handle)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    /// A stop channel no signal ever reaches.
    fn unstopped() -> tokio::sync::mpsc::Receiver<()> {
        tokio::sync::mpsc::channel(1).1
    }

    fn service(root: &Path) -> RunnerService {
        RunnerService::new(
            plakous::tools::ExecutionEnvironment::host(
                plakous::tools::ExecutionEnvironmentScope::Run(
                    "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                ),
                root,
                ".",
                plakous::tools::ExecutionEnvironmentConfig::default(),
            )
            .unwrap(),
            crate::RunnerIdentity {
                runner_id: plakous::tools::RunnerId::new("endpoint-test").unwrap(),
                version: VersionTriple::current("test", "debug"),
                boot_id: "boot".into(),
                binary_id: None,
            },
        )
        .unwrap()
    }

    /// Starts and promotes a job that runs `prelude`, records its process
    /// group's leader and sleeps; returns that leader.
    async fn sleeping_job(
        port: &plakous::tools::runner::RunnerSessions,
        root: &Path,
        prelude: &str,
    ) -> rustix::process::Pid {
        use plakous::tools::{
            JoinedProcessCommand, JoinedProcessStartRequest, JoinedProcessTerminalMode,
            OperationClass, OperationContext,
        };
        let leader = root.join("job.pid");
        let script = format!(
            "{prelude} echo $$ > '{}.new'; mv '{0}.new' '{0}'; exec sleep 300",
            leader.display()
        );
        let request = JoinedProcessStartRequest::new(
            JoinedProcessCommand::literal(
                crate::service::test_program("sh"),
                ["-c".to_owned(), script],
            )
            .unwrap(),
            ".",
            Vec::new(),
            true,
            JoinedProcessTerminalMode::Pipes,
        )
        .unwrap();
        let control = OperationContext::new(plakous::model::CancellationToken::new()).with_class(
            OperationClass::EffectCall {
                call_id: "00000000-0000-0000-0000-000000000006".parse().unwrap(),
                attempt_id: "00000000-0000-0000-0000-000000000007".parse().unwrap(),
            },
        );
        let process = port.start(request, control).await.unwrap();
        port.promote(process).await.unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(pid) = std::fs::read_to_string(&leader) {
                return rustix::process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
            }
            assert!(Instant::now() < until, "the job did not start");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn group_alive(leader: rustix::process::Pid) -> bool {
        rustix::process::test_kill_process_group(leader).is_ok()
    }

    async fn bound(socket: &Path) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !socket.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    /// A stop signal ends a daemon whose job runs: the job's process group
    /// is gone, the socket is removed and the next daemon takes the lock at
    /// once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_signal_stops_the_jobs_and_frees_the_socket_and_lock() {
        let root = tempfile::tempdir().unwrap();
        let (runner, _link, port, _) =
            crate::service::native_job_ack_tests::port(root.path()).await;
        let socket = root.path().join("run/runner.sock");
        let (signals, stop) = tokio::sync::mpsc::channel(2);
        let serving = tokio::spawn({
            let socket = socket.clone();
            async move { serve_socket(runner, &socket, Duration::from_secs(300), stop).await }
        });
        bound(&socket).await;
        let leader = sleeping_job(&port, root.path(), "").await;
        assert!(group_alive(leader));
        signals.send(()).await.unwrap();
        tokio::time::timeout(STOP_CLEANUP_BOUND, serving)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!group_alive(leader), "the job outlived its daemon");
        assert!(!socket.exists());

        let (signals, stop) = tokio::sync::mpsc::channel(2);
        let next = tokio::spawn({
            let socket = socket.clone();
            let runner = service(root.path());
            async move { serve_socket(runner, &socket, Duration::from_secs(300), stop).await }
        });
        bound(&socket).await;
        signals.send(()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    /// A second stop signal ends the cleanup without waiting for a job that
    /// ignores SIGTERM, which the first one would wait out until SIGKILL.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_stop_signal_ends_the_cleanup_at_once() {
        let root = tempfile::tempdir().unwrap();
        let (runner, _link, port, _) =
            crate::service::native_job_ack_tests::port(root.path()).await;
        let socket = root.path().join("run/runner.sock");
        let (signals, stop) = tokio::sync::mpsc::channel(2);
        let serving = tokio::spawn({
            let socket = socket.clone();
            async move { serve_socket(runner, &socket, Duration::from_secs(300), stop).await }
        });
        bound(&socket).await;
        let leader = sleeping_job(&port, root.path(), "trap '' TERM;").await;
        signals.send(()).await.unwrap();
        signals.send(()).await.unwrap();
        tokio::time::timeout(Duration::from_millis(500), serving)
            .await
            .unwrap_or_else(|_| panic!("the second signal waited for the cleanup"))
            .unwrap()
            .unwrap();
        assert!(group_alive(leader), "the cleanup was not cut short");
        assert!(!socket.exists());
        let _ = rustix::process::kill_process_group(leader, rustix::process::Signal::KILL);
    }

    #[test]
    fn transient_accept_faults_do_not_end_the_daemon() {
        for errno in [
            rustix::io::Errno::MFILE,
            rustix::io::Errno::NFILE,
            rustix::io::Errno::INTR,
            rustix::io::Errno::CONNABORTED,
        ] {
            assert!(transient_accept(&io::Error::from_raw_os_error(
                errno.raw_os_error()
            )));
        }
        assert!(!transient_accept(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
    }

    #[tokio::test]
    async fn an_unknown_endpoint_stat_does_not_stop_a_serving_daemon() {
        use std::os::unix::fs::PermissionsExt as _;
        if rustix::process::geteuid().is_root() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("run/runner.sock");
        let serving = serve_socket(
            service(root.path()),
            &socket,
            Duration::from_secs(300),
            unstopped(),
        );
        tokio::pin!(serving);
        tokio::select! {
            result = &mut serving => panic!("daemon ended before binding: {result:?}"),
            () = async { while !socket.exists() { tokio::task::yield_now().await; } } => {}
        }
        let _connection = UnixStream::connect(&socket).await.unwrap();
        std::fs::set_permissions(
            socket.parent().unwrap(),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let stayed = tokio::time::timeout(Duration::from_millis(650), &mut serving)
            .await
            .is_err();
        std::fs::set_permissions(
            socket.parent().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        assert!(
            stayed,
            "an inaccessible endpoint is not evidence of deletion"
        );
        std::fs::remove_file(&socket).unwrap();
        tokio::time::timeout(Duration::from_secs(5), serving)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn runner_directory_creation_cannot_resurrect_a_missing_parent() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("missing-home");
        assert!(private_directory(&parent.join("run")).is_err());
        assert!(!parent.exists());
    }

    #[tokio::test(start_paused = true)]
    async fn runner_state_refuses_linked_pid_locks() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("s.sock");
        let lock = socket.with_extension("lock");
        let target = root.path().join("target");
        for link in [
            std::os::unix::fs::symlink::<&Path, &Path>,
            std::fs::hard_link,
        ] {
            std::fs::write(&target, "keep").unwrap();
            link(&target, &lock).unwrap();
            let result =
                serve_socket(service(root.path()), &socket, Duration::ZERO, unstopped()).await;
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
            assert!(result.is_err());
            std::fs::remove_file(&lock).unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_links_neither_reset_the_grace_nor_delay_daemon_exit() {
        use crate::connection::FrameStream;
        use crate::protocol::{Bind, RunnerFrame};
        use crate::{ClientWindows, RunnerClient};

        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("run/runner.sock");
        let grace = Duration::from_secs(8);
        let runner = service(root.path());
        let version = runner.hello().version.clone();
        let serving = tokio::spawn({
            let socket = socket.clone();
            async move { serve_socket(runner, &socket, grace, unstopped()).await }
        });
        while !socket.exists() {
            assert!(!serving.is_finished());
            tokio::task::yield_now().await;
        }
        let (client, _) = RunnerClient::connect(
            UnixStream::connect(&socket).await.unwrap(),
            Bind {
                host_id: "home".into(),
                host_instance: "fixture".into(),
                version,
                inspect: false,
            },
            ClientWindows::default(),
        )
        .await
        .unwrap();
        assert_eq!(client.lines().await.unwrap(), Vec::new());
        tokio::time::sleep(grace / 2).await;
        assert!(client.is_connected());
        let mut unbound = FrameStream::new(UnixStream::connect(&socket).await.unwrap());
        assert!(matches!(
            unbound.next::<RunnerFrame>().await,
            Some(Ok(RunnerFrame::Hello(_)))
        ));

        tokio::time::timeout(grace * 3 / 4, serving)
            .await
            .unwrap_or_else(|error| panic!("a late idle link restarted the idle grace: {error}"))
            .unwrap()
            .unwrap();
        assert!(!socket.exists());
        client.closed().await;
        assert!(unbound.next::<RunnerFrame>().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn carrier_eof_ends_an_idle_bound_link() {
        use crate::protocol::Bind;
        use crate::{ClientWindows, RunnerClient};

        let root = tempfile::tempdir().unwrap();
        let service = service(root.path());
        let version = service.hello().version.clone();
        let (carrier, runner) = UnixStream::pair().unwrap();
        let serving = tokio::spawn(async move { service.serve_connection(runner).await });
        let (client, _) = RunnerClient::connect(
            carrier,
            Bind {
                host_id: "home".into(),
                host_instance: "fixture".into(),
                version,
                inspect: false,
            },
            ClientWindows::default(),
        )
        .await
        .unwrap();
        assert_eq!(client.lines().await.unwrap(), Vec::new());
        client.disconnect();
        tokio::time::timeout(Duration::from_secs(1), serving)
            .await
            .unwrap_or_else(|error| panic!("carrier EOF waited for a liveness deadline: {error}"))
            .unwrap();
    }

    #[tokio::test]
    async fn a_daemon_exits_when_its_endpoint_disappears_or_is_replaced() {
        for replacement in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let socket = root.path().join("run/runner.sock");
            let serving = serve_socket(
                service(root.path()),
                &socket,
                Duration::from_secs(300),
                unstopped(),
            );
            tokio::pin!(serving);
            tokio::select! {
                biased;
                result = &mut serving => panic!("daemon ended before binding: {result:?}"),
                () = async { while !socket.exists() { tokio::task::yield_now().await; } } => {}
            }
            let _connection = UnixStream::connect(&socket).await.unwrap();
            let successor = if replacement {
                std::fs::remove_file(&socket).unwrap();
                Some(UnixListener::bind(&socket).unwrap())
            } else {
                std::fs::remove_dir_all(socket.parent().unwrap()).unwrap();
                None
            };
            tokio::time::timeout(Duration::from_secs(5), &mut serving)
                .await
                .unwrap_or_else(|error| panic!("unreachable daemon must exit: {error}"))
                .unwrap();
            assert_eq!(socket.exists(), successor.is_some());
        }
    }

    #[tokio::test]
    async fn replacing_run_while_waiting_for_the_lock_refuses_bind() {
        let root = tempfile::tempdir().unwrap();
        let run = root.path().join("run");
        std::fs::create_dir(&run).unwrap();
        let socket = run.join("s.sock");
        let probe = File::create(socket.with_extension("lock")).unwrap();
        probe.lock().unwrap();
        let serving = serve_socket(service(root.path()), &socket, Duration::ZERO, unstopped());
        tokio::pin!(serving);
        tokio::select! {
            biased;
            result = &mut serving => panic!("expected a lock wait: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        std::fs::rename(&run, root.path().join("old")).unwrap();
        std::fs::create_dir(&run).unwrap();
        std::fs::write(&socket, "keep").unwrap();
        probe.unlock().unwrap();
        let result = serving.await;
        assert_eq!(std::fs::read_to_string(&socket).unwrap(), "keep");
        assert!(matches!(result, Err(DaemonError::Io(_))));
    }

    #[tokio::test]
    async fn a_start_waits_out_a_concurrent_lock_probe() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runner.lock");
        let probe = File::create(&path).unwrap();
        probe.lock().unwrap();
        let socket = directory.path().join("runner.sock");
        let service = RunnerService::new(
            plakous::tools::ExecutionEnvironment::host(
                plakous::tools::ExecutionEnvironmentScope::Run(
                    "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                ),
                directory.path(),
                ".",
                plakous::tools::ExecutionEnvironmentConfig::default(),
            )
            .unwrap(),
            crate::RunnerIdentity {
                runner_id: plakous::tools::RunnerId::new("probe-test").unwrap(),
                version: VersionTriple::current("test", "debug"),
                boot_id: "boot".into(),
                binary_id: None,
            },
        )
        .unwrap();
        let acquire = serve_socket(service, &socket, Duration::from_secs(1), unstopped());
        tokio::pin!(acquire);
        tokio::select! {
            biased;
            result = &mut acquire => panic!("the probe must not refuse startup: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        probe.unlock().unwrap();
        tokio::select! {
            biased;
            result = &mut acquire => panic!("the daemon must first bind its socket: {result:?}"),
            () = async { while !socket.exists() { tokio::task::yield_now().await; } } => {}
        }
        assert_eq!(socket.metadata().unwrap().mode() & 0o777, 0o600);
        assert!(matches!(
            probe.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        acquire.await.unwrap();
        assert!(!socket.exists());
    }

    #[test]
    fn a_socket_path_past_the_platform_limit_is_refused_by_name() {
        let short = Path::new("/tmp/run/v1-0123456789ab.sock");
        assert!(check_socket_path(short).is_ok());
        let long = PathBuf::from(format!("/tmp/{}/v1-0123456789ab.sock", "d".repeat(100)));
        let refused = check_socket_path(&long).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
        assert!(refused.to_string().contains(&long.display().to_string()));
    }

    #[tokio::test]
    async fn an_overlong_socket_is_refused_before_the_daemon_prepares_anything() {
        let root = tempfile::tempdir().unwrap();
        let long = root.path().join("d".repeat(120));
        std::fs::create_dir(&long).unwrap();
        let run = long.join("run");
        let socket = run.join("runner.sock");
        let Err(DaemonError::Io(refused)) =
            serve_socket(service(root.path()), &socket, Duration::ZERO, unstopped()).await
        else {
            panic!("an overlong socket path was served");
        };
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
        assert!(refused.to_string().contains(&socket.display().to_string()));
        assert!(!run.exists(), "nothing is created");
    }

    /// A bound socket goes with its guard on any exit, even before its
    /// identity is read, but a socket that replaced it stays.
    #[tokio::test]
    async fn a_bound_socket_is_unlinked_on_every_exit_unless_replaced() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("s.sock");
        let directory = File::open(root.path()).unwrap();
        let name = socket.file_name().unwrap();
        let _listener = UnixListener::bind(&socket).unwrap();
        drop(BoundSocket::new(&directory, name));
        assert!(!socket.exists());

        let _listener = UnixListener::bind(&socket).unwrap();
        let mut bound = BoundSocket::new(&directory, name);
        bound.identify().unwrap();
        // Kept linked elsewhere so the replacement cannot reuse its inode.
        std::fs::rename(&socket, root.path().join("old.sock")).unwrap();
        let _replacement = UnixListener::bind(&socket).unwrap();
        drop(bound);
        assert!(socket.exists());
    }

    /// A socket directory another user owns is refused by name before
    /// anything is written there.
    #[tokio::test]
    async fn a_socket_directory_of_another_user_is_refused() {
        // The sandbox may own its root; the system directory is foreign.
        let theirs = Path::new("/usr");
        if rustix::process::geteuid().is_root() {
            return;
        }
        let refused = private_directory(theirs).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        let ours = tempfile::tempdir().unwrap();
        private_directory(&ours.path().join("run")).unwrap();
        private_directory(&ours.path().join("run")).unwrap();
        let service = RunnerService::new(
            plakous::tools::ExecutionEnvironment::host(
                plakous::tools::ExecutionEnvironmentScope::Run(
                    plakous::model::RunId::try_from(uuid::Uuid::new_v4()).unwrap(),
                ),
                ours.path(),
                ".",
                plakous::tools::ExecutionEnvironmentConfig::default(),
            )
            .unwrap(),
            crate::RunnerIdentity {
                runner_id: plakous::tools::RunnerId::new("daemon-test").unwrap(),
                version: VersionTriple::current("test", "debug"),
                boot_id: "boot".into(),
                binary_id: None,
            },
        )
        .unwrap();
        let Err(DaemonError::Io(refused)) = serve_socket(
            service,
            &theirs.join("plak-runner-test.sock"),
            Duration::ZERO,
            unstopped(),
        )
        .await
        else {
            panic!("a socket in another user's directory was served");
        };
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
    }
}
