//! End-to-end cross-binary operator workflow proof composing `plak-host`,
//! `plak-gateway`, `plak-runner`, and `plak` with a loopback SSE upstream and
//! verbatim printed invite/pair flags.
//!
//! Exercises:
//! 1. `plak-host init` (auto-UUID) -> `token add --out` -> `settings init --out`.
//! 2. Read-only `0444` `host.toml` -> live `plak-host serve` -> `settings push` / `get`.
//! 3. `plak-host runner invite --relay-base ... --json` -> invoke real `plak-runner`
//!    with its exact printed `init-edge` command -> `plak-runner identity --json` ->
//!    live `plak-runner connect --edge` -> invoke real `plak-host` with `init-edge`'s
//!    exact printed `runner pair` command against the LIVE host (zero restart,
//!    read-only `host.toml`) -> verify `plak-host runner list --json` shows dynamic,
//!    pinned, online runner.
//! 4. Run a real offline settled turn via `plak run` through `plak-host` +
//!    `plak-gateway` + loopback OpenAI-compatible SSE server.
//! 5. `plak-host backup` -> mutate settings -> `drain` -> `plak-host restore` ->
//!    restart & verify rev 1 settings and session recovered.
//! 6. `plak export-all <dir>` -> stand up a second fresh `plak-host` with the same
//!    Home UUID -> re-enroll & pair runner -> `plak import-all <dir>` -> verify
//!    settings + settled session + restored title + transcript migrated cleanly.

#![allow(clippy::unwrap_used, reason = "integration test assertions")]

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const HOST_BIN: &str = env!("CARGO_BIN_EXE_plak-host");
const WAIT: Duration = Duration::from_secs(20);
const PRINCIPAL: &str = "alice@example.test";
const OWNER_PRINCIPAL: &str = "operator@example.test";
const TURN_ANSWER: &str = "hello-from-operator-flow";

struct SiblingBins {
    gateway: PathBuf,
    runner: PathBuf,
    client: PathBuf,
}

fn sibling_bins() -> &'static SiblingBins {
    static BINS: OnceLock<SiblingBins> = OnceLock::new();
    BINS.get_or_init(|| {
        let host_bin = Path::new(HOST_BIN);
        let bin_dir = host_bin.parent().unwrap();
        let gateway = bin_dir.join("plak-gateway");
        let runner = bin_dir.join("plak-runner");
        let client = bin_dir.join("plak");
        let missing: Vec<&str> = [
            ("plak-gateway", &gateway),
            ("plak-runner", &runner),
            ("plak", &client),
        ]
        .into_iter()
        .filter_map(|(name, path)| (!path.is_file()).then_some(name))
        .collect();
        if !missing.is_empty() {
            let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("Cargo.toml");
            let profile = bin_dir.file_name().and_then(|n| n.to_str()).unwrap();
            let parent = bin_dir.parent().unwrap();
            let (target_dir, triple) = if parent.join("CACHEDIR.TAG").is_file() {
                (parent, None)
            } else if let Some(grand) = parent.parent()
                && grand.join("CACHEDIR.TAG").is_file()
            {
                (grand, parent.file_name().and_then(|n| n.to_str()))
            } else {
                (parent, None)
            };
            let mut build = Command::new(env!("CARGO"));
            build
                .args(["build", "--locked", "--offline", "--manifest-path"])
                .arg(&manifest)
                .arg("--target-dir")
                .arg(target_dir);
            if profile == "release" {
                build.arg("--release");
            }
            if let Some(triple) = triple {
                build.args(["--target", triple]);
            }
            for bin in &missing {
                build.args(["--bin", bin]);
            }
            let output = build.output().unwrap();
            assert!(
                output.status.success(),
                "building sibling binaries {missing:?} failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        for path in [&gateway, &runner, &client] {
            assert!(path.is_file(), "missing {}", path.display());
        }
        SiblingBins {
            gateway,
            runner,
            client,
        }
    })
}

fn has_machine_id() -> bool {
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/etc/machine-id").is_ok_and(|id| {
            let trimmed = id.trim();
            let valid_shape = match trimmed.len() {
                32 => trimmed.bytes().all(|b| b.is_ascii_hexdigit()),
                36 => trimmed.bytes().enumerate().all(|(idx, b)| {
                    if matches!(idx, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                }),
                _ => false,
            };
            valid_shape && trimmed.bytes().any(|b| b != b'0' && b != b'-')
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

fn free_loopback_addr() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn success(output: Output, label: &str) -> String {
    assert!(
        output.status.success(),
        "{label} failed (status {:?}):\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Tokenizes a POSIX single-quoted command string emitted by `runner invite`
/// or `plak-runner init-edge`, preserving exact flag and argument boundaries.
fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_ascii_whitespace() {
            if in_word {
                words.push(std::mem::take(&mut current));
                in_word = false;
            }
            continue;
        }
        in_word = true;
        if ch == '\'' {
            let mut closed = false;
            for inner in chars.by_ref() {
                if inner == '\'' {
                    closed = true;
                    break;
                }
                current.push(inner);
            }
            assert!(closed, "unbalanced single quote in command: {input}");
        } else {
            current.push(ch);
        }
    }
    if in_word {
        words.push(current);
    }
    words
}

fn drain_http_request(stream: &mut TcpStream) {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                if buf.len() > 256 * 1024 {
                    return;
                }
            }
        }
    };
    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let content_len = header_text
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| val.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let already_read = buf.len().saturating_sub(header_end);
    let mut remaining = content_len.saturating_sub(already_read);
    while remaining > 0 {
        let want = remaining.min(chunk.len());
        match stream.read(&mut chunk[..want]) {
            Ok(0) | Err(_) => break,
            Ok(n) => remaining = remaining.saturating_sub(n),
        }
    }
}

/// Minimal loopback OpenAI-compatible SSE responder for deterministic offline turns.
struct FakeUpstream {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeUpstream {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let sse = format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"{TURN_ANSWER}\"}},\"finish_reason\":null}}]}}\n\n\
                 data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
                 data: [DONE]\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        drain_http_request(&mut stream);
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                        let _ = stream.shutdown(Shutdown::Write);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{addr}/v1"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for FakeUpstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct ChildGuard(Child);

impl ChildGuard {
    fn wait_exit(mut self, label: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert_eq!(status.code(), Some(0), "{label} exited with {status:?}");
                return;
            }
            assert!(Instant::now() < deadline, "{label} exit timed out");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn stop(mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn base_path_env() -> OsString {
    std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"))
}

fn apply_sandbox_env(cmd: &mut Command, home: &Path) {
    cmd.env_clear()
        .env("PATH", base_path_env())
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("XDG_CONFIG_HOME", home.join("xc"))
        .env("XDG_STATE_HOME", home.join("xs"))
        .env("XDG_RUNTIME_DIR", home.join("xr"));
}

struct RunnerStopGuard {
    bin: PathBuf,
    plak_home: PathBuf,
    home: PathBuf,
}

impl Drop for RunnerStopGuard {
    fn drop(&mut self) {
        let mut cmd = Command::new(&self.bin);
        apply_sandbox_env(&mut cmd, &self.home);
        let _ = cmd.env("PLAK_HOME", &self.plak_home).arg("stop").output();
    }
}

struct ReadonlyFileGuard(PathBuf);

impl ReadonlyFileGuard {
    fn lock(path: PathBuf) -> Self {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        Self(path)
    }
}

impl Drop for ReadonlyFileGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o600));
        }
    }
}

struct GatewayInstance {
    bin: PathBuf,
    root: PathBuf,
    plak_home: PathBuf,
    xdg_state: PathBuf,
    xdg_runtime: PathBuf,
    addr: SocketAddr,
}

impl GatewayInstance {
    fn start(bin: &Path, root: &Path, upstream_base_url: &str) -> (Self, ChildGuard) {
        let dir = root.join("g");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let plak_home = dir.join("h");
        let xdg_state = dir.join("st");
        let xdg_runtime = dir.join("rt");
        for p in [&plak_home, &xdg_state, &xdg_runtime] {
            fs::create_dir(p).unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let gw = Self {
            bin: bin.to_path_buf(),
            root: root.to_path_buf(),
            plak_home,
            xdg_state,
            xdg_runtime,
            addr: free_loopback_addr(),
        };
        gw.run(&["init", "--tcp", &gw.addr.to_string()]);
        let gw_toml = gw.plak_home.join("gateway.toml");
        let mut content = fs::read_to_string(&gw_toml).unwrap();
        let _ = writeln!(
            content,
            "\n[openai_compat]\nbase_url = {}",
            serde_json::to_string(upstream_base_url).unwrap()
        );
        fs::write(&gw_toml, content).unwrap();
        let mut proc = ChildGuard(
            gw.command(&["serve"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + WAIT;
        loop {
            assert!(
                proc.0.try_wait().unwrap().is_none(),
                "plak-gateway serve exited prematurely"
            );
            if gw.command(&["check"]).output().unwrap().status.success() {
                break;
            }
            assert!(Instant::now() < deadline, "plak-gateway startup timed out");
            std::thread::sleep(Duration::from_millis(30));
        }
        (gw, proc)
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.root)
            .env("PLAK_HOME", &self.plak_home)
            .env("XDG_STATE_HOME", &self.xdg_state)
            .env("XDG_RUNTIME_DIR", &self.xdg_runtime)
            .args(args);
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        success(self.command(args).output().unwrap(), "plak-gateway")
    }

    fn drain(&self, proc: ChildGuard) {
        self.run(&["drain"]);
        proc.wait_exit("plak-gateway drain");
    }
}

struct HostInstance {
    root: PathBuf,
    config_dir: PathBuf,
    state_dir: PathBuf,
    addr: SocketAddr,
}

impl HostInstance {
    fn new(parent: &Path, name: &str) -> Self {
        let dir = parent.join(name);
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            root: parent.to_path_buf(),
            config_dir: dir.join("c"),
            state_dir: dir.join("s"),
            addr: free_loopback_addr(),
        }
    }

    fn config_path(&self) -> PathBuf {
        self.config_dir.join("host.toml")
    }

    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn relay_base(&self) -> String {
        format!("ws://{}", self.addr)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(HOST_BIN);
        cmd.current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.root)
            .args(args);
        if args[0] == "init" {
            cmd.arg("--config-dir")
                .arg(&self.config_dir)
                .arg("--state-dir")
                .arg(&self.state_dir)
                .arg("--listen")
                .arg(self.addr.to_string());
        } else {
            cmd.arg("--config").arg(self.config_path());
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        success(self.command(args).output().unwrap(), args[0])
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.run(args)).unwrap()
    }

    fn start(&self, expected_home_id: &str) -> ChildGuard {
        let mut daemon = ChildGuard(
            self.command(&["serve"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + WAIT;
        loop {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "plak-host serve exited prematurely"
            );
            let out = self.command(&["status", "--json"]).output().unwrap();
            if out.status.success() {
                let status: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(status["home_id"], expected_home_id);
                assert_eq!(status["listen_addr"], self.addr.to_string());
                return daemon;
            }
            assert!(Instant::now() < deadline, "plak-host startup timed out");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn drain(&self, daemon: ChildGuard) {
        self.run(&["drain", "--cut"]);
        daemon.wait_exit("plak-host drain");
    }
}

fn run_runner(runner_bin: &Path, home: &Path, plak_home: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new(runner_bin);
    apply_sandbox_env(&mut cmd, home);
    cmd.current_dir(home).env("PLAK_HOME", plak_home).args(args);
    success(cmd.output().unwrap(), "plak-runner")
}

fn run_client(client_bin: &Path, home: &Path, config: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new(client_bin);
    apply_sandbox_env(&mut cmd, home);
    cmd.current_dir(home).env("PLAK_CONFIG", config).args(args);
    success(cmd.output().unwrap(), "plak")
}

fn copy_private_file(src: &Path, dst: &Path) {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let bytes = fs::read(src).unwrap();
    fs::write(dst, bytes).unwrap();
    fs::set_permissions(dst, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Runs `plak-host runner invite`, executes its exact printed `plak-runner init-edge`
/// command, starts `plak-runner connect --edge`, and executes `init-edge`'s exact
/// printed `plak-host runner pair` command against the live running host.
fn invite_enroll_and_pair_live(
    host: &HostInstance,
    runner_bin: &Path,
    home: &Path,
    runner_home: &Path,
    workspace: &Path,
    alias: &str,
    force_re_enroll: bool,
) -> (ChildGuard, Value, Value) {
    let invite = host.json(&[
        "runner",
        "invite",
        alias,
        "--relay-base",
        &host.relay_base(),
        "--deployment",
        "lab",
        "--json",
    ]);
    assert_eq!(invite["name"], alias);
    assert_eq!(invite["deployment"], "lab");

    let relay_token_copy = runner_home.join("edge/relay.token");
    copy_private_file(
        &host.config_dir.join("runner-relay.token"),
        &relay_token_copy,
    );

    // Parse and execute the EXACT `plak-runner init-edge` command printed by `runner invite`.
    let invite_cmd = invite["command"].as_str().unwrap();
    let mut init_edge_words = split_shell_words(invite_cmd);
    assert_eq!(init_edge_words[0], "plak-runner");
    assert_eq!(init_edge_words[1], "init-edge");
    let token_flag_pos = init_edge_words
        .iter()
        .position(|w| w == "--token-file")
        .unwrap();
    assert_eq!(
        init_edge_words[token_flag_pos + 1],
        "<path/to/runner-relay.token>"
    );
    relay_token_copy
        .to_str()
        .unwrap()
        .clone_into(&mut init_edge_words[token_flag_pos + 1]);
    init_edge_words.push("--root".to_owned());
    init_edge_words.push(workspace.to_str().unwrap().to_owned());
    if force_re_enroll {
        init_edge_words.push("--force".to_owned());
    }
    init_edge_words.push("--json".to_owned());

    let init_edge_args: Vec<&str> = init_edge_words[1..].iter().map(String::as_str).collect();
    let init_edge_out = run_runner(runner_bin, home, runner_home, &init_edge_args);
    let init_edge: Value = serde_json::from_str(&init_edge_out).unwrap();
    let runner_key = init_edge["runner_key"].as_str().unwrap();
    assert_ne!(runner_key, "");

    // Verify `plak-runner identity --json` exposes matching public metadata.
    let identity_out = run_runner(runner_bin, home, runner_home, &["identity", "--json"]);
    let identity: Value = serde_json::from_str(&identity_out).unwrap();
    assert_eq!(identity["fingerprint"], init_edge["fingerprint"]);
    assert_eq!(identity["runner_key"], runner_key);
    assert_eq!(identity["protocol"], 11);

    // Start the real `plak-runner connect --edge` uplink in a hermetic environment
    // (no ambient `INVOCATION_ID`, `DBUS_SESSION_BUS_ADDRESS`, `PLAK_*`, or `XDG_*`).
    let uplink_log = home.join(format!("uplink-{alias}.log"));
    let log_file = fs::File::create(&uplink_log).unwrap();
    let mut uplink_cmd = Command::new(runner_bin);
    apply_sandbox_env(&mut uplink_cmd, home);
    let mut uplink = ChildGuard(
        uplink_cmd
            .current_dir(home)
            .env("PLAK_HOME", runner_home)
            .args(["connect", "--edge"])
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file))
            .spawn()
            .unwrap(),
    );

    // Parse and execute the EXACT `plak-host runner pair` command printed by `plak-runner init-edge`.
    let pair_cmd = init_edge["pair_command"].as_str().unwrap();
    let pair_words = split_shell_words(pair_cmd);
    assert_eq!(pair_words[0], "plak-host");
    assert_eq!(pair_words[1], "runner");
    assert_eq!(pair_words[2], "pair");

    let mut pair_args: Vec<&str> = pair_words[1..].iter().map(String::as_str).collect();
    pair_args.push("--json");

    // Wait boundedly until the runner uplink finishes connecting to the host's relay and pairs.
    let deadline = Instant::now() + WAIT;
    let pair_reply: Value = loop {
        if let Some(status) = uplink.0.try_wait().unwrap() {
            let log = fs::read_to_string(&uplink_log).unwrap_or_default();
            panic!("plak-runner connect --edge exited early ({status:?}): {log}");
        }
        let out = host.command(&pair_args).output().unwrap();
        if out.status.success() {
            break serde_json::from_slice(&out.stdout).unwrap();
        }
        if Instant::now() >= deadline {
            let log = fs::read_to_string(&uplink_log).unwrap_or_default();
            panic!(
                "live `plak-host runner pair` timed out;\nlast stderr: {}\nuplink log: {log}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    assert_eq!(pair_reply["name"], alias);
    assert_eq!(pair_reply["source"], "dynamic");
    assert_eq!(pair_reply["pinned"], true);
    assert_eq!(pair_reply["online"], true);

    // Zero host restart: `plak-host runner list --json` immediately reports the hot-reloaded runner.
    let listed = host.json(&["runner", "list", "--json"]);
    assert_eq!(listed["host_running"], true);
    let rows = listed["runners"].as_array().unwrap();
    let row = rows.iter().find(|entry| entry["name"] == alias).unwrap();
    assert_eq!(row["source"], "dynamic");
    assert_eq!(row["pinned"], true);
    assert_eq!(row["online"], true);
    assert_eq!(row["runner_id"], pair_reply["runner_id"]);

    // After binding, `plak-runner identity --json` also reflects the minted stable `runner_id`.
    let id_after: Value = serde_json::from_str(&run_runner(
        runner_bin,
        home,
        runner_home,
        &["identity", "--json"],
    ))
    .unwrap();
    assert_eq!(id_after["runner_id"], pair_reply["runner_id"]);
    assert_eq!(id_after["runner_key"], runner_key);

    (uplink, init_edge, pair_reply)
}

#[test]
fn end_to_end_operator_onboarding_hot_reload_backup_restore_and_fleet_migration() {
    let bins = sibling_bins();
    // Keep Unix socket paths within macOS's 104-byte `SUN_LEN` bound even when
    // `cargo test` runs outside `just nextest` with a long `/var/folders/...` TMPDIR.
    let default_temp = tempfile::tempdir().unwrap();
    let temp = if default_temp
        .path()
        .canonicalize()
        .unwrap()
        .as_os_str()
        .len()
        > 45
    {
        drop(default_temp);
        tempfile::Builder::new()
            .prefix("p")
            .tempdir_in("/tmp")
            .unwrap()
    } else {
        default_temp
    };
    let root = temp.path().canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    for xdg in ["xc", "xs", "xr"] {
        let dir = root.join(xdg);
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }

    let secrets_dir = root.join("k");
    fs::create_dir(&secrets_dir).unwrap();
    fs::set_permissions(&secrets_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let workspace = root.join("w");
    fs::create_dir(&workspace).unwrap();

    let runner_home = root.join("r");
    fs::create_dir(&runner_home).unwrap();
    fs::set_permissions(&runner_home, fs::Permissions::from_mode(0o700)).unwrap();
    let _runner_stop = RunnerStopGuard {
        bin: bins.runner.clone(),
        plak_home: runner_home.clone(),
        home: root.clone(),
    };

    // Start offline loopback upstream + real `plak-gateway` so we can settle a real turn.
    let upstream = FakeUpstream::start();
    let (gateway, gw_proc) = GatewayInstance::start(&bins.gateway, &root, &upstream.base_url);
    let gw_key_a = secrets_dir.join("gw-a.key");
    let gw_key_b = secrets_dir.join("gw-b.key");
    for (caller, out_path) in [("host-a", &gw_key_a), ("host-b", &gw_key_b)] {
        gateway.run(&[
            "caller",
            "add",
            caller,
            "--source",
            "127.0.0.1/32",
            "--relay",
            "openai-compat",
            "--key-out",
            out_path.to_str().unwrap(),
        ]);
    }

    // 1. Host A: auto-UUID `init` (no `--home-id`), `token add --out`, `settings init --out`.
    let host_a = HostInstance::new(&root, "a");
    let init_a = host_a.json(&[
        "init",
        "--deployment",
        "lab",
        "--gateway-url",
        &gateway.url(),
        "--json",
    ]);
    let home_id = init_a["home_id"].as_str().unwrap().to_owned();
    assert_eq!(home_id.len(), 36);
    assert_eq!(home_id, home_id.to_ascii_lowercase());
    copy_private_file(&gw_key_a, &host_a.config_dir.join("gateway.key"));

    let user_tok_a = secrets_dir.join("a-user.tok");
    let owner_tok_a = secrets_dir.join("a-owner.tok");
    let user_add = host_a.json(&[
        "token",
        "add",
        "--name",
        "cli",
        "--principal",
        PRINCIPAL,
        "--role",
        "user",
        "--out",
        user_tok_a.to_str().unwrap(),
        "--json",
    ]);
    assert!(user_add.get("token").is_none());
    assert_eq!(user_add["token_file"], user_tok_a.to_str().unwrap());

    let owner_add = host_a.json(&[
        "token",
        "add",
        "--name",
        "ops",
        "--principal",
        OWNER_PRINCIPAL,
        "--role",
        "owner",
        "--out",
        owner_tok_a.to_str().unwrap(),
        "--json",
    ]);
    assert!(owner_add.get("token").is_none());

    let settings_file = secrets_dir.join("settings.json");
    host_a.json(&[
        "settings",
        "init",
        "--principal",
        PRINCIPAL,
        "--account",
        "openai=lead",
        "--out",
        settings_file.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        fs::symlink_metadata(&settings_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    // Retarget the generated settings document to the local loopback `openai-compat` gateway.
    let mut settings_doc: Value =
        serde_json::from_str(&fs::read_to_string(&settings_file).unwrap()).unwrap();
    settings_doc["templates"]["lead"]["account"] = json!("openai-compat");
    settings_doc["templates"]["lead"]["model"] = json!("dev");
    settings_doc["templates"]["lead"]["effort"] = json!(null);
    settings_doc["openai_compat"] = json!({
        "base_url": upstream.base_url,
        "context_window": 131_072
    });
    fs::write(
        &settings_file,
        serde_json::to_string_pretty(&settings_doc).unwrap(),
    )
    .unwrap();

    // 2. Make Host A's `host.toml` read-only (0444, simulating /nix/store) and start `serve`.
    let host_a_toml_bytes = fs::read(host_a.config_path()).unwrap();
    let host_a_toml_ino = fs::symlink_metadata(host_a.config_path()).unwrap().ino();
    let _ro_a = ReadonlyFileGuard::lock(host_a.config_path());
    let daemon_a = host_a.start(&home_id);

    let pushed = host_a.json(&[
        "settings",
        "push",
        settings_file.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(pushed["revision"], 1);
    let got = host_a.json(&["settings", "get", "--json"]);
    assert_eq!(got["revision"], 1);
    assert_eq!(got["document"]["principals"], json!([PRINCIPAL]));

    // Configure `plak` client for Host A.
    let client_cfg = secrets_dir.join("plak.toml");
    run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "host",
            "add",
            "src",
            &host_a.origin(),
            "--bearer-file",
            user_tok_a.to_str().unwrap(),
            "--admin-file",
            owner_tok_a.to_str().unwrap(),
            "--default",
        ],
    );

    let machine_id_available = has_machine_id();
    let mut settled_session_id = None;
    let mut uplink_a = None;

    // 3. Real cross-binary runner invite -> init-edge -> live pair (zero restart, 0444 host.toml).
    if machine_id_available {
        let (uplink, _init_edge, _pair) = invite_enroll_and_pair_live(
            &host_a,
            &bins.runner,
            &root,
            &runner_home,
            &workspace,
            "workbox",
            false,
        );
        let host_a_meta = fs::symlink_metadata(host_a.config_path()).unwrap();
        assert_eq!(host_a_meta.permissions().mode() & 0o777, 0o444);
        assert_eq!(host_a_meta.ino(), host_a_toml_ino);
        assert_eq!(fs::read(host_a.config_path()).unwrap(), host_a_toml_bytes);
        assert_eq!(
            fs::symlink_metadata(host_a.state_dir.join("runners.toml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // Run a real offline turn via `plak run` so the session settles with committed history.
        let run_out = run_client(
            &bins.client,
            &root,
            &client_cfg,
            &[
                "run",
                "--machine",
                "workbox",
                "--workspace",
                workspace.to_str().unwrap(),
                "--title",
                "migrated-session",
                "--json",
                "say hello",
            ],
        );
        let result_line: Value = run_out
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .find(|v| v["type"] == "result")
            .unwrap();
        assert_eq!(result_line["outcome"], "completed");
        assert_eq!(result_line["text"], TURN_ANSWER);
        let sid = result_line["session"].as_str().unwrap().to_owned();
        assert_ne!(sid, "");
        settled_session_id = Some(sid);
        uplink_a = Some(uplink);
    } else {
        eprintln!(
            "operator_flow: skipping live runner/session steps (missing valid /etc/machine-id)"
        );
    }

    // 4. Backup -> mutate settings to rev 2 -> drain -> restore snapshot -> restart & verify rev 1.
    let snap_path = PathBuf::from(host_a.run(&["backup", "--label", "pre-migrate"]).trim());
    assert!(snap_path.join("home.sqlite3").is_file());

    let mut doc_v2 = got["document"].clone();
    doc_v2["principals"] = json!([PRINCIPAL, "bob@example.test"]);
    let settings_v2 = secrets_dir.join("settings-v2.json");
    fs::write(&settings_v2, serde_json::to_string_pretty(&doc_v2).unwrap()).unwrap();
    let pushed_v2 = host_a.json(&["settings", "push", settings_v2.to_str().unwrap(), "--json"]);
    assert_eq!(pushed_v2["revision"], 2);

    host_a.drain(daemon_a);
    let restored = host_a.json(&["restore", snap_path.to_str().unwrap(), "--json"]);
    assert_eq!(restored["home_id"], home_id);
    if settled_session_id.is_some() {
        assert!(restored["trees_restored"].as_u64().unwrap() >= 1);
        assert!(restored["lines_restored"].as_u64().unwrap() >= 1);
    }

    let daemon_a2 = host_a.start(&home_id);
    let after_restore = host_a.json(&["settings", "get", "--json"]);
    assert_eq!(after_restore["revision"], 1);
    assert_eq!(after_restore["document"]["principals"], json!([PRINCIPAL]));

    // 5. `plak export-all <dir>` from Host A.
    let fleet_dir = root.join("f");
    let export_out = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &["export-all", fleet_dir.to_str().unwrap(), "--json"],
    );
    let exported: Value = serde_json::from_str(export_out.trim()).unwrap();
    assert_eq!(exported["type"], "exported_all");
    assert_eq!(exported["settings_present"], true);
    let expected_sessions = usize::from(settled_session_id.is_some());
    assert_eq!(exported["sessions"], expected_sessions);
    assert!(fleet_dir.join("manifest.json").is_file());
    assert!(fleet_dir.join("settings.json").is_file());

    // Stop Host A and its runner uplink before migrating to fresh Host B.
    if let Some(uplink) = uplink_a {
        uplink.stop();
    }
    host_a.drain(daemon_a2);

    // 6. Stand up fresh Host B with the same Home UUID (read-only host.toml), re-pair runner,
    //    and migrate settings + settled sessions via `plak import-all`.
    let host_b = HostInstance::new(&root, "b");
    let init_b = host_b.json(&[
        "init",
        "--home-id",
        &home_id,
        "--deployment",
        "lab",
        "--gateway-url",
        &gateway.url(),
        "--json",
    ]);
    assert_eq!(init_b["home_id"], home_id);
    copy_private_file(&gw_key_b, &host_b.config_dir.join("gateway.key"));

    let user_tok_b = secrets_dir.join("b-user.tok");
    let owner_tok_b = secrets_dir.join("b-owner.tok");
    host_b.json(&[
        "token",
        "add",
        "--name",
        "cli",
        "--principal",
        PRINCIPAL,
        "--role",
        "user",
        "--out",
        user_tok_b.to_str().unwrap(),
        "--json",
    ]);
    host_b.json(&[
        "token",
        "add",
        "--name",
        "ops",
        "--principal",
        OWNER_PRINCIPAL,
        "--role",
        "owner",
        "--out",
        owner_tok_b.to_str().unwrap(),
        "--json",
    ]);

    let _ro_b = ReadonlyFileGuard::lock(host_b.config_path());
    let daemon_b = host_b.start(&home_id);

    let uplink_b = if machine_id_available {
        let (uplink, _, _) = invite_enroll_and_pair_live(
            &host_b,
            &bins.runner,
            &root,
            &runner_home,
            &workspace,
            "workbox",
            true,
        );
        Some(uplink)
    } else {
        None
    };

    run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "host",
            "add",
            "dst",
            &host_b.origin(),
            "--bearer-file",
            user_tok_b.to_str().unwrap(),
            "--admin-file",
            owner_tok_b.to_str().unwrap(),
        ],
    );

    // Dry-run verifies offline checksums without contacting Host B.
    let plan_out = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "import-all",
            fleet_dir.to_str().unwrap(),
            "--dry-run",
            "--json",
        ],
    );
    let plan: Value = serde_json::from_str(plan_out.trim()).unwrap();
    assert_eq!(plan["type"], "import_plan");
    assert_eq!(plan["push_settings"], true);
    assert_eq!(plan["sessions"], expected_sessions);

    // Real import-all into Host B.
    let import_out = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "import-all",
            fleet_dir.to_str().unwrap(),
            "--json",
        ],
    );
    let imported: Value = serde_json::from_str(import_out.trim()).unwrap();
    assert_eq!(imported["type"], "imported_all");
    assert_eq!(imported["settings_pushed"], true);
    assert_eq!(imported["sessions"], expected_sessions);

    // Verify Host B received settings rev 1 and (when machine-id available) the migrated
    // settled session with both its restored title and full transcript history.
    let settings_b = host_b.json(&["settings", "get", "--json"]);
    assert_eq!(settings_b["revision"], 1);
    assert_eq!(settings_b["document"]["principals"], json!([PRINCIPAL]));

    if settled_session_id.is_some() {
        let ls_out = run_client(
            &bins.client,
            &root,
            &client_cfg,
            &["--host", "dst", "ls", "--all", "--json"],
        );
        let rows: Vec<Value> = ls_out
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "expected 1 migrated session on Host B: {ls_out}"
        );
        assert_eq!(rows[0]["title"], "migrated-session");
        assert_eq!(rows[0]["machine"], "workbox");
        let new_sid = rows[0]["session"].as_str().unwrap();
        let log_out = run_client(
            &bins.client,
            &root,
            &client_cfg,
            &["--host", "dst", "log", new_sid, "--full"],
        );
        assert!(
            log_out.contains(TURN_ANSWER),
            "migrated session transcript missing expected answer:\n{log_out}"
        );
    }

    if let Some(uplink) = uplink_b {
        uplink.stop();
    }
    host_b.drain(daemon_b);
    gateway.drain(gw_proc);
}

fn run_client_raw(client_bin: &Path, home: &Path, config: &Path, args: &[&str]) -> Output {
    Command::new(client_bin)
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xc"))
        .env("XDG_STATE_HOME", home.join("xs"))
        .env("XDG_RUNTIME_DIR", home.join("xr"))
        .env("PLAK_CONFIG", config)
        .env_remove("PLAK_HOME")
        .output()
        .unwrap()
}

fn raw_http_post(addr: SocketAddr, path: &str, bearer: &str, body: &[u8]) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {bearer}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let resp_body = text
        .split_once("\r\n\r\n")
        .map_or_else(String::new, |(_, b)| b.to_owned());
    (status, resp_body)
}

#[test]
fn cross_home_adopt_and_preserve_principals_round_trip() {
    if !has_machine_id() {
        eprintln!("operator_flow: skipping cross-home adopt test (missing valid /etc/machine-id)");
        return;
    }
    let bins = sibling_bins();
    let default_temp = tempfile::tempdir().unwrap();
    let temp = if default_temp
        .path()
        .canonicalize()
        .unwrap()
        .as_os_str()
        .len()
        > 45
    {
        drop(default_temp);
        tempfile::Builder::new()
            .prefix("p")
            .tempdir_in("/tmp")
            .unwrap()
    } else {
        default_temp
    };
    let root = temp.path().canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    for xdg in ["xc", "xs", "xr"] {
        let dir = root.join(xdg);
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let secrets_dir = root.join("k");
    fs::create_dir(&secrets_dir).unwrap();
    fs::set_permissions(&secrets_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = root.join("w");
    fs::create_dir(&workspace).unwrap();
    let unconsented_ws = root.join("unconsented");
    fs::create_dir(&unconsented_ws).unwrap();

    let runner_home = root.join("r");
    fs::create_dir(&runner_home).unwrap();
    fs::set_permissions(&runner_home, fs::Permissions::from_mode(0o700)).unwrap();
    let _runner_stop = RunnerStopGuard {
        bin: bins.runner.clone(),
        plak_home: runner_home.clone(),
        home: root.clone(),
    };

    let upstream = FakeUpstream::start();
    let (gateway, gw_proc) = GatewayInstance::start(&bins.gateway, &root, &upstream.base_url);
    let gw_key_a = secrets_dir.join("gw-a.key");
    let gw_key_b = secrets_dir.join("gw-b.key");
    for (caller, out_path) in [("adopt-a", &gw_key_a), ("adopt-b", &gw_key_b)] {
        gateway.run(&[
            "caller",
            "add",
            caller,
            "--source",
            "127.0.0.1/32",
            "--relay",
            "openai-compat",
            "--key-out",
            out_path.to_str().unwrap(),
        ]);
    }

    // Host A: distinct Home UUID A, principal alice@example.test, max_model_rounds = 12.
    let host_a = HostInstance::new(&root, "a");
    let home_id_a = host_a.json(&[
        "init",
        "--deployment",
        "lab",
        "--gateway-url",
        &gateway.url(),
        "--json",
    ])["home_id"]
        .as_str()
        .unwrap()
        .to_owned();
    copy_private_file(&gw_key_a, &host_a.config_dir.join("gateway.key"));

    let user_tok_a = secrets_dir.join("a-user.tok");
    let owner_tok_a = secrets_dir.join("a-owner.tok");
    host_a.json(&[
        "token",
        "add",
        "--name",
        "cli",
        "--principal",
        PRINCIPAL,
        "--role",
        "user",
        "--out",
        user_tok_a.to_str().unwrap(),
        "--json",
    ]);
    host_a.json(&[
        "token",
        "add",
        "--name",
        "ops",
        "--principal",
        OWNER_PRINCIPAL,
        "--role",
        "owner",
        "--out",
        owner_tok_a.to_str().unwrap(),
        "--json",
    ]);

    let settings_a_file = secrets_dir.join("settings-a.json");
    host_a.json(&[
        "settings",
        "init",
        "--principal",
        PRINCIPAL,
        "--account",
        "openai=lead",
        "--out",
        settings_a_file.to_str().unwrap(),
        "--json",
    ]);
    let mut settings_a: Value =
        serde_json::from_str(&fs::read_to_string(&settings_a_file).unwrap()).unwrap();
    settings_a["templates"]["lead"]["account"] = json!("openai-compat");
    settings_a["templates"]["lead"]["model"] = json!("dev");
    settings_a["templates"]["lead"]["effort"] = json!(null);
    settings_a["max_model_rounds"] = json!(12);
    settings_a["openai_compat"] = json!({
        "base_url": upstream.base_url,
        "context_window": 131_072
    });
    fs::write(
        &settings_a_file,
        serde_json::to_string_pretty(&settings_a).unwrap(),
    )
    .unwrap();

    let daemon_a = host_a.start(&home_id_a);
    host_a.json(&[
        "settings",
        "push",
        settings_a_file.to_str().unwrap(),
        "--json",
    ]);

    let client_cfg = secrets_dir.join("plak.toml");
    run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "host",
            "add",
            "src",
            &host_a.origin(),
            "--bearer-file",
            user_tok_a.to_str().unwrap(),
            "--admin-file",
            owner_tok_a.to_str().unwrap(),
            "--default",
        ],
    );

    let (uplink_a, _, _) = invite_enroll_and_pair_live(
        &host_a,
        &bins.runner,
        &root,
        &runner_home,
        &workspace,
        "workbox",
        false,
    );

    // Run a real settled turn on Host A, then export both fleet archive and single session.
    let run_out = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "run",
            "--machine",
            "workbox",
            "--workspace",
            workspace.to_str().unwrap(),
            "--title",
            "adopted-session",
            "--json",
            "say hello from host a",
        ],
    );
    let result_line: Value = run_out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["type"] == "result")
        .unwrap();
    assert_eq!(result_line["outcome"], "completed");
    let sid_a = result_line["session"].as_str().unwrap().to_owned();

    let fleet_dir = root.join("fleet-a");
    run_client(
        &bins.client,
        &root,
        &client_cfg,
        &["export-all", fleet_dir.to_str().unwrap(), "--json"],
    );
    let single_export = root.join("single.json");
    run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "export",
            &sid_a,
            "-o",
            single_export.to_str().unwrap(),
            "--json",
        ],
    );

    uplink_a.stop();
    host_a.drain(daemon_a);

    // Host B: BRAND NEW distinct Home UUID B, distinct principal bob@example.test.
    let target_principal = "bob@example.test";
    let host_b = HostInstance::new(&root, "b");
    let home_id_b = host_b.json(&[
        "init",
        "--deployment",
        "lab",
        "--gateway-url",
        &gateway.url(),
        "--json",
    ])["home_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(home_id_a, home_id_b);
    copy_private_file(&gw_key_b, &host_b.config_dir.join("gateway.key"));

    let user_tok_b = secrets_dir.join("b-user.tok");
    let owner_tok_b = secrets_dir.join("b-owner.tok");
    host_b.json(&[
        "token",
        "add",
        "--name",
        "cli",
        "--principal",
        target_principal,
        "--role",
        "user",
        "--out",
        user_tok_b.to_str().unwrap(),
        "--json",
    ]);
    host_b.json(&[
        "token",
        "add",
        "--name",
        "ops",
        "--principal",
        OWNER_PRINCIPAL,
        "--role",
        "owner",
        "--out",
        owner_tok_b.to_str().unwrap(),
        "--json",
    ]);

    let daemon_b = host_b.start(&home_id_b);
    let (uplink_b, _, _) = invite_enroll_and_pair_live(
        &host_b,
        &bins.runner,
        &root,
        &runner_home,
        &workspace,
        "workbox",
        true,
    );

    run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "host",
            "add",
            "dst",
            &host_b.origin(),
            "--bearer-file",
            user_tok_b.to_str().unwrap(),
            "--admin-file",
            owner_tok_b.to_str().unwrap(),
        ],
    );

    // Before settings exist on Host B, --adopt refuses cleanly (no settings revision).
    let no_settings_adopt = run_client_raw(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "import",
            single_export.to_str().unwrap(),
            "--adopt",
        ],
    );
    assert!(!no_settings_adopt.status.success());
    assert!(
        String::from_utf8_lossy(&no_settings_adopt.stderr).contains("no settings revision"),
        "{}",
        String::from_utf8_lossy(&no_settings_adopt.stderr)
    );

    // Seed Host B rev 1 with its own principal bob@example.test and different settings.
    host_b.json(&[
        "settings",
        "init",
        "--principal",
        target_principal,
        "--account",
        "openai=lead",
        "--push",
        "--json",
    ]);

    // Default `plak import` (without --adopt) refuses cross-home document.
    let strict_refused = run_client_raw(
        &bins.client,
        &root,
        &client_cfg,
        &["--host", "dst", "import", single_export.to_str().unwrap()],
    );
    assert!(!strict_refused.status.success());
    assert!(
        String::from_utf8_lossy(&strict_refused.stderr).contains(&home_id_a),
        "{}",
        String::from_utf8_lossy(&strict_refused.stderr)
    );

    // Non-owner bearer token on POST /admin/import/adopt is refused with HTTP 403.
    let user_bearer_b = fs::read_to_string(&user_tok_b).unwrap().trim().to_owned();
    let owner_bearer_b = fs::read_to_string(&owner_tok_b).unwrap().trim().to_owned();
    let export_bytes = fs::read(&single_export).unwrap();
    let (status, _) = raw_http_post(
        host_b.addr,
        "/admin/import/adopt",
        &user_bearer_b,
        &export_bytes,
    );
    assert_eq!(status, 403);

    // Tampered history_digest on POST /admin/import/adopt is refused with HTTP 422.
    let mut bad_digest: Value = serde_json::from_slice(&export_bytes).unwrap();
    bad_digest["export"]["history_digest"] = json!("not-valid-hex");
    let (status, _) = raw_http_post(
        host_b.addr,
        "/admin/import/adopt",
        &owner_bearer_b,
        bad_digest.to_string().as_bytes(),
    );
    assert_eq!(status, 422);

    // Before Host B receives Host A's matching template/model settings, --adopt refuses cleanly.
    let mismatched_settings_adopt = run_client_raw(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "import",
            single_export.to_str().unwrap(),
            "--adopt",
        ],
    );
    assert!(!mismatched_settings_adopt.status.success());
    let mismatch_stderr = String::from_utf8_lossy(&mismatched_settings_adopt.stderr);
    assert!(
        mismatch_stderr.contains("root template `lead`")
            && mismatch_stderr.contains("push matching settings first"),
        "{mismatch_stderr}"
    );

    // `plak import-all --preserve-principals --adopt` migrates settings (keeping bob@example.test)
    // and adopts the session from Host A onto Host B.
    let import_all_out = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "import-all",
            fleet_dir.to_str().unwrap(),
            "--preserve-principals",
            "--adopt",
            "--json",
        ],
    );
    let imported: Value = serde_json::from_str(import_all_out.trim()).unwrap();
    assert_eq!(imported["type"], "imported_all");
    assert_eq!(imported["settings_pushed"], true);
    assert_eq!(imported["sessions"], 1);
    let adopted_sid = imported["results"][0]["session"]
        .as_str()
        .unwrap()
        .to_owned();

    // Verify Host B preserved its own principal (never added alice@example.test)
    // while adopting Host A's max_model_rounds and openai_compat template.
    let settings_b = host_b.json(&["settings", "get", "--json"]);
    assert_eq!(settings_b["revision"], 2);
    assert_eq!(
        settings_b["document"]["principals"],
        json!([target_principal])
    );
    assert_eq!(settings_b["document"]["max_model_rounds"], 12);

    // As bob@example.test, list, inspect transcript, AND execute a real follow-up turn on the adopted session!
    let ls_out = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &["--host", "dst", "ls", "--all", "--json"],
    );
    let rows: Vec<Value> = ls_out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["session"], adopted_sid);
    assert_eq!(rows[0]["title"], "adopted-session");
    assert_eq!(rows[0]["machine"], "workbox");

    let log_out = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &["--host", "dst", "log", &adopted_sid, "--full"],
    );
    assert!(
        log_out.contains(TURN_ANSWER),
        "adopted session missing restored transcript:\n{log_out}"
    );

    let followup_out = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "send",
            &adopted_sid,
            "--json",
            "follow up on host b",
        ],
    );
    let followup_result: Value = followup_out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["type"] == "result")
        .unwrap();
    assert_eq!(followup_result["outcome"], "completed");
    assert_eq!(followup_result["text"], TURN_ANSWER);

    // Single `plak import --adopt` with mismatched runner_id and nonexistent settings_revision
    // ALSO succeeds, boots, and accepts a real follow-up turn!
    let mut mutated: Value = serde_json::from_slice(&export_bytes).unwrap();
    mutated["source"]["runner"]["runner_id"] = json!("different-source-machine-id");
    mutated["source"]["settings_revision"] = json!(999);
    let rebound_file = root.join("rebound.json");
    fs::write(&rebound_file, mutated.to_string()).unwrap();

    let single_adopted = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "import",
            rebound_file.to_str().unwrap(),
            "--adopt",
            "--json",
        ],
    );
    let single_res: Value = serde_json::from_str(single_adopted.trim()).unwrap();
    let single_sid = single_res["session"].as_str().unwrap().to_owned();
    let single_followup = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "send",
            &single_sid,
            "--json",
            "follow up after runner rebind",
        ],
    );
    let single_result: Value = single_followup
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["type"] == "result")
        .unwrap();
    assert_eq!(single_result["outcome"], "completed");

    // Refusals under --adopt: unpaired runner name and unconsented workspace root.
    let mut bad_runner = mutated.clone();
    bad_runner["source"]["runner"]["name"] = json!("missing-box");
    let bad_runner_file = root.join("bad-runner.json");
    fs::write(&bad_runner_file, bad_runner.to_string()).unwrap();
    let err = run_client_raw(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "import",
            bad_runner_file.to_str().unwrap(),
            "--adopt",
        ],
    );
    assert!(!err.status.success());
    assert!(
        String::from_utf8_lossy(&err.stderr).contains("not paired"),
        "{}",
        String::from_utf8_lossy(&err.stderr)
    );

    let mut bad_ws = mutated.clone();
    bad_ws["source"]["runner"]["workspace_root"] = json!(unconsented_ws.to_str().unwrap());
    bad_ws["source"]["runner"]["workspace_cwd"] = json!(unconsented_ws.to_str().unwrap());
    let bad_ws_file = root.join("bad-ws.json");
    fs::write(&bad_ws_file, bad_ws.to_string()).unwrap();
    let err = run_client_raw(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "import",
            bad_ws_file.to_str().unwrap(),
            "--adopt",
        ],
    );
    assert!(!err.status.success());
    assert!(
        String::from_utf8_lossy(&err.stderr).contains("refused the workspace"),
        "{}",
        String::from_utf8_lossy(&err.stderr)
    );

    // A syntactically valid 64-hex tampered history_digest is still refused by the
    // Line's cryptographic seed commitment (`seed_refused`) and cannot run a turn.
    let mut tampered = mutated;
    tampered["export"]["history_digest"] = json!("00".repeat(32));
    let tampered_file = root.join("tampered-commitment.json");
    fs::write(&tampered_file, tampered.to_string()).unwrap();
    let tampered_imported = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "import",
            tampered_file.to_str().unwrap(),
            "--adopt",
            "--json",
        ],
    );
    let tampered_sid = serde_json::from_str::<Value>(tampered_imported.trim()).unwrap()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let tampered_turn = run_client_raw(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "send",
            &tampered_sid,
            "--json",
            "must not run on tampered history",
        ],
    );
    assert!(
        !tampered_turn.status.success(),
        "tampered seed_commitment must not complete a turn:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&tampered_turn.stdout),
        String::from_utf8_lossy(&tampered_turn.stderr)
    );

    // Live `plak settings put --preserve-principals` updates Host B while keeping bob@example.test.
    let mut settings_update = settings_a;
    settings_update["max_model_rounds"] = json!(18);
    let update_file = root.join("update-settings.json");
    fs::write(&update_file, settings_update.to_string()).unwrap();
    let put_out = run_client(
        &bins.client,
        &root,
        &client_cfg,
        &[
            "--host",
            "dst",
            "settings",
            "put",
            update_file.to_str().unwrap(),
            "--preserve-principals",
            "--json",
        ],
    );
    let put_json: Value = serde_json::from_str(put_out.trim()).unwrap();
    assert_eq!(put_json["revision"], "3");
    let settings_b_after = host_b.json(&["settings", "get", "--json"]);
    assert_eq!(
        settings_b_after["document"]["principals"],
        json!([target_principal])
    );
    assert_eq!(settings_b_after["document"]["max_model_rounds"], 18);

    uplink_b.stop();
    host_b.drain(daemon_b);
    gateway.drain(gw_proc);
}
