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

fn accept_http(listener: &TcpListener) -> (std::net::TcpStream, String, String, Vec<u8>) {
    let wait = Duration::from_secs(10);
    let deadline = Instant::now() + wait;
    listener.set_nonblocking(true).unwrap();
    let stream = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("waiting for request: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(wait)).unwrap();
    let mut reader = BufReader::new(&stream);
    let mut req_line = String::new();
    reader.read_line(&mut req_line).unwrap();
    let mut headers = String::new();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
        headers.push_str(&line);
    }
    let mut body = vec![0; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    (stream, req_line, headers, body)
}

fn respond_http(stream: &mut std::net::TcpStream, status: u16, etag: Option<&str>, body: &str) {
    let etag_hdr = etag.map_or_else(String::new, |t| format!("ETag: {t}\r\n"));
    write!(
        stream,
        "HTTP/1.1 {status} Test\r\n{etag_hdr}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

#[test]
fn preserve_principals_and_adopt_cli_commands() {
    let temp = TempDir::new();
    let root = &temp.0;
    fs::create_dir(root.join("sessions")).unwrap();
    let incoming_settings = r#"{"principals":["alice@source.test"],"profiles":{"main":{"root":"lead"}},"prompts":{"system":"new prompt"},"revision":1}"#;
    let sha_settings = "86eb9f120df60eeeb398c16d102cae24a78ac6c9af303084e955b9e1b3e6f953";
    let manifest = json!({
        "version": 1,
        "exported_at": 1,
        "host_url": "https://source.invalid",
        "settings_present": true,
        "settings_etag": "\"3\"",
        "settings_sha256": sha_settings,
        "sessions": [{
            "id": "abc",
            "archived": false,
            "title": null,
            "sha256": "4899ca7147f0e6d9011790d1583a6932561cd1fa3518434c2409fe852a5995cc"
        }],
        "skipped_busy": []
    });
    fs::write(root.join("manifest.json"), manifest.to_string()).unwrap();
    fs::write(root.join("settings.json"), incoming_settings).unwrap();
    let session_file = root.join("sessions/abc.json");
    fs::write(&session_file, SESSION).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let owner = root.join("admin");
    let bearer = root.join("bearer");
    fs::write(&owner, MARKER).unwrap();
    fs::write(&bearer, "offline-user-fixture").unwrap();
    fs::set_permissions(&owner, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&bearer, fs::Permissions::from_mode(0o600)).unwrap();
    let config = root.join("config.toml");
    fs::write(
        &config,
        format!(
            "default='target'\n[hosts.target]\nurl='http://{}'\nbearer_file={bearer:?}\nadmin_file={owner:?}\n",
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_plak"))
            .env("PLAK_CONFIG", &config)
            .args(args)
            .output()
            .unwrap()
    };

    // --skip-settings conflicts with --preserve-principals.
    let conflict = run(&[
        "import-all",
        root.to_str().unwrap(),
        "--skip-settings",
        "--preserve-principals",
    ]);
    assert_eq!(conflict.status.code(), Some(2));

    // --dry-run records preserve_principals and adopt, compatible with --overwrite-settings.
    let plan_out = run(&[
        "import-all",
        root.to_str().unwrap(),
        "--overwrite-settings",
        "--preserve-principals",
        "--adopt",
        "--dry-run",
        "--json",
    ]);
    assert!(plan_out.status.success());
    let plan: Value = serde_json::from_slice(&plan_out.stdout).unwrap();
    assert_eq!(plan["preserve_principals"], true);
    assert_eq!(plan["overwrite_settings"], true);
    assert_eq!(plan["adopt"], true);

    // 1. `plak import --adopt` hits POST /admin/import/adopt.
    let listener_clone = listener.try_clone().unwrap();
    let server = std::thread::spawn(move || {
        let (mut s, req_line, _, body) = accept_http(&listener_clone);
        assert_eq!(req_line, "POST /admin/import/adopt HTTP/1.1\r\n");
        assert_eq!(body, SESSION.as_bytes());
        respond_http(
            &mut s,
            200,
            None,
            r#"{"kind":"created","session":"adopted-1","tree_id":"tree-1"}"#,
        );
    });
    let out = run(&[
        "import",
        session_file.to_str().unwrap(),
        "--adopt",
        "--json",
    ]);
    server.join().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let imported: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(imported["session"], "adopted-1");

    // 2. `plak import-all --preserve-principals --adopt` preserves target principals & adopts.
    let target_settings = json!({
        "revision": 1,
        "principals": ["bob@target.test"],
        "profiles": {"old": {}},
        "prompts": {"system": "old prompt"}
    })
    .to_string();
    let listener_clone = listener.try_clone().unwrap();
    let server = std::thread::spawn(move || {
        let (mut s, req_line, _, _) = accept_http(&listener_clone);
        assert_eq!(req_line, "GET /admin/settings HTTP/1.1\r\n");
        respond_http(&mut s, 200, Some("\"5\""), &target_settings);

        let (mut s, req_line, headers, body) = accept_http(&listener_clone);
        assert_eq!(req_line, "PUT /admin/settings HTTP/1.1\r\n");
        assert!(headers.to_ascii_lowercase().contains("if-match: \"5\""));
        let sent: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(sent["principals"], json!(["bob@target.test"]));
        assert_eq!(sent["prompts"]["system"], "new prompt");
        respond_http(&mut s, 204, Some("\"6\""), "");

        let (mut s, req_line, _, body) = accept_http(&listener_clone);
        assert_eq!(req_line, "POST /admin/import/adopt HTTP/1.1\r\n");
        assert_eq!(body, SESSION.as_bytes());
        respond_http(
            &mut s,
            200,
            None,
            r#"{"kind":"created","session":"adopted-2","tree_id":"tree-2"}"#,
        );
    });
    let out = run(&[
        "import-all",
        root.to_str().unwrap(),
        "--preserve-principals",
        "--adopt",
        "--json",
    ]);
    server.join().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let imported: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(imported["settings_pushed"], true);
    assert_eq!(imported["results"][0]["session"], "adopted-2");

    // 3. `plak settings put` (and `push` alias) with `--preserve-principals`:
    //    accepts envelope and raw document, preserves target principals, handles 412 & fresh host & bad envelope.
    let envelope_file = root.join("settings-env.json");
    fs::write(
        &envelope_file,
        json!({
            "revision": "99",
            "document": {
                "revision": 1,
                "principals": ["alice@source.test"],
                "profiles": {"main": {"root": "lead"}},
                "prompts": {"system": "via-put"}
            }
        })
        .to_string(),
    )
    .unwrap();
    let bad_envelope = root.join("bad-env.json");
    fs::write(
        &bad_envelope,
        json!({"revision": "1", "document": {}, "extra": true}).to_string(),
    )
    .unwrap();
    let bad = run(&[
        "settings",
        "put",
        bad_envelope.to_str().unwrap(),
        "--preserve-principals",
    ]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("envelope"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );

    let api_target = json!({
        "revision": "8",
        "document": {
            "revision": 1,
            "principals": ["bob@target.test"],
            "profiles": {"old": {}},
            "prompts": {"system": "old"}
        }
    })
    .to_string();
    let api_empty = json!({"revision": "0", "document": null}).to_string();

    // Success via `settings push` alias + envelope input.
    let listener_clone = listener.try_clone().unwrap();
    let api_target_1 = api_target.clone();
    let server = std::thread::spawn(move || {
        let (mut s, req_line, _, _) = accept_http(&listener_clone);
        assert_eq!(req_line, "GET /api/settings HTTP/1.1\r\n");
        respond_http(&mut s, 200, Some("\"8\""), &api_target_1);

        let (mut s, req_line, headers, body) = accept_http(&listener_clone);
        assert_eq!(req_line, "PUT /api/settings HTTP/1.1\r\n");
        assert!(headers.to_ascii_lowercase().contains("if-match: \"8\""));
        let sent: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(sent["principals"], json!(["bob@target.test"]));
        assert_eq!(sent["prompts"]["system"], "via-put");
        respond_http(
            &mut s,
            200,
            Some("\"9\""),
            r#"{"revision":"9","document":{}}"#,
        );
    });
    let out = run(&[
        "settings",
        "push",
        envelope_file.to_str().unwrap(),
        "--preserve-principals",
        "--json",
    ]);
    server.join().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pushed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pushed["revision"], "9");

    // 412 conflict on concurrent write.
    let listener_clone = listener.try_clone().unwrap();
    let server = std::thread::spawn(move || {
        let (mut s, req_line, _, _) = accept_http(&listener_clone);
        assert_eq!(req_line, "GET /api/settings HTTP/1.1\r\n");
        respond_http(&mut s, 200, Some("\"8\""), &api_target);

        let (mut s, req_line, _, _) = accept_http(&listener_clone);
        assert_eq!(req_line, "PUT /api/settings HTTP/1.1\r\n");
        respond_http(&mut s, 412, None, "");
    });
    let conflict = run(&[
        "settings",
        "put",
        envelope_file.to_str().unwrap(),
        "--preserve-principals",
    ]);
    server.join().unwrap();
    assert_eq!(conflict.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("412"),
        "{}",
        String::from_utf8_lossy(&conflict.stderr)
    );

    // Fresh host with null document refuses cleanly without issuing PUT.
    let listener_clone = listener.try_clone().unwrap();
    let server = std::thread::spawn(move || {
        let (mut s, req_line, _, _) = accept_http(&listener_clone);
        assert_eq!(req_line, "GET /api/settings HTTP/1.1\r\n");
        respond_http(&mut s, 200, Some("\"0\""), &api_empty);
    });
    let fresh = run(&[
        "settings",
        "put",
        envelope_file.to_str().unwrap(),
        "--preserve-principals",
    ]);
    server.join().unwrap();
    assert_eq!(fresh.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&fresh.stderr).contains("no settings yet"),
        "{}",
        String::from_utf8_lossy(&fresh.stderr)
    );
}
