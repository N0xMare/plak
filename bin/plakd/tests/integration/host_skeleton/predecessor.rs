//! The restart-upgrade path from a literal production predecessor, without
//! test overrides: planned stop of the predecessor, stopped backup, start of
//! the candidate on the same stores, or refusal at an offline format cut.

use super::*;
use crate::gateway_process::GatewayProcess;
use plakd::home::paths::PlakPaths;
use plakd::store::session_records::{SessionRecordStore as _, SqliteSessionStore};
use plakd::test_hooks::contracts::orchestration::store::SqliteTreeStore;
use plakd::test_hooks::contracts::orchestration::{
    protocol::MessagePurpose,
    tree::{ProductAgentTree, TreeStore as _},
};
use plakd_wire_types::lifecycle::{HostLifecyclePhase, HostLifecycleReason};
use plakous_offline_crash_harness::ledger_signature::{
    inspect_branch_checkpoint, inspect_process_notices, inspect_root_lifecycles,
};
use serde_json::Value;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

mod browser;
#[cfg(target_os = "linux")]
mod cut;
mod source;
use browser::Browser;

const HISTORY: [&str; 3] = [
    "first retained reply",
    "second retained reply",
    "runner started",
];
const STREAM: &str = "predecessor streaming";
const FINAL: &str = "predecessor stream completed";
const RESUMED: &str = "candidate reply";
const SETTLED: &str = "predecessor job joined";

#[test]
fn production_predecessor_restart_upgrade_preserves_live_work() {
    let directory = std::env::var_os("PLAK_INSTALL_PREDECESSOR")
        .expect("prepare the pinned predecessor with tools/gate/build_predecessor.py");
    let old = PathBuf::from(directory).join("plakd");
    let candidate = PathBuf::from(
        std::env::var_os("PLAK_TEST_BINARY").expect("install profile requires the candidate build"),
    );
    let (fixture, script) = root_wake::child_fixture(true).expect("short fixture socket paths");
    let candidate = restart::identified_image(&fixture, &candidate, 'b');
    let workspace = fixture.root.join("local");
    std::fs::create_dir(&workspace).unwrap();
    let mut paired = Paired::new(&fixture, &old);
    let socket = configure(&fixture, &paired);
    paired.pair(&fixture, &old);

    let (old_facts, new_facts) = probe_pair(&fixture, &old, &candidate);
    let new_id = binary_id(&fixture, &candidate);
    if old_facts["state_key"] != new_facts["state_key"] {
        let mut source = start_host(
            &fixture,
            &old,
            Startup::Predecessor,
            &paired,
            &socket,
            &workspace,
        );
        let refusal = fixture
            .base_command_from(&candidate)
            .arg("host")
            .output()
            .unwrap();
        assert!(!refusal.status.success(), "{refusal:?}");
        assert!(
            String::from_utf8_lossy(&refusal.stderr).contains("offline_cut_required"),
            "{refusal:?}"
        );
        assert!(!PlakPaths::explicit(fixture.home()).state_dir().exists());
        Client::connect_at_version(&source.socket, source_wire_version(&fixture, &old));
        stop(&mut source);
        return;
    }
    let same_runner_protocol = old_facts["runner"]["protocol"] == new_facts["runner"]["protocol"];
    seed_script(&fixture, &script, !same_runner_protocol);

    run(fixture
        .base_command_from(&old)
        .args(["mcp", "test", "fake"]));
    let _gateway = start_gateway(&fixture, &old);
    let health: Value = serde_json::from_str(&run(fixture
        .base_command_from(&candidate)
        .args(["gateway", "check", "--json"])))
    .unwrap();
    assert_eq!(health["holder"], true);
    assert!(health["accounts"].is_array() && health["versions"].is_array());
    let old_service = gateway_check(&fixture, &old);
    assert_eq!(gateway_check(&fixture, &candidate), old_service);
    let mut local = start_local_runner(&fixture, &old);
    let runner_pids = (local.id(), paired.daemon.id());
    let mut host = start_host(
        &fixture,
        &old,
        Startup::Predecessor,
        &paired,
        &socket,
        &workspace,
    );
    let pid = host.child.as_ref().unwrap().id();
    let old_wire = source_wire_version(&fixture, &old);
    let mut client = Client::connect_at_version(&host.socket, old_wire);
    paired.ready(&mut client);
    let login = crate::web_endpoint::handoff_cookie(&socket);
    let mut web = Browser::connect(&socket, &login, old_wire);

    let document = fixture.root.join("predecessor-export.json");
    let root = seed(&fixture, &mut client, &workspace, &old, &document);
    assert_terminals(&lifecycles(&fixture, &root), HISTORY.len());
    assert!(
        std::fs::read_to_string(fixture.root.join("mcp-list.log"))
            .unwrap()
            .lines()
            .any(|line| line == "list"),
        "the predecessor did not negotiate tools with the offline MCP server"
    );
    let original_job = check_job(&fixture, i32::try_from(runner_pids.0).unwrap());
    if !same_runner_protocol {
        settle_obsolete_job(&fixture, &candidate, &root);
    }
    let prior = lifecycles(&fixture, &root);

    let old_generation = web.welcome.host_generation;
    web.attach(&root.node);
    web.prompt("keep this websocket streaming during the cut");
    web.wait_for_text(STREAM);
    eventually("source child model did not park", || {
        child_dispatches(&fixture) == 1
    });

    paired.advance(&candidate);
    drop(client);
    stop(&mut host);
    assert!(web.expect_stopped() <= 1, "duplicate source terminal");
    let backup = fixture.root.join("stopped-backup");
    run(fixture
        .base_command_from(&candidate)
        .args(["store", "backup", "--stopped"])
        .arg(&backup));
    assert_private_backup(&backup);
    let mut host = start_host(
        &fixture,
        &candidate,
        Startup::Reported,
        &paired,
        &socket,
        &workspace,
    );
    let successor_pid = host.child.as_ref().unwrap().id();
    assert_ne!(successor_pid, pid);
    assert_eq!(gateway_check(&fixture, &candidate), old_service);

    let mut web = Browser::connect(&socket, &login, WIRE_VERSION);
    assert_ne!(web.welcome.host_generation, old_generation);
    assert_eq!(web.welcome.binary_id, new_id);
    runner::wait_local_runner_ready(&host);
    let mut client = Client::connect(&host);
    paired.ready(&mut client);
    assert_eq!((local.id(), paired.daemon.id()), runner_pids);
    assert!(
        local.try_wait().unwrap().is_none(),
        "old local daemon exited"
    );
    assert!(
        paired.daemon.try_wait().unwrap().is_none(),
        "old paired daemon exited"
    );
    std::fs::write(fixture.root.join("finish-stream"), []).unwrap();
    verify_resumed_root(
        &fixture,
        &mut web,
        &root,
        &prior,
        successor_pid,
        same_runner_protocol.then_some(original_job),
    );
    verify_predecessor_fork(&fixture, &mut client, &root);
    let imported = import(&fixture, &candidate, &workspace, &document);
    assert_ne!(imported, root.id);
    assert_imported_history(&fixture, &imported);
    drop(web);
    stop(&mut host);
    assert_child_continued_once(&fixture, &root.node);
}

fn verify_predecessor_fork(fixture: &Fixture, client: &mut Client, root: &Root) {
    let paths = PlakPaths::explicit(fixture.home());
    // The child can submit before its turn and attempt have settled.
    eventually(
        "the predecessor's child did not settle before the fork",
        || {
            plakd::test_hooks::contracts::hosted::runtime::epoch_rebind_refusal(
                &paths,
                &root.node.tree_id,
            )
            .is_none()
        },
    );
    let db = paths.runtime_database();
    let attachment = client.attach(101, &root.node);
    let known = client.rows(102);
    let source = inspect_branch_checkpoint(&db, root.locator).unwrap();
    assert_eq!(
        client.request(
            103,
            Op::Intent {
                client_id: None,
                attachment,
                intent: SessionIntent::ForkSession {
                    account: None,
                    compact: false,
                },
                blobs: Vec::new(),
            },
        ),
        Outcome::Ok(Answer::Accepted { duplicate: false })
    );
    let new = |row: &SessionRow| !known.iter().any(|known| known.session == row.session);
    let rows = client.rows_until(104, |rows| rows.iter().any(new));
    let fork = rows.iter().find(|row| new(row)).unwrap();
    client.attach(105, &fork.node);
    let fork_locator = locator(fixture, &fork.session);
    assert_ne!(fork_locator.branch_id(), root.locator.branch_id());
    let fork = inspect_branch_checkpoint(&db, fork_locator).unwrap();
    let source = source.manifest();
    let fork = fork.manifest();
    assert_eq!(
        source.provider_configuration(),
        fork.provider_configuration()
    );
    assert_eq!(
        source.tools().registry().bytes(),
        fork.tools().registry().bytes()
    );
    assert_eq!(
        source.tools().exposure().bytes(),
        fork.tools().exposure().bytes()
    );
}

fn assert_private_backup(directory: &Path) {
    for name in ["product.sqlite3", "runtime.sqlite3"] {
        let meta = std::fs::symlink_metadata(directory.join(name)).unwrap();
        assert!(meta.is_file() && meta.permissions().mode() & 0o777 == 0o600);
    }
    assert!(!directory.join("subagents.sqlite3").exists());
}

/// The candidate's binary id, as `plakd version` names it.
fn binary_id(fixture: &Fixture, image: &Path) -> String {
    let label = run(fixture.base_command_from(image).arg("version"));
    label
        .split_once("; binary ")
        .and_then(|(_, rest)| rest.split([';', ')']).next())
        .unwrap()
        .to_owned()
}

fn verify_resumed_root(
    fixture: &Fixture,
    web: &mut Browser,
    root: &Root,
    prior: &[Value],
    pid: u32,
    retained_job: Option<(i32, i32)>,
) {
    web.attach(&root.node);
    web.history_contains(&[HISTORY[0], HISTORY[1]]);
    assert_eq!(custody_pid(fixture, &root.node.tree_id), Some(pid));
    let shells = std::fs::read_to_string(fixture.root.join("shell-invocations")).unwrap();
    let pid_text = pid.to_string();
    assert_eq!(shells.lines().filter(|row| *row == pid_text).count(), 1);
    let reopened = locator(fixture, &root.id);
    assert_eq!(reopened.session_id(), root.locator.session_id());
    assert_eq!(reopened.branch_id(), root.locator.branch_id());
    let expected_turns = if retained_job.is_some() { 4 } else { 5 };
    root_wake::idle_turns(fixture, &root.id, expected_turns);
    let finished = lifecycles(fixture, root);
    assert_terminals(&finished, prior.len() + 1);
    assert_eq!(&finished[..prior.len()], prior);

    if let Some(original_job) = retained_job {
        assert_eq!(check_job(fixture, original_job.1), original_job);
        std::fs::write(fixture.root.join("job.release"), []).unwrap();
    }
    assert_retained_output(fixture, root);
    let marker = std::fs::read_to_string(fixture.root.join("job.marker")).unwrap();
    assert_eq!(marker.lines().count(), 1, "the original job was replayed");
    eventually("candidate did not continue the child", || {
        child_dispatches(fixture) == 2
    });
    std::fs::write(fixture.root.join("release-child"), []).unwrap();
    root_wake::submitted_result(fixture, &root.node);
}

fn settle_obsolete_job(fixture: &Fixture, candidate: &Path, root: &Root) {
    let probe = || -> Value {
        serde_json::from_str(&run(fixture.base_command_from(candidate).args([
            "session",
            "check-reopen",
            &root.id,
        ])))
        .unwrap()
    };
    let report = probe();
    assert_eq!(report["verdict"], "refused", "{report}");
    assert!(
        report["reason"]
            .as_str()
            .unwrap()
            .contains("obsolete runner protocol still has work or unconsumed terminals"),
        "{report}"
    );
    std::fs::write(fixture.root.join("job.release"), []).unwrap();
    assert_retained_output(fixture, root);
    root_wake::idle_turns(fixture, &root.id, u64::try_from(HISTORY.len() + 1).unwrap());
    let deadline = Instant::now() + WAIT;
    loop {
        let report = probe();
        if report["reason"].as_str().is_none_or(|reason| {
            !reason.starts_with("obsolete runner protocol still has work")
                && !reason.starts_with("cannot verify obsolete runner settlement")
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the source job did not clear the upgrade preflight: {report}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn assert_child_continued_once(fixture: &Fixture, node: &NodeAddress) {
    let paths = PlakPaths::explicit(fixture.home());
    let store = SqliteTreeStore::open(&paths.product_database()).unwrap();
    let tree = ProductAgentTree::reopen(store.load(&node.tree_id).unwrap().unwrap());
    assert_eq!(
        tree.commands()
            .keys()
            .filter(|id| id.starts_with(ProductAgentTree::LOSS_RESUME_COMMAND_PREFIX))
            .count(),
        1,
        "the successor must schedule exactly one continuation"
    );
    assert_eq!(
        tree.messages()
            .values()
            .filter(|mail| mail.purpose == MessagePurpose::Result && mail.to == tree.root_agent_id)
            .count(),
        1,
        "the continued child must deliver exactly one result"
    );
}

fn import(fixture: &Fixture, candidate: &Path, workspace: &Path, document: &Path) -> String {
    let imported = run(fixture
        .base_command_from(candidate)
        .current_dir(workspace)
        .args(["session", "import"])
        .arg(document));
    imported
        .lines()
        .find_map(|line| line.strip_prefix("resume with: plakd run --session "))
        .unwrap()
        .to_owned()
}

fn assert_imported_history(fixture: &Fixture, session: &str) {
    let db = PlakPaths::explicit(fixture.home()).runtime_database();
    let checkpoint = inspect_branch_checkpoint(&db, locator(fixture, session)).unwrap();
    let history = checkpoint.manifest().canonical().history();
    let text = history
        .segments()
        .iter()
        .flat_map(plakous::model::HistorySegment::items)
        .flat_map(plakous::model::ConversationItem::blocks)
        .filter_map(|block| match block {
            plakous::model::ContentBlock::Text(text) => Some(text.text()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        text.contains(&HISTORY[0]) && text.contains(&HISTORY[1]) && !text.contains(&HISTORY[2]),
        "import did not preserve the checkpoint exported before the cut: {text:?}"
    );
}

fn child_dispatches(fixture: &Fixture) -> usize {
    if fixture.root.join("child-evidence.jsonl").exists() {
        crash::client_control::child_dispatches(fixture)
    } else {
        0
    }
}

fn run(command: &mut Command) -> String {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{} {:?}: {}",
        Path::new(command.get_program()).display(),
        command.get_args(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn eventually(detail: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !ready() {
        assert!(Instant::now() < deadline, "{detail}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn probe(fixture: &Fixture, binary: &Path) -> Value {
    serde_json::from_str(&run(fixture
        .base_command_from(binary)
        .args(["version", "--build-info"])))
    .unwrap()
}

fn source_wire_version(fixture: &Fixture, binary: &Path) -> u32 {
    let schema: Value = serde_json::from_str(&run(fixture
        .base_command_from(binary)
        .args(["wire", "schema"])))
    .unwrap();
    u32::try_from(schema["wire_version"].as_u64().unwrap()).unwrap()
}

fn probe_pair(fixture: &Fixture, old: &Path, candidate: &Path) -> (Value, Value) {
    let old_facts = probe(fixture, old);
    let new_facts = probe(fixture, candidate);
    let pin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.config/install-predecessor");
    assert_eq!(
        old_facts["revision"],
        std::fs::read_to_string(pin).unwrap().trim()
    );
    assert_ne!(
        binary_id(fixture, old),
        binary_id(fixture, candidate),
        "the test requires two distinct executables"
    );
    assert_ne!(old_facts["revision"], new_facts["revision"]);
    (old_facts, new_facts)
}

struct Paired {
    id: String,
    path: String,
    link: PathBuf,
    daemon: Child,
}

impl Paired {
    fn new(fixture: &Fixture, predecessor: &Path) -> Self {
        let runner = ChildRunner::of(fixture);
        let link = fixture.root.join("paired-command");
        symlink(predecessor, &link).unwrap();
        let bin = fixture.root.join("bridge-bin");
        std::fs::create_dir(&bin).unwrap();
        let shim = bin.join("ssh");
        let home = runner.home.to_str().unwrap();
        let state = runner.home.join("os-state");
        std::fs::write(&shim, format!(
            "#!/bin/sh\nn=0\nwhile [ \"$1\" != -- ]; do [ \"$n\" -lt 64 ] || exit 2; n=$((n + 1)); shift; done\nshift\n[ \"$1\" = fixture ] || exit 2\nshift\n[ \"$#:$1\" != 1:true ] || exit 0\n[ \"$1\" = {} ] || exit 2\nexport HOME={} PLAK_HOME={} XDG_STATE_HOME={}\nexec \"$@\"\n",
            shell_words::quote(link.to_str().unwrap()), shell_words::quote(home),
            shell_words::quote(home), shell_words::quote(state.to_str().unwrap()),
        )).unwrap();
        std::fs::set_permissions(shim, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(fixture.home().join("host-id"), CHILD_RUNNER_HOST).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let daemon = runner.start_daemon_from(predecessor);
        Self {
            id: String::new(),
            path,
            link,
            daemon,
        }
    }

    fn pair(&mut self, fixture: &Fixture, predecessor: &Path) {
        run(fixture
            .base_command_from(predecessor)
            .env("PATH", &self.path)
            .args(["runner", "pair", "paired"]));
        let pin: Value = serde_json::from_slice(
            &std::fs::read(fixture.home().join("runners/paired/runner.json")).unwrap(),
        )
        .unwrap();
        pin["runner_id"].as_str().unwrap().clone_into(&mut self.id);
    }

    fn advance(&self, candidate: &Path) {
        let next = self.link.with_extension("next");
        symlink(candidate, &next).unwrap();
        std::fs::rename(next, &self.link).unwrap();
    }

    fn ready(&self, client: &mut Client) {
        use plakous_host_protocol::wire::RunnerStatus;
        let deadline = Instant::now() + WAIT;
        loop {
            let Outcome::Ok(Answer::Options { options }) =
                client.request(8, Op::SessionOptions { workspace: None })
            else {
                panic!("runner picker refused");
            };
            let row = options
                .runners
                .iter()
                .find(|row| row.runner.runner_id == self.id);
            if row.is_some_and(|row| row.status == RunnerStatus::Ready) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "paired runner not ready: {:?}",
                options.runners
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn configure(fixture: &Fixture, paired: &Paired) -> PathBuf {
    use crate::web_endpoint::{CSP, LOGIN, ORIGIN};
    let home = fixture.home();
    let gateway = fixture.gateway_socket();
    write_private(
        &home.join("gateway.toml"),
        &format!("socket = {:?}\n", gateway.to_str().unwrap()),
    );
    let server = PathBuf::from(std::env::var_os("PLAK_MCP_SERVER").expect("offline MCP server"));
    let mcp_log = fixture.root.join("mcp-list.log");
    let mcp_log = mcp_log.to_str().unwrap();
    let server = server.to_str().unwrap();
    fixture.write_config(&format!(
        "[root]\nagent = \"lead\"\n[orchestration]\nsubagents = true\n\
         [compaction]\nenabled = false\n[web]\nallow = [{LOGIN:?}]\norigin = {ORIGIN:?}\n\
         [runners.paired]\nssh = \"fixture\"\ncommand = {:?}\n\
         [mcp_servers.fake]\ntransport = \"stdio\"\ncommand = {server:?}\nargs = [\"--list-log\", {mcp_log:?}]\n",
        paired.link.to_str().unwrap(),
    ));
    let ui = fixture.root.join("ui");
    std::fs::create_dir(&ui).unwrap();
    std::fs::write(
        ui.join("index.html"),
        "<!doctype html><title>Offline upgrade</title>",
    )
    .unwrap();
    std::fs::write(ui.join("csp.json"), json!({"header": CSP}).to_string()).unwrap();
    fixture.root.join("w.sock")
}

fn seed_script(fixture: &Fixture, original: &Value, settle_job: bool) {
    let mut script = original.clone();
    let marker = fixture.root.join("job.marker");
    let marker = shell_words::quote(marker.to_str().unwrap());
    let job = format!(
        "marker={marker}; printf '%s %s\\n' \"$$\" \"$PPID\" >> \"$marker\"; \
         n=0; until [ -f \"${{marker%.marker}}.release\" ]; do [ \"$n\" -lt 3000 ] || exit 42; \
         n=$((n + 1)); sleep 0.05; done; printf 'retained output\\n'; exit 7"
    );
    script["steps"] = json!([
        {"output":{"text":HISTORY[0]}},
        {"output":{"text":HISTORY[1]}},
        {"output":{"tool":{"name":"process_session_start","arguments":{
            "command": job,
            "workdir":".","login":false,"tty":false,"keep_stdin_open":false,
            "yield_time_ms":0,"max_output_bytes":4096
        }}}, "finish":"tool_calls"},
        {"output":{"text":HISTORY[2]}},
        original["steps"][0].clone(),
        stream_step(fixture),
        {"output":{"text":RESUMED}},
    ]);
    if settle_job {
        script["steps"].as_array_mut().unwrap().splice(
            4..4,
            [
                json!({"output":{"tool":{"name":"process_session_poll","arguments":{
                    "session_id":"$session_id","cursor":"$cursor","yield_time_ms":0,
                    "max_output_bytes":4096,"max_output_records":64
                }}}, "finish":"tool_calls"}),
                json!({"output":{"tool":{"name":"process_session_terminate","arguments":{
                    "session_id":"$session_id"
                }}}, "finish":"tool_calls"}),
                json!({"output":{"text":SETTLED}}),
            ],
        );
    }
    fixture.write_script(&script);
}

fn stream_step(fixture: &Fixture) -> Value {
    json!({
        "stream": [{"text": STREAM}, {"gate": {"file": fixture.root.join("finish-stream")}}],
        "output": {"text": FINAL}
    })
}

fn start_gateway(fixture: &Fixture, image: &Path) -> GatewayProcess {
    GatewayProcess::start(
        &mut fixture.base_command_from(image),
        &fixture.gateway_socket(),
        &fixture.root.join("gateway.log"),
    )
}

fn gateway_check(fixture: &Fixture, image: &Path) -> String {
    let text = run(fixture.base_command_from(image).args(["gateway", "check"]));
    assert!(
        text.lines().any(|line| line.starts_with("account ")),
        "{text}"
    );
    text.lines()
        .find_map(|line| line.strip_prefix("gateway "))
        .and_then(|line| line.split_once(" protocol "))
        .unwrap()
        .0
        .to_owned()
}

fn start_local_runner(fixture: &Fixture, image: &Path) -> Child {
    let log = std::fs::File::create(fixture.root.join("runner.log")).unwrap();
    let mut runner = Child::spawn(
        fixture
            .base_command_from(image)
            .args(["runner", "serve", "--local"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log),
    );
    eventually("predecessor local runner did not listen", || {
        assert!(
            runner.try_wait().unwrap().is_none(),
            "{}",
            std::fs::read_to_string(fixture.root.join("runner.log")).unwrap()
        );
        std::fs::read_dir(fixture.home().join("host/runner"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| entry.path().join("run/r.sock").exists())
    });
    runner
}

/// Whether the image reports its startup inventories; the pinned
/// predecessor reads them before it serves and logs no completion.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Startup {
    Predecessor,
    Reported,
}

fn start_host(
    fixture: &Fixture,
    image: &Path,
    startup: Startup,
    paired: &Paired,
    socket: &Path,
    workspace: &Path,
) -> Host {
    let shell = fixture.root.join("login-shell");
    let calls = fixture.root.join("shell-invocations");
    let calls = shell_words::quote(calls.to_str().unwrap());
    std::fs::write(
        &shell,
        format!("#!/bin/sh\nprintf '%s\\n' \"$PPID\" >> {calls}\nprintf '%s' \"$PATH\"\n"),
    )
    .unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
    let process = spawn_host(
        fixture
            .base_command_from(image)
            .current_dir(workspace)
            .env("PATH", &paired.path)
            .env("SHELL", shell)
            .args([
                "host",
                "--web",
                &format!("unix:{}", socket.display()),
                "--ui",
            ])
            .arg(fixture.root.join("ui")),
    );
    match startup {
        Startup::Reported => await_serving_host(process),
        Startup::Predecessor => await_serving_predecessor(process),
    }
    .unwrap()
}

struct Root {
    id: String,
    node: NodeAddress,
    locator: plakous::sessions::SessionLocator,
}

fn seed(
    fixture: &Fixture,
    client: &mut Client,
    workspace: &Path,
    predecessor: &Path,
    document: &Path,
) -> Root {
    let (session, node) = create_root(client, workspace);
    let attachment = client.attach(2, &node);
    let product = source::open(fixture);
    for (index, answer) in HISTORY.into_iter().enumerate() {
        client.prompt(3, attachment, &format!("fixture prompt {index}"), answer);
        if index == 1 {
            source::idle_locator(&product, &session, 2);
            run(fixture
                .base_command_from(predecessor)
                .current_dir(workspace)
                .args(["session", "export", &session, "--out"])
                .arg(document));
        }
    }
    Root {
        locator: source::idle_locator(&product, &session, HISTORY.len().try_into().unwrap()),
        id: session,
        node,
    }
}

fn create_root(client: &mut Client, workspace: &Path) -> (String, NodeAddress) {
    let created = client.request(1, new_session(workspace));
    let Outcome::Ok(Answer::Created { session, node, .. }) = created else {
        panic!("predecessor refused fixture session creation: {created:?}");
    };
    (session, node)
}

fn locator(fixture: &Fixture, session: &str) -> plakous::sessions::SessionLocator {
    SqliteSessionStore::new(PlakPaths::explicit(fixture.home()))
        .load(session)
        .unwrap()
        .plakous_locator
        .unwrap()
}

fn lifecycles(fixture: &Fixture, root: &Root) -> Vec<Value> {
    let paths = PlakPaths::explicit(fixture.home());
    let (open, mut terminals) =
        inspect_root_lifecycles(&paths.runtime_database(), root.locator).unwrap();
    assert!(open.is_none(), "root still has open turn {open:?}");
    // Drain's internal cancellation is a separate command for the same turn,
    // not a second prompt admission or terminal publication.
    terminals.retain(|row| row["command"].as_str().unwrap().starts_with("plak.queue."));
    terminals
}

fn assert_terminals(ledger: &[Value], expected: usize) {
    assert_eq!(ledger.len(), expected, "{ledger:?}");
    assert_eq!(
        ledger
            .iter()
            .map(|row| row["turn"].as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        expected
    );
    assert!(
        ledger
            .iter()
            .all(|row| matches!(row["state"].as_str(), Some("completed" | "finalized")))
    );
}

fn check_job(fixture: &Fixture, daemon: i32) -> (i32, i32) {
    let marker = fixture.root.join("job.marker");
    eventually("background job did not start", || {
        std::fs::read_to_string(&marker).is_ok_and(|row| row.ends_with('\n'))
    });
    let value = std::fs::read_to_string(marker).unwrap();
    assert_eq!(value.lines().count(), 1, "{value}");
    let (pid, owner) = value.trim().split_once(' ').unwrap();
    let pid = pid.parse().unwrap();
    assert_eq!(owner.parse::<i32>().unwrap(), daemon, "job changed runner");
    assert!(runner::alive(pid), "job {pid} exited before its release");
    (pid, daemon)
}

fn assert_retained_output(fixture: &Fixture, root: &Root) {
    let db = PlakPaths::explicit(fixture.home()).runtime_database();
    eventually(
        "the original runner's job notice did not reach the host",
        || inspect_process_notices(&db, root.locator).unwrap() == [1],
    );
    let checkpoint = inspect_branch_checkpoint(&db, root.locator).unwrap();
    let notices = checkpoint
        .manifest()
        .canonical()
        .history()
        .segments()
        .iter()
        .flat_map(plakous::model::HistorySegment::items)
        .flat_map(plakous::model::ConversationItem::blocks)
        .filter_map(|block| match block {
            plakous::model::ContentBlock::Text(text)
                if text.text().contains("<process_notice ") =>
            {
                Some(text.text())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].contains("retained output") && notices[0].contains("exit_code=\"7\""),
        "{notices:?}"
    );
}
