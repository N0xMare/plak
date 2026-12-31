mod sign_in;

use std::cell::Cell;
use std::collections::BTreeMap;

use futures_util::FutureExt as _;
use plakd_wire_types::workspace_view::WorkspaceReadError;

use super::super::lifecycle::LifecycleResult;
use super::super::socket::{HomeBinding, ProcessStop};
use super::super::tests::{pin, settings};
use super::super::{
    DirectoryProjection, ForkSession, NewSession, PairingChange, PairingProof, ProjectionResult,
    SessionCreation, SessionExport,
};
use super::*;
use crate::hosted::cloud::gateway::Script;
use crate::hosted::cloud::line::{ExportReply, LineExport, LineHistory, QueueEdit, seed_fixture};
use crate::hosted::cloud::sql::{NativeDatabase, Sql as _};
use crate::hosted::cloud::tree::{ForkSource, TreeRequest};
use crate::hosted::cloud::{Error, Receipt, Settlement, Stream};
use crate::orchestration::tree::hosted::line_for_node;

struct Mock {
    db: NativeDatabase,
    now: Cell<i64>,
    ids: Cell<u32>,
    fail_arm: Cell<bool>,
    alarm: Cell<Option<i64>>,
    deliveries: RefCell<Vec<Envelope>>,
    failures: Cell<u32>,
    source: RefCell<Option<ForkSource>>,
    export: RefCell<String>,
    checks: Cell<u32>,
    revoked: RefCell<Vec<String>>,
    stops: RefCell<Vec<String>>,
    peak: Cell<usize>,
    active: Cell<usize>,
    fail_sockets: Cell<bool>,
    presence: RefCell<String>,
    lineless: Cell<bool>,
    asked: Cell<u32>,
    routes: Cell<u32>,
    gateway: std::cell::OnceCell<Script>,
    /// What happens elsewhere while a sleep goes on, and whether it ends.
    /// Without it none does.
    meanwhile: RefCell<Option<Box<dyn FnMut() -> bool>>>,
    tasks: RefCell<Vec<LocalFuture<'static, ()>>>,
    /// The connection of the one socket, if there is one.
    device: RefCell<Option<String>>,
    /// The frames it was sent.
    sent: RefCell<Vec<Value>>,
    /// The lines that were edited, and the one that never answers.
    edited: RefCell<Vec<(String, QueueEdit)>>,
    silent_line: Cell<Option<&'static str>>,
}

fn actor() -> Rc<HomeActor<Mock>> {
    let actor = HomeActor::admit(Mock {
        db: NativeDatabase::hosted(rusqlite::Connection::open_in_memory().unwrap()),
        now: Cell::new(0),
        ids: Cell::new(0),
        fail_arm: Cell::new(false),
        alarm: Cell::new(None),
        deliveries: RefCell::new(vec![]),
        failures: Cell::new(0),
        source: RefCell::new(None),
        export: RefCell::new(String::new()),
        checks: Cell::new(0),
        revoked: RefCell::new(vec![]),
        stops: RefCell::new(vec![]),
        peak: Cell::new(0),
        active: Cell::new(0),
        fail_sockets: Cell::new(false),
        presence: RefCell::new(String::new()),
        lineless: Cell::new(false),
        asked: Cell::new(0),
        routes: Cell::new(0),
        gateway: std::cell::OnceCell::new(),
        meanwhile: RefCell::default(),
        tasks: RefCell::default(),
        device: RefCell::default(),
        sent: RefCell::default(),
        edited: RefCell::default(),
        silent_line: Cell::default(),
    })
    .unwrap();
    actor
        .run(|tx| {
            tx.put_settings(0, &settings(&["browser", "removed"]))?;
            tx.apply_pairing_proof(
                PairingChange::Pair("remote"),
                None,
                &PairingProof::Bound(pin()),
            )
        })
        .unwrap();
    actor
}

impl HomeHost for Mock {
    type Database = NativeDatabase;
    type Socket = usize;
    fn database(&self) -> &NativeDatabase {
        &self.db
    }
    fn now_ms(&self) -> i64 {
        self.now.get()
    }
    fn random_id(&self) -> String {
        self.ids.set(self.ids.get() + 1);
        format!("00000000-0000-4000-8000-{:012}", self.ids.get())
    }
    fn arm(&self, at: i64) -> LocalFuture<'_, Result<()>> {
        Box::pin(async move {
            if self.fail_arm.get() {
                return Err(Error::Protocol("alarm unavailable"));
            }
            self.alarm.set(Some(at));
            Ok(())
        })
    }
    fn sockets(&self) -> Result<Vec<usize>> {
        if self.fail_sockets.get() {
            return Err(Error::Protocol("socket enumeration failed"));
        }
        Ok(self.device.borrow().iter().map(|_| 0).collect())
    }
    fn fork_source<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(async {
            Ok(self
                .source
                .borrow()
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?)
        })
    }
    fn export_history<'a>(
        &'a self,
        line: &'a str,
        head: &'a str,
    ) -> LocalFuture<'a, Result<String>> {
        Box::pin(async move {
            let source = self.source.borrow();
            let source = source.as_ref().unwrap();
            assert_eq!(line, format!("line:{}", source.source_line));
            assert_eq!(head, source.source_head);
            Ok(self.export.borrow().clone())
        })
    }
    fn sleep(&self, ms: u32) -> LocalFuture<'_, ()> {
        Box::pin(async move {
            let ends = (self.meanwhile.borrow_mut().as_mut()).is_some_and(|meanwhile| meanwhile());
            if !ends {
                std::future::pending::<()>().await;
            }
            self.now.set(self.now.get() + i64::from(ms));
        })
    }
    fn attachment(&self, _: &usize) -> Result<Option<String>> {
        Ok(self.device.borrow().clone())
    }
    fn save(&self, _: &usize, connection: &str) -> Result<()> {
        *self.device.borrow_mut() = Some(connection.to_owned());
        Ok(())
    }
    fn buffered(&self, _: &usize) -> Result<Option<u64>> {
        Ok(Some(0))
    }
    fn send(&self, _: &usize, frames: &[String]) -> Result<()> {
        let frames = frames.iter().map(|frame| serde_json::from_str(frame));
        self.sent
            .borrow_mut()
            .extend(frames.map(std::result::Result::unwrap));
        Ok(())
    }
    fn close(&self, _: &usize, _: u16, _: &str) -> Result<()> {
        unreachable!()
    }
    fn accept(&self, _: &str) -> Result<usize> {
        unreachable!()
    }
    fn spawn(&self, task: LocalFuture<'static, ()>) {
        self.tasks.borrow_mut().push(task);
    }
    fn root_turn<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        unreachable!()
    }
    fn edit_queue<'a>(
        &'a self,
        line: &'a str,
        edit: &'a QueueEdit,
    ) -> LocalFuture<'a, Result<Option<bool>>> {
        Box::pin(async move {
            if self.silent_line.get() == Some(line) {
                std::future::pending::<()>().await;
            }
            self.edited
                .borrow_mut()
                .push((line.to_owned(), edit.clone()));
            Ok(Some(true))
        })
    }
    fn topology<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        unreachable!()
    }
    fn wire_attach<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        unreachable!()
    }
    fn call_target<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        unreachable!()
    }
    fn wire_agent<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        unreachable!()
    }
    fn queue<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        unreachable!()
    }
    fn call_detail<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        unreachable!()
    }
    fn compact<'a>(&'a self, _: &'a str, _: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        unreachable!()
    }
    fn close_for_delete<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<bool>> {
        unreachable!()
    }
    fn root_line<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        unreachable!()
    }
    fn deliver_now<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<bool>> {
        unreachable!()
    }
    fn forget<'a>(&'a self, _: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        unreachable!()
    }
}
impl HomePlatform for Mock {
    fn owner_principal(&self) -> &'static str {
        "owner"
    }
    fn binary_id(&self) -> &'static str {
        "fixture"
    }
    fn test_hooks_enabled(&self) -> bool {
        false
    }
    fn jitter_ms(&self, _: u32) -> u32 {
        17
    }
    fn write_alarm(&self, at: Option<i64>) -> LocalFuture<'_, Result<()>> {
        Box::pin(async move {
            self.alarm.set(at);
            Ok(())
        })
    }
    fn close_principal_sockets(&self, principal: &str) {
        self.revoked.borrow_mut().push(principal.to_owned());
    }
    fn gateway_transport(&self) -> Option<(&dyn HttpTransport, &str)> {
        let script = self.gateway.get()?;
        Some((script, "fixture"))
    }
    fn runner_config(&self) -> Option<Arc<RunnerConfig>> {
        self.routes.set(self.routes.get() + 1);
        None
    }
    fn runner_opener(&self) -> Option<Rc<dyn RelayLegOpener>> {
        None
    }
    fn runner_version(&self) -> VersionTriple {
        VersionTriple::current("fixture", "offline")
    }
    fn pairing_endpoint(&self) -> Option<(&str, &str)> {
        None
    }
    fn runner_presence_query<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> LocalFuture<'a, Option<RunnerRelayStatus>> {
        Box::pin(async { RunnerRelayStatus::read(&self.presence.borrow()) })
    }
    fn deliver_to_tree<'a>(
        &'a self,
        frame: &'a Envelope,
        ack: i64,
    ) -> LocalFuture<'a, Result<Delivery>> {
        Box::pin(async move {
            assert!(self.alarm.get().is_some());
            assert_eq!(ack + 1, frame.seq);
            self.deliveries.borrow_mut().push(frame.clone());
            if self.failures.get() > 0 {
                self.failures.set(self.failures.get() - 1);
                return Err(Error::Protocol("lost receipt"));
            }
            Ok(Delivery::Receipt(Receipt {
                proto: frame.proto,
                admitted_revision: 1,
                stream: frame.stream.clone(),
                seq: frame.seq,
                msg_id: frame.msg_id.clone(),
                settlement: Settlement::Applied(json!({"kind":"created"})),
            }))
        })
    }
    fn tree_has_line(&self, _: &str, line: &str) -> LocalFuture<'static, bool> {
        self.checks.set(self.checks.get() + 1);
        Box::pin(std::future::ready(line == "line:a"))
    }
    fn tree_process_targets<'a>(
        &'a self,
        tree: &'a str,
        _: Option<&'a str>,
    ) -> LocalFuture<'a, Result<Vec<ProcessTarget>>> {
        self.asked.set(self.asked.get() + 1);
        let found = if self.lineless.get() || tree.starts_with("other") {
            Vec::new()
        } else {
            targets()
        };
        Box::pin(async { Ok(found) })
    }
    fn line_stop_processes<'a>(
        &'a self,
        line: &'a str,
        _: Option<&'a str>,
        _: bool,
    ) -> LocalFuture<'a, StopAnswer> {
        Box::pin(async move {
            self.stops.borrow_mut().push(line.to_owned());
            self.active.set(self.active.get() + 1);
            self.peak.set(self.peak.get().max(self.active.get()));
            tokio::task::yield_now().await;
            self.active.set(self.active.get() - 1);
            if line == "l1" {
                StopAnswer::Refused
            } else {
                StopAnswer::Accepted
            }
        })
    }
}

fn identity(name: &str) -> IngressIdentity {
    IngressIdentity {
        principal: name.into(),
        exp: 1_000,
    }
}
fn request() -> NewSession {
    serde_json::from_value(json!({"request_id":"00000000-0000-4000-8000-000000000101","runner":{"name":"remote","runner_id":"machine"},"workspace":"/work"})).unwrap()
}
fn projection(tree: &str, body: Option<Value>) -> DirectoryProjection {
    DirectoryProjection {
        proto: 1,
        stream: Stream {
            src: format!("tree:{tree}"),
            dst: "home".into(),
        },
        revision: 1,
        body,
    }
}
/// The Tree and session of the last creation sent.
fn last_created(actor: &HomeActor<Mock>) -> (String, String) {
    let body = actor
        .host()
        .deliveries
        .borrow()
        .last()
        .unwrap()
        .body
        .clone();
    let TreeRequest::CreateTree(seed) = serde_json::from_value(body).unwrap() else {
        panic!("not a creation")
    };
    (seed.tree_id, seed.session_id)
}
/// Publishes the directory row of the last creation sent.
fn list_last(actor: &HomeActor<Mock>) {
    let (tree, session) = last_created(actor);
    let row = json!({"session":session,"title":"saved"});
    actor
        .project_directory(&projection(&tree, Some(row)), &[])
        .unwrap();
}
/// From now on each creation's row arrives while its answer waits for it.
fn list_late(actor: &Rc<HomeActor<Mock>>) {
    let weak = Rc::downgrade(actor);
    let meanwhile = move || {
        list_last(&weak.upgrade().unwrap());
        false
    };
    *actor.host().meanwhile.borrow_mut() = Some(Box::new(meanwhile));
}
fn response(answer: HomeResponse, expected: u16) -> Option<String> {
    let HomeResponse::Http { status, body, .. } = answer else {
        panic!("not HTTP: {answer:?}")
    };
    assert_eq!(status, expected, "{body:?}");
    body
}

#[test]
fn catalogs_share_capacity_but_not_keys_and_expire_at_the_boundary() {
    let mut cache = SharedCatalogs::default();
    let live = r#"{"expires_at":2}"#;
    for n in 0..32 {
        cache.put("codex", &n.to_string(), live, 0);
    }
    assert_eq!(cache.get("codex", "0", 0).as_deref(), Some(live));
    cache.put("grok", "0", r#"{"expires_at":3}"#, 0);
    assert_eq!(cache.get("codex", "1", 0), None);
    cache.put(
        "codex",
        "0",
        &format!(r#"{{"expires_at":4,"text":"{}"}}"#, "a".repeat(1024 * 1024)),
        0,
    );
    assert_eq!(cache.get("codex", "0", 1999).as_deref(), Some(live));
    assert_eq!(cache.get("codex", "0", 2000), None);
    assert!(cache.get("grok", "0", 2000).is_some());
}

#[tokio::test]
async fn ownership_is_shared_and_a_closure_fences_a_pending_check() {
    let actor = actor();
    let frame = |n| json!({"proto":1,"stream":{"src":"line:a","dst":"home"},"revision":n,"body":{"tree":"tree:t","deltas":[{"text":"chunk"}]}});
    for n in 1..=2 {
        assert_eq!(actor.project_deltas(&frame(n)).await.unwrap(), "applied");
    }
    assert_eq!(actor.host().checks.get(), 1);
    let close = projection("t", None);
    actor.host().fail_sockets.set(true);
    assert!(actor.project_directory(&close, &[]).is_err());
    actor.host().fail_sockets.set(false);
    actor.project_deltas(&frame(3)).await.unwrap();
    assert_eq!(
        actor.project_directory(&close, &[]).unwrap(),
        ProjectionResult::Unchanged
    );
    actor.project_deltas(&frame(4)).await.unwrap();
    assert_eq!(
        actor.host().checks.get(),
        2,
        "a notification retry must not repeat closure"
    );
    let cache = LineOwnerCache::default();
    let (tx, rx) = futures_channel::oneshot::channel();
    let mut pending = Box::pin(cache.owns("t", "l", || Box::pin(async { rx.await.unwrap() })));
    assert!(pending.as_mut().now_or_never().is_none());
    cache.forget("t", Some("l"));
    tx.send(true).unwrap();
    assert!(!pending.await);
    assert!(!cache.owns("t", "l", || Box::pin(async { false })).await);
    assert!(cache.owns("t", "l", || Box::pin(async { true })).await);
}

#[tokio::test]
async fn arm_precedes_commit_and_alarm_retries_the_same_head_and_sweeps() {
    let actor = actor();
    let host = actor.host();
    let browser = identity("browser");
    let request = request();
    host.fail_arm.set(true);
    assert!(matches!(
        actor.new_session(None, &browser, &request).await.unwrap(),
        SessionCreation::Refused { .. }
    ));
    assert!(host.deliveries.borrow().is_empty());
    assert_eq!(actor.socket_alarm().unwrap(), None);
    host.fail_arm.set(false);
    host.failures.set(2);
    let SessionCreation::Pending { tree_id } =
        actor.new_session(None, &browser, &request).await.unwrap()
    else {
        panic!("not pending")
    };
    assert_eq!(host.alarm.get(), Some(2017));
    actor
        .project_directory(&projection(&tree_id, Some(json!({"session":"s"}))), &[])
        .unwrap();
    let diagnostics = actor
        .admin(&identity("owner"), &json!({"kind":"diagnostics"}), None)
        .await
        .unwrap();
    let status: Value = serde_json::from_str(&response(diagnostics, 200).unwrap()).unwrap();
    assert_eq!(status["sessions"][0]["redelivery_failures"], 1);
    assert_eq!(status["sessions"][0]["undelivered"], true);
    assert_eq!(status["gateway"]["reachable"], false);
    assert_eq!(status["runners"][0]["runner_id"], "machine");
    actor
        .run(|tx| {
            tx.object
                .sql()
                .run("INSERT INTO home_wire_ticket VALUES('expired','{}',1)", &[])?;
            Ok(())
        })
        .unwrap();
    host.now.set(2017);
    actor.alarm().await.unwrap();
    assert_eq!(host.alarm.get(), Some(6034));
    assert_eq!(
        actor
            .run(|tx| Ok(tx.object.sql().run("DELETE FROM home_wire_ticket", &[])?))
            .unwrap(),
        0
    );
    host.now.set(6034);
    actor.alarm().await.unwrap();
    assert_eq!(host.alarm.get(), None);
    assert!(
        actor
            .run(|tx| tx.redelivery_failure_counts())
            .unwrap()
            .is_empty()
    );
    assert!(
        matches!(actor.new_session(None, &browser,&request).await.unwrap(),SessionCreation::Created{tree_id:t,..} if t==tree_id)
    );
    let deliveries = host.deliveries.borrow();
    assert_eq!(deliveries.len(), 3);
    assert!(deliveries.iter().all(|f| f == &deliveries[0]));
}

fn targets() -> Vec<ProcessTarget> {
    (0..13)
        .map(|i| ProcessTarget {
            line_id: Some(format!("l{i}")),
            agent_id: format!("a{i}"),
            parent_agent_id: (i != 0).then(|| "root".into()),
            runner_id: Some(format!("m{}", i % 2)),
        })
        .collect()
}

#[tokio::test]
async fn process_groups_require_every_machine_and_bound_the_combined_reply() {
    let pins = BTreeMap::from([("m1".into(), "second".into())]);
    assert!(process_groups(&targets(), "first", "m0", &BTreeMap::new()).is_none());
    let groups = process_groups(&targets(), "first", "m0", &pins).unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].lines["l0"], "root");
    assert_eq!(groups[1].lines["l3"], "a3");
    let answer = processes::collect_processes(&groups, |_| async {
        Ok(json!({"processes":["é".repeat(65_536)]}))
    })
    .await;
    assert_eq!(answer.unwrap_err(), WorkspaceReadError::TooLarge);
    let actor = actor();
    actor
        .project_directory(&projection("t", Some(json!({"session":"s"}))), &[])
        .unwrap();
    let mut stop = ProcessStop {
        tree_id: "t".into(),
        agent: None,
        id: None,
        interrupt: false,
    };
    let browser = identity("browser");
    assert_eq!(
        actor.stop_processes(&browser, &stop).await.unwrap(),
        "unknown"
    );
    assert_eq!(actor.host().peak.get(), 6);
    assert_eq!(actor.host().stops.borrow().len(), 13);
    stop.id = Some("l1:p1".into());
    assert_eq!(
        actor.stop_processes(&browser, &stop).await.unwrap(),
        "refused"
    );
    stop.id = Some("l2:p0".into());
    assert_eq!(
        actor.stop_processes(&browser, &stop).await.unwrap(),
        "unknown_node"
    );
    assert_eq!(actor.host().stops.borrow().len(), 14);
}

/// An older runner would only close a readings channel, so none is opened to
/// it, and it is still listed with what is known.
#[tokio::test]
async fn a_view_opens_a_readings_channel_only_to_a_runner_that_reported_readings() {
    let actor = actor();
    let load = |more: &str| {
        format!(
            r#"{{"online":true,"channels":0,"load":{{"jobs":0,"load1":0.5,"mem_used":3,"mem_total":8,"sampled_at":5{more}}}}}"#
        )
    };
    for (presence, online, has_readings, routes) in [
        (String::new(), None, false, 0),
        (
            r#"{"online":true,"channels":0}"#.into(),
            Some(true),
            false,
            0,
        ),
        (load(""), Some(true), false, 0),
        (
            load(r#","readings":"from a later build""#),
            Some(true),
            false,
            0,
        ),
        (load(r#","readings":{"sampled_at":5}"#), Some(true), true, 1),
    ] {
        actor.host().presence.replace(presence.clone());
        let rows = actor.machine_rows(true).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "remote");
        assert_eq!(rows[0].online, online, "{presence}");
        assert_eq!(rows[0].readings.is_some(), has_readings, "{presence}");
        assert_eq!(actor.host().routes.get(), routes, "{presence}");
    }
    // Readings it cannot decode do not cost the load beside them.
    let later = RunnerRelayStatus::read(&load(r#","readings":"from a later build""#)).unwrap();
    assert_eq!(later.load.unwrap().load1, Some(0.5));
    // The tool opens no channel, and says null for what was not reported.
    let answer = actor.machines_tool().await.unwrap();
    assert_eq!(actor.host().routes.get(), 1);
    let machine = &answer["machines"][0];
    assert_eq!(machine["machine"], "remote");
    for reading in ["state", "cpu_busy_percent", "memory_free_gib", "gpus"] {
        assert_eq!(machine.get(reading), Some(&Value::Null), "{reading}");
    }
}

/// A command can run before its session's line is known here. The process
/// gets its session within the same watch, without asking on every report.
#[tokio::test]
async fn a_process_is_named_once_its_line_has_a_session() {
    use super::super::settings::MachineSession;
    use plakd_wire_types::machines::{Detail, PlakProcess, Process};

    let actor = actor();
    let host = actor.host();
    host.lineless.set(true);
    let watch = machines::Watch::default();
    let sessions = [MachineSession {
        tree: "t".into(),
        session: "s".into(),
        working: true,
    }];
    let named = async || {
        let detail = Detail {
            processes: Some(vec![Process {
                plak: Some(PlakProcess {
                    line: "l3".into(),
                    ..PlakProcess::default()
                }),
                ..Process::default()
            }]),
            ..Detail::default()
        };
        let detail = actor.name_sessions(&watch, &sessions, detail).await;
        let plak = detail.processes.unwrap().remove(0).plak.unwrap();
        plak.session.zip(plak.agent)
    };
    assert_eq!(named().await, None);
    host.lineless.set(false);
    host.now.set(4_000);
    assert_eq!(named().await, None);
    assert_eq!(
        host.asked.get(),
        1,
        "a missing line is not asked for at once"
    );
    host.now.set(5_000);
    let known = Some(("s".to_owned(), "a3".to_owned()));
    assert_eq!(named().await, known);
    assert_eq!(named().await, known);
    assert_eq!(host.asked.get(), 2, "a known line is not asked for again");
}

/// An idle session's command is found however many sessions the machine has,
/// with a bounded number asked for each report.
#[tokio::test]
async fn a_process_is_named_by_the_last_of_many_sessions() {
    use plakd_wire_types::machines::{Detail, PlakProcess, Process};

    let actor = actor();
    let machine = pin().machine;
    let row = |session: &str, updated_at: usize| json!({"session":session,"runner":{"runner_id":machine},"busy":false,"updated_at":updated_at});
    let project = |tree: &str, body| {
        let projection = projection(tree, Some(body));
        actor.project_directory(&projection, &[]).unwrap();
    };
    project("t", row("old", 1));
    for n in 0..150 {
        let name = format!("other{n}");
        project(&name, row(&name, n + 2));
    }
    let sessions = actor.run(|tx| tx.machine_sessions(&machine)).unwrap();
    assert_eq!(sessions.len(), 151);
    let named = async |watch: &machines::Watch, line: &str| {
        let detail = Detail {
            processes: Some(vec![Process {
                plak: Some(PlakProcess {
                    line: line.into(),
                    ..PlakProcess::default()
                }),
                ..Process::default()
            }]),
            ..Detail::default()
        };
        let before = actor.host().asked.get();
        let detail = actor.name_sessions(watch, &sessions, detail).await;
        let plak = detail.processes.unwrap().remove(0).plak.unwrap();
        (plak.session, actor.host().asked.get() - before)
    };
    let watch = machines::Watch::default();
    assert_eq!(named(&watch, "l3").await, (None, 60));
    assert_eq!(named(&watch, "l3").await, (None, 60));
    assert_eq!(named(&watch, "l3").await, (Some("old".into()), 31));
    assert_eq!(named(&watch, "l3").await, (Some("old".into()), 0));
    // A line that nobody has is asked about ever less often.
    let watch = machines::Watch::default();
    let mut asked = Vec::new();
    for second in 0..60 {
        actor.host().now.set(second * 1_000);
        if named(&watch, "nobody").await.1 > 0 {
            asked.push(second);
        }
    }
    assert_eq!(asked, [0, 1, 2, 7, 8, 9, 19, 20, 21, 41, 42, 43]);
}

/// A session works on a machine only while an agent does there. The root's
/// turn keeps another machine from being unpaired, and does not use it.
#[tokio::test]
async fn a_session_counts_only_on_the_machines_it_works_on() {
    let actor = actor();
    let machine = pin().machine;
    let mut working = Vec::new();
    for (own, busy, runners) in [
        ("m0", true, Some(json!(["m0"]))),
        ("m0", true, Some(json!(["m0", machine]))),
        (&*machine, true, Some(json!(["m1"]))),
        (&*machine, true, Some(json!([machine]))),
        (&*machine, false, Some(json!([]))),
        // Stored before the tree named them.
        ("m0", true, None),
        (&*machine, true, None),
        (&*machine, false, None),
    ] {
        let mut body = json!({
            "session":"s", "runner":{"runner_id":own}, "busy":busy, "updated_at":1,
            "remote_runners":if own == "m0" { json!([machine]) } else { json!([]) },
        });
        if let Some(runners) = runners {
            body["working_runners"] = runners;
        }
        let mut projection = projection("t", Some(body));
        projection.revision = u64::try_from(working.len()).unwrap() + 1;
        actor.project_directory(&projection, &[]).unwrap();
        let rows = actor.machine_rows(false).await.unwrap();
        working.push(rows[0].working_sessions);
    }
    assert_eq!(working, [0, 1, 0, 1, 0, 0, 1, 0]);
}

#[tokio::test]
async fn settings_cas_revokes_only_after_owner_commit() {
    let actor = actor();
    let owner = identity("owner");
    let browser = identity("browser");
    let op = |rev: &str| json!({"kind":"putSettings","expectedRevision":rev});
    let text = |names: &[&str]| serde_json::to_string(&settings(names)).unwrap();
    let edited = text(&["browser"]);
    response(
        actor
            .admin(&owner, &op("01"), Some(edited.clone()))
            .await
            .unwrap(),
        428,
    );
    response(
        actor
            .admin(&owner, &op("0"), Some(edited.clone()))
            .await
            .unwrap(),
        412,
    );
    response(
        actor
            .browser(&browser, &op("1"), Some(&edited))
            .await
            .unwrap(),
        400,
    );
    response(
        actor
            .browser(&browser, &op("1"), Some(&text(&["removed", "browser"])))
            .await
            .unwrap(),
        200,
    );
    assert!(actor.host().revoked.borrow().is_empty());
    response(
        actor
            .admin(&owner, &op("2"), Some(edited.clone()))
            .await
            .unwrap(),
        204,
    );
    assert_eq!(*actor.host().revoked.borrow(), ["removed"]);
    assert!(!actor.allowed(&identity("removed")).unwrap());
    assert!(matches!(
        actor.admin(&browser, &op("3"), Some(edited)).await.unwrap(),
        HomeResponse::Refused
    ));
}

const HEAD: &str = "fixture-head";
const DIGEST: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";

/// Lets the created `tree` be forked and exported, at rest on [`HEAD`].
fn settle(actor: &HomeActor<Mock>, tree: &str) {
    let host = actor.host();
    let body = host.deliveries.borrow()[0].body.clone();
    let TreeRequest::CreateTree(seed) = serde_json::from_value(body).unwrap() else {
        panic!("not genesis")
    };
    let line = line_for_node(tree, tree).unwrap();
    host.source.replace(Some(ForkSource {
        source_line: line.clone(),
        source_head: HEAD.into(),
        settings_revision: seed.settings_revision,
        profile: seed.profile,
        runner: seed.runner,
        imported_rows: vec![],
    }));
    let (history, _, _) = seed_fixture().unwrap();
    let export = LineExport {
        line,
        head: HEAD.into(),
        history: LineHistory::from_portable(&history).unwrap(),
        history_digest: DIGEST.into(),
    };
    host.export
        .replace(serde_json::to_string(&ExportReply::Export(Box::new(export))).unwrap());
}

#[derive(Clone, Copy, Debug)]
enum Creates {
    New,
    Fork,
    Import,
}

/// A Home that lists one session, which can be forked or imported again.
async fn with_source() -> (Rc<HomeActor<Mock>>, ForkSession, String) {
    let actor = actor();
    list_late(&actor);
    let mut first = request();
    first.request_id = "00000000-0000-4000-8000-000000000102".into();
    let created = actor.new_session(None, &identity("browser"), &first).await;
    let SessionCreation::Created {
        tree_id,
        session_id,
    } = created.unwrap()
    else {
        panic!("not created")
    };
    list_last(&actor);
    settle(&actor, &tree_id);
    let export = json!({"kind":"exportSession","session":session_id});
    let export = actor.admin(&identity("owner"), &export, None).await;
    let document = response(export.unwrap(), 200).unwrap();
    let fork = ForkSession {
        request_id: "00000000-0000-4000-8000-000000000103".into(),
        tree_id,
        account: None,
        source: actor.host().source.borrow().clone().unwrap(),
        history_digest: DIGEST.into(),
    };
    (actor, fork, document)
}

/// The answer to one creation: the status an import has, its kind, and its
/// Tree.
async fn create(
    actor: &HomeActor<Mock>,
    how: Creates,
    fork: &ForkSession,
    document: &str,
) -> (Option<u16>, String, String) {
    let browser = identity("browser");
    let (status, answer) = match how {
        Creates::New => {
            let answer = actor.new_session(None, &browser, &request()).await.unwrap();
            (None, serde_json::to_value(answer).unwrap())
        }
        Creates::Fork => {
            let answer = actor.reserve_fork(None, &browser, fork).await;
            (None, serde_json::to_value(answer).unwrap())
        }
        Creates::Import => {
            let (owner, import) = (identity("owner"), json!({"kind":"importSession"}));
            let answer = actor.admin(&owner, &import, Some(document.into())).await;
            let HomeResponse::Http { status, body, .. } = answer.unwrap() else {
                panic!("not HTTP")
            };
            (Some(status), serde_json::from_str(&body.unwrap()).unwrap())
        }
    };
    let text = |key: &str| answer[key].as_str().unwrap().to_owned();
    (status, text("kind"), text("tree_id"))
}

#[tokio::test]
async fn a_session_is_told_created_only_once_home_lists_it() {
    for how in [Creates::New, Creates::Fork, Creates::Import] {
        let (actor, fork, document) = with_source().await;
        let (status, kind, tree) = create(&actor, how, &fork, &document).await;
        assert_eq!(kind, "created", "{how:?}");
        assert!(status.is_none_or(|status| status == 200));
        let (sent, session) = last_created(&actor);
        assert_eq!(sent, tree);
        let found = actor.run(|tx| tx.find_session(&session)).unwrap();
        assert!(found.is_some(), "{how:?} was told created before its row");
    }
}

#[tokio::test]
async fn a_created_session_home_does_not_list_yet_stays_pending_under_its_request() {
    for how in [Creates::New, Creates::Fork, Creates::Import] {
        let (actor, fork, document) = with_source().await;
        *actor.host().meanwhile.borrow_mut() = Some(Box::new(|| true));
        let (status, kind, tree) = create(&actor, how, &fork, &document).await;
        assert_eq!(kind, "pending", "{how:?}");
        assert!(status.is_none_or(|status| status == 202));
        assert_eq!(last_created(&actor).0, tree);
        // An import names itself anew each time.
        if matches!(how, Creates::Import) {
            continue;
        }
        let sent = actor.host().deliveries.borrow().len();
        let again = create(&actor, how, &fork, &document).await;
        assert_eq!(again, (None, "pending".into(), tree.clone()), "{how:?}");
        list_last(&actor);
        let again = create(&actor, how, &fork, &document).await;
        assert_eq!(again, (None, "created".into(), tree), "{how:?}");
        assert_eq!(actor.host().deliveries.borrow().len(), sent);
    }
}

/// A new session's kind, asked under request `n` over `conn`.
async fn new_over(actor: &HomeActor<Mock>, conn: &str, n: u32) -> String {
    let mut new = request();
    new.request_id = format!("00000000-0000-4000-8000-{:012}", 900 + n);
    let browser = identity("browser");
    let answer = actor.new_session(Some(conn), &browser, &new).await;
    let answer = serde_json::to_value(answer.unwrap()).unwrap();
    answer["kind"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_connection_waits_for_one_stalled_creation_and_again_once_its_row_has_come() {
    let (actor, fork, _) = with_source().await;
    let host = actor.host();
    let stalled = || *host.meanwhile.borrow_mut() = Some(Box::new(|| true));
    list_late(&actor);
    assert_eq!(new_over(&actor, "a", 0).await, "created");
    stalled();
    assert_eq!(new_over(&actor, "a", 1).await, "pending");
    assert_eq!(host.now.get(), 5_000);
    let first = last_created(&actor);
    // Neither other creations nor the same one hold up what follows, also
    // behind the replay of one that was listed long before.
    for (n, kind) in [
        (2, "pending"),
        (1, "pending"),
        (0, "created"),
        (3, "pending"),
    ] {
        assert_eq!(new_over(&actor, "a", n).await, kind);
    }
    let browser = identity("browser");
    let forked = actor.reserve_fork(Some("a"), &browser, &fork).await;
    assert!(matches!(forked, SessionCreation::Pending { .. }));
    assert_eq!(host.now.get(), 5_000);
    // Another connection waits for its own.
    assert_eq!(new_over(&actor, "b", 4).await, "pending");
    assert_eq!(host.now.get(), 10_000);

    // The first row comes, and the next one is late but in time.
    let row = json!({"session": first.1, "title": "saved"});
    let row = projection(&first.0, Some(row));
    actor.project_directory(&row, &[]).unwrap();
    list_late(&actor);
    assert_eq!(new_over(&actor, "a", 5).await, "created");
    // So a new stall is waited for again.
    stalled();
    assert_eq!(new_over(&actor, "a", 6).await, "pending");
    assert_eq!(host.now.get(), 15_000);
    assert_eq!(new_over(&actor, "a", 7).await, "pending");
    assert_eq!(host.now.get(), 15_000);

    // A connection that is gone leaves nothing behind.
    *host.device.borrow_mut() = Some(json!({"conn": "a"}).to_string());
    actor.closed(&0).unwrap();
    let overdue = actor.wire.overdue.borrow();
    assert_eq!(overdue.keys().collect::<Vec<_>>(), ["b"]);
}

/// Counts how often a task is woken.
#[derive(Default)]
struct Wakes(std::sync::atomic::AtomicUsize);

impl std::task::Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[tokio::test]
async fn a_creation_that_waits_is_woken_by_its_own_row_and_forgotten_after() {
    let (actor, _, _) = with_source().await;
    let waits = || actor.unlisted.borrow().len();
    *actor.host().meanwhile.borrow_mut() = Some(Box::new(|| true));
    for (n, conn) in ["a", "b", "c"].into_iter().enumerate() {
        let kind = new_over(&actor, conn, u32::try_from(n).unwrap()).await;
        assert_eq!(kind, "pending");
    }
    assert_eq!(waits(), 0, "a wait that ran out stays");

    *actor.host().meanwhile.borrow_mut() = None;
    let count = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&count));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut dropped = Box::pin(new_over(&actor, "d", 10));
    assert!(dropped.as_mut().poll(&mut cx).is_pending());
    let mut waiting = Box::pin(new_over(&actor, "e", 11));
    assert!(waiting.as_mut().poll(&mut cx).is_pending());
    assert_eq!(waits(), 2);
    drop(dropped);
    assert_eq!(waits(), 1, "a dropped wait stays");

    let before = count.0.load(std::sync::atomic::Ordering::Relaxed);
    let other = projection("another", Some(json!({"session": "s", "title": "other"})));
    actor.project_directory(&other, &[]).unwrap();
    let woken = || count.0.load(std::sync::atomic::Ordering::Relaxed) - before;
    assert_eq!(woken(), 0, "another session's row woke it");
    list_last(&actor);
    assert_eq!(woken(), 1);
    assert_eq!(waiting.await, "created");
    assert_eq!(waits(), 0);
}

#[tokio::test]
async fn a_session_deleted_before_its_creation_is_answered_was_created() {
    let (actor, fork, document) = with_source().await;
    let weak = Rc::downgrade(&actor);
    *actor.host().meanwhile.borrow_mut() = Some(Box::new(move || {
        let actor = weak.upgrade().unwrap();
        list_last(&actor);
        let (tree, session) = last_created(&actor);
        let deleted = actor.run(|tx| {
            assert!(tx.reserve_delete(&tree, 0)?);
            tx.delete_session(&session, 0)
        });
        assert!(matches!(deleted, Ok(LifecycleResult::Deleted { .. })));
        false
    }));
    let (_, kind, _) = create(&actor, Creates::New, &fork, &document).await;
    assert_eq!(kind, "created");
}

#[tokio::test]
async fn export_and_restore_stage_only_the_exact_committed_line_and_head() {
    let actor = actor();
    let owner = identity("owner");
    let host = actor.host();
    list_late(&actor);
    let SessionCreation::Created {
        tree_id,
        session_id,
    } = actor
        .new_session(None, &identity("browser"), &request())
        .await
        .unwrap()
    else {
        panic!("not created")
    };
    list_last(&actor);
    let op = json!({"kind":"exportSession","session":session_id});
    response(actor.admin(&owner, &op, None).await.unwrap(), 409);
    settle(&actor, &tree_id);
    let source = host.source.borrow().clone().unwrap();
    let (line, head, digest) = (source.source_line, HEAD, DIGEST);
    // The listed title is the tree's own, not one the user gave.
    let export = actor.admin(&owner, &op, None).await.unwrap();
    let text = response(export, 200).unwrap();
    assert_eq!(SessionExport::read(&text).unwrap().title, None);
    actor
        .run(|tx| tx.rename_session(&session_id, Some("given"), 100))
        .unwrap();
    let export = actor.admin(&owner, &op, None).await.unwrap();
    assert!(json!(&export).get("body").is_none());
    let text = response(export, 200).unwrap();
    assert_eq!(
        SessionExport::read(&text).unwrap().title.as_deref(),
        Some("given")
    );
    let import = json!({"kind":"importSession"});
    response(
        actor
            .admin(&owner, &import, Some("{}".into()))
            .await
            .unwrap(),
        422,
    );
    let created = response(actor.admin(&owner, &import, Some(text)).await.unwrap(), 200).unwrap();
    let result: Value = serde_json::from_str(&created).unwrap();
    assert_ne!(result["session"], session_id);
    assert_eq!(
        actor.staged_export(line.as_str(), "wrong", digest).unwrap(),
        None
    );
    assert_eq!(
        actor
            .staged_export(line.as_str(), head, digest)
            .unwrap()
            .as_ref(),
        Some(&*host.export.borrow())
    );
    actor
        .release_import(result["tree_id"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        actor.staged_export(line.as_str(), head, digest).unwrap(),
        None
    );
}

#[tokio::test]
async fn concurrent_batches_share_one_lookup_and_the_oldest_pin_is_bounded() {
    let cache = LineOwnerCache::default();
    let count = Cell::new(0);
    let lookup = || -> LocalFuture<'static, bool> {
        count.set(count.get() + 1);
        Box::pin(async {
            tokio::task::yield_now().await;
            true
        })
    };
    let (a, b) = futures_util::future::join(
        cache.owns("t", "first", lookup),
        cache.owns("t", "first", lookup),
    )
    .await;
    assert!(a && b);
    assert_eq!(count.get(), 1);
    for i in 0..1024 {
        assert!(cache.owns("t", &i.to_string(), lookup).await);
    }
    assert!(cache.owns("t", "first", lookup).await);
    assert_eq!(count.get(), 1026);
}

#[tokio::test]
async fn bounded_process_reads_stop_after_the_first_oversized_batch() {
    let groups: Vec<_> = (0..17)
        .map(|n| ProcessGroup {
            name: n.to_string(),
            runner_id: n.to_string(),
            lines: BTreeMap::new(),
        })
        .collect();
    let asked = Cell::new(0);
    let read = |_: &ProcessGroup| {
        asked.set(asked.get() + 1);
        async { Ok(json!({"processes":["x".repeat(48*1024)]})) }
    };
    assert_eq!(
        processes::collect_processes(&groups, read)
            .await
            .unwrap_err(),
        WorkspaceReadError::TooLarge
    );
    assert_eq!(asked.get(), 6);
}

#[tokio::test]
async fn a_repaired_alias_refuses_workspace_reads_before_decoding_the_verb() {
    let actor = actor();
    let row = json!({"session":"older","runner":{"name":"remote","runner_id":"earlier-machine","workspace_root":"/work","workspace_cwd":"/work"}});
    actor
        .project_directory(&projection("old", Some(row)), &[])
        .unwrap();
    let op = json!({"kind":"sessionRead","session":"older","route":"files/read"});
    let answer = actor
        .browser(&identity("browser"), &op, Some(r#"{"path":"README.md"}"#))
        .await
        .unwrap();
    assert_eq!(
        response(answer, 503).as_deref(),
        Some(r#"{"error":"runner_unavailable"}"#)
    );
}

#[tokio::test]
async fn adopt_import_rebinds_across_homes_and_refuses_unauthorized_or_invalid_inputs() {
    let (_source_actor, _, exported) = with_source().await;
    let mut parsed: Value = serde_json::from_str(&exported).unwrap();
    parsed["home_id"] = json!("source-home-other");
    parsed["source"]["runner"]["runner_id"] = json!("source-machine-old");
    parsed["source"]["settings_revision"] = json!(77);
    let cross_home_doc = parsed.to_string();

    // Fresh target actor with no settings and no paired runner yet.
    let target = HomeActor::admit(Mock {
        db: NativeDatabase::hosted(rusqlite::Connection::open_in_memory().unwrap()),
        now: Cell::new(0),
        ids: Cell::new(0),
        fail_arm: Cell::new(false),
        alarm: Cell::new(None),
        deliveries: RefCell::new(vec![]),
        failures: Cell::new(0),
        source: RefCell::new(None),
        export: RefCell::new(String::new()),
        checks: Cell::new(0),
        revoked: RefCell::new(vec![]),
        stops: RefCell::new(vec![]),
        peak: Cell::new(0),
        active: Cell::new(0),
        fail_sockets: Cell::new(false),
        presence: RefCell::new(String::new()),
        lineless: Cell::new(false),
        asked: Cell::new(0),
        routes: Cell::new(0),
        gateway: std::cell::OnceCell::new(),
        meanwhile: RefCell::default(),
        tasks: RefCell::default(),
        device: RefCell::default(),
        sent: RefCell::default(),
        edited: RefCell::default(),
        silent_line: Cell::default(),
    })
    .unwrap();
    list_late(&target);

    let owner = identity("owner");
    let non_owner = identity("browser");
    let adopt_op = json!({"kind": "importSession", "adopt": true});
    let strict_op = json!({"kind": "importSession"});

    // Non-owner caller is refused before reading body.
    assert!(matches!(
        target
            .admin(&non_owner, &adopt_op, Some(cross_home_doc.clone()))
            .await
            .unwrap(),
        HomeResponse::Refused
    ));

    // Invalid envelope and malformed history_digest are refused with 422 even with adopt.
    response(
        target
            .admin(&owner, &adopt_op, Some("{}".into()))
            .await
            .unwrap(),
        422,
    );
    let mut bad_digest = parsed.clone();
    bad_digest["export"]["history_digest"] = json!("not-a-hex-digest");
    response(
        target
            .admin(&owner, &adopt_op, Some(bad_digest.to_string()))
            .await
            .unwrap(),
        422,
    );

    // Unpaired runner name is refused with 409.
    let err = response(
        target
            .admin(&owner, &adopt_op, Some(cross_home_doc.clone()))
            .await
            .unwrap(),
        409,
    )
    .unwrap();
    assert!(err.contains("not paired"), "{err}");

    // Pair `remote` on target with a brand new machine id, still without settings.
    target
        .run(|tx| {
            tx.apply_pairing_proof(
                PairingChange::Pair("remote"),
                None,
                &PairingProof::Bound(super::super::RunnerPin {
                    machine: "target-machine-new".into(),
                    runner_key: "target-runner-pub".into(),
                    host_key: "target-host-pub".into(),
                }),
            )
        })
        .unwrap();
    let err = response(
        target
            .admin(&owner, &adopt_op, Some(cross_home_doc.clone()))
            .await
            .unwrap(),
        409,
    )
    .unwrap();
    assert!(err.contains("no settings revision"), "{err}");

    // Push target settings lacking the root template `coder`: adopt refuses 409 before staging.
    let mut missing_template = settings(&["target-user"]);
    let coder_template = missing_template.templates.remove("coder").unwrap();
    missing_template
        .templates
        .insert("other".into(), coder_template);
    missing_template.default_profile.root = Some("other".into());
    target
        .run(|tx| tx.put_settings(0, &missing_template))
        .unwrap();
    let err = response(
        target
            .admin(&owner, &adopt_op, Some(cross_home_doc.clone()))
            .await
            .unwrap(),
        409,
    )
    .unwrap();
    assert!(
        err.contains("import_refused") && err.contains("does not define root template `coder`"),
        "{err}"
    );
    assert!(target.host().deliveries.borrow().is_empty());

    // Push target settings defining `coder` with a different model: adopt refuses 409 before staging.
    let mut wrong_model = settings(&["target-user"]);
    wrong_model.templates.get_mut("coder").unwrap().model = "different-model".into();
    target.run(|tx| tx.put_settings(1, &wrong_model)).unwrap();
    let err = response(
        target
            .admin(&owner, &adopt_op, Some(cross_home_doc.clone()))
            .await
            .unwrap(),
        409,
    )
    .unwrap();
    assert!(
        err.contains("import_refused")
            && err.contains("root template `coder`")
            && err.contains("`different-model`"),
        "{err}"
    );
    assert!(target.host().deliveries.borrow().is_empty());

    // Push matching settings on target so latest revision is 3.
    target
        .run(|tx| tx.put_settings(2, &settings(&["target-user"])))
        .unwrap();

    // Strict import without adopt still refuses cross-home document.
    let strict_err = response(
        target
            .admin(&owner, &strict_op, Some(cross_home_doc.clone()))
            .await
            .unwrap(),
        409,
    )
    .unwrap();
    assert!(strict_err.contains("source-home-other"), "{strict_err}");

    // Owner import with adopt succeeds and rebinds runner_id and settings_revision.
    let created = response(
        target
            .admin(&owner, &adopt_op, Some(cross_home_doc))
            .await
            .unwrap(),
        200,
    )
    .unwrap();
    let reply: Value = serde_json::from_str(&created).unwrap();
    assert_eq!(reply["kind"], "created");
    let frame = target.host().deliveries.borrow().last().unwrap().clone();
    let TreeRequest::CreateTree(create) = serde_json::from_value(frame.body).unwrap() else {
        panic!("expected CreateTree");
    };
    assert_eq!(create.home_id, target.admitted().id());
    assert_eq!(create.runner.name, "remote");
    assert_eq!(create.runner.runner_id, "target-machine-new");
    assert_eq!(create.settings_revision, 3);
}
