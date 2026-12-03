//! Shared public host/store/dispatch oracles, independent of terminal stimulus.
use super::*;
use plakd::wire_transport::PlakExtension;
use plakous_host_protocol::client::{self, Transport};
pub(super) type Commit = (u64, String, u64);
pub(super) type Signature = Vec<(String, u64, String, Option<Vec<String>>)>;

/// Keep the directory's real timestamp ordering independent of UUID ties.
/// Only trace capture/replay uses this fixture barrier, never the client.
pub(super) fn separate_session_timestamp(fixture: &Fixture, session: &str) {
    let paths = plakd::home::paths::PlakPaths::explicit(fixture.home());
    let database = rusqlite::Connection::open_with_flags(
        paths.product_database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let until = Instant::now() + WAIT;
    let mut previous = None;
    let mut stable_since = Instant::now();
    loop {
        let signature: (i64, i64) = database
            .query_row(
                "SELECT updated_at,revision FROM sessions WHERE id=?1",
                [session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        if previous != Some(signature) {
            previous = Some(signature);
            stable_since = Instant::now();
        }
        if stable_since.elapsed() >= Duration::from_millis(1100)
            && std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                > u64::try_from(signature.0).unwrap()
        {
            break;
        }
        assert!(
            Instant::now() < until,
            "fixture checkpoint did not settle before the new-session boundary"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The next stop must sort strictly after the newly created session, not tie
/// its update second and fall back to random UUID ordering.
pub(super) fn separate_stop_timestamp(fixture: &Fixture) {
    let paths = plakd::home::paths::PlakPaths::explicit(fixture.home());
    let database = rusqlite::Connection::open_with_flags(
        paths.product_database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let newest: i64 = database
        .query_row("SELECT MAX(updated_at) FROM sessions", [], |row| row.get(0))
        .unwrap();
    let until = Instant::now() + WAIT;
    while std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        <= u64::try_from(newest).unwrap()
    {
        assert!(
            Instant::now() < until,
            "fixture clock did not pass the directory update"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn review_rows(host: &Host) -> Vec<SessionRow> {
    let stream = UnixStream::connect(&host.socket).unwrap();
    crate::socket_timeout::allow_closed_peer(stream.set_read_timeout(Some(WAIT))).unwrap();
    let (send, receive, _) = client::connect_directory_with::<PlakExtension>(
        Transport::new(stream.try_clone().unwrap(), stream),
        Hello {
            proto: WIRE_VERSION,
            binary_id: "review".into(),
            caps: Vec::new(),
        },
        crate::protocol_14::decode,
    )
    .unwrap();
    send.request_operation(Op::ListSessions {
        workspace: None,
        runner: None,
        include_archived: false,
    })
    .unwrap();
    match receive.recv_response(WAIT).unwrap().1 {
        Outcome::Ok(Answer::Sessions { rows }) => rows,
        other => panic!("{other:?}"),
    }
}

pub(super) fn create(host: &Host, fixture: &Fixture) -> Option<String> {
    const SOURCE_TITLE: &str = "original source";

    let stream = UnixStream::connect(&host.socket).ok()?;
    crate::socket_timeout::allow_closed_peer(stream.set_read_timeout(Some(WAIT))).unwrap();
    let (send, receive, _) = client::connect_directory_with::<PlakExtension>(
        Transport::new(stream.try_clone().unwrap(), stream),
        Hello {
            proto: WIRE_VERSION,
            binary_id: "crash-terminal".into(),
            caps: Vec::new(),
        },
        crate::protocol_14::decode,
    )
    .ok()?;
    send.request_operation(Op::NewSession {
        runner: plakous_host_protocol::wire::RunnerLabel::local(),
        profile: None,
        model: None,
        workspace: fixture.workspace().display().to_string(),
        template: None,
        request_id: REQUEST.into(),
        accounts: Vec::new(),
    })
    .ok()?;
    let Outcome::Ok(Answer::Created { session, .. }) = receive.recv_response(WAIT).ok()?.1 else {
        return None;
    };
    // Pin the captured source title independently of the first prompt.
    send.request_operation(Op::RenameSession {
        session: session.clone(),
        title: Some(SOURCE_TITLE.to_owned()),
    })
    .ok()?;
    let Outcome::Ok(Answer::Renamed { .. }) = receive.recv_response(WAIT).ok()?.1 else {
        return None;
    };

    // Rename acknowledges the commit, not directory publication. Wait for the
    // row before replay, which compares the captured directory answer exactly.
    let until = Instant::now() + WAIT;
    loop {
        send.request_operation(Op::ListSessions {
            workspace: None,
            runner: None,
            include_archived: false,
        })
        .ok()?;
        let outcome = match receive.recv_response(until.saturating_duration_since(Instant::now())) {
            Ok((_, outcome)) => outcome,
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("source title was not published"),
        };
        let Outcome::Ok(Answer::Sessions { rows }) = outcome else {
            panic!("expected session directory, got {outcome:?}");
        };
        if rows
            .iter()
            .any(|row| row.session == session && row.title.as_deref() == Some(SOURCE_TITLE))
        {
            return Some(session);
        }
        assert!(Instant::now() < until, "source title was not published");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(in super::super) fn script(fixture: &Fixture, child: bool) {
    if !child {
        // These journeys stop the root only after its answer, and a cut is a
        // commit, not an instant: the busy release's stall would only hold
        // every answer back.
        let mut root = busy_script();
        root["steps"][0]["stream"]
            .as_array_mut()
            .unwrap()
            .retain(|event| event.get("stall").is_none());
        fixture.write_script(&root);
        return;
    }
    let child_script = fixture.root.join("child.json");
    std::fs::write(&child_script, json!({"version": 1, "repeat_last_step": true, "steps": [{"stream": [{"text": "child working"}, {"stall": 30000}]}]}).to_string()).unwrap();
    let mut root = spawning_script();
    root["product_child_script"] = json!(child_script);
    root["steps"].as_array_mut().unwrap().remove(1);
    fixture.write_script(&root);
    let config = fixture.home().join("config.toml");
    let text = std::fs::read_to_string(&config)
        .unwrap()
        .replace("subagents = false", "subagents = true");
    write_private(&config, &text);
}

pub(in super::super) fn child_dispatches(fixture: &Fixture) -> usize {
    read_evidence(fixture.root.join("child-evidence.jsonl"))
        .unwrap()
        .iter()
        .filter(|record| record.kind == EvidenceKind::ProviderDispatched)
        .count()
}

/// Keep identity readiness consistently cold in capture and public replay.
/// Otherwise a background image hash may race the reconnect welcome.
pub(super) fn cold_script(fixture: &Fixture, child: bool) {
    script(fixture, child);
    // The cuts prove that recovery dispatches nothing without consent, so
    // they hold losses instead of the host's default continue.
    let config = fixture.home().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    write_private(
        &config,
        &format!("{text}\n[host]\nresume_after_loss = \"hold\"\n"),
    );
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.script()).unwrap()).unwrap();
    document["identity_hash_delay_ms"] = json!(300_000);
    fixture.write_script(&document);
}

pub(super) fn wait_stopped_tree(fixture: &Fixture, host: &Host, session: &str, child: bool) {
    use plakd::test_hooks::contracts::orchestration::tree::TreeStore as _;
    let until = Instant::now() + WAIT;
    if child {
        let node = review_rows(host)
            .into_iter()
            .find(|row| row.session == session)
            .unwrap()
            .node;
        let paths = plakd::home::paths::PlakPaths::explicit(fixture.home());
        let store = plakd::test_hooks::contracts::orchestration::store::SqliteTreeStore::open(
            &paths.product_database(),
        )
        .unwrap();
        loop {
            let tree = store.load(&node.tree_id).unwrap().unwrap();
            let tree = tree.rows();
            if tree.state == plakd::test_hooks::contracts::orchestration::tree::TreeAdmissionState::Interrupted
                && tree.nodes().values().all(|node| {
                    !node.active_turn
                        && (node.agent_id == tree.root_agent_id
                            || node.status
                                == plakous_host_protocol::topology::NodeStatus::Interrupted
                            || node.status.is_finished())
                })
            {
                break;
            }
            assert!(
                Instant::now() < until,
                "the pilot's stopped tree never settled: {tree:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

pub(super) fn notice_committed(fixture: &Fixture, session: &str, text: &str) -> bool {
    let paths = plakd::home::paths::PlakPaths::explicit(fixture.home());
    let record = plakd::store::ProductStore::inspect_session_read_only(&paths, session).unwrap();
    record.transcript.items().iter().any(|item| {
        matches!(&item.row, plakd::store::sessions::TranscriptRow::Notice(notice) if notice.text == text)
    })
}

pub(super) fn signature(trace: &Path) -> Signature {
    let trace = std::fs::read_to_string(trace).unwrap();
    let mut commits = indexed_trace_rows(&trace)
        .map(|row| {
            let label = row["label"].as_str().unwrap();
            (
                row["store"].as_str().unwrap().to_owned(),
                row["store_ordinal"].as_u64().unwrap(),
                label.to_owned(),
                (label != "unlabelled")
                    .then(|| serde_json::from_value(row["tables"].clone()).unwrap()),
            )
        })
        .collect::<Vec<_>>();
    commits.sort();
    commits
}

pub(super) fn indexed_trace_rows(trace: &str) -> impl Iterator<Item = serde_json::Value> {
    trace
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|row| row["indexed"] == true)
}
