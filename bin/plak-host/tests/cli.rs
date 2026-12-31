//! Drive only the compiled CLI and loopback listeners in a private home.
#![allow(clippy::unwrap_used, reason = "integration test assertions")]

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use plakd_native::holder::HostLock;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{Message, client, client::IntoClientRequest as _};

const BIN: &str = env!("CARGO_BIN_EXE_plak-host");
const HOME_ID: &str = "12345678-1234-4000-8000-123456789abc";
const WAIT: Duration = Duration::from_secs(15);

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn version() {
    let version = success(Command::new(BIN).arg("--version").output().unwrap());
    assert_eq!(
        version.trim(),
        concat!("plak-host ", env!("CARGO_PKG_VERSION"))
    );
}

struct Home {
    _temp: tempfile::TempDir,
    root: PathBuf,
    addr: SocketAddr,
}

impl Home {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        Self {
            _temp: temp,
            root,
            addr,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.root)
            .args(args);
        if args[0] == "init" {
            cmd.args(["--config-dir", "config", "--state-dir", "state"])
                .arg("--listen")
                .arg(self.addr.to_string());
        } else {
            cmd.arg("--config").arg(self.root.join("config/host.toml"));
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        success(self.command(args).output().unwrap())
    }
    fn fails(&self, args: &[&str]) -> Output {
        let output = self.command(args).output().unwrap();
        assert!(!output.status.success());
        output
    }
    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.run(args)).unwrap()
    }

    fn start(&self) -> Daemon {
        let mut daemon = Daemon(
            self.command(&["serve"])
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let until = Instant::now() + WAIT;
        loop {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "host exited at startup"
            );
            let output = self.command(&["status", "--json"]).output().unwrap();
            if output.status.success() {
                let status: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(status["pid"], daemon.0.id());
                assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));
                assert_eq!(status["home_id"], HOME_ID);
                assert_eq!(status["listen_addr"], self.addr.to_string());
                return daemon;
            }
            assert!(Instant::now() < until, "host startup timed out");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn http(&self, request: &str, headers: &str, body: &str) -> (u16, Option<String>) {
        let mut stream = TcpStream::connect(self.addr).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        write!(
            stream,
            "{request} HTTP/1.1\r\nHost: {0}\r\nOrigin: http://{0}\r\n\
            {headers}\r\nContent-Length: {1}\r\nConnection: close\r\n\r\n{body}",
            self.addr,
            body.len()
        )
        .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        let status = reply.split_whitespace().nth(1).unwrap().parse().unwrap();
        let cookie = reply.lines().find_map(|line| {
            let value = line.strip_prefix("set-cookie: ")?;
            Some(value.split(';').next()?.to_owned())
        });
        (status, cookie)
    }
}

struct Daemon(Child);
impl Daemon {
    fn wait(mut self) {
        let until = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert_eq!(status.code(), Some(0));
                return;
            }
            assert!(Instant::now() < until, "drain timed out");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn private_init_dry_run_and_doctor() {
    let home = Home::new();
    let output = home.command(&["init"]).output().unwrap();
    assert_eq!(output.stderr.len(), 0);
    let summary = success(output);
    assert!(summary.contains("runner_edge_public_key:"));
    let config = home.root.join("config");
    for file in [
        "tokens.toml",
        "cookie.key",
        "runner-edge.key",
        "runner-relay.token",
        "host.toml",
    ] {
        let path = config.join(file);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let secret = fs::read(path).unwrap();
        assert!(
            !summary
                .as_bytes()
                .windows(secret.len())
                .any(|w| w == secret)
        );
        if let Ok(text) = std::str::from_utf8(&secret) {
            assert!(!summary.contains(text.trim()));
        }
    }
    home.fails(&["init"]);
    home.fails(&["status"]);
    let status = home.json(&["status", "--dry-run", "--json"]);
    assert_eq!(status["config"], config.join("host.toml").to_str().unwrap());
    assert_eq!(
        status["state_dir"],
        home.root.join("state").to_str().unwrap()
    );
    assert_eq!(
        status["admin_socket"],
        home.root.join("state/admin.sock").to_str().unwrap()
    );
    assert_eq!(status["listen"], home.addr.to_string());
    assert_eq!(status["web_origin"], format!("http://{}", home.addr));
    let stopped_doctor = home.json(&["doctor", "--json"]);
    assert_eq!(stopped_doctor["host_running"], false);
    assert_eq!(stopped_doctor["ok"], true);
    let stopped_nofile = stopped_doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "nofile")
        .unwrap();
    assert_eq!(stopped_nofile["ok"], true);
    assert!(
        stopped_nofile["detail"]
            .as_str()
            .unwrap()
            .contains("environment hard limit"),
        "{stopped_nofile}"
    );
    let cookie = config.join("cookie.key");
    fs::set_permissions(&cookie, fs::Permissions::from_mode(0o644)).unwrap();
    let failed = home.fails(&["doctor", "--json"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&failed.stdout).unwrap()["ok"],
        false
    );
    fs::set_permissions(&cookie, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(config.join("runner-edge.key"), "malformed").unwrap();
    home.fails(&["doctor"]);
}

#[test]
fn token_output_is_one_time_and_listing_is_metadata_only() {
    let home = Home::new();
    home.run(&["init"]);
    let args = ["token", "add", "--name", "laptop", "--principal", "alice"];
    let output = home.command(&args).output().unwrap();
    let note = String::from_utf8(output.stderr.clone()).unwrap();
    let token = success(output);
    let token = token.trim();
    assert_eq!(token.len(), 43);
    assert!(note.contains("hash") && !note.contains(token));
    home.fails(&args);
    let add = home.run(&[
        "token",
        "add",
        "--name",
        "ops",
        "--principal",
        "operator",
        "--role",
        "owner",
        "--json",
    ]);
    let owner: Value = serde_json::from_str(&add).unwrap();
    let other = owner["token"].as_str().unwrap();
    assert_eq!(add.matches(other).count(), 1);
    let store = fs::read_to_string(home.root.join("config/tokens.toml")).unwrap();
    let list = home.run(&["token", "list", "--json"]);
    let text = home.run(&["token", "list"]);
    for secret in [token, other] {
        assert!(!store.contains(secret) && !list.contains(secret) && !text.contains(secret));
    }
    assert!(store.contains("sha256"));
    let rows: Vec<Value> = serde_json::from_str(&list).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["name"], "laptop");
    assert_eq!(rows[0]["principal"], "alice");
    assert_eq!(rows[0]["role"], "user");
    assert_eq!(rows[1]["role"], "owner");
    for row in rows {
        assert_eq!(row.as_object().unwrap().len(), 4);
        assert!(row["created_at"].is_u64());
    }
    home.run(&["token", "revoke", "laptop"]);
    home.fails(&["token", "revoke", "laptop"]);
    assert!(!home.run(&["token", "list"]).contains("laptop"));
}

fn check_snapshot(output: &str) {
    let path = Path::new(output.trim());
    assert!(path.join("home.sqlite3").is_file());
    for item in fs::read_dir(path).unwrap() {
        let item = item.unwrap();
        assert!(item.file_type().unwrap().is_file());
        assert!(matches!(
            item.file_name().to_str(),
            Some("home.sqlite3" | "settings.json")
        ));
    }
}

#[test]
fn serve_live_tokens_backup_drain_and_restart() {
    let home = Home::new();
    let assets = home.root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("index.html"), "test page").unwrap();
    let init = home.run(&[
        "init",
        "--home-id",
        HOME_ID,
        "--deployment",
        "test",
        "--assets-dir",
        assets.to_str().unwrap(),
    ]);
    assert!(init.contains(&format!("/v1/test/<machine>/{HOME_ID}")));
    let daemon = home.start();
    let live_status = home.json(&["status", "--json"]);
    assert!(
        live_status.get("nofile_soft").is_some(),
        "status must report nofile_soft: {live_status}"
    );
    assert!(
        live_status.get("nofile_hard").is_some(),
        "status must report nofile_hard: {live_status}"
    );
    let running_doctor = home.json(&["doctor", "--json"]);
    assert_eq!(running_doctor["host_running"], true);
    assert_eq!(running_doctor["ok"], true);
    let running_nofile = running_doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "nofile")
        .unwrap();
    assert_eq!(running_nofile["ok"], true);
    assert!(
        running_nofile["detail"]
            .as_str()
            .unwrap()
            .contains("daemon soft limit"),
        "{running_nofile}"
    );
    let token = home.run(&["token", "add", "--name", "live", "--principal", "alice"]);
    let body = serde_json::to_string(token.trim()).unwrap();
    let login = || home.http("POST /auth/login", "Content-Type: application/json", &body);
    let (code, cookie) = login();
    assert_eq!(code, 200);
    let session = format!("Cookie: {}", cookie.unwrap());
    assert_eq!(home.http("GET /index.html", &session, "").0, 200);
    home.run(&["token", "revoke", "live"]);
    assert_eq!(login().0, 401);
    assert_eq!(home.http("GET /index.html", &session, "").0, 403);
    home.fails(&["backup", "--offline"]);
    let dest = home.root.join("snapshots");
    let receipt = home.run(&[
        "backup",
        "--label",
        "online",
        "--dest",
        dest.to_str().unwrap(),
    ]);
    assert!(Path::new(receipt.trim()).starts_with(dest));
    check_snapshot(&receipt);
    assert!(home.run(&["drain", "--timeout", "2"]).contains("2000 ms"));
    daemon.wait();
    drop(HostLock::acquire(&home.root.join("state")).unwrap());
    check_snapshot(&home.run(&["backup", "--offline"]));
    check_snapshot(&home.run(&["backup", "--label", "stopped"]));
    let restarted = home.start();
    assert!(home.run(&["drain", "--cut"]).contains("cut: true"));
    restarted.wait();
}

#[test]
fn init_validates_before_publishing_and_force_preserves_identity() {
    let home = Home::new();
    let path = home.root.join("config/host.toml");
    home.fails(&["init", "--home-id", "not-a-uuid"]);
    assert!(!path.exists());
    let gateway = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", gateway.local_addr().unwrap());
    let socket = home.root.join("state/local.sock");
    home.run(&[
        "init",
        "--home-id",
        HOME_ID,
        "--gateway-url",
        &url,
        "--admin-socket",
        "state/local.sock",
        "--assets-dir",
        "assets",
    ]);
    let config = plakd_native::config::HostConfig::load(&path).unwrap();
    assert_eq!(config.admin_socket, socket);
    assert_eq!(config.assets_dir, Some(home.root.join("assets")));
    assert_eq!(
        config.gateway_url.unwrap().port(),
        gateway.local_addr().unwrap().port()
    );
    let key = fs::read(&config.runner_edge_key_file).unwrap();
    home.fails(&[
        "init",
        "--force",
        "--home-id",
        "00000000-0000-4000-8000-000000000001",
    ]);
    assert!(fs::read_to_string(&path).unwrap().contains(&url));
    home.run(&["init", "--force"]);
    assert!(key == fs::read(config.runner_edge_key_file).unwrap());
    assert_eq!(home.json(&["doctor", "--json"])["home_id"], HOME_ID);
}

#[tokio::test]
async fn revoke_closes_an_admitted_wire_even_with_another_device() {
    let home = Home::new();
    home.run(&["init", "--home-id", HOME_ID]);
    let daemon = home.start();
    let principal = "alice@example.test";
    let settings = json!({
        "revision": 1, "principals": [principal],
        "default_profile": {"root": "coder", "working_set": []}, "profiles": {},
        "templates": {"coder": {
            "account": "openai-api", "model": "gpt-5.4", "composition": "direct",
            "protocol": "auto", "description": "Root", "max_tier": "mutate",
            "tools": [], "spawns": [], "may_adopt": false, "delegation": "explicit",
            "requires_native_mint": false, "show_model": false
        }},
        "prompts": {"variant": "parity"},
        "tools": {"web_search_max_uses": 1, "web_search_allowed_domains": [],
            "web_search_blocked_domains": [], "x_search_allowed_handles": []},
        "subagents": false, "max_model_rounds": 1, "compaction_enabled": false
    });
    let reply = plakd_native::ops::unix_admin_request(
        &home.root.join("state/admin.sock"),
        "PUT",
        "/admin/settings",
        &[("if-match", "\"0\""), ("content-type", "application/json")],
        Some(settings.to_string().as_bytes()),
    )
    .await
    .unwrap();
    assert_eq!(reply.status, 204);
    let add = |name: &str| home.run(&["token", "add", "--name", name, "--principal", principal]);
    let token = add("lost");
    let other = add("other");
    let connect = |bearer: &str| {
        let mut request = format!("ws://{}/wire", home.addr)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("origin", format!("http://{}", home.addr).parse().unwrap());
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", bearer.trim()).parse().unwrap(),
        );
        let stream = TcpStream::connect(home.addr).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let (mut ws, _) = client(request, stream).unwrap();
        let hello = json!({"frame": "hello", "proto": 14, "binary_id": "cli-test", "caps": []});
        ws.send(Message::text(hello.to_string())).unwrap();
        let welcome: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(welcome["frame"], "welcome");
        assert_eq!(
            welcome["binary_id"],
            concat!("plak-host-", env!("CARGO_PKG_VERSION"))
        );
        ws
    };
    let mut wire = connect(&token);
    home.run(&["token", "revoke", "lost"]);
    let Message::Close(Some(frame)) = wire.read().unwrap() else {
        panic!("expected wire close");
    };
    assert_eq!(u16::from(frame.code), 1008);
    connect(&other).close(None).unwrap();
    home.run(&["drain"]);
    daemon.wait();
}

#[test]
fn operator_socket_bind_failure_drains_and_cleanup_preserves_replacement() {
    let home = Home::new();
    home.run(&["init", "--home-id", HOME_ID]);
    let socket = home.root.join("state/admin.sock.t");
    fs::write(&socket, "occupied").unwrap();
    home.fails(&["serve"]);
    assert!(!home.root.join("state/admin.sock").exists());
    assert!(socket.is_file());
    drop(HostLock::acquire(&home.root.join("state")).unwrap());
    fs::remove_file(&socket).unwrap();
    let daemon = home.start();
    home.run(&["token", "add", "--name", "live", "--principal", "alice"]);
    fs::remove_file(&socket).unwrap();
    let _replacement = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    home.run(&["drain"]);
    daemon.wait();
    assert!(socket.exists());
}

#[test]
fn doctor_reports_each_file_failure_once_even_when_metadata_fails() {
    let home = Home::new();
    home.run(&["init"]);
    fs::remove_file(home.root.join("config/tokens.toml")).unwrap();
    let relay = home.root.join("config/runner-relay.token");
    fs::remove_file(&relay).unwrap();
    std::os::unix::fs::symlink(&relay, &relay).unwrap();
    let output = home.fails(&["doctor", "--json"]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], false);
    let checks = report["checks"].as_array().unwrap();
    for name in ["tokens_file", "runner_relay_token_file"] {
        let mut items = checks.iter().filter(|item| item["name"] == name);
        assert_eq!(items.next().unwrap()["ok"], false);
        assert!(items.next().is_none());
    }
    assert!(
        !checks
            .iter()
            .any(|item| item["name"] == "runner_relay_token")
    );
}

#[test]
fn init_auto_uuid_prints_cleanly_in_text_and_json_and_persists() {
    let home = Home::new();
    let report = home.json(&["init", "--deployment", "lab", "--json"]);
    let home_id = report["home_id"].as_str().unwrap();
    assert_eq!(home_id.len(), 36);
    assert_eq!(home_id, home_id.to_ascii_lowercase());
    assert!(
        report["edge_public_key"]
            .as_str()
            .is_some_and(|k| !k.is_empty())
    );
    assert_eq!(report["edge_public_key"], report["runner_edge_public_key"]);
    assert_eq!(
        report["runner_route"],
        format!("/v1/lab/<machine>/{home_id}")
    );
    assert_eq!(home.json(&["doctor", "--json"])["home_id"], home_id);

    // --force without --home-id preserves the auto-generated UUID.
    let forced = home.json(&["init", "--force", "--json"]);
    assert_eq!(forced["home_id"], home_id);

    // Running daemon admits the exact same Home UUID.
    let mut daemon = Daemon(
        home.command(&["serve"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let until = Instant::now() + WAIT;
    loop {
        assert!(daemon.0.try_wait().unwrap().is_none());
        let output = home.command(&["status", "--json"]).output().unwrap();
        if output.status.success() {
            let status: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(status["home_id"], home_id);
            break;
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(30));
    }
    // Refuses overwriting host-managed files or writing inside state_dir via settings init --out.
    for managed in ["config/host.toml", "config/tokens.toml"] {
        let target = home.root.join(managed);
        let before = fs::read(&target).unwrap();
        let err = home.fails(&[
            "settings",
            "init",
            "--principal",
            "alice@example.test",
            "--out",
            target.to_str().unwrap(),
        ]);
        assert!(
            String::from_utf8(err.stderr)
                .unwrap()
                .contains("host-managed")
        );
        assert_eq!(fs::read(&target).unwrap(), before);
    }
    let state_tree = home.root.join("state/trees/evil.sqlite3");
    let state_err = home.fails(&[
        "settings",
        "init",
        "--principal",
        "alice@example.test",
        "--out",
        state_tree.to_str().unwrap(),
    ]);
    assert!(
        String::from_utf8(state_err.stderr)
            .unwrap()
            .contains("state_dir")
    );
    assert!(!state_tree.exists());

    home.run(&["drain", "--cut"]);
    daemon.wait();
}

#[test]
fn token_add_out_writes_0600_suppresses_stdout_and_refuses_symlinks_or_world_dirs() {
    use std::os::unix::fs::symlink;

    let home = Home::new();
    home.run(&["init"]);
    let priv_dir = home.root.join("secrets");
    fs::create_dir(&priv_dir).unwrap();
    fs::set_permissions(&priv_dir, fs::Permissions::from_mode(0o700)).unwrap();

    // 1. Text mode with --out writes 0600 `<token>\n` and suppresses raw token from stdout/stderr.
    let tok_path = priv_dir.join("laptop.token");
    let out = home
        .command(&[
            "token",
            "add",
            "--name",
            "laptop",
            "--principal",
            "alice@example.test",
            "--out",
            tok_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8(out.stderr.clone()).unwrap();
    let stdout = success(out);
    assert_eq!(
        fs::symlink_metadata(&tok_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let raw = fs::read_to_string(&tok_path).unwrap();
    assert!(raw.ends_with('\n'));
    let token = raw.trim();
    assert_eq!(token.len(), 43);
    assert!(!stdout.contains(token));
    assert!(!stderr.contains(token));

    // 2. JSON mode with --out emits metadata + token_file WITHOUT echoing token.
    let tok2_path = priv_dir.join("ops.token");
    let json_out = home.json(&[
        "token",
        "add",
        "--name",
        "ops",
        "--principal",
        "owner@example.test",
        "--role",
        "owner",
        "--out",
        tok2_path.to_str().unwrap(),
        "--json",
    ]);
    let raw2 = fs::read_to_string(&tok2_path).unwrap();
    let token2 = raw2.trim();
    assert_eq!(token2.len(), 43);
    assert!(json_out.get("token").is_none());
    assert_eq!(json_out["name"], "ops");
    assert_eq!(json_out["token_file"], tok2_path.to_str().unwrap());
    assert!(!json_out.to_string().contains(token2));

    // 3. Refuses symlink target and leaves NO orphaned token in tokens.toml.
    let sym = priv_dir.join("symlink.token");
    symlink(&tok_path, &sym).unwrap();
    home.fails(&[
        "token",
        "add",
        "--name",
        "orphan-sym",
        "--principal",
        "alice@example.test",
        "--out",
        sym.to_str().unwrap(),
    ]);
    assert!(!home.run(&["token", "list"]).contains("orphan-sym"));

    // 4. Refuses world-readable parent dir (0755) and leaves no orphaned token.
    let world_dir = home.root.join("world");
    fs::create_dir(&world_dir).unwrap();
    fs::set_permissions(&world_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let bad_path = world_dir.join("leak.token");
    home.fails(&[
        "token",
        "add",
        "--name",
        "orphan-world",
        "--principal",
        "alice@example.test",
        "--out",
        bad_path.to_str().unwrap(),
    ]);
    assert!(!bad_path.exists());
    assert!(!home.run(&["token", "list"]).contains("orphan-world"));

    // 5. Refuses overwriting host-managed files and any path inside state_dir.
    for managed in ["config/tokens.toml", "config/host.toml"] {
        let target = home.root.join(managed);
        let before = fs::read(&target).unwrap();
        let err = home.fails(&[
            "token",
            "add",
            "--name",
            "orphan-managed",
            "--principal",
            "alice@example.test",
            "--out",
            target.to_str().unwrap(),
        ]);
        let stderr = String::from_utf8(err.stderr).unwrap();
        assert!(
            stderr.contains("host-managed"),
            "expected host-managed refusal for {managed}: {stderr}"
        );
        assert_eq!(fs::read(&target).unwrap(), before);
        assert!(!home.run(&["token", "list"]).contains("orphan-managed"));
    }
    let state_wal = home.root.join("state/home.sqlite3-wal");
    let state_err = home.fails(&[
        "token",
        "add",
        "--name",
        "orphan-state",
        "--principal",
        "alice@example.test",
        "--out",
        state_wal.to_str().unwrap(),
    ]);
    assert!(
        String::from_utf8(state_err.stderr)
            .unwrap()
            .contains("state_dir")
    );
    assert!(!state_wal.exists());
    assert!(!home.run(&["token", "list"]).contains("orphan-state"));

    // 6. Rolls back the added token when write_private_file fails after precheck
    // (0500 owner-only dir passes precheck, then refuses temp file creation).
    let ro_dir = home.root.join("ro-secrets");
    fs::create_dir(&ro_dir).unwrap();
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)).unwrap();
    let ro_path = ro_dir.join("rollback.token");
    home.fails(&[
        "token",
        "add",
        "--name",
        "orphan-rollback",
        "--principal",
        "alice@example.test",
        "--out",
        ro_path.to_str().unwrap(),
    ]);
    assert!(!ro_path.exists());
    assert!(!home.run(&["token", "list"]).contains("orphan-rollback"));
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700)).unwrap();
}

/// A running host at revision 1, whose template `old` no session can use, as
/// when a newer host has another table of models. `helper` works and spawns it.
/// Sessions start from `lead` with `working_set`. Answers with its settings and
/// the file to push from.
async fn host_with_an_old_template(working_set: &[&str]) -> (Home, Daemon, Value, PathBuf) {
    let home = Home::new();
    home.run(&["init", "--home-id", HOME_ID]);
    let daemon = home.start();
    let init = ["settings", "init", "--principal", "alice@example.test"];
    let accounts = ["--account", "openai=lead", "--account", "openai=old"];
    let mut settings = home.json(&[&init[..], &accounts].concat());
    settings["templates"]["old"]["model"] = json!("gpt-5.4");
    settings["templates"]["helper"] = settings["templates"]["lead"].clone();
    settings["templates"]["helper"]["spawns"] = json!(["old"]);
    settings["default_profile"]["working_set"] = json!(working_set);
    let reply = plakd_native::ops::unix_admin_request(
        &home.root.join("state/admin.sock"),
        "PUT",
        "/admin/settings",
        &[("if-match", "\"0\""), ("content-type", "application/json")],
        Some(settings.to_string().as_bytes()),
    )
    .await
    .unwrap();
    assert_eq!(reply.status, 204);
    let file = home.root.join("config/settings.json");
    (home, daemon, settings, file)
}

#[tokio::test]
async fn settings_push_refuses_only_the_templates_it_breaks() {
    let (home, daemon, mut settings, file) = host_with_an_old_template(&[]).await;
    let push = ["settings", "push", file.to_str().unwrap()];
    settings["principals"] = json!(["bob@example.test"]);
    fs::write(&file, settings.to_string()).unwrap();
    // Each push that keeps it says so, apart from its result.
    for args in [&push[..], &[&push[..], &["--if-match", "2"]].concat()] {
        let pushed = home.command(args).output().unwrap();
        let warning = String::from_utf8(pushed.stderr.clone()).unwrap();
        assert!(success(pushed).starts_with("pushed settings"));
        assert!(
            warning.contains("template `old`: model is not"),
            "{warning}"
        );
        assert_eq!(warning.lines().count(), 1, "{warning}");
    }

    settings["templates"]["lead"]["model"] = json!("gpt-5.4");
    fs::write(&file, settings.to_string()).unwrap();
    for args in [&push[..], &[&push[..], &["--if-match", "3"]].concat()] {
        let refused = String::from_utf8(home.fails(args).stderr).unwrap();
        assert!(
            refused.contains("template `lead`: model is not"),
            "{refused}"
        );
    }
    assert_eq!(home.json(&["settings", "get", "--json"])["revision"], 3);
    home.run(&["drain", "--cut"]);
    daemon.wait();
}

#[tokio::test]
async fn settings_push_does_not_let_a_profile_reach_a_broken_template() {
    let (home, daemon, settings, file) = host_with_an_old_template(&[]).await;
    // `helper` is only added: that it spawns `old` is in the settings already.
    for (key, value) in [("root", json!("old")), ("working_set", json!(["helper"]))] {
        let mut settings = settings.clone();
        settings["default_profile"][key] = value;
        fs::write(&file, settings.to_string()).unwrap();
        let refused = home.fails(&["settings", "push", file.to_str().unwrap()]);
        let refused = String::from_utf8(refused.stderr).unwrap();
        assert!(
            refused.contains("template `old`: model is not"),
            "{refused}"
        );
    }
    assert_eq!(home.json(&["settings", "get", "--json"])["revision"], 1);
    home.run(&["drain", "--cut"]);
    daemon.wait();
}

/// `settings init` puts every account but the first in the working set, where
/// a model can retire. Sessions still work then, until they start from it.
#[tokio::test]
async fn settings_push_does_not_start_a_profile_from_a_broken_template_it_reaches() {
    let (home, daemon, mut settings, file) = host_with_an_old_template(&["old"]).await;
    let push = ["settings", "push", file.to_str().unwrap()];
    settings["principals"] = json!(["bob@example.test"]);
    fs::write(&file, settings.to_string()).unwrap();
    home.run(&push);
    settings["default_profile"]["root"] = json!("old");
    fs::write(&file, settings.to_string()).unwrap();
    let refused = String::from_utf8(home.fails(&push).stderr).unwrap();
    assert!(
        refused.contains("template `old`: model is not"),
        "{refused}"
    );
    assert_eq!(home.json(&["settings", "get", "--json"])["revision"], 2);
    home.run(&["drain", "--cut"]);
    daemon.wait();
}

/// That someone else changed the settings comes before what is wrong with
/// these: here the other one repaired the template they still have broken.
#[tokio::test]
async fn settings_push_names_a_stale_revision_before_any_fault() {
    let (home, daemon, mut settings, file) = host_with_an_old_template(&[]).await;
    let mut repaired = settings.clone();
    repaired["templates"]["old"] = settings["templates"]["lead"].clone();
    fs::write(&file, repaired.to_string()).unwrap();
    let push = ["settings", "push", file.to_str().unwrap()];
    home.run(&push);
    // The second one the host itself would refuse.
    for max_turns in [json!(null), json!(0)] {
        settings["templates"]["lead"]["max_turns"] = max_turns;
        fs::write(&file, settings.to_string()).unwrap();
        let stale = home.fails(&[&push[..], &["--if-match", "1"]].concat());
        let stale = String::from_utf8(stale.stderr).unwrap();
        assert!(stale.contains("412"), "{stale}");
    }
    assert_eq!(home.json(&["settings", "get", "--json"])["revision"], 2);
    home.run(&["drain", "--cut"]);
    daemon.wait();
}

#[test]
fn settings_init_get_push_and_cas_412() {
    let home = Home::new();
    home.run(&["init", "--home-id", HOME_ID]);
    let daemon = home.start();

    // Fresh Home has revision 0 and null document.
    let initial = home.json(&["settings", "get", "--json"]);
    assert_eq!(initial["revision"], 0);
    assert_eq!(initial["etag"], "\"0\"");
    assert!(initial["document"].is_null());

    // settings init --out writes 0600 valid JSON with requested accounts.
    let out_file = home.root.join("config/settings.json");
    let init_res = home.json(&[
        "settings",
        "init",
        "--principal",
        "alice@example.test",
        "--account",
        "openai=lead",
        "--account",
        "anthropic=reviewer",
        "--out",
        out_file.to_str().unwrap(),
        "--push",
        "--json",
    ]);
    assert_eq!(init_res["revision"], 1);
    assert_eq!(init_res["etag"], "\"1\"");
    assert_eq!(
        fs::symlink_metadata(&out_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let got = home.json(&["settings", "get", "--json"]);
    assert_eq!(got["revision"], 1);
    assert_eq!(got["document"]["principals"], json!(["alice@example.test"]));
    assert_eq!(
        got["document"]["templates"]["reviewer"]["account"],
        "anthropic"
    );

    // settings push <file> without --if-match auto-reads current ETag and advances to rev 2.
    let mut doc = got["document"].clone();
    // It fits the limit, but not with the indentation settings get prints.
    let principals = (0..4_000).map(|n| format!("{n:0>232}@example.test"));
    doc["principals"] = principals.collect();
    assert!(serde_json::to_string_pretty(&doc).unwrap().len() > 1_000_000);
    fs::write(&out_file, doc.to_string()).unwrap();
    let pushed = home.json(&["settings", "push", out_file.to_str().unwrap(), "--json"]);
    assert_eq!(pushed["revision"], 2);
    assert_eq!(pushed["etag"], "\"2\"");

    // settings push - reads from stdin what settings get prints, and advances to rev 3.
    let printed = home.run(&["settings", "get"]);
    let mut child = home
        .command(&["settings", "push", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(printed.as_bytes())
        .unwrap();
    let stdin_out = success(child.wait_with_output().unwrap());
    let stdin_json: Value = serde_json::from_str(&stdin_out).unwrap();
    assert_eq!(stdin_json["revision"], 3);

    // Explicit stale --if-match fails cleanly with CAS 412.
    let conflict = home.fails(&[
        "settings",
        "push",
        out_file.to_str().unwrap(),
        "--if-match",
        "1",
    ]);
    let err_text = String::from_utf8(conflict.stderr).unwrap();
    assert!(
        err_text.contains("412"),
        "expected 412 conflict: {err_text}"
    );

    // Refuses overwriting host-managed files or writing inside state_dir via settings init --out.
    for managed in ["config/host.toml", "config/tokens.toml"] {
        let target = home.root.join(managed);
        let before = fs::read(&target).unwrap();
        let err = home.fails(&[
            "settings",
            "init",
            "--principal",
            "alice@example.test",
            "--out",
            target.to_str().unwrap(),
        ]);
        assert!(
            String::from_utf8(err.stderr)
                .unwrap()
                .contains("host-managed")
        );
        assert_eq!(fs::read(&target).unwrap(), before);
    }
    let state_tree = home.root.join("state/trees/evil.sqlite3");
    let state_err = home.fails(&[
        "settings",
        "init",
        "--principal",
        "alice@example.test",
        "--out",
        state_tree.to_str().unwrap(),
    ]);
    assert!(
        String::from_utf8(state_err.stderr)
            .unwrap()
            .contains("state_dir")
    );
    assert!(!state_tree.exists());

    home.run(&["drain", "--cut"]);
    daemon.wait();
}

#[test]
fn restore_refuses_running_corrupt_tainted_and_recovers_on_restart() {
    let home = Home::new();
    home.run(&["init", "--home-id", HOME_ID]);
    let daemon = home.start();

    // Push rev 1 (alice) and take backup snap1.
    home.run(&[
        "settings",
        "init",
        "--principal",
        "alice@example.test",
        "--push",
    ]);
    let snap1 = PathBuf::from(home.run(&["backup", "--label", "rev1"]).trim());

    // Advance to rev 2 (bob).
    let v2 = home.run(&["settings", "init", "--principal", "bob@example.test"]);
    let v2_path = home.root.join("config/v2.json");
    fs::write(&v2_path, v2).unwrap();
    home.run(&["settings", "push", v2_path.to_str().unwrap()]);
    assert_eq!(home.json(&["settings", "get", "--json"])["revision"], 2);

    // Restore refuses while the host is running.
    home.fails(&["restore", snap1.to_str().unwrap()]);

    // Drain cleanly.
    home.run(&["drain", "--cut"]);
    daemon.wait();

    // Plant runners.toml and stale WAL file; restore preserves runners.toml and backups/ and clears WAL.
    let runners_toml = home.root.join("state/runners.toml");
    fs::write(&runners_toml, "version = 1\n").unwrap();
    fs::set_permissions(&runners_toml, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(home.root.join("state/home.sqlite3-wal"), b"stale").unwrap();

    // Corrupt and secret-tainted snapshots (with valid 0700/0600 modes) are refused before mutating live state.
    let corrupt = home.root.join("corrupt-snap");
    fs::create_dir(&corrupt).unwrap();
    fs::set_permissions(&corrupt, fs::Permissions::from_mode(0o700)).unwrap();
    let corrupt_db = corrupt.join("home.sqlite3");
    fs::write(&corrupt_db, vec![0xaa_u8; 4096]).unwrap();
    fs::set_permissions(&corrupt_db, fs::Permissions::from_mode(0o600)).unwrap();
    let corrupt_err = home.fails(&["restore", corrupt.to_str().unwrap()]);
    let corrupt_msg = String::from_utf8(corrupt_err.stderr).unwrap();
    assert!(
        corrupt_msg.contains("integrity"),
        "expected integrity failure, got: {corrupt_msg}"
    );

    let tainted = home.root.join("tainted-snap");
    fs::create_dir(&tainted).unwrap();
    fs::set_permissions(&tainted, fs::Permissions::from_mode(0o700)).unwrap();
    let tainted_db = tainted.join("home.sqlite3");
    fs::copy(snap1.join("home.sqlite3"), &tainted_db).unwrap();
    fs::set_permissions(&tainted_db, fs::Permissions::from_mode(0o600)).unwrap();
    let tainted_secret = tainted.join("tokens.toml");
    fs::write(&tainted_secret, b"version = 1\n").unwrap();
    fs::set_permissions(&tainted_secret, fs::Permissions::from_mode(0o600)).unwrap();
    let tainted_err = home.fails(&["restore", tainted.to_str().unwrap()]);
    let tainted_msg = String::from_utf8(tainted_err.stderr).unwrap();
    assert!(
        tainted_msg.contains("forbidden"),
        "expected forbidden secret failure, got: {tainted_msg}"
    );

    // Valid restore succeeds.
    let restored = home.json(&["restore", snap1.to_str().unwrap(), "--json"]);
    assert_eq!(restored["home_id"], HOME_ID);
    assert!(restored["databases_restored"].as_u64().unwrap() >= 1);
    assert!(runners_toml.is_file());
    assert!(snap1.is_dir());
    assert!(!home.root.join("state/home.sqlite3-wal").exists());

    // Restart daemon and confirm rev 1 (alice) recovered cleanly.
    let restarted = home.start();
    let recovered = home.json(&["settings", "get", "--json"]);
    assert_eq!(recovered["revision"], 1);
    assert_eq!(
        recovered["document"]["principals"],
        json!(["alice@example.test"])
    );
    home.run(&["drain", "--cut"]);
    restarted.wait();
}

#[test]
fn runner_invite_leaks_zero_secrets_and_readonly_host_toml_enforces_static_precedence() {
    let home = Home::new();
    home.run(&["init", "--home-id", HOME_ID, "--deployment", "prod"]);

    // Verify `runner invite` outputs non-secret metadata without leaking secret files.
    let invite_text = home.run(&["runner", "invite", "workbox", "--deployment", "prod"]);
    let invite_json = home.json(&[
        "runner",
        "invite",
        "workbox",
        "--deployment",
        "prod",
        "--json",
    ]);
    assert_eq!(invite_json["name"], "workbox");
    assert_eq!(invite_json["home_id"], HOME_ID);
    assert_eq!(invite_json["deployment"], "prod");
    assert!(
        invite_json["relay_url_template"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/v1/prod/{{fingerprint}}/{HOME_ID}"))
    );
    assert!(
        invite_json["command"]
            .as_str()
            .unwrap()
            .contains("plak-runner init-edge")
    );
    for secret_name in [
        "runner-relay.token",
        "runner-edge.key",
        "cookie.key",
        "tokens.toml",
    ] {
        let secret_bytes = fs::read(home.root.join("config").join(secret_name)).unwrap();
        if let Ok(secret_text) = std::str::from_utf8(&secret_bytes) {
            let trimmed = secret_text.trim();
            if !trimmed.is_empty() {
                assert!(!invite_text.contains(trimmed), "leaked {secret_name}");
                assert!(
                    !invite_json.to_string().contains(trimmed),
                    "leaked {secret_name} in JSON"
                );
            }
        }
    }

    // Add a static runner to host.toml and make host.toml read-only (0444).
    let pub_key = invite_json["host_public_key"].as_str().unwrap();
    let fp = "a".repeat(64);
    let host_toml_path = home.root.join("config/host.toml");
    let host_toml = format!(
        "{}\n[runners.staticbox]\nrelay = \"ws://{}/v1/prod/{fp}/{HOME_ID}\"\nrunner_key = \"{pub_key}\"\nrunner_id = \"r-static\"\nmachine_id = \"m-static\"\n",
        fs::read_to_string(&host_toml_path).unwrap(),
        home.addr
    );
    fs::write(&host_toml_path, host_toml).unwrap();
    fs::set_permissions(&host_toml_path, fs::Permissions::from_mode(0o444)).unwrap();

    // Seed a dynamic runner in state/runners.toml (0600).
    let runners_path = home.root.join("state/runners.toml");
    fs::write(
        &runners_path,
        format!(
            r#"version = 1

[runners.dynbox]
relay = "ws://{}/v1/prod/{fp}/{HOME_ID}"
runner_key = "{pub_key}"
runner_id = "r-dyn"
machine_id = "m-dyn"
"#,
            home.addr
        ),
    )
    .unwrap();
    fs::set_permissions(&runners_path, fs::Permissions::from_mode(0o600)).unwrap();

    // Start daemon against read-only host.toml.
    let daemon = home.start();

    let listed = home.json(&["runner", "list", "--json"]);
    assert_eq!(listed["host_running"], true);
    let rows = listed["runners"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let dyn_row = rows.iter().find(|r| r["name"] == "dynbox").unwrap();
    let static_row = rows.iter().find(|r| r["name"] == "staticbox").unwrap();
    assert_eq!(dyn_row["source"], "dynamic");
    assert_eq!(static_row["source"], "static");

    // Static runner refuses both `runner pair` and `runner rm`.
    let rm_static = home.fails(&["runner", "rm", "staticbox"]);
    assert!(
        String::from_utf8(rm_static.stderr)
            .unwrap()
            .contains("host.toml")
    );
    let pair_static = home.fails(&[
        "runner",
        "pair",
        "staticbox",
        "--relay",
        &format!("ws://{}/v1/prod/{fp}/{HOME_ID}", home.addr),
        "--runner-key",
        pub_key,
    ]);
    assert!(
        String::from_utf8(pair_static.stderr)
            .unwrap()
            .contains("host.toml")
    );

    // Dynamic runner removal works live without restarting the host.
    let rm_dyn = home.json(&["runner", "rm", "dynbox", "--json"]);
    assert_eq!(rm_dyn["removed"], true);
    let listed_after = home.json(&["runner", "list", "--json"]);
    let rows_after = listed_after["runners"].as_array().unwrap();
    assert_eq!(rows_after.len(), 1);
    assert_eq!(rows_after[0]["name"], "staticbox");

    // Restore writable host.toml before TempDir cleanup.
    fs::set_permissions(&host_toml_path, fs::Permissions::from_mode(0o600)).unwrap();
    // Refuses overwriting host-managed files or writing inside state_dir via settings init --out.
    for managed in ["config/host.toml", "config/tokens.toml"] {
        let target = home.root.join(managed);
        let before = fs::read(&target).unwrap();
        let err = home.fails(&[
            "settings",
            "init",
            "--principal",
            "alice@example.test",
            "--out",
            target.to_str().unwrap(),
        ]);
        assert!(
            String::from_utf8(err.stderr)
                .unwrap()
                .contains("host-managed")
        );
        assert_eq!(fs::read(&target).unwrap(), before);
    }
    let state_tree = home.root.join("state/trees/evil.sqlite3");
    let state_err = home.fails(&[
        "settings",
        "init",
        "--principal",
        "alice@example.test",
        "--out",
        state_tree.to_str().unwrap(),
    ]);
    assert!(
        String::from_utf8(state_err.stderr)
            .unwrap()
            .contains("state_dir")
    );
    assert!(!state_tree.exists());

    home.run(&["drain", "--cut"]);
    daemon.wait();
}

#[test]
fn settings_push_preserve_principals_updates_config_and_enforces_cas() {
    let home = Home::new();
    home.run(&["init", "--home-id", HOME_ID]);
    let daemon = home.start();

    let incoming_file = home.root.join("incoming.json");
    let source_doc = home.run(&[
        "settings",
        "init",
        "--principal",
        "alice@source.test",
        "--account",
        "openai=lead",
        "--account",
        "anthropic=reviewer",
    ]);
    let mut source_val: Value = serde_json::from_str(&source_doc).unwrap();
    source_val["max_model_rounds"] = json!(42);
    fs::write(
        &incoming_file,
        serde_json::to_string_pretty(&source_val).unwrap(),
    )
    .unwrap();

    // Fresh host (rev 0, null settings) refuses --preserve-principals cleanly.
    let fresh_err = home.fails(&[
        "settings",
        "push",
        incoming_file.to_str().unwrap(),
        "--preserve-principals",
    ]);
    let fresh_msg = String::from_utf8(fresh_err.stderr).unwrap();
    assert!(
        fresh_msg.contains("no settings yet"),
        "expected fresh-host refusal, got: {fresh_msg}"
    );

    // Initialize target host with its own principals and single account.
    home.run(&[
        "settings",
        "init",
        "--principal",
        "bob@target.test",
        "--principal",
        "carol@target.test",
        "--account",
        "openai=lead",
        "--push",
    ]);
    let before = home.json(&["settings", "get", "--json"]);
    assert_eq!(before["revision"], 1);
    assert!(before["document"]["templates"].get("reviewer").is_none());

    // Push incoming source settings with --preserve-principals: keeps target principals,
    // updates templates and settings fields.
    let pushed = home.json(&[
        "settings",
        "push",
        incoming_file.to_str().unwrap(),
        "--preserve-principals",
        "--json",
    ]);
    assert_eq!(pushed["revision"], 2);
    assert_eq!(pushed["etag"], "\"2\"");

    let after = home.json(&["settings", "get", "--json"]);
    assert_eq!(after["revision"], 2);
    assert_eq!(
        after["document"]["principals"],
        json!(["bob@target.test", "carol@target.test"])
    );
    assert_eq!(
        after["document"]["templates"]["reviewer"]["account"],
        "anthropic"
    );
    assert_eq!(after["document"]["max_model_rounds"], 42);

    // Explicit stale --if-match with --preserve-principals fails with 412 conflict.
    let stale = home.fails(&[
        "settings",
        "push",
        incoming_file.to_str().unwrap(),
        "--preserve-principals",
        "--if-match",
        "1",
    ]);
    let stale_msg = String::from_utf8(stale.stderr).unwrap();
    assert!(
        stale_msg.contains("412"),
        "expected 412 conflict: {stale_msg}"
    );

    // Wrapper envelope is refused cleanly.
    let bad_env = home.root.join("envelope.json");
    fs::write(
        &bad_env,
        json!({"revision": "2", "document": source_val}).to_string(),
    )
    .unwrap();
    let env_err = home.fails(&[
        "settings",
        "push",
        bad_env.to_str().unwrap(),
        "--preserve-principals",
    ]);
    let env_msg = String::from_utf8(env_err.stderr).unwrap();
    assert!(
        env_msg.contains("envelope"),
        "expected envelope refusal, got: {env_msg}"
    );

    home.run(&["drain", "--cut"]);
    daemon.wait();
}
