//! Exercise the actual Wire 14 and admin clients against offline peers.
#![allow(clippy::unwrap_used, reason = "test assertions")]
use futures_util::{SinkExt as _, StreamExt as _};
use plak_client::{
    Connection, Host,
    config::HostConfig,
    fleet::{Archive, export_all},
};
use plakd_wire_types::{session_export::VERSION, v14::LiveWork};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

const OWNER: &str = "fixture-owner-marker";
const SETTINGS: &str = r#"{"profiles":{"main":{}}}"#;
fn mode(path: &Path) -> u32 {
    path.metadata().unwrap().permissions().mode() & 0o777
}
fn host(root: &Path, listener: &TcpListener) -> Host {
    let path = root.join("owner");
    fs::write(&path, OWNER).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    Host::new(
        "local".into(),
        HostConfig {
            url: format!("http://{}", listener.local_addr().unwrap()),
            admin_file: Some(path),
            ..HostConfig::default()
        },
    )
    .unwrap()
}
fn row(session: &str, activity: &str, archived: bool) -> Value {
    json!({"session":session,"node":{"tree_id":"tree","agent_id":"agent"},"title":session,
        "workspace":"/work","runner":{"name":"runner","runner_id":"machine"},
        "runner_status":{"status":"unknown"},"attention":[],"cost_root":{"status":"unknown"},
        "cost_tree":{"cost":{"status":"unknown"},"complete":false},"activity_seq":1,
        "archived":archived,"superseded_by":null,"differences":[],"created_at":1,"updated_at":2,
        "residency":"dormant","activity":activity,"live_work":LiveWork::default(),"environment":"host"})
}
/// Every row is listed with a title; the user gave only `z` one.
fn export(id: &str) -> String {
    let mut document = json!({"format":"plak-session-export","kind":"portable_session",
        "version":VERSION,"session":id});
    if id == "z" {
        document["title"] = json!("z");
    }
    document.to_string()
}
type Socket = WebSocketStream<TcpStream>;
async fn receive(socket: &mut Socket) -> Value {
    serde_json::from_slice(&socket.next().await.unwrap().unwrap().into_data()).unwrap()
}
async fn wire(listener: &TcpListener) -> Socket {
    let mut socket = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap();
    assert_eq!(receive(&mut socket).await["proto"], 14);
    socket.send(Message::text(json!({"frame":"welcome","proto":14,"binary_id":"test","extension":null,"host_generation":1,"state_key":"test","caps":[]}).to_string())).await.unwrap();
    socket
}
async fn answer(socket: &mut Socket, expected: &str, body: Value) -> Value {
    let request = receive(socket).await;
    assert_eq!(request["op"]["op"], expected);
    socket
        .send(Message::text(
            json!({"frame":"response","id":request["id"],"outcome":{"ok":body}}).to_string(),
        ))
        .await
        .unwrap();
    request["op"].clone()
}
async fn http(listener: &TcpListener, route: &str, payload: &str, status: u16, reply: &str) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        bytes.push(stream.read_u8().await.unwrap());
    }
    let headers = String::from_utf8(bytes).unwrap();
    assert!(headers.starts_with(&format!("{route} HTTP/1.1")));
    assert!(!headers.contains("origin:"));
    assert!(headers.contains(&format!("authorization: Bearer {OWNER}")));
    if route.starts_with("PUT") {
        assert!(headers.contains("if-match: \"7\""));
    }
    let mut sent = vec![0; payload.len()];
    stream.read_exact(&mut sent).await.unwrap();
    assert_eq!(sent, payload.as_bytes());
    let response = format!(
        "HTTP/1.1 {status} Test\r\nETag: \"7\"\r\nContent-Length: {}\r\n\r\n{reply}",
        reply.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

async fn serve(listener: &TcpListener) {
    let mut socket = wire(listener).await;
    for _ in 0..2 {
        http(listener, "GET /admin/settings", "", 200, SETTINGS).await;
        let rows = [
            row("z", "idle", true),
            row("b", "busy", false),
            row("a", "idle", false),
            row("c", "busy", false),
            row("race", "idle", false),
        ];
        let op = answer(
            &mut socket,
            "list_sessions",
            json!({"answer":"sessions","rows":rows}),
        )
        .await;
        assert_eq!(op["include_archived"], true);
    }
    http(
        listener,
        "GET /admin/sessions/a/export",
        "",
        200,
        &export("a"),
    )
    .await;
    http(listener, "GET /admin/sessions/race/export", "", 409, "{}").await;
    http(
        listener,
        "GET /admin/sessions/z/export",
        "",
        200,
        &export("z"),
    )
    .await;
    http(listener, "GET /admin/settings", "", 200, SETTINGS).await;
    for status in [412, 400] {
        http(listener, "GET /admin/settings", "", 200, SETTINGS).await;
        http(listener, "PUT /admin/settings", SETTINGS, status, OWNER).await;
    }
    http(listener, "GET /admin/settings", "", 200, SETTINGS).await;
    http(listener, "PUT /admin/settings", SETTINGS, 204, "").await;
    http(
        listener,
        "POST /admin/import",
        &export("a"),
        202,
        r#"{"kind":"pending","tree_id":"tree-a"}"#,
    )
    .await;
    http(
        listener,
        "POST /admin/import",
        &export("z"),
        200,
        r#"{"kind":"created","session":"new-z","tree_id":"tree-z"}"#,
    )
    .await;
    let rename = answer(
        &mut socket,
        "rename_session",
        json!({"answer":"renamed","session":"new-z","title":"z"}),
    )
    .await;
    assert_eq!(rename["title"], "z");
    let archive = answer(
        &mut socket,
        "archive_session",
        json!({"answer":"archive_updated","session":"new-z","archived":true}),
    )
    .await;
    assert_eq!(archive["session"], "new-z");
    assert_eq!(archive["archived"], true);
}

#[tokio::test]
async fn fleet_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("archive");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = host(temp.path(), &listener);
    let client = async {
        let mut connection = Connection::open(&host, "fixture").await.unwrap();
        let refused = export_all(&mut connection, &dir, true, false, false)
            .await
            .err()
            .unwrap();
        assert!(refused.to_string().contains("b, c"));
        assert!(!dir.exists());
        let manifest = export_all(&mut connection, &dir, true, true, false)
            .await
            .unwrap();
        assert_eq!(manifest.skipped_busy, ["b", "c", "race"]);
        let raw = fs::read_to_string(dir.join("manifest.json")).unwrap();
        assert!(!raw.contains(OWNER));
        let json: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(json["sessions"][0]["title"], Value::Null);
        assert_eq!(json["sessions"][1]["archived"], true);
        assert_eq!(json["sessions"][1]["title"], "z");
        assert_eq!(json["settings_etag"], "\"7\"");
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("sessions")), 0o700);
        for name in [
            "settings.json",
            "sessions/z.json",
            "sessions/a.json",
            "manifest.json",
        ] {
            let path = dir.join(name);
            assert_eq!(mode(&path), 0o600);
            let bytes = fs::read(&path).unwrap();
            fs::write(&path, "{}").unwrap();
            assert!(Archive::open(&dir).is_err());
            fs::remove_file(&path).unwrap();
            let target = temp.path().join("copy");
            fs::write(&target, &bytes).unwrap();
            symlink(&target, &path).unwrap();
            assert!(Archive::open(&dir).is_err());
            fs::remove_file(&path).unwrap();
            fs::write(&path, &bytes).unwrap();
        }
        let archive = Archive::open(&dir).unwrap();
        let err = archive.push_settings(&host, false).await.unwrap_err();
        assert!(err.to_string().contains("--skip-settings"));
        for (code, detail) in [
            ("412", "settings changed concurrently"),
            ("400", "verify settings.json schema/content"),
        ] {
            let error = archive
                .push_settings(&host, true)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(code) && error.contains(detail));
            assert!(!error.contains(OWNER));
        }
        archive.push_settings(&host, true).await.unwrap();
        for entry in &archive.manifest().sessions {
            let result = archive.import_session(&host, entry).await.unwrap();
            assert_eq!(result.tree_id, format!("tree-{}", entry.id));
            if let Some(id) = result.session {
                entry.restore_metadata(&mut connection, &id).await.unwrap();
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(serve(&listener), client)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn late_busy_ends_export_without_publishing_or_fetching_the_next_session() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("backup");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = host(temp.path(), &listener);
    let serve = async {
        let mut socket = wire(&listener).await;
        for _ in 0..2 {
            http(&listener, "GET /admin/settings", "", 200, SETTINGS).await;
            let rows = [
                row("first", "idle", false),
                row("race", "idle", false),
                row("z", "idle", false),
            ];
            answer(
                &mut socket,
                "list_sessions",
                json!({"answer":"sessions","rows":rows}),
            )
            .await;
            http(
                &listener,
                "GET /admin/sessions/first/export",
                "",
                200,
                &export("first"),
            )
            .await;
            http(&listener, "GET /admin/sessions/race/export", "", 409, "{}").await;
        }
    };
    let client = async {
        let mut connection = Connection::open(&host, "fixture").await.unwrap();
        for existing in [false, true] {
            if existing {
                fs::create_dir(&dir).unwrap();
            }
            let err = export_all(&mut connection, &dir, true, false, false)
                .await
                .err()
                .unwrap();
            assert!(err.to_string().contains("busy sessions: race"));
            assert_eq!(dir.exists(), existing);
            if existing {
                assert_eq!(dir.read_dir().unwrap().count(), 0);
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(serve, client)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn preserve_principals_and_adopt_fleet_import() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("archive");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = host(temp.path(), &listener);
    let source_settings = json!({
        "revision": 1,
        "principals": ["alice@source.test"],
        "profiles": {"main": {"root": "lead"}},
        "prompts": {"system": "new prompt"}
    })
    .to_string();
    let target_settings = json!({
        "revision": 1,
        "principals": ["bob@target.test"],
        "profiles": {"old": {}},
        "prompts": {"system": "old prompt"}
    })
    .to_string();
    let expected_merged = json!({
        "revision": 1,
        "principals": ["bob@target.test"],
        "profiles": {"main": {"root": "lead"}},
        "prompts": {"system": "new prompt"}
    })
    .to_string();

    let serve = async {
        let mut socket = wire(&listener).await;
        http(&listener, "GET /admin/settings", "", 200, &source_settings).await;
        answer(
            &mut socket,
            "list_sessions",
            json!({"answer": "sessions", "rows": [row("a", "idle", false)]}),
        )
        .await;
        http(
            &listener,
            "GET /admin/sessions/a/export",
            "",
            200,
            &export("a"),
        )
        .await;
        // 1. Fresh host (null settings) refuses --preserve-principals.
        http(&listener, "GET /admin/settings", "", 200, "null").await;
        // 2. Concurrent write (412) fails cleanly with If-Match.
        http(&listener, "GET /admin/settings", "", 200, &target_settings).await;
        http(
            &listener,
            "PUT /admin/settings",
            &expected_merged,
            412,
            OWNER,
        )
        .await;
        // 3. Preserving principals succeeds and keeps target principals.
        http(&listener, "GET /admin/settings", "", 200, &target_settings).await;
        http(&listener, "PUT /admin/settings", &expected_merged, 204, "").await;
        // 4. Adopted import hits POST /admin/import/adopt.
        http(
            &listener,
            "POST /admin/import/adopt",
            &export("a"),
            200,
            r#"{"kind":"created","session":"adopted-a","tree_id":"tree-a"}"#,
        )
        .await;
    };
    let client = async {
        let mut connection = Connection::open(&host, "fixture").await.unwrap();
        export_all(&mut connection, &dir, true, false, false)
            .await
            .unwrap();
        let archive = Archive::open(&dir).unwrap();
        let err = archive
            .push_settings_with_options(&host, false, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no settings yet"), "{err}");

        let err = archive
            .push_settings_with_options(&host, false, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("412"), "{err}");
        assert!(!err.contains(OWNER));

        archive
            .push_settings_with_options(&host, false, true)
            .await
            .unwrap();
        let entry = &archive.manifest().sessions[0];
        let imported = archive
            .import_session_with_adopt(&host, entry, true)
            .await
            .unwrap();
        assert_eq!(imported.session.as_deref(), Some("adopted-a"));
        assert_eq!(imported.tree_id, "tree-a");
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(serve, client)
    })
    .await
    .unwrap();
}
