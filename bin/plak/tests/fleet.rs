//! The offline plan must work without credentials, and a skip-settings
//! restore must send nothing except the admitted session.
#![allow(clippy::unwrap_used, reason = "integration tests")]
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const SESSION: &str = r#"{"format":"plak-session-export","version":16,"kind":"portable_session"}"#;
const SETTINGS: &str = r#"{"revision":1}"#;
const MARKER: &str = "offline-owner-fixture";

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn verified_plan_and_skip_settings_import() {
    let temp = TempDir::new();
    let root = &temp.0;
    fs::create_dir(root.join("sessions")).unwrap();
    let manifest = json!({"version":1,"exported_at":1,"host_url":"https://source.invalid",
        "settings_present":true,"settings_etag":"\"3\"",
        "settings_sha256":"d8560b7658c792bdded69837b055e2ed54708be6123b7bb4cc9fadf261ea091f",
        "sessions":[{"id":"abc","archived":false,"title":null,
        "sha256":"4899ca7147f0e6d9011790d1583a6932561cd1fa3518434c2409fe852a5995cc"}],
        "skipped_busy":["busy"]});
    fs::write(root.join("manifest.json"), manifest.to_string()).unwrap();
    let settings = root.join("settings.json");
    let session = root.join("sessions/abc.json");
    fs::write(&settings, SETTINGS).unwrap();
    fs::write(&session, SESSION).unwrap();
    let config = root.join("config.toml");
    let run = |args: &[&str], success: bool| -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_plak"))
            .env("PLAK_CONFIG", &config)
            .arg("import-all")
            .arg(root)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        for stream in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(stream).contains(MARKER));
        }
        assert_eq!(
            output.status.success(),
            success,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let plan = run(&["--dry-run"], true);
    assert_eq!(plan["sessions"], 1);
    assert_eq!(plan["push_settings"], true);
    assert_eq!(
        run(&["--skip-settings", "--dry-run"], true)["push_settings"],
        false
    );
    for (path, data) in [(&settings, SETTINGS), (&session, SESSION)] {
        fs::write(path, "tampered").unwrap();
        let error = run(&["--skip-settings"], false);
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("checksum mismatch")
        );
        fs::write(path, data).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let owner = root.join("admin");
    fs::write(&owner, MARKER).unwrap();
    fs::set_permissions(&owner, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(
        &config,
        format!(
            "default='target'\n[hosts.target]\nurl='http://{}'\nadmin_file={owner:?}\n",
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let server = std::thread::spawn(move || {
        let wait = Duration::from_secs(10);
        let deadline = Instant::now() + wait;
        listener.set_nonblocking(true).unwrap();
        let mut stream = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("waiting for import: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(wait)).unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "POST /admin/import HTTP/1.1\r\n");
        while line != "\r\n" {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
        }
        let mut body = vec![0; SESSION.len()];
        reader.read_exact(&mut body).unwrap();
        assert_eq!(body, SESSION.as_bytes());
        let response = r#"{"kind":"created","session":"new","tree_id":"tree"}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
    });
    let result = run(&["--skip-settings"], true);
    server.join().unwrap();
    assert_eq!(result["settings_pushed"], false);
    assert_eq!(result["results"][0]["tree_id"], "tree");
}
