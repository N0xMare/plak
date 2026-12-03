//! `plakd host` end to end: the real binary takes its home's host lock,
//! serves its sessions' directory on the control socket to its own user
//! only, creates, opens and serves sessions there, refuses a second host by
//! name, and stops on `SIGTERM`, handing its sessions off and removing its
//! socket.
//!
//! Every wait is for an event (a line on stderr, a frame, an exit) bounded
//! by the fixture's liveness deadline.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "private real-process test harness"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc;

use plakd::store::sessions::projector::RootInterruptCause;
use plakd_wire_types::PlakExtension;
use plakous_host_protocol::wire::{
    Answer, ClientFrame, Hello, HostFrame, NodeAddress, Op, Outcome, RequestId, SessionActivity,
    SessionEnvironment, SessionResidency, SessionRow, WIRE_VERSION, decode_line, encode_line,
};
use plakous_host_protocol::{Draft, SessionIntent};
use serde_json::json;

use super::offline_support::TestChild as Child;
use super::offline_support::*;

/// A started `plakd host` and the socket its start line names.
struct Host {
    child: Option<Child>,
    socket: PathBuf,
    /// Its stderr lines after the start line.
    lines: mpsc::Receiver<String>,
}

/// Starts `plakd host`; its stderr lines arrive on `lines`.
fn spawn(fixture: &Fixture) -> (Child, mpsc::Receiver<String>) {
    spawn_with(fixture, &[])
}

/// [`spawn`] with `extra` arguments to `plakd host`.
fn spawn_with(fixture: &Fixture, extra: &[&str]) -> (Child, mpsc::Receiver<String>) {
    spawn_env(fixture, extra, &[])
}

/// [`spawn_with`] with `env` set for the host.
fn spawn_env(
    fixture: &Fixture,
    extra: &[&str],
    env: &[(&str, String)],
) -> (Child, mpsc::Receiver<String>) {
    spawn_host(
        fixture
            .command()
            .arg("host")
            .args(extra)
            .envs(env.iter().map(|(name, value)| (*name, value.as_str()))),
    )
}

fn spawn_host(command: &mut std::process::Command) -> (Child, mpsc::Receiver<String>) {
    let mut child = Child::spawn(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    );
    let stderr = child.stderr.take().unwrap();
    let (send, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    (child, lines)
}

fn start(fixture: &Fixture) -> Host {
    start_with(fixture, &[])
}

fn start_with(fixture: &Fixture, extra: &[&str]) -> Host {
    start_env(fixture, extra, &[])
}

fn start_env(fixture: &Fixture, extra: &[&str], env: &[(&str, String)]) -> Host {
    try_start(fixture, extra, env).expect("plakd host started")
}

/// [`start_env`], or `None` when the host ended before it served.
fn try_start(fixture: &Fixture, extra: &[&str], env: &[(&str, String)]) -> Option<Host> {
    serving_host(spawn_env(fixture, extra, env))
}

#[test]
fn a_live_host_serves_gateway_status_after_drain_and_crash_restarts() {
    use super::gateway_process::GatewayProcess;
    use plakd_wire_types::console::{CustodyMode, HostRequest, HostResponse};
    let fixture = Fixture::new(&json!({"version": 1, "steps": []}));
    write_private(
        &fixture.home().join("agents/lead.toml"),
        "account = \"anthropic\"\nmodel = \"claude-sonnet-5\"\neffort = \"medium\"\ncomposition = \"direct\"\ndescription = \"offline provider fixture\"\n",
    );
    let (upstream_port, turns) = gateway_upstream::start();
    let socket = fixture.gateway_socket();
    write_private(
        &fixture.home().join("gateway.toml"),
        &format!("socket = {:?}\n", socket.to_str().unwrap()),
    );
    let start_gateway = || {
        GatewayProcess::start(
            fixture
                .base_command()
                .env("ANTHROPIC_API_KEY", "fixture-only")
                .env(
                    "PLAK_TEST_GATEWAY_ANTHROPIC_PORT",
                    upstream_port.to_string(),
                ),
            &socket,
            &fixture.root.join("gateway.log"),
        )
    };
    let mut gateway = start_gateway();
    let mut host = await_serving_host(spawn_host(
        fixture
            .base_command()
            .env_remove("PLAK_TEST_MODEL")
            .arg("host"),
    ))
    .unwrap();
    let mut client = Client::connect(&host);
    let status = |client: &mut Client, id| {
        let answer = client.request(
            id,
            Op::Host {
                request: HostRequest::AccountsStatus {
                    account_id: Some("anthropic".into()),
                    cursor: None,
                    limit: None,
                },
            },
        );
        let Outcome::Ok(Answer::Host {
            response:
                HostResponse::AccountsStatus {
                    rows, diagnostics, ..
                },
        }) = answer
        else {
            panic!("expected account status: {answer:?}");
        };
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].custody.mode, CustodyMode::Service);
    };
    status(&mut client, 1);
    let created = client.request(2, new_session(&fixture.workspace()));
    let Outcome::Ok(Answer::Created { node, .. }) = created else {
        panic!("could not create relayed session: {created:?}");
    };
    let attachment = client.attach(3, &node);
    let prompt = |client: &mut Client, id, stage| {
        gateway_upstream::prompt(client, id, attachment, stage);
        assert_eq!(turns.recv_timeout(WAIT).unwrap(), stage);
    };
    prompt(&mut client, 4, "before drain");
    let drained = fixture
        .base_command()
        .args(["gateway", "drain"])
        .output()
        .unwrap();
    assert!(
        drained.status.success(),
        "{}",
        String::from_utf8_lossy(&drained.stderr)
    );
    gateway.wait_for_drain();
    let gateway = start_gateway();
    status(&mut client, 5);
    prompt(&mut client, 6, "after drain");
    drop(gateway);
    let _gateway = start_gateway();
    status(&mut client, 7);
    prompt(&mut client, 8, "after crash");
    stop(&mut host);
}

mod gateway_upstream;
mod openai_compat;
#[cfg(feature = "web")]
mod predecessor;

fn serving_host(process: (Child, mpsc::Receiver<String>)) -> Option<Host> {
    await_serving_host(process).ok()
}

fn await_serving_host(process: (Child, mpsc::Receiver<String>)) -> Result<Host, String> {
    let host = await_serving_predecessor(process)?;
    // The socket serves before the start's inventories; fixtures act on a
    // host that has finished starting unless they hold the start themselves.
    await_startup(&host.lines)?;
    Ok(host)
}

/// [`await_serving_host`] for an image that reads its startup inventories
/// before it serves and reports no completion.
fn await_serving_predecessor(
    (child, lines): (Child, mpsc::Receiver<String>),
) -> Result<Host, String> {
    let mut last = String::new();
    let line = loop {
        let line = lines
            .recv_timeout(WAIT)
            .map_err(|error| format!("host startup: {error}; last diagnostic: {last}"))?;
        if line.starts_with("plakd host: serving on ") {
            break line;
        }
        if !line.is_empty() {
            last = line;
        }
    };
    let socket = line
        .strip_prefix("plakd host: serving on ")
        .and_then(|rest| rest.split(" (host ").next())
        .unwrap_or_else(|| panic!("start line: {line}"));
    assert!(line.contains(", instance "), "{line}");
    Ok(Host {
        child: Some(child),
        socket: PathBuf::from(socket),
        lines,
    })
}

fn await_startup(lines: &mpsc::Receiver<String>) -> Result<(), String> {
    loop {
        let line = lines
            .recv_timeout(WAIT)
            .map_err(|error| format!("host startup inventories: {error}"))?;
        if line.starts_with("plakd host: startup complete") {
            return Ok(());
        }
        if line.starts_with("plakd host: startup failed") {
            return Err(line);
        }
    }
}

#[test]
fn a_host_launch_directory_containing_its_home_is_not_a_workspace_default() {
    let Some(fixture) = fixture() else { return };
    let mut child = Child::spawn(
        fixture
            .command()
            .arg("host")
            .current_dir(&fixture.root)
            .env("HOME", &fixture.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    );
    let stderr = child.stderr.take().unwrap();
    let (send, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    let mut host = serving_host((child, lines)).expect("host serves outside any workspace");
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Options { options }) =
        client.request(1, Op::SessionOptions { workspace: None })
    else {
        panic!("options refused")
    };
    let local = options
        .runners
        .iter()
        .find(|row| row.runner.runner_id == "local")
        .unwrap();
    assert_eq!(local.default_workspace, None);
    assert!(
        !local
            .recent_workspaces
            .iter()
            .any(|recent| recent.path == fixture.root.to_str().unwrap())
    );
    assert!(
        matches!(client.request(2, new_session(&fixture.home())), Outcome::Refused(
        plakous_host_protocol::wire::RequestRefusal::PlacementRefused { reason, .. }
    ) if matches!(*reason, plakous_host_protocol::wire::PlacementReason::WorkspaceRefused { kind: plakous_host_protocol::wire::WorkspaceRefusalKind::ProductHome, .. }))
    );
    assert_eq!(client.rows(3), []);
    stop(&mut host);
}

/// The host fixture, or `None` where this platform's socket path limit is
/// shorter than the fixture's home allows.
fn fixture() -> Option<Fixture> {
    let fixture = Fixture::new(&json!({"version": 1, "steps": []}));
    let socket = fixture.home().join("host/run/r00.e00.p00.t00.sock");
    (socket.as_os_str().len() < 100).then_some(fixture)
}

#[test]
fn many_resident_sessions_run_concurrent_turns_and_drain_together() {
    const SESSIONS: usize = 20;
    let Some(fixture) = fixture() else { return };
    let release = fixture.root.join("release-turns");
    fixture.write_script(&json!({
        "version": 1,
        "repeat_last_step": true,
        "steps": [{
            "gate": {"file": release},
            "output": {"text": ANSWER}
        }]
    }));
    let mut host = start(&fixture);
    let mut directory = Client::connect(&host);
    let sessions: Vec<_> = (0..SESSIONS)
        .map(|index| {
            let request = new_session_request(
                &fixture.workspace(),
                None,
                &uuid::Uuid::new_v4().to_string(),
            );
            let Outcome::Ok(Answer::Created { node, .. }) =
                directory.request(index as u64 + 1, request)
            else {
                panic!("session was not created");
            };
            node
        })
        .collect();
    std::thread::scope(|scope| {
        // Release the provider gate on failure too: scoped clients must be
        // able to finish before a directory assertion can unwind.
        let release_on_exit = ReleaseTurns(&release);
        let clients: Vec<_> = sessions
            .iter()
            .map(|node| {
                let mut client = Client::connect(&host);
                scope.spawn(move || {
                    let attachment = client.attach(1, node);
                    client.prompt(2, attachment, "concurrent turn", ANSWER);
                    client
                })
            })
            .collect();
        directory.rows_until(100, |rows| {
            rows.len() == SESSIONS
                && rows.iter().all(|row| {
                    row.residency == SessionResidency::Resident
                        && row.activity == SessionActivity::Busy
                })
        });
        drop(release_on_exit);
        let _attachments: Vec<_> = clients
            .into_iter()
            .map(|client| client.join().unwrap())
            .collect();
        directory.rows_until(101, |rows| {
            rows.len() == SESSIONS && rows.iter().all(|row| row.activity == SessionActivity::Idle)
        });
    });
    stop(&mut host);
}

struct ReleaseTurns<'a>(&'a std::path::Path);

impl Drop for ReleaseTurns<'_> {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0, []);
    }
}

/// One connection to the host's socket.
struct Client {
    protocol: u32,
    socket: Option<PathBuf>,
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    retained: Option<std::collections::VecDeque<HostFrame<PlakExtension>>>,
    read_deadline: Option<std::time::Instant>,
}

impl Client {
    /// Connects and says hello; the welcome names no session.
    fn connect(host: &Host) -> Self {
        Self::connect_at(&host.socket)
    }

    /// [`Self::connect`] to the socket at `socket`.
    fn connect_at(socket: &std::path::Path) -> Self {
        Self::connect_at_version(socket, WIRE_VERSION)
    }

    fn connect_at_version(socket: &std::path::Path, protocol: u32) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        let mut client = Self {
            protocol,
            socket: Some(socket.to_path_buf()),
            reader: BufReader::new(stream.try_clone().unwrap()),
            stream,
            retained: None,
            read_deadline: None,
        };
        client.send(&ClientFrame::Hello(Hello {
            proto: protocol,
            binary_id: "host-test".into(),
            caps: Vec::new(),
        }));
        let HostFrame::Welcome(welcome) = client.next() else {
            panic!("not welcomed");
        };
        assert_eq!(welcome.session, None, "a host of many sessions names none");
        assert_eq!(welcome.proto, protocol);
        client
    }

    fn send(&mut self, frame: &ClientFrame<PlakExtension>) {
        self.stream
            .write_all(encode_line(frame).unwrap().as_bytes())
            .unwrap();
    }

    fn next(&mut self) -> HostFrame<PlakExtension> {
        if let Some(frame) = self
            .retained
            .as_mut()
            .and_then(std::collections::VecDeque::pop_front)
        {
            return frame;
        }
        self.read_frame()
    }

    /// Retains asynchronous observations that precede a request's response.
    fn retain_observations(&mut self) {
        self.retained = Some(std::collections::VecDeque::new());
    }

    fn read_frame(&mut self) -> HostFrame<PlakExtension> {
        self.try_read_frame()
            .unwrap_or_else(|error| self.read_failed(&error))
    }

    fn try_read_frame(&mut self) -> std::io::Result<HostFrame<PlakExtension>> {
        loop {
            let line = self.try_read_wire_line()?;
            let frame = crate::protocol_14::decode_for(line.trim_end(), self.protocol);
            if let Some(frame) = frame.unwrap_or_else(|error| panic!("{error}: {line}")) {
                return Ok(frame);
            }
        }
    }

    fn read_wire_line(&mut self) -> String {
        self.try_read_wire_line()
            .unwrap_or_else(|error| self.read_failed(&error))
    }

    fn try_read_wire_line(&mut self) -> std::io::Result<String> {
        use std::io::{Error, ErrorKind};

        let mut line = String::new();
        let timeout = match self.read_deadline {
            Some(deadline) => deadline
                .checked_duration_since(std::time::Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| {
                    Error::new(ErrorKind::TimedOut, "host observation deadline expired")
                })?,
            None => WAIT,
        };
        crate::socket_timeout::allow_closed_peer(self.stream.set_read_timeout(Some(timeout)))?;
        if self.reader.read_line(&mut line)? == 0 {
            return Err(Error::new(ErrorKind::UnexpectedEof, "the host closed"));
        }
        Ok(line)
    }

    fn read_failed(&self, error: &std::io::Error) -> ! {
        panic!(
            "host client read failed: {error}; buffered bytes={}; reader {}; writer {}",
            self.reader.buffer().len(),
            socket_state(self.reader.get_ref()),
            socket_state(&self.stream),
        )
    }

    /// Sends request `id` and returns its outcome, skipping what comes
    /// before it unless observation retention was requested.
    fn request(&mut self, id: RequestId, op: Op<PlakExtension>) -> Outcome<PlakExtension> {
        self.send(&ClientFrame::Request { id, op });
        loop {
            match self.read_frame() {
                HostFrame::Response {
                    id: answered,
                    outcome,
                } if answered == id => return outcome,
                frame => {
                    if let Some(held) = &mut self.retained {
                        held.push_back(frame);
                    }
                }
            }
        }
    }

    fn rows(&mut self, id: RequestId) -> Vec<SessionRow> {
        match self.request(
            id,
            Op::ListSessions {
                workspace: None,
                runner: None,
                include_archived: false,
            },
        ) {
            Outcome::Ok(Answer::Sessions { rows }) => rows,
            other => panic!("not listed: {other:?}"),
        }
    }

    /// A separate watch leaves this connection's attachment and observations intact.
    fn wait_for_row(&self, session: &str, ready: impl FnMut(&SessionRow) -> bool) -> SessionRow {
        let socket = self
            .socket
            .as_deref()
            .expect("directory watch needs a host socket");
        Self::watch_row_at(socket, session, ready)
    }

    fn watch_row_at(
        socket: &std::path::Path,
        session: &str,
        mut ready: impl FnMut(&SessionRow) -> bool,
    ) -> SessionRow {
        let mut watcher = Self::connect_at(socket);
        watcher.read_deadline = Some(std::time::Instant::now() + WAIT);
        watcher.retain_observations();
        let Outcome::Ok(Answer::Watching { attachment }) = watcher.request(
            1,
            Op::WatchSessions {
                include_archived: false,
            },
        ) else {
            panic!("no directory watch");
        };
        loop {
            if let HostFrame::Directory {
                attachment: watched,
                rows,
                ..
            } = watcher.next()
                && watched == attachment
                && let Some(row) = rows
                    .into_iter()
                    .find(|row| row.session == session && ready(row))
            {
                return row;
            }
        }
    }

    fn rows_until(
        &mut self,
        id: RequestId,
        ready: impl Fn(&[SessionRow]) -> bool,
    ) -> Vec<SessionRow> {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let rows = self.rows(id);
            if ready(&rows) {
                return rows;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "directory did not converge: {rows:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Attaches, retrying a definite attach-queue `backpressure` refusal.
    fn attach(&mut self, id: RequestId, node: &NodeAddress) -> u64 {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            match self.request(id, Op::Attach { node: node.clone() }) {
                Outcome::Ok(Answer::Attached { attachment }) => return attachment,
                Outcome::Refused(plakous_host_protocol::wire::RequestRefusal::Backpressure)
                    if std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                other => panic!("not attached: {other:?}"),
            }
        }
    }

    /// Waits for `answer`, failing if this prompt is refused.
    fn prompt(&mut self, id: RequestId, attachment: u64, text: &str, answer: &str) {
        assert!(
            self.try_prompt(id, attachment, text, answer).is_ok(),
            "prompt {id} was refused: {text:?}"
        );
    }

    /// Returns the answer or the error notice explaining this prompt's refusal.
    fn try_prompt(
        &mut self,
        id: RequestId,
        attachment: u64,
        text: &str,
        answer: &str,
    ) -> Result<(), String> {
        self.retained.get_or_insert_with(Default::default);
        let accepted = self.request(
            id,
            Op::Intent {
                client_id: Some(uuid::Uuid::new_v4().to_string().parse().unwrap()),
                attachment,
                intent: SessionIntent::Prompt(Draft::from(text)),
                blobs: Vec::new(),
            },
        );
        assert_eq!(accepted, Outcome::Ok(Answer::Accepted { duplicate: false }));
        let mut draft_accepted = false;
        let mut refusal = None;
        loop {
            if let HostFrame::Event {
                attachment: observed,
                observation,
                ..
            } = self.next()
                && observed == attachment
            {
                if let plakous_host_protocol::SessionObservation::Row(
                    plakd::store::sessions::TranscriptRow::Notice(notice),
                ) = &observation
                    && notice.tone == plakd::store::sessions::NoticeTone::Error
                {
                    refusal = Some(notice.text.clone());
                }
                if matches!(&observation,
                    plakous_host_protocol::SessionObservation::DraftRejected(SessionIntent::Prompt(draft))
                    if draft.text == text)
                {
                    return Err(refusal.unwrap_or_else(|| {
                        "the host rejected the draft without an error notice".into()
                    }));
                }
                if matches!(&observation,
                    plakous_host_protocol::SessionObservation::DraftAccepted(SessionIntent::Prompt(draft))
                    if draft.text == text)
                {
                    draft_accepted = true;
                    continue;
                }
                if draft_accepted && format!("{observation:?}").contains(answer) {
                    return Ok(());
                }
            }
        }
    }
}

fn socket_state(stream: &UnixStream) -> String {
    use std::os::fd::AsRawFd as _;
    format!(
        "fd={} stat={:?} local={:?} peer={:?}",
        stream.as_raw_fd(),
        rustix::fs::fstat(stream).map(|stat| (stat.st_dev, stat.st_ino, stat.st_mode)),
        stream.local_addr(),
        stream.peer_addr(),
    )
}

const ANSWER: &str = "the host answer";
const REQUEST: &str = "00000000-0000-4000-8000-0000000000a1";

#[test]
fn prompt_refusals_fail_strict_callers_and_report_errors_to_retry_callers() {
    use plakd_wire_types::v14::{HostFrameV14, Observation, ObservationV14, TranscriptStream};

    for (before_response, strict) in [(false, false), (true, false), (false, true), (true, true)] {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut client = Client {
            protocol: WIRE_VERSION,
            socket: None,
            reader: BufReader::new(stream.try_clone().unwrap()),
            stream,
            retained: None,
            read_deadline: None,
        };
        let observation = plakous_host_protocol::SessionObservation::<PlakExtension>::DraftRejected(
            SessionIntent::Prompt(Draft::from("retry this prompt")),
        );
        let refusal = HostFrame::Event {
            client_id: None,
            attachment: 7,
            seq: 2,
            class: observation.class(),
            observation,
            blobs: Vec::new(),
        };
        let accepted = HostFrame::Response {
            id: 42,
            outcome: Outcome::Ok(Answer::Accepted { duplicate: false }),
        };
        let stale_answer = Observation::Draft(ObservationV14::TranscriptStream(TranscriptStream {
            row: plakous_host_protocol::views::transcript::RowKey::new(
                1,
                plakous_host_protocol::views::transcript::Lane::Runtime,
                0,
            ),
            offset: 0,
            end: 21,
            text: "no answer will arrive".into(),
        }));
        peer.write_all(
            encode_line(&HostFrameV14::Event {
                client_id: None,
                attachment: 7,
                seq: 1,
                class: plakous_host_protocol::observation::ObservationClass::Event(
                    plakous_host_protocol::observation::Delivery::Droppable,
                ),
                observation: Box::new(stale_answer),
                blobs: Vec::new(),
            })
            .unwrap()
            .as_bytes(),
        )
        .unwrap();
        let frames = if before_response {
            [refusal, accepted]
        } else {
            [accepted, refusal]
        };
        for frame in frames {
            peer.write_all(encode_line(&frame).unwrap().as_bytes())
                .unwrap();
        }
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        if strict {
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                client.prompt(42, 7, "retry this prompt", "no answer will arrive");
            }))
            .expect_err("a strict prompt must fail on refusal");
            assert_eq!(
                panic.downcast_ref::<String>().unwrap(),
                "prompt 42 was refused: \"retry this prompt\""
            );
        } else {
            assert!(
                client
                    .try_prompt(42, 7, "retry this prompt", "no answer will arrive")
                    .is_err()
            );
        }
    }
}

#[test]
fn lifecycle_real_product_archive_delete_releases_idle_actor_without_reopen() {
    let Some(fixture) = fixture() else { return };
    let mut host = start(&fixture);
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { session, node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("session not created");
    };
    let attachment = client.attach(2, &node);
    let mut admin = Client::connect(&host);
    let until = std::time::Instant::now() + WAIT;
    loop {
        let rows = admin.rows(3);
        if rows.iter().any(|row| {
            row.session == session
                && row.residency == SessionResidency::Resident
                && row.activity == SessionActivity::Idle
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < until,
            "attached actor never became idle: {rows:?}"
        );
        std::thread::yield_now();
    }
    assert_eq!(
        admin.request(
            4,
            Op::ArchiveSession {
                session: session.clone(),
                archived: true
            }
        ),
        Outcome::Ok(Answer::ArchiveUpdated {
            session: session.clone(),
            archived: true
        })
    );
    admin.rows_until(5, <[SessionRow]>::is_empty);
    loop {
        if matches!(client.next(), HostFrame::Detached { attachment: ended } if ended == attachment)
        {
            break;
        }
    }
    assert_eq!(
        admin.request(
            6,
            Op::DeleteSession {
                session: session.clone(),
                abandon_children: false,
                abandon_jobs: false,
            }
        ),
        Outcome::Ok(Answer::Deleted {
            session: session.clone()
        })
    );
    let openings = host
        .lines
        .try_iter()
        .filter(|line| line.starts_with("plakd host: opening session "))
        .count();
    assert_eq!(openings, 1, "lifecycle unexpectedly reopened the runtime");
    drop(client);
    drop(admin);
    stop(&mut host);
}

#[test]
fn oversized_assistant_response_settles_with_typed_failure_and_can_be_archived() {
    use plakous_host_protocol::{SessionObservation, TurnPhase};

    let Some(fixture) = fixture() else { return };
    // The block itself fits, but JSON escaping takes the history group over
    // the checkpoint bound and the unsplit live event over the wire bound.
    fixture.write_script(&json!({"version": 1, "steps": [
        {"output": {"text": "\0".repeat(3 * 1024 * 1024)}}
    ]}));
    let mut host = start(&fixture);
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { session, node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("session not created");
    };
    let attachment = client.attach(2, &node);
    assert_eq!(
        client.request(
            3,
            Op::Intent {
                client_id: Some(uuid::Uuid::new_v4().to_string().parse().unwrap()),
                attachment,
                intent: SessionIntent::Prompt(Draft::from("oversized answer")),
                blobs: Vec::new(),
            }
        ),
        Outcome::Ok(Answer::Accepted { duplicate: false })
    );
    loop {
        if let HostFrame::Event {
            observation: SessionObservation::TurnLifecycle(lifecycle),
            ..
        } = client.next()
            && lifecycle.phase != TurnPhase::Admitted
        {
            assert_eq!(lifecycle.phase, TurnPhase::Failed);
            assert_eq!(lifecycle.model_error_kind.as_deref(), Some("OutputLimit"));
            break;
        }
    }
    let mut admin = Client::connect(&host);
    admin.rows_until(5, |rows| {
        rows.iter()
            .any(|row| row.session == session && row.activity == SessionActivity::Idle)
    });
    assert_eq!(
        admin.request(
            6,
            Op::ArchiveSession {
                session: session.clone(),
                archived: true
            }
        ),
        Outcome::Ok(Answer::ArchiveUpdated {
            session,
            archived: true
        })
    );
    drop(client);
    drop(admin);
    stop(&mut host);
}

fn new_session(workspace: &std::path::Path) -> Op<PlakExtension> {
    new_session_request(workspace, None, REQUEST)
}

fn new_session_request(
    workspace: &std::path::Path,
    template: Option<&str>,
    request_id: &str,
) -> Op<PlakExtension> {
    Op::NewSession {
        runner: plakous_host_protocol::wire::RunnerLabel::local(),
        profile: None,
        model: None,
        workspace: workspace.display().to_string(),
        template: template.map(str::to_owned),
        request_id: request_id.into(),
        accounts: Vec::new(),
    }
}

fn stop(host: &mut Host) {
    stop_with(host, "-TERM");
}

fn stop_with(host: &mut Host, signal: &str) {
    let pid = host.child.as_ref().unwrap().id().to_string();
    let killed = std::process::Command::new("kill")
        .args([signal, &pid])
        .status()
        .unwrap();
    assert!(killed.success());
    let (done, exited) = mpsc::channel();
    let mut child = host.child.take().unwrap();
    std::thread::spawn(move || {
        let _ = done.send(child.wait());
    });
    let status = exited
        .recv_timeout(WAIT)
        .unwrap_or_else(|error| {
            panic!(
                "plakd host stop: {error}; diagnostics: {}",
                host.lines.try_iter().collect::<Vec<_>>().join("\n")
            )
        })
        .unwrap();
    assert!(status.success(), "{status}");
}

/// A client creates a session in a workspace, and a retry of the same
/// request answers the same session; the directory lists it dormant with
/// the host's environment; an attach opens it, a prompt reads the scripted
/// answer, and a watch shows it resident. A stop hands it off, and the next
/// host lists it dormant and serves it again.
#[test]
fn a_client_creates_attaches_and_prompts_a_session_across_host_restarts() {
    let Some(fixture) = fixture() else { return };
    fixture.write_script(&json!({
        "version": 1,
        "steps": [{"output": {"text": ANSWER}}, {"output": {"text": ANSWER}}]
    }));
    let mut host = start(&fixture);
    let mut client = Client::connect(&host);
    let created = client.request(1, new_session(&fixture.workspace()));
    let Outcome::Ok(Answer::Created {
        session,
        node,
        environment,
    }) = created.clone()
    else {
        panic!("not created: {created:?}");
    };
    assert_eq!(environment, SessionEnvironment::Host);
    assert_eq!(
        client.request(2, new_session(&fixture.workspace())),
        created
    );
    let rows = client.rows_until(3, |rows| !rows.is_empty());
    assert_eq!(rows.len(), 1, "one session for one request: {rows:?}");
    assert_eq!(rows[0].session, session);
    assert_eq!(rows[0].node, node);
    assert_eq!(rows[0].residency, SessionResidency::Dormant);
    assert_eq!(rows[0].hosted_elsewhere, None);
    let attachment = client.attach(4, &node);
    client.prompt(5, attachment, "hello from the host test", ANSWER);
    let mut watcher = Client::connect(&host);
    assert!(matches!(
        watcher.request(
            1,
            Op::WatchSessions {
                include_archived: false
            }
        ),
        Outcome::Ok(Answer::Watching { .. })
    ));
    let HostFrame::Directory {
        seq,
        snapshot,
        rows,
        ..
    } = watcher.next()
    else {
        panic!("no directory");
    };
    assert_eq!((seq, snapshot), (1, true));
    assert_eq!(rows[0].residency, SessionResidency::Resident);
    assert_ne!(rows[0].activity, SessionActivity::HeldAfterLoss);
    drop(client);
    drop(watcher);
    stop(&mut host);
    assert!(!host.socket.exists());

    let host = start(&fixture);
    let mut client = Client::connect(&host);
    let rows = client.rows(1);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].residency, SessionResidency::Dormant);
    assert_eq!(
        rows[0].hosted_elsewhere, None,
        "a stopped host holds nothing"
    );
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "after the restart", ANSWER);
}

fn kill(host: &mut Host) {
    let mut child = host.child.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
}

/// A host killed after it answered `created` left the session durable: the
/// next host answers the same request with the same session and lists it
/// once. A host killed while it held a session resident left its custody
/// naming a dead instance: the next host lists the session dormant and
/// free, never held elsewhere, and its attach takes the tree over.
#[test]
fn a_crashed_hosts_sessions_read_free_and_open_again() {
    let Some(fixture) = fixture() else { return };
    fixture.write_script(&json!({
        "version": 1,
        "steps": [{"output": {"text": ANSWER}}, {"output": {"text": ANSWER}}]
    }));
    let mut host = start(&fixture);
    let mut client = Client::connect(&host);
    let created = client.request(1, new_session(&fixture.workspace()));
    drop(client);
    kill(&mut host);
    let mut host = start(&fixture);
    let mut client = Client::connect(&host);
    assert_eq!(
        client.request(1, new_session(&fixture.workspace())),
        created
    );
    let rows = client.rows(2);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let node = rows[0].node.clone();
    let attachment = client.attach(3, &node);
    client.prompt(4, attachment, "before the crash", ANSWER);
    drop(client);
    kill(&mut host);
    // The dead host's socket is replaced by the next one under its lock.
    let host = start(&fixture);
    let mut client = Client::connect(&host);
    let rows = client.rows(1);
    assert_eq!(rows[0].residency, SessionResidency::Dormant);
    assert_eq!(
        rows[0].hosted_elsewhere, None,
        "a crashed holder is proven gone by its free instance lock"
    );
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "after the crash", ANSWER);
}

/// An embedded `plakd agent` started on `session`, once it said hello.
struct Agent {
    child: Child,
    /// Its JSONL records after the hello, kept so its stdout stays read.
    _records: mpsc::Receiver<serde_json::Value>,
}

/// Starts `plakd agent --session <session>`; `Ok` once it opened the session,
/// `Err` with its first JSONL error record when it was refused.
fn embedded(fixture: &Fixture, session: &str) -> Result<Agent, serde_json::Value> {
    let mut child = Child::spawn(
        fixture
            .command()
            .args(["agent", "--session", session])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    );
    let stdout = child.stdout.take().unwrap();
    let (send, records) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(record) = serde_json::from_str::<serde_json::Value>(&line) {
                let _ = send.send(record);
            }
        }
    });
    loop {
        let record = records
            .recv_timeout(WAIT)
            .expect("plakd agent said something");
        match record["kind"].as_str() {
            Some("hello") => {
                return Ok(Agent {
                    child,
                    _records: records,
                });
            }
            Some("error") => return Err(record),
            _ => {}
        }
    }
}

/// Waits until the directory reads `session`'s row dormant.
fn dormant(client: &mut Client, from: RequestId) -> RequestId {
    let deadline = std::time::Instant::now() + WAIT;
    let mut id = from;
    while client.rows(id)[0].residency != SessionResidency::Dormant {
        assert!(std::time::Instant::now() < deadline, "never released");
        std::thread::sleep(std::time::Duration::from_millis(200));
        id += 1;
    }
    id + 1
}

fn wait_for_holder(client: &mut Client, id: RequestId, expected: Option<u32>) -> SessionRow {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let row = client.rows(id).remove(0);
        if row.hosted_elsewhere.as_ref().map(|holder| holder.pid) == expected {
            return row;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the directory did not publish the holder: {row:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[test]
fn cross_process_record_notice_publishes_directory_row() {
    const CHILD_HOME: &str = "PLAK_TEST_DIRECTORY_NOTICE_HOME";
    if let Some(home) = std::env::var_os(CHILD_HOME) {
        let paths = plakd::home::paths::PlakPaths::explicit(home.into());
        let mut record = plakd::store::sessions::SessionRecord::new(paths.home().to_owned());
        record.title = Some("external record".into());
        plakd::store::ProductStore::open(&paths)
            .unwrap()
            .commit(&mut record)
            .unwrap();
        return;
    }
    let Some(fixture) = fixture() else { return };
    let host = start_env(
        &fixture,
        &[],
        &[("PLAK_TEST_DIRECTORY_REVALIDATE_MS", "60000".into())],
    );
    let mut client = Client::connect(&host);
    assert_eq!(client.rows(1), [] as [SessionRow; 0]);
    let spawned = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "host_skeleton::cross_process_record_notice_publishes_directory_row",
        ])
        .env(CHILD_HOME, fixture.home())
        .output()
        .unwrap();
    assert!(spawned.status.success(), "{spawned:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    for id in 2.. {
        if client
            .rows(id)
            .iter()
            .any(|row| row.title.as_deref() == Some("external record"))
        {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the external commit notice was not published"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// An embedded `plakd agent` that holds a session (its runtime lease, a
/// session with no tree hub and so no custody): the directory names it with
/// its pid and its environment, the host's attach is refused
/// `tree_hosted_elsewhere` naming it and opens nothing; once the holder is
/// killed, its free process lock proves it gone, the row reads free and the
/// next attach opens the session.
#[test]
fn a_session_an_embedded_face_holds_is_refused_until_its_holder_is_gone() {
    let Some(fixture) = fixture() else { return };
    fixture.write_script(&json!({
        "version": 1,
        "steps": [{"output": {"text": ANSWER}}, {"output": {"text": ANSWER}}]
    }));
    let host = start_with(&fixture, &["--idle-release", "1"]);
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { session, node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("not created");
    };
    let attachment = client.attach(10, &node);
    client.prompt(11, attachment, "the first turn", ANSWER);
    client.request(12, Op::Detach { attachment });
    let id = dormant(&mut client, 13);
    kill_local_daemon_only(&fixture.home());
    let agent = embedded(&fixture, &session).expect("plakd agent opened the session");
    let pid = agent.child.id();
    let row = wait_for_holder(&mut client, id, Some(pid));
    assert_eq!(row.hosted_elsewhere.map(|held| held.pid), Some(pid));
    assert_eq!(row.environment, SessionEnvironment::Cli);
    assert_eq!(row.residency, SessionResidency::Dormant);
    match client.request(id + 1, Op::Attach { node: node.clone() }) {
        Outcome::Refused(plakous_host_protocol::wire::RequestRefusal::TreeHostedElsewhere {
            pid: named,
            ..
        }) => assert_eq!(named, pid),
        other => panic!("not refused as held elsewhere: {other:?}"),
    }
    // A second embedded face is refused naming the holder, which is not
    // plakd host.
    let refused = embedded(&fixture, &session)
        .err()
        .expect("a second embedded face opened the held session");
    assert_eq!(refused["code"], "tree_hosted_elsewhere", "{refused}");
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains(&format!("pid {pid}")), "{message}");
    assert!(message.contains("use that process"), "{message}");
    assert!(!message.contains("it is plakd host"), "{message}");
    drop(agent);
    let row = wait_for_holder(&mut client, id + 2, None);
    assert_eq!(
        row.hosted_elsewhere, None,
        "a killed holder still reads held"
    );
    assert_eq!(row.environment, SessionEnvironment::Host);
    let attachment = client.attach(id + 3, &node);
    client.prompt(id + 4, attachment, "after the holder", ANSWER);
}

/// A root turn that spawns a sub-agent, waits for it and answers: the
/// session's tree is durable, and its hub holds the tree's custody while the
/// session is open.
fn spawning_script() -> serde_json::Value {
    json!({
        "version": 1,
        "tree": true,
        "durable_tree": true,
        "repeat_last_step": true,
        "steps": [
            {"output": {"tool": {"name": "spawn_agent", "arguments": {
                "template": "review",
                "tier": "read_only",
                "description": "reviewer",
                "prompt": "review the diff",
                "output_schema_json": "{\"type\":\"object\",\"properties\":{\"summary\":{\"type\":\"string\"}},\"required\":[\"summary\"],\"additionalProperties\":false}"
            }}}, "finish": "tool_calls"},
            {"output": {"tool": {"name": "wait_agent", "arguments": {
                "agent_ids": ["$result.agent_id"]
            }}}, "finish": "tool_calls"},
            {"output": {"text": ANSWER}}
        ]
    })
}

/// The tree's stored custody holder's process id, when a record is held.
fn custody_pid(fixture: &Fixture, tree: &str) -> Option<u32> {
    use plakd::test_hooks::contracts::orchestration::tree::TreeCustody as _;
    let paths = plakd::home::paths::PlakPaths::explicit(fixture.home());
    let store = plakd::test_hooks::contracts::orchestration::store::SqliteTreeStore::open(
        &paths.product_database(),
    )
    .unwrap();
    store
        .custody(tree)
        .unwrap()
        .filter(|record| !record.released)
        .map(|record| record.holding.host.instance.pid())
}

/// A tree in custody (its root spawned a sub-agent) is held by its custody
/// holder: while another live process (this test) holds the custody of the
/// dormant tree, the directory names that process and the host's attach is
/// refused `tree_hosted_elsewhere` naming it. An embedded `plakd agent` that
/// opens the session holds the tree's custody and is named; killed, its
/// stale custody reads free (its instance lock is free), and the host's next
/// attach takes the tree over, its custody now naming the host.
#[test]
fn a_tree_in_custody_is_named_by_its_holder_until_the_holder_is_gone() {
    let Some(fixture) = fixture() else { return };
    fixture.write_script(&spawning_script());
    let host = start_with(&fixture, &["--idle-release", "1"]);
    let host_pid = host.child.as_ref().unwrap().id();
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { session, node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("not created");
    };
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "delegate this", ANSWER);
    assert_eq!(custody_pid(&fixture, &node.tree_id), Some(host_pid));
    client.request(4, Op::Detach { attachment });
    let id = dormant(&mut client, 5);
    assert_eq!(
        custody_pid(&fixture, &node.tree_id),
        None,
        "a dormant tree is released"
    );

    // This process takes the dormant tree's custody: a live holder elsewhere.
    let paths = plakd::home::paths::PlakPaths::explicit(fixture.home());
    let store = plakd::store::tree::open_tree_store(&paths).unwrap();
    let hold =
        plakd::test_hooks::contracts::orchestration::tree::acquire_custody(&store, &node.tree_id)
            .unwrap();
    let me = std::process::id();
    let row = wait_for_holder(&mut client, id, Some(me));
    assert_eq!(row.hosted_elsewhere.map(|held| held.pid), Some(me));
    match client.request(id + 1, Op::Attach { node: node.clone() }) {
        Outcome::Refused(plakous_host_protocol::wire::RequestRefusal::TreeHostedElsewhere {
            pid,
            ..
        }) => assert_eq!(pid, me),
        other => panic!("not refused as held elsewhere: {other:?}"),
    }
    plakd::test_hooks::contracts::orchestration::tree::release_custody_hold(&store, hold).unwrap();
    assert_eq!(
        wait_for_holder(&mut client, id + 2, None).hosted_elsewhere,
        None
    );

    // An embedded face takes it, and is killed holding it.
    kill_local_daemon_only(&fixture.home());
    let agent = embedded(&fixture, &session).expect("plakd agent opened the session");
    let agent_pid = agent.child.id();
    assert_eq!(custody_pid(&fixture, &node.tree_id), Some(agent_pid));
    assert_eq!(
        wait_for_holder(&mut client, id + 3, Some(agent_pid))
            .hosted_elsewhere
            .as_ref()
            .map(|held| held.pid),
        Some(agent_pid)
    );
    let mut agent = agent;
    agent.child.kill().unwrap();
    agent.child.wait().unwrap();
    assert_eq!(
        custody_pid(&fixture, &node.tree_id),
        Some(agent_pid),
        "the killed holder's custody record stays held"
    );
    assert_eq!(
        wait_for_holder(&mut client, id + 4, None).hosted_elsewhere,
        None,
        "a crashed holder's stale custody reads held"
    );
    client.attach(id + 5, &node);
    assert_eq!(
        custody_pid(&fixture, &node.tree_id),
        Some(host_pid),
        "the host did not take the tree over"
    );
}

/// One indexed commit of a traced run: its store and its ordinal there.
fn indexed_commits(trace: &std::path::Path) -> Vec<(u64, String, u64)> {
    std::fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|commit| commit["indexed"] == true)
        .map(|commit| {
            (
                commit["ordinal"].as_u64().unwrap(),
                commit["store"].as_str().unwrap().to_owned(),
                commit["store_ordinal"].as_u64().unwrap(),
            )
        })
        .collect()
}

/// The last indexed commit's ordinal so far.
fn traced(trace: &std::path::Path) -> u64 {
    indexed_commits(trace).last().map_or(0, |commit| commit.0)
}

/// The cut lifecycle: a new session, its first attach (materializing it), a
/// turn, and a `release_session` once the turn's answer and its canonical
/// `Completed` terminal were both observed. `false` once the host was killed;
/// a refused or unexpected turn or release fails the test.
fn host_lifecycle(fixture: &Fixture, host: &Host) -> bool {
    use plakous_host_protocol::{SessionObservation, TurnPhase};

    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut client = Client::connect(host);
        let Outcome::Ok(Answer::Created { session, node, .. }) =
            client.request(1, new_session(&fixture.workspace()))
        else {
            panic!("not created");
        };
        let attachment = client.attach(2, &node);
        let text = "a turn before the release";
        client.retain_observations();
        assert_eq!(
            client.request(
                3,
                Op::Intent {
                    client_id: Some(uuid::Uuid::new_v4().to_string().parse().unwrap()),
                    attachment,
                    intent: SessionIntent::Prompt(Draft::from(text)),
                    blobs: Vec::new(),
                },
            ),
            Outcome::Ok(Answer::Accepted { duplicate: false })
        );
        // Text can arrive before the canonical result; release waits for both.
        let (mut turn, mut answered, mut completed) = (None, false, false);
        while !(answered && completed) {
            let HostFrame::Event {
                attachment: observed,
                observation,
                ..
            } = client.next()
            else {
                continue;
            };
            if observed != attachment {
                continue;
            }
            match &observation {
                SessionObservation::DraftRejected(SessionIntent::Prompt(draft))
                    if draft.text == text =>
                {
                    return Err("the turn was refused".to_owned());
                }
                SessionObservation::TurnLifecycle(lifecycle) => match lifecycle.phase {
                    TurnPhase::Admitted => {
                        let admitted = turn.get_or_insert_with(|| lifecycle.turn_id.clone());
                        if *admitted != lifecycle.turn_id {
                            return Err(format!("a second turn was admitted: {lifecycle:?}"));
                        }
                    }
                    TurnPhase::Completed if turn.as_ref() == Some(&lifecycle.turn_id) => {
                        completed = true;
                    }
                    phase => return Err(format!("the turn ended {phase:?}: {lifecycle:?}")),
                },
                _ => answered |= turn.is_some() && format!("{observation:?}").contains(ANSWER),
            }
        }
        match client.request(4, Op::ReleaseSession { session }) {
            Outcome::Ok(Answer::Released) => Ok(()),
            other => Err(format!("the release answered {other:?}")),
        }
    }));
    match ran {
        Ok(Ok(())) => true,
        Ok(Err(failure)) => panic!("{failure}"),
        Err(_) => false,
    }
}

/// A replay's indexed trace rows in commit order.
fn indexed_rows(trace: &str) -> Vec<serde_json::Value> {
    trace
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|row| row["indexed"] == true)
        .collect()
}

/// The lifecycle window of the cut at `store:store_ordinal`, from the
/// replay's own trace through its kill row inclusive (cross-store
/// interleaving differs between runs); `uncut` when the replay never reached
/// it. The product prompt write enters the turn. The turn's terminal is the
/// first runtime provider completion or command finalization after it: this
/// one-step script's completion records its Terminal decision, which
/// recovery finishes (spec 01 §5.5). A runtime `release` after the terminal is
/// the release window.
fn cut_window(rows: &[serde_json::Value], store: &str, store_ordinal: u64) -> &'static str {
    let Some(kill) = rows
        .iter()
        .position(|row| row["store"] == store && row["store_ordinal"] == store_ordinal)
    else {
        return "uncut";
    };
    let has = |row: &serde_json::Value, field: &str, value: &str| {
        row[field]
            .as_array()
            .is_some_and(|values| values.iter().any(|item| item == value))
    };
    let cut = &rows[..=kill];
    let Some(entry) = cut
        .iter()
        .position(|row| row["store"] == "product" && has(row, "tables", "prompt_history"))
    else {
        return "create-or-materialize";
    };
    let terminal = cut[entry + 1..].iter().any(|row| {
        row["store"] == "runtime"
            && (has(row, "classes", "change:provider:completed")
                || has(row, "classes", "change:command:finalized"))
    });
    if !terminal {
        "turn"
    } else if cut[kill]["store"] == "runtime" && cut[kill]["label"] == "release" {
        "release"
    } else {
        "ended"
    }
}

/// Creation, first open and release (spec 05 §2.6): kill the real host at every
/// indexed commit of a new session's creation, its first open, a turn and
/// its release, and a restarted host recovers each cut: the replayed
/// request answers one session (never two), the crashed host reads gone,
/// an attach opens the session; no cut leaves a
/// handoff, a cut at or after the turn's terminal leaves no loss, and a cut
/// before or after the turn answers the next one. Losses are held
/// explicitly: under the host default a cut inside the turn continues once
/// by itself, after the attach answers.
#[test]
fn host_crash_cuts_of_create_materialize_and_release_recover() {
    let Some(probe) = fixture() else { return };
    drop(probe);
    let script = json!({
        "version": 1,
        "repeat_last_step": true,
        "steps": [{"output": {"text": ANSWER}}]
    });
    let baseline = fixture().unwrap();
    hold_losses(&baseline);
    baseline.write_script(&script);
    let trace = baseline.root.join("baseline-trace.jsonl");
    let mut host = start_env(
        &baseline,
        &[],
        &[(
            plakous_offline_crash_harness::commit_trace::TRACE_ENV,
            trace.display().to_string(),
        )],
    );
    assert!(host_lifecycle(&baseline, &host), "the baseline ran");
    stop(&mut host);
    let commits = indexed_commits(&trace);
    assert!(commits.len() > 2, "{commits:?}");
    let mut outcomes = std::collections::BTreeMap::<&str, usize>::new();
    for (_, store, store_ordinal) in &commits {
        let fixture = fixture().unwrap();
        hold_losses(&fixture);
        fixture.write_script(&script);
        let cut_trace = fixture.root.join("cut-trace.jsonl");
        let env = [
            (
                plakous_offline_crash_harness::commit_trace::TRACE_ENV,
                cut_trace.display().to_string(),
            ),
            (
                plakous_offline_crash_harness::commit_trace::KILL_ENV,
                format!("{store}:{store_ordinal}"),
            ),
        ];
        let mut killed = None;
        let ran = try_start(&fixture, &[], &env).is_some_and(|mut host| {
            let ran = host_lifecycle(&fixture, &host);
            if ran {
                stop(&mut host);
            } else {
                killed = Some(host);
            }
            ran
        });
        let rows = indexed_rows(&std::fs::read_to_string(&cut_trace).unwrap_or_default());
        // `uncut`: the selector fell after the lifecycle (a renewal, a late write).
        let window = cut_window(&rows, store, *store_ordinal);
        assert!(
            ran || window != "uncut",
            "cut {store}:{store_ordinal}: the host died without reaching its kill row"
        );
        if let Some(mut host) = killed {
            let status = host.child.take().unwrap().wait().unwrap();
            assert!(
                !status.success(),
                "cut {store}:{store_ordinal}: the host ended cleanly"
            );
        }
        eprintln!("checking cut {store}:{store_ordinal} ({window})");
        let host = start(&fixture);
        let mut client = Client::connect(&host);
        let Outcome::Ok(Answer::Created { session, node, .. }) =
            client.request(1, new_session(&fixture.workspace()))
        else {
            panic!("cut {store}:{store_ordinal}: the replay made no session");
        };
        let rows = client.rows_until(2, |rows| !rows.is_empty());
        assert_eq!(rows.len(), 1, "cut {store}:{store_ordinal}: {rows:?}");
        assert_eq!(
            rows[0].hosted_elsewhere, None,
            "cut {store}:{store_ordinal}: the crashed host reads alive"
        );
        let attachment = client.attach(3, &node);
        // A cut inside the turn is the open law's (a loss held, or the
        // prompt restored to a paused queue, which takes no new turn); every
        // cut before or after it answers the next turn.
        if window != "turn" {
            client.prompt(4, attachment, "after the cut", ANSWER);
        }
        let (interrupts, decisions) = root_record(&fixture, &session);
        assert!(
            !interrupts.contains(&RootInterruptCause::Handoff),
            "cut {store}:{store_ordinal}: {interrupts:?}"
        );
        assert_eq!(
            decisions, 0,
            "cut {store}:{store_ordinal}: nothing continues by itself"
        );
        if window == "turn" {
            assert!(
                interrupts
                    .iter()
                    .all(|cause| *cause == RootInterruptCause::OwnerLost),
                "cut {store}:{store_ordinal} in the turn: {interrupts:?}"
            );
        } else {
            assert!(
                !interrupts.contains(&RootInterruptCause::OwnerLost),
                "cut {store}:{store_ordinal} ({window}) lost a turn that was not running: {interrupts:?}"
            );
        }
        *outcomes.entry(window).or_default() += 1;
    }
    eprintln!("host crash cuts by window: {outcomes:?}");
    assert!(
        outcomes.contains_key("release"),
        "no cut fell in the release: {outcomes:?}"
    );
}

/// A captured baseline and replay of the cut lifecycle: the replay committed
/// `product:6` right after the provider dispatch, before the command was
/// finalized, where the baseline committed it after the finalization.
#[test]
fn a_release_cut_is_classified_from_its_own_replay_trace() {
    // store, store ordinal, label, change classes, tables.
    const LIFECYCLE: &str = "\
        tree 1 unlabelled - product_schema
        product 1 unlabelled - conversation_ids,identity_bindings,sessions
        runtime 1 create - sessions,store_meta
        runtime 2 release - sessions,store_meta
        runtime 3 acquire - store_meta
        product 2 unlabelled - sessions
        product 3 unlabelled - sessions
        product 4 unlabelled - identity_bindings,prompt_history,queue_items,sessions
        product 5 unlabelled - identity_bindings,sessions,submissions
        runtime 4 commit change:command:prepared sessions
        runtime 5 commit change:command:dispatched sessions
        runtime 6 commit - sessions
        runtime 7 commit change:provider:prepared sessions
        runtime 8 commit change:provider:dispatched sessions
        runtime 9 commit change:provider:completed sessions
        runtime 10 commit change:command:finalized,change:provider:finalized sessions
        product 6 unlabelled - sessions
        product 7 unlabelled - identity_bindings,queue_items,sessions
        product 8 unlabelled - sessions
        runtime 11 release - sessions,store_meta";
    let list = |field: &'static str| -> Vec<&'static str> {
        field.split(',').filter(|item| *item != "-").collect()
    };
    let baseline: Vec<_> = LIFECYCLE
        .lines()
        .map(|line| {
            let [store, store_ordinal, label, classes, tables] = line
                .split_whitespace()
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            json!({"indexed": true, "store": store,
                "store_ordinal": store_ordinal.parse::<u64>().unwrap(),
                "label": label, "classes": list(classes), "tables": list(tables)})
        })
        .collect();
    // The replay's trace ends at its kill row, `product:6`.
    let replay: Vec<_> = baseline[..14]
        .iter()
        .chain(&baseline[16..17])
        .cloned()
        .collect();
    assert_eq!(cut_window(&baseline, "product", 6), "ended");
    assert_eq!(cut_window(&replay, "product", 6), "turn");
    assert_eq!(cut_window(&baseline, "runtime", 10), "ended");
    assert_eq!(cut_window(&baseline, "runtime", 11), "release");
    assert_eq!(cut_window(&baseline, "runtime", 2), "create-or-materialize");
    assert_eq!(cut_window(&baseline, "product", 3), "create-or-materialize");
    assert_eq!(cut_window(&baseline, "product", 4), "turn");
    assert_eq!(cut_window(&baseline, "runtime", 8), "turn");
    // The provider completion records the Terminal decision recovery finishes.
    assert_eq!(cut_window(&baseline, "runtime", 9), "ended");
    // A replay that never reached its selector is no window, and no witness.
    assert_eq!(cut_window(&replay, "runtime", 11), "uncut");
    assert_eq!(cut_window(&baseline, "runtime", 12), "uncut");
    // A terminal counts only after the prompt write.
    let promptless: Vec<_> = baseline
        .iter()
        .filter(|row| row["store"] != "product" || row["store_ordinal"] != 4)
        .cloned()
        .collect();
    assert_eq!(
        cut_window(&promptless, "runtime", 11),
        "create-or-materialize"
    );
    let mut late_prompt = promptless.clone();
    late_prompt.insert(18, baseline[7].clone());
    assert_eq!(cut_window(&late_prompt, "runtime", 11), "turn");
}

/// Custody precedes inspection; process-free release permits embedded open.
#[test]
fn an_embedded_face_respects_custody_then_opens_a_process_free_release() {
    let Some(fixture) = fixture() else { return };
    fixture.write_script(&json!({
        "version": 1,
        "steps": [{"output": {"text": ANSWER}}]
    }));
    let host = start(&fixture);
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { session, node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("not created");
    };
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "held by the host", ANSWER);
    let refused = embedded(&fixture, &session)
        .err()
        .expect("a second live session opened");
    assert_eq!(refused["code"], "tree_hosted_elsewhere", "{refused}");
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("plakd host"), "{message}");
    assert_eq!(
        client.request(
            4,
            Op::ReleaseSession {
                session: session.clone()
            }
        ),
        Outcome::Ok(Answer::Released)
    );
    embedded(&fixture, &session).expect("plakd agent opened the released session");
}

/// A session the host created and nothing ever opened opens in an embedded
/// face first, which creates its runtime session.
#[test]
fn a_host_created_session_nothing_opened_opens_in_an_embedded_face() {
    let Some(fixture) = fixture() else { return };
    let host = start(&fixture);
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { session, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("not created");
    };
    embedded(&fixture, &session).expect("plakd agent opened the unopened session");
}

const PREFIX: &str = "the handed-off prefix";
const CONTINUED: &str = "the continued answer";

/// Holds every owner loss for the operator's Resume: the explicit policy a
/// test needs to prove that nothing continues by itself, since an unset
/// policy continues under `plakd host`.
fn hold_losses(fixture: &Fixture) {
    let config = fixture.home().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    write_private(
        &config,
        &format!("{text}\n[host]\nresume_after_loss = \"hold\"\n"),
    );
}

/// The root interrupts and continuation decisions the session's product
/// record holds.
fn root_record(fixture: &Fixture, session: &str) -> (Vec<RootInterruptCause>, usize) {
    use plakd::store::session_records::SessionRecordStore as _;
    let paths = plakd::home::paths::PlakPaths::explicit(fixture.home());
    let store = plakd::store::session_records::SqliteSessionStore::new(paths);
    let intents = store.load_intents(session).unwrap();
    (
        intents
            .root_interrupts
            .iter()
            .map(|intent| intent.value.cause)
            .collect(),
        intents.root_continuations.len(),
    )
}

fn accept_send_now_steer(client: &mut Client, fixture: &Fixture, session: &str, attachment: u64) {
    use plakd::store::session_records::SessionRecordStore as _;
    use plakd::store::sessions::projector::{Delivery, SubmissionKind};
    let store = plakd::store::session_records::SqliteSessionStore::new(
        plakd::home::paths::PlakPaths::explicit(fixture.home()),
    );
    let draft = Draft::from("continue with this additional constraint");
    assert_eq!(
        client.request(
            4,
            Op::Intent {
                client_id: Some(uuid::Uuid::new_v4().to_string().parse().unwrap()),
                attachment,
                intent: SessionIntent::FollowUp(draft),
                blobs: Vec::new(),
            }
        ),
        Outcome::Ok(Answer::Accepted { duplicate: false })
    );
    let deadline = std::time::Instant::now() + WAIT;
    let queued = loop {
        if let Some(item) = store.load(session).unwrap().pending_queue.last().cloned() {
            break item;
        }
        assert!(std::time::Instant::now() < deadline, "draft was not queued");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert_eq!(
        client.request(
            5,
            Op::Intent {
                client_id: None,
                attachment,
                intent: SessionIntent::SendQueuedNow {
                    id: queued.id,
                    revision: queued.revision
                },
                blobs: Vec::new(),
            }
        ),
        Outcome::Ok(Answer::Accepted { duplicate: false })
    );
    loop {
        let intents = store.load_intents(session).unwrap();
        let views = store.load_views(session).unwrap().unwrap();
        if intents.submissions.iter().any(|submission| {
            submission.kind == SubmissionKind::SendNowSteer
                && matches!(
                    views.state.deliveries.get(&submission.command_id),
                    Some(Delivery::Accepted)
                )
        }) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "steer was not admitted"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// A host stopped while a root turn runs hands the turn off; the next
/// host's start scan continues it once by itself, with no client attached,
/// and the host after that continues nothing more.
#[test]
fn a_sigterm_hands_a_running_turn_to_the_next_host_which_continues_it_once() {
    let Some(fixture) = fixture() else { return };
    fixture.write_script(&json!({
        "version": 1,
        "steps": [{"stream": [{"text": PREFIX}, {"stall": 30000}]}]
    }));
    let mut host = start(&fixture);
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { session, node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("not created");
    };
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "a long turn", PREFIX);
    accept_send_now_steer(&mut client, &fixture, &session, attachment);
    stop(&mut host);
    let (interrupts, decisions) = root_record(&fixture, &session);
    assert_eq!(interrupts, [RootInterruptCause::Handoff]);
    assert_eq!(decisions, 0);

    fixture.write_script(&json!({
        "version": 1,
        "steps": [{"output": {"text": CONTINUED}}]
    }));
    let mut host = start(&fixture);
    let continuing = format!("plakd host: continuing session {session}");
    assert!(
        std::iter::from_fn(|| host.lines.recv_timeout(WAIT).ok()).any(|line| line == continuing),
        "the start scan did not continue the handed-off session"
    );
    let deadline = std::time::Instant::now() + WAIT;
    while root_record(&fixture, &session).1 == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "no continuation decided"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let mut client = Client::connect(&host);
    client.send(&ClientFrame::Request {
        id: 1,
        op: Op::Attach { node: node.clone() },
    });
    let deadline = std::time::Instant::now() + WAIT;
    while !format!("{:?}", client.next()).contains(CONTINUED) {
        assert!(
            std::time::Instant::now() < deadline,
            "the continuation never answered"
        );
    }
    drop(client);
    stop(&mut host);
    assert_eq!(root_record(&fixture, &session).1, 1, "one continuation");

    let host = start(&fixture);
    let mut client = Client::connect(&host);
    client.rows(1);
    assert!(
        !host
            .lines
            .try_iter()
            .any(|line| line.starts_with("plakd host: continuing session ")),
        "a continued session was continued again"
    );
    assert_eq!(root_record(&fixture, &session).1, 1);
}

/// A process-free release detaches and permits an embedded open.
#[test]
fn a_released_session_is_dormant_but_keeps_its_daemon_line() {
    let Some(fixture) = fixture() else { return };
    fixture.write_script(&json!({
        "version": 1,
        "steps": [{"output": {"text": ANSWER}}]
    }));
    let host = start(&fixture);
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { session, node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("not created");
    };
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "before the release", ANSWER);
    client.send(&ClientFrame::Request {
        id: 4,
        op: Op::ReleaseSession {
            session: session.clone(),
        },
    });
    let mut detached = false;
    loop {
        match client.next() {
            HostFrame::Detached { attachment: ended } if ended == attachment => detached = true,
            HostFrame::Response { id: 4, outcome } => {
                assert_eq!(outcome, Outcome::Ok(Answer::Released));
                break;
            }
            _ => {}
        }
    }
    assert!(detached, "the attachment did not end with detached");
    assert_eq!(client.rows(5)[0].residency, SessionResidency::Dormant);
    embedded(&fixture, &session).expect("plakd agent opened the released session");
}

/// Planned handoff (spec 05 §2.6): a host stopping with a root turn
/// running is killed during its handoff, once at once and once after the
/// handoff is durable. A session whose handoff was recorded is continued
/// once by the next host's start scan; one whose handoff was not is not
/// continued by itself under the explicit hold policy, and its next open
/// records the loss and holds it.
/// No session is continued twice.
#[test]
fn host_crash_sigkill_mid_handoff_continues_each_handed_off_turn_once() {
    for after_handoff in [false, true] {
        let Some(fixture) = fixture() else { return };
        let config = fixture.home().join("config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        write_private(
            &config,
            &format!("{text}\n[host]\nresume_after_loss = \"hold\"\n"),
        );
        fixture.write_script(&json!({
            "version": 1,
            "steps": [{"stream": [{"text": PREFIX}, {"stall": 30000}]}]
        }));
        let mut host = start(&fixture);
        let mut client = Client::connect(&host);
        let Outcome::Ok(Answer::Created { session, node, .. }) =
            client.request(1, new_session(&fixture.workspace()))
        else {
            panic!("not created");
        };
        let attachment = client.attach(2, &node);
        client.prompt(3, attachment, "a long turn", PREFIX);
        let pid = host.child.as_ref().unwrap().id().to_string();
        assert!(
            std::process::Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        if after_handoff {
            let deadline = std::time::Instant::now() + WAIT;
            while !root_record(&fixture, &session)
                .0
                .contains(&RootInterruptCause::Handoff)
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the handoff was never recorded"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        kill(&mut host);
        drop(client);
        let handed_off = root_record(&fixture, &session)
            .0
            .contains(&RootInterruptCause::Handoff);
        assert!(!after_handoff || handed_off);
        fixture.write_script(&json!({
            "version": 1,
            "repeat_last_step": true,
            "steps": [{"output": {"text": CONTINUED}}]
        }));
        let mut host = start(&fixture);
        let continuing = format!("plakd host: continuing session {session}");
        if handed_off {
            assert!(
                std::iter::from_fn(|| host.lines.recv_timeout(WAIT).ok())
                    .any(|line| line == continuing),
                "a handed-off session was not continued"
            );
            let deadline = std::time::Instant::now() + WAIT;
            while root_record(&fixture, &session).1 == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "no continuation decided"
                );
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        } else {
            let mut client = Client::connect(&host);
            client.rows(1);
            assert!(
                !host.lines.try_iter().any(|line| line == continuing),
                "a turn not handed off was continued by itself"
            );
            client.attach(2, &node);
            let deadline = std::time::Instant::now() + WAIT;
            while !root_record(&fixture, &session)
                .0
                .contains(&RootInterruptCause::OwnerLost)
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the loss was never recorded"
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        stop(&mut host);
        let decisions = root_record(&fixture, &session).1;
        assert_eq!(
            decisions,
            usize::from(handed_off),
            "after_handoff={after_handoff}"
        );
        // A third host continues nothing more.
        let mut host = start(&fixture);
        Client::connect(&host).rows(1);
        stop(&mut host);
        assert_eq!(root_record(&fixture, &session).1, decisions);
    }
}

/// A request id that is not a uuid, or a workspace that is not a
/// directory, creates nothing.
#[test]
fn a_new_session_that_cannot_be_made_creates_nothing() {
    let Some(fixture) = fixture() else { return };
    let host = start(&fixture);
    let mut client = Client::connect(&host);
    assert!(matches!(
        client.request(
            1,
            new_session_request(&fixture.workspace(), None, "not-a-uuid")
        ),
        Outcome::Refused(plakous_host_protocol::wire::RequestRefusal::Malformed { .. })
    ));
    assert!(matches!(
        client.request(2, new_session(&fixture.root.join("nowhere"))),
        Outcome::Refused(plakous_host_protocol::wire::RequestRefusal::PlacementRefused { reason, .. })
            if matches!(reason.as_ref(), plakous_host_protocol::wire::PlacementReason::WorkspaceRefused {
                kind: plakous_host_protocol::wire::WorkspaceRefusalKind::NotFound, ..
            })
    ));
    assert!(matches!(
        client.request(
            3,
            new_session_request(&fixture.workspace(), Some("no-such-template"), REQUEST)
        ),
        Outcome::Refused(
            plakous_host_protocol::wire::RequestRefusal::BindingRefused {
                kind: plakous_host_protocol::wire::BindingRefusalKind::UnknownTemplate,
            }
        )
    ));
    assert_eq!(client.rows(4), Vec::new());
    // A replay answers the session its request made, whatever became of
    // the workspace since.
    let made = fixture.workspace().join("made");
    std::fs::create_dir_all(&made).unwrap();
    let created = client.request(5, new_session(&made));
    assert!(
        matches!(created, Outcome::Ok(Answer::Created { .. })),
        "{created:?}"
    );
    std::fs::remove_dir(&made).unwrap();
    assert_eq!(client.request(6, new_session(&made)), created);
    assert_eq!(client.rows_until(7, |rows| !rows.is_empty()).len(), 1);
    // The same request id with another workspace asks for something else.
    assert!(matches!(
        client.request(8, new_session(&fixture.workspace())),
        Outcome::Refused(plakous_host_protocol::wire::RequestRefusal::Malformed { .. })
    ));
    // The same request id with another template's binding asks for
    // something else too.
    write_private(
        &fixture.home().join("agents").join("other.toml"),
        "account = \"codex\"\nmodel = \"another-model\"\neffort = \"medium\"\ncomposition = \"direct\"\ndescription = \"another binding\"\n",
    );
    let request_id = "00000000-0000-4000-8000-0000000000a3";
    assert!(matches!(
        client.request(
            11,
            new_session_request(&fixture.workspace(), None, request_id)
        ),
        Outcome::Ok(Answer::Created { .. })
    ));
    assert!(matches!(
        client.request(
            12,
            new_session_request(&fixture.workspace(), Some("other"), request_id)
        ),
        Outcome::Refused(plakous_host_protocol::wire::RequestRefusal::Malformed { .. })
    ));
    // A file is not a workspace.
    let file = fixture.root.join("a-file");
    std::fs::write(&file, "not a directory").unwrap();
    assert!(matches!(
        client.request(
            9,
            new_session_request(&file, None, "00000000-0000-4000-8000-0000000000a2")
        ),
        Outcome::Refused(plakous_host_protocol::wire::RequestRefusal::PlacementRefused { reason, .. })
            if matches!(reason.as_ref(), plakous_host_protocol::wire::PlacementReason::WorkspaceRefused {
                kind: plakous_host_protocol::wire::WorkspaceRefusalKind::NotDirectory, ..
            })
    ));
    assert_eq!(client.rows_until(10, |rows| rows.len() >= 2).len(), 2);
}

/// Replays of one request racing on several connections make one session,
/// and every one of them is answered it.
#[test]
fn concurrent_replays_of_one_request_make_one_session() {
    let Some(fixture) = fixture() else { return };
    let host = start(&fixture);
    let socket = host.socket.clone();
    let answers: Vec<Outcome<PlakExtension>> = std::thread::scope(|scope| {
        let replays: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    let mut client = Client::connect_at(&socket);
                    client.request(1, new_session(&fixture.workspace()))
                })
            })
            .collect();
        replays
            .into_iter()
            .map(|replay| replay.join().unwrap())
            .collect()
    });
    assert!(
        matches!(answers[0], Outcome::Ok(Answer::Created { .. })),
        "{answers:?}"
    );
    assert!(
        answers.iter().all(|answer| *answer == answers[0]),
        "{answers:?}"
    );
    assert_eq!(Client::connect(&host).rows(1).len(), 1);
}

/// A web endpoint that cannot bind stops the host before it serves, and
/// the host leaves no control socket behind.
#[test]
fn a_web_endpoint_that_cannot_bind_leaves_no_control_socket() {
    let Some(fixture) = fixture() else { return };
    let config = fixture.home().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    write_private(
        &config,
        &format!(
            "{text}\n[web]\nallow = [\"a@example.com\"]\norigin = \"https://h.example.ts.net\"\n"
        ),
    );
    // The socket's directory is a file: the listener cannot be made.
    let blocked = fixture.root.join("blocked");
    std::fs::write(&blocked, "a file").unwrap();
    let (mut child, _lines) = spawn_with(
        &fixture,
        &["--web", &format!("unix:{}/web.sock", blocked.display())],
    );
    assert!(!child.wait().unwrap().success());
    let run = fixture.home().join("host/run");
    let sockets: Vec<_> = std::fs::read_dir(&run)
        .map_or_default(|entries| entries.flatten().map(|entry| entry.path()).collect());
    assert_eq!(sockets, Vec::<PathBuf>::new(), "a control socket was left");
}

/// An idle session releases itself, the directory reads it dormant, and the
/// next attach opens it again.
#[test]
fn an_idle_session_releases_and_the_next_attach_opens_it() {
    let Some(fixture) = fixture() else { return };
    fixture.write_script(&json!({
        "version": 1,
        "steps": [{"output": {"text": ANSWER}}, {"output": {"text": ANSWER}}]
    }));
    let host = start_with(&fixture, &["--idle-release", "1"]);
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("not created");
    };
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "before the release", ANSWER);
    assert_eq!(
        client.request(4, Op::Detach { attachment }),
        Outcome::Ok(Answer::Detached)
    );
    let deadline = std::time::Instant::now() + WAIT;
    let mut id = 5;
    loop {
        id += 1;
        if client.rows(id)[0].residency == SessionResidency::Dormant {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never released");
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let attachment = client.attach(id + 1, &node);
    client.prompt(id + 2, attachment, "after the release", ANSWER);
}

/// A second host of the same home and state key refuses, naming the first
/// one's pid; a `SIGTERM` stops the first, which removes its socket and
/// releases the lock, so the next host starts.
#[test]
fn a_second_host_refuses_and_a_sigterm_stops_the_first() {
    let Some(fixture) = fixture() else { return };
    let mut first = start(&fixture);
    let (mut second, lines) = spawn(&fixture);
    let status = second.wait().unwrap();
    assert!(!status.success());
    let refusal: Vec<String> = lines.iter().collect();
    let pid = first.child.as_ref().unwrap().id().to_string();
    assert!(
        refusal
            .iter()
            .any(|line| line.contains("plakd host is already running") && line.contains(&pid)),
        "{refusal:?}"
    );
    assert!(first.socket.exists());

    let killed = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap();
    assert!(killed.success());
    let (done, exited) = mpsc::channel();
    let mut child = first.child.take().unwrap();
    std::thread::spawn(move || {
        let _ = done.send(child.wait());
    });
    let status = exited
        .recv_timeout(WAIT)
        .expect("plakd host stopped")
        .unwrap();
    assert!(status.success(), "{status}");
    assert!(!first.socket.exists());
    let next = start(&fixture);
    assert_eq!(next.socket, first.socket);
}

/// Unreadable custody omits only its row and never admits an open.
#[test]
fn a_broken_tree_row_degrades_the_directory_but_does_not_admit_an_open() {
    let Some(fixture) = fixture() else { return };
    let host = start_env(
        &fixture,
        &[],
        &[("PLAK_TEST_DIRECTORY_REVALIDATE_MS", "120".into())],
    );
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("not created");
    };
    let paths = plakd::home::paths::PlakPaths::explicit(fixture.home());
    let mut create_healthy = new_session(&fixture.workspace());
    let Op::NewSession { request_id, .. } = &mut create_healthy else {
        unreachable!();
    };
    *request_id = "00000000-0000-4000-8000-0000000000b9".into();
    let Outcome::Ok(Answer::Created { node: healthy, .. }) = client.request(2, create_healthy)
    else {
        panic!("healthy session not created");
    };
    assert_ne!(healthy, node);
    client.rows_until(3, |rows| rows.len() == 2);
    rusqlite::Connection::open(paths.product_database())
        .unwrap()
        .execute(
            "INSERT INTO agent_tree_custody(tree_id,fence,host_id,host_instance,host_name,claimed_at,renewed_at,released) VALUES(?1,1,'h','not an instance','m',0,0,0)",
            [&node.tree_id],
        )
        .unwrap();
    // The raw write sent no notice; the timed check must omit only this row.
    let rows = client.rows_until(3, |rows| rows.len() == 1 && rows[0].node == healthy);
    assert_eq!(rows[0].profile.as_deref(), Some("custom"));
    assert_eq!(rows[0].activity_seq, 0);
    let attachment = client.attach(4, &node);
    assert!(
        matches!(
            client.request(
                5,
                Op::Intent {
                    attachment,
                    intent: SessionIntent::Prompt("must not execute".into()),
                    client_id: None,
                    blobs: Vec::new(),
                }
            ),
            Outcome::Refused(_)
        ),
        "degraded directory facts must never authorize execution"
    );
    assert_eq!(crash::dispatches(&fixture), 0);
}

/// A root turn its host lost and an open held is continued by the next
/// host's start scan only under `resume_after_loss = "continue"`, the
/// default, and never under an explicit `hold`.
#[test]
fn a_held_loss_continues_at_the_next_start_only_under_continue() {
    let Some(fixture) = fixture() else { return };
    let config = fixture.home().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    write_private(
        &config,
        &format!("{text}\n[host]\nresume_after_loss = \"hold\"\n"),
    );
    fixture.write_script(&json!({
        "version": 1,
        "steps": [{"stream": [{"text": PREFIX}, {"stall": 30000}]}]
    }));
    let mut host = start(&fixture);
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { session, node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("not created");
    };
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "a turn the host loses", PREFIX);
    drop(client);
    kill(&mut host);
    fixture.write_script(&json!({
        "version": 1,
        "repeat_last_step": true,
        "steps": [{"output": {"text": CONTINUED}}]
    }));
    // The next open records the loss and holds it.
    let mut host = start(&fixture);
    let mut client = Client::connect(&host);
    client.attach(1, &node);
    let deadline = std::time::Instant::now() + WAIT;
    while !root_record(&fixture, &session)
        .0
        .contains(&RootInterruptCause::OwnerLost)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the loss was never recorded"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    drop(client);
    stop(&mut host);
    let continuing = format!("plakd host: continuing session {session}");
    // Under hold, the next host leaves it held.
    let mut host = start(&fixture);
    Client::connect(&host).rows(1);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        !host.lines.try_iter().any(|line| line == continuing),
        "a held loss continued under hold"
    );
    stop(&mut host);
    assert_eq!(root_record(&fixture, &session).1, 0);
    // Without the setting, the default continue lets the next host's scan
    // continue it by itself.
    write_private(&config, &text);
    let mut host = start(&fixture);
    assert!(
        std::iter::from_fn(|| host.lines.recv_timeout(WAIT).ok()).any(|line| line == continuing),
        "a held loss did not continue under continue"
    );
    let deadline = std::time::Instant::now() + WAIT;
    while root_record(&fixture, &session).1 == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "no continuation decided"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    stop(&mut host);
}

/// A stop of a running turn whose attachment detaches before the stop
/// settles is still answered, with no other frame to carry it.
#[test]
fn a_stop_is_answered_after_its_attachment_detaches() {
    let Some(fixture) = fixture() else { return };
    fixture.write_script(&json!({
        "version": 1,
        "steps": [{"stream": [{"text": PREFIX}, {"stall": 30000}]}]
    }));
    let host = start(&fixture);
    let mut client = Client::connect(&host);
    let Outcome::Ok(Answer::Created { session, node, .. }) =
        client.request(1, new_session(&fixture.workspace()))
    else {
        panic!("not created");
    };
    let attachment = client.attach(2, &node);
    client.prompt(3, attachment, "a turn to stop", PREFIX);
    client.send(&ClientFrame::Request {
        id: 4,
        op: Op::StopSession { session },
    });
    client.send(&ClientFrame::Request {
        id: 5,
        op: Op::Detach { attachment },
    });
    let mut answered = std::collections::BTreeMap::new();
    while answered.len() < 2 {
        if let HostFrame::Response { id, outcome } = client.next() {
            answered.insert(id, outcome);
        }
    }
    assert_eq!(
        answered[&4],
        Outcome::Ok(Answer::Stopped {
            runner_pending: false
        })
    );
    assert_eq!(answered[&5], Outcome::Ok(Answer::Detached));
}

mod accounts;
mod bridge;
mod child_continuation;
mod continuation_identity;
mod crash;
mod directory;
mod profiles;
mod reload;
mod requests;
mod restart;
mod retirement;
mod revision_cuts;
mod root_wake;
mod runner;
mod singleton;
pub(crate) mod sweep;
mod verify_only;
