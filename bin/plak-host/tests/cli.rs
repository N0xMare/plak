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
    assert_eq!(home.json(&["doctor", "--json"])["host_running"], false);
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
    assert_eq!(home.json(&["doctor", "--json"])["host_running"], true);
    let token = home.run(&["token", "add", "--name", "live", "--principal", "alice"]);
    let body = serde_json::to_string(token.trim()).unwrap();
    let login = || home.http("POST /auth/login", "Content-Type: application/json", &body);
    let (code, cookie) = login();
    assert_eq!(code, 200);
    let session = format!("Cookie: {}", cookie.unwrap());
    assert_eq!(home.http("GET /", &session, "").0, 200);
    home.run(&["token", "revoke", "live"]);
    assert_eq!(login().0, 401);
    assert_eq!(home.http("GET /", &session, "").0, 403);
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
