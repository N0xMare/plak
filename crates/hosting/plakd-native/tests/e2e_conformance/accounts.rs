//! Scenarios 10 to 12: a session goes on after its root's account reached its
//! limit, at the reset or on another account.

use futures_util::{SinkExt as _, StreamExt as _};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::{WebSocketStream, client_async};

use plakd_wire_types::DraftImage;

use super::*;

/// What the gateway serves beside [`GATEWAY_ACCOUNT`], which accounts are at
/// their limit, and every model request it was sent.
#[derive(Default)]
pub(super) struct Accounts {
    pub(super) others: Mutex<Vec<&'static str>>,
    limits: Mutex<HashMap<&'static str, u64>>,
    requests: Mutex<Vec<Relayed>>,
}

#[derive(Clone, Debug)]
pub(super) struct Relayed {
    pub(super) account: String,
    at_ms: u64,
    refused: bool,
    pub(super) body: Value,
}

impl Relayed {
    /// The user messages the model was sent.
    pub(super) fn users(&self) -> Vec<String> {
        let input = self.body["input"].as_array().unwrap();
        input
            .iter()
            .filter(|item| item["role"] == "user")
            .map(extract_item_text)
            .collect()
    }
}

impl Accounts {
    pub(super) fn served(&self) -> Vec<String> {
        std::iter::once(GATEWAY_ACCOUNT)
            .chain(self.others.lock().unwrap().iter().copied())
            .map(str::to_owned)
            .collect()
    }

    /// Records a model request; answers the provider's refusal when the
    /// account is at its limit.
    pub(super) fn relayed(&self, account: &str, body: &Value) -> Option<String> {
        let at_ms = gw_now_ms();
        let resets_at = self
            .limits
            .lock()
            .unwrap()
            .get(account)
            .copied()
            .filter(|resets_at| at_ms < resets_at * 1000);
        self.requests.lock().unwrap().push(Relayed {
            account: account.to_owned(),
            at_ms,
            refused: resets_at.is_some(),
            body: body.clone(),
        });
        resets_at.map(|resets_at| {
            json!({"error": {"type": "usage_limit_reached", "message": "The usage limit has been reached",
                "resets_at": resets_at}})
            .to_string()
        })
    }

    pub(super) fn requests(&self) -> Vec<Relayed> {
        self.requests.lock().unwrap().clone()
    }

    /// Limits `account` for the next `seconds`; answers when that ends.
    pub(super) fn limit(&self, account: &'static str, seconds: u64) -> u64 {
        let resets_at = gw_now_ms() / 1000 + seconds;
        self.limits.lock().unwrap().insert(account, resets_at);
        resets_at
    }
}

/// The scripted replies of these scenarios. A turn may carry the notice of a
/// move after its prompt.
pub(super) fn script(
    prompt: &str,
    calls: &[&Value],
    output_of: impl Fn(&str) -> Option<String>,
) -> Option<ScriptStep> {
    let call = |name: &str, args: Value| ScriptStep::ToolCall {
        text: None,
        name: name.to_owned(),
        args,
    };
    if let Some(task) = ["hold the fort", "scout ahead"]
        .into_iter()
        .find(|task| prompt.starts_with(&format!("send someone to {task}")))
    {
        if !calls.is_empty() {
            return Some(ScriptStep::Text(format!("sent someone to {task}")));
        }
        return Some(call(
            "spawn_agent",
            json!({"template": "helper", "description": task, "prompt": task, "tier": "mutate"}),
        ));
    }
    if prompt.contains("fort held: true") {
        return Some(ScriptStep::Text("the fort was held".to_owned()));
    }
    if prompt.contains("hold the fort") {
        if calls.is_empty() {
            let command = "touch holding.flag; for i in $(seq 600); do \
                [ -f relief.flag ] && echo relieved && break; sleep 0.1; done";
            return Some(call("bash", json!({"command": command})));
        }
        let output = output_of("bash").unwrap_or_default();
        let relieved = output.contains("relieved");
        return Some(ScriptStep::Text(format!("fort held: {relieved}")));
    }
    if prompt.starts_with("leave a server running") {
        if !calls.is_empty() {
            return Some(ScriptStep::Text("it is running".to_owned()));
        }
        let args = json!({"command": "exec sleep 61", "timeout": 0});
        return Some(call("bash", args));
    }
    prompt
        .contains("<account_notice")
        .then(|| ScriptStep::Text("went on after the move".to_owned()))
}

/// What only the account that produced it may be sent back.
const REASONING: &str = "reasoning-of-the-first-account";

/// The reasoning that comes with the call for a sub-agent to hold the fort.
pub(super) fn reasoning(step: &ScriptStep, response: &str) -> Option<Value> {
    match step {
        ScriptStep::ToolCall { args, .. } if args["description"] == "hold the fort" => Some(
            json!({"type": "reasoning", "id": format!("rs_{response}"), "summary": [],
                "encrypted_content": REASONING}),
        ),
        _ => None,
    }
}

/// A client on the raw protocol.
struct Wire {
    socket: WebSocketStream<TcpStream>,
    id: u64,
    /// What arrived beside an answer and was not looked at yet.
    unread: std::collections::VecDeque<Value>,
}

impl Wire {
    /// A client that names `root_account`.
    async fn open(stack: &E2eStack) -> Self {
        Self::open_with(stack, json!(["root_account"])).await
    }

    async fn open_with(stack: &E2eStack, caps: Value) -> Self {
        let config = &stack.client_host.config;
        let url = format!("{}/wire", config.url.replacen("http", "ws", 1));
        let token = fs::read_to_string(config.bearer_file.as_ref().unwrap()).unwrap();
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            http::header::AUTHORIZATION,
            format!("Bearer {}", token.trim()).parse().unwrap(),
        );
        request
            .headers_mut()
            .insert(http::header::ORIGIN, config.url.parse().unwrap());
        let stream = TcpStream::connect(stack.host_cfg.listen).await.unwrap();
        let (socket, _) = client_async(request, stream).await.unwrap();
        let mut wire = Self {
            socket,
            id: 0,
            unread: std::collections::VecDeque::new(),
        };
        let hello =
            json!({"frame": "hello", "proto": 14, "binary_id": "e2e-accounts", "caps": caps});
        wire.send(&hello).await;
        assert_eq!(wire.read("the welcome").await["frame"], "welcome");
        wire
    }

    async fn send(&mut self, frame: &Value) {
        let frame = Message::text(frame.to_string());
        self.socket.send(frame).await.unwrap();
    }

    async fn read(&mut self, what: &str) -> Value {
        let read = async {
            loop {
                match self.socket.next().await {
                    Some(Ok(Message::Text(text))) => return serde_json::from_str(&text).unwrap(),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    other => panic!("waiting for {what}: {other:?}"),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), read)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    /// The outcome of `op`.
    async fn ask(&mut self, op: Value) -> Value {
        self.id += 1;
        let id = self.id;
        let what = op.to_string();
        self.send(&json!({"frame": "request", "id": id, "op": op}))
            .await;
        loop {
            let mut frame = self.read(&what).await;
            if frame["frame"] == "response" && frame["id"] == id {
                return frame["outcome"].take();
            }
            self.unread.push_back(frame);
        }
    }

    /// What `pick` takes from the next frame it accepts.
    async fn next<T>(&mut self, what: &str, pick: impl Fn(&Value) -> Option<T>) -> T {
        while let Some(frame) = self.unread.pop_front() {
            if let Some(value) = pick(&frame) {
                return value;
            }
        }
        loop {
            let frame = self.read(what).await;
            if let Some(value) = pick(&frame) {
                return value;
            }
        }
    }

    /// The next root account shown that satisfies `wanted`.
    async fn account(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        self.next(what, |frame| {
            let shown = &frame["observation"];
            (shown["kind"] == "root_account" && wanted(&shown["body"]))
                .then(|| shown["body"].clone())
        })
        .await
    }

    /// The next listed row's reasons that satisfy `wanted`.
    async fn reasons(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        self.next(what, |frame| {
            let shown = &frame["rows"][0]["attention"];
            (frame["frame"] == "directory" && wanted(shown)).then(|| shown.clone())
        })
        .await
    }

    /// Attaches the root of `tree`; answers the attachment.
    async fn attach(&mut self, tree: &str) -> u64 {
        let node = json!({"tree_id": tree, "agent_id": tree});
        let outcome = self.ask(json!({"op": "attach", "node": node})).await;
        outcome["ok"]["attachment"]
            .as_u64()
            .unwrap_or_else(|| panic!("not attached: {outcome}"))
    }

    /// The account that the only session is listed with.
    async fn listed_on(&mut self) -> Value {
        let op = json!({"op": "list_sessions", "include_archived": false});
        let outcome = self.ask(op).await;
        let row = &outcome["ok"]["rows"][0];
        assert!(row["session"].is_string(), "{outcome}");
        row.get("account").cloned().unwrap_or_default()
    }

    async fn watch(&mut self) {
        let op = json!({"op": "watch_sessions", "include_archived": false});
        let outcome = self.ask(op).await;
        assert_eq!(outcome["ok"]["answer"], "watching", "{outcome}");
    }
}

/// The text of the last assistant row a fresh client is shown, and every
/// user row's.
async fn transcript(stack: &E2eStack, node: &wire::NodeAddress) -> (Option<String>, Vec<String>) {
    let mut conn = Connection::open(&stack.client_host, "e2e-transcript")
        .await
        .unwrap();
    let view = conn.attach(node).await.unwrap();
    let mut users = Vec::new();
    let mut reply = None;
    for row in view.rows() {
        match &row.row {
            TranscriptRow::User { text, .. } => users.push(text.clone()),
            TranscriptRow::Assistant { text } => reply = Some(text.clone()),
            _ => {}
        }
    }
    (reply, users)
}

/// Asks to move the root of `attachment` from its first account to `to`, and
/// to resubmit `turn` there.
fn move_to(attachment: u64, to: &str, turn: Option<&Value>) -> Value {
    let mut op = json!({"op": "move_root_account", "attachment": attachment,
        "from": GATEWAY_ACCOUNT, "to": to});
    if let Some(turn) = turn {
        op["turn_id"] = turn.clone();
    }
    op
}

/// Waits until a fresh client is shown `reply` as the last answer; answers
/// every user row.
async fn replied(stack: &E2eStack, node: &wire::NodeAddress, reply: &str) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (shown, users) = transcript(stack, node).await;
        if shown.as_deref() == Some(reply) {
            return users;
        }
        assert!(Instant::now() < deadline, "no {reply:?}, last {shown:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn session(stack: &E2eStack, conn: &mut Connection) -> wire::NodeAddress {
    let runner = conn.runner("devbox").await.unwrap();
    let new = NewSession {
        request_id: uuid::Uuid::new_v4().to_string(),
        runner,
        workspace: stack.workspace.display().to_string(),
        profile: None,
        template: Some("coder".to_owned()),
        model: None,
        accounts: Vec::new(),
    };
    conn.create(new).await.unwrap().1
}

/// Stops the host and starts it again on the same state and address.
pub(super) async fn restart(stack: &mut E2eStack) {
    let host = stack.host.take().unwrap();
    host.drain(Duration::from_secs(10), true).await.unwrap();
    stack.host = Some(NativeHost::start(stack.host_cfg.clone()).await.unwrap());
    stack.runner.as_mut().unwrap().redial().await;
}

pub(super) const SECOND: &str = "openai/second";
/// The header of a one pixel PNG, which is as far as anyone here looks.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0";

pub(super) fn picture() -> DraftImage {
    DraftImage {
        name: "plan.png".to_owned(),
        media_type: "image/png".to_owned(),
        bytes: PNG.to_vec(),
        source_dimensions: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_limited_session_goes_on_once_at_the_reset_across_a_restart() {
    let mut stack = E2eStack::start().await;
    let gateway = Arc::clone(&stack.gateway.state);
    gateway.accounts.others.lock().unwrap().push(SECOND);
    let mut conn = Connection::open(&stack.client_host, "e2e-old")
        .await
        .unwrap();
    let node = session(&stack, &mut conn).await;
    let mut view = conn.attach(&node).await.unwrap();
    let mut wire = Wire::open(&stack).await;
    let attachment = wire.attach(&node.tree_id).await;
    let first = wire.account("the account", |_| true).await;
    assert_eq!(first, json!({"kind": "openai", "account": GATEWAY_ACCOUNT}));
    let mut list = Wire::open(&stack).await;
    list.watch().await;
    let mut old = Wire::open_with(&stack, json!([])).await;
    old.watch().await;

    let resets_at = gateway.accounts.limit(GATEWAY_ACCOUNT, 12);
    conn.submit(&mut view, Mode::Prompt, "sum it up".to_owned(), Vec::new())
        .await
        .unwrap();
    let limited = wire
        .account("the limit", |body| body["limit"]["resets_at"].is_u64())
        .await;
    let turn = limited["limit"]["turn_id"].clone();
    let since = limited["limit"]["since"].clone();
    assert_eq!(
        limited["limit"],
        json!({"turn_id": turn, "since": since, "resets_at": resets_at, "alternatives": [SECOND]})
    );
    let reason = json!({"reason": "usage_limit", "account": GATEWAY_ACCOUNT, "since": since});
    let row = list
        .reasons("the limited row", |row| row[0].is_object())
        .await;
    assert_eq!(row, json!([reason]));

    let ask = json!({"op": "continue_at_reset", "attachment": attachment, "turn_id": turn});
    assert_eq!(wire.ask(ask.clone()).await["ok"]["answer"], "accepted");
    let waits = wire
        .account("the wait", |body| body["limit"]["continue_at"].is_u64())
        .await;
    assert_eq!(waits["limit"]["continue_at"], resets_at);
    let mut waiting = reason.clone();
    waiting["continue_at"] = json!(resets_at);
    let is_waiting = |row: &Value| row[0]["continue_at"].is_u64();
    let row = list.reasons("the waiting row", is_waiting).await;
    assert_eq!(row, json!([waiting]));
    let row = old
        .reasons("the old client's row", |row| row[0].is_object())
        .await;
    assert_eq!(row, json!([reason]));
    let again = wire.ask(ask).await;
    assert_eq!(
        again["refused"]["reason"]["refusal"], "already_continued",
        "{again}"
    );

    restart(&mut stack).await;
    assert!(gw_now_ms() < resets_at * 1000, "the restart took too long");
    let mut wire = Wire::open(&stack).await;
    wire.attach(&node.tree_id).await;
    let waits = wire.account("the kept wait", |_| true).await;
    assert_eq!(waits["limit"]["continue_at"], resets_at);
    let mut list = Wire::open(&stack).await;
    list.watch().await;
    let row = list.reasons("the kept row", is_waiting).await;
    assert_eq!(row, json!([waiting]));

    let running = wire
        .account("the resubmitted turn", |body| body["limit"].is_null())
        .await;
    assert_eq!(running["account"], GATEWAY_ACCOUNT);
    list.reasons("the ended wait", |row| *row == json!([]))
        .await;
    wire.next("the reply", |frame| {
        (frame["observation"]["kind"] == "turn_lifecycle"
            && frame["observation"]["body"]
                .to_string()
                .contains("completed"))
        .then_some(())
    })
    .await;

    let (reply, users) = transcript(&stack, &node).await;
    assert_eq!(reply.as_deref(), Some("echo sum it up"));
    assert_eq!(users, ["sum it up", "sum it up"]);
    let requests = gateway.accounts.requests();
    let sent: Vec<(&str, bool)> = requests
        .iter()
        .map(|request| (request.account.as_str(), request.refused))
        .collect();
    assert_eq!(sent, [(GATEWAY_ACCOUNT, true), (GATEWAY_ACCOUNT, false)]);
    assert!(requests[1].at_ms >= resets_at * 1000);
    assert_eq!(requests[1].users().last().unwrap(), "sum it up");
    assert_eq!(gateway.invalid.load(Ordering::Relaxed), 0);
    stack.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_limited_session_moves_to_another_account_while_a_sub_agent_runs() {
    let settings = subagents_settings_json(&["alice@example.test"], false);
    let mut stack = E2eStack::start_with(WorkspaceInit::Git, settings).await;
    let gateway = Arc::clone(&stack.gateway.state);
    gateway.accounts.others.lock().unwrap().push(SECOND);
    let mut conn = Connection::open(&stack.client_host, "e2e-move")
        .await
        .unwrap();
    let node = session(&stack, &mut conn).await;
    let mut view = conn.attach(&node).await.unwrap();
    let first = "send someone to hold the fort";
    let reply = run_prompt_and_settle(&mut conn, &mut view, first).await;
    assert_eq!(reply, "sent someone to hold the fort");
    let holding = stack.workspace.join("holding.flag");
    wait_until(Duration::from_secs(20), "the sub-agent's command", || {
        holding.exists()
    })
    .await;

    // The root meets the limit while its sub-agent runs a command.
    let mut wire = Wire::open(&stack).await;
    assert_eq!(wire.listed_on().await, GATEWAY_ACCOUNT);
    let attachment = wire.attach(&node.tree_id).await;
    let resets_at = gateway.accounts.limit(GATEWAY_ACCOUNT, 6);
    conn.submit(&mut view, Mode::Prompt, "sum it up".to_owned(), Vec::new())
        .await
        .unwrap();
    let limited = wire
        .account("the limit", |body| body["limit"]["resets_at"].is_u64())
        .await;
    let turn = &limited["limit"]["turn_id"];
    let ask = json!({"op": "continue_at_reset", "attachment": attachment, "turn_id": turn});
    assert_eq!(wire.ask(ask).await["ok"]["answer"], "accepted");
    // It is held in the queue, and must survive the move there.
    conn.submit(
        &mut view,
        Mode::FollowUp,
        "then this".to_owned(),
        vec![picture()],
    )
    .await
    .unwrap();

    let refused = wire
        .ask(move_to(attachment, "openai/third", Some(turn)))
        .await;
    assert_eq!(
        refused["refused"]["reason"]["refusal"], "account_choice_invalid",
        "{refused}"
    );
    let moved = wire.ask(move_to(attachment, SECOND, Some(turn))).await;
    assert_eq!(moved["ok"]["answer"], "accepted", "{moved}");
    let moved = wire
        .account("the new account", |body| body["account"] == SECOND)
        .await;
    assert_eq!(moved, json!({"kind": "openai", "account": SECOND}));
    assert_eq!(Wire::open(&stack).await.listed_on().await, SECOND);
    let mut old = Wire::open_with(&stack, json!([])).await;
    assert!(old.listed_on().await.is_null());
    let users = replied(&stack, &node, "echo then this").await;
    let pictured = "then this\n[image: png 1x1 1 KB]";
    assert_eq!(users, [first, "sum it up", "sum it up", pictured]);

    // The turn went on once, on the new account and at once, with the whole
    // conversation and the notice, and without running a tool again.
    let of = |account: &str| -> Vec<Relayed> {
        let requests = gateway.accounts.requests();
        let on_it = requests.into_iter().filter(|it| it.account == account);
        on_it.collect()
    };
    let sent = of(SECOND);
    assert_eq!(sent.len(), 2);
    assert!(sent[0].at_ms < resets_at * 1000);
    let said = sent[0].users();
    let again = said.last().unwrap();
    assert!(again.starts_with("sum it up\n\n[harness]\n<account_notice"));
    assert!(again.contains(&format!("from account {GATEWAY_ACCOUNT} to {SECOND}")));
    let spawns = |request: &Relayed| {
        let input = request.body["input"].as_array().unwrap();
        input
            .iter()
            .filter(|item| item["type"] == "function_call" && item["name"] == "spawn_agent")
            .count()
    };
    assert_eq!(spawns(&sent[0]), 1);
    // The first account's reasoning went back to it, and to no other.
    let reasoned = |requests: &[Relayed]| {
        requests
            .iter()
            .any(|request| request.body.to_string().contains(REASONING))
    };
    assert!(reasoned(&of(GATEWAY_ACCOUNT)));
    assert!(!reasoned(&sent));
    assert!(sent[1].body["input"].to_string().contains("data:image/png"));
    assert_eq!(sent[1].users().last().unwrap(), "then this");
    let tree = conn.topology(&mut view).await.unwrap();
    assert_eq!(tree.nodes.len(), 2, "{tree:?}");

    // The sub-agent went on through it all, on the account it started with.
    tokio::time::sleep(Duration::from_millis(
        (resets_at * 1000).saturating_sub(gw_now_ms()),
    ))
    .await;
    let before = of(GATEWAY_ACCOUNT).len();
    fs::write(stack.workspace.join("relief.flag"), "").unwrap();
    wait_until(Duration::from_secs(20), "the sub-agent's end", || {
        of(GATEWAY_ACCOUNT).len() > before
    })
    .await;
    let last = of(GATEWAY_ACCOUNT).pop().unwrap();
    assert!(!last.refused);
    assert!(last.body["input"].to_string().contains("relieved"));
    // Its result wakes the root on the new account.
    replied(&stack, &node, "the fort was held").await;
    assert_eq!(of(SECOND).len(), 3);

    // After a restart the session still runs there, and so does a sub-agent
    // spawned since.
    drop(wire);
    drop(conn);
    restart(&mut stack).await;
    assert_eq!(Wire::open(&stack).await.listed_on().await, SECOND);
    let mut conn = Connection::open(&stack.client_host, "e2e-moved")
        .await
        .unwrap();
    let mut view = conn.attach(&node).await.unwrap();
    let before = of(GATEWAY_ACCOUNT).len();
    let reply = run_prompt_and_settle(&mut conn, &mut view, "send someone to scout ahead").await;
    assert_eq!(reply, "sent someone to scout ahead");
    wait_until(Duration::from_secs(20), "the second sub-agent", || {
        of(SECOND).iter().any(|request| {
            request.users().last().is_some_and(|text| {
                text.contains("scout ahead") && !text.starts_with("send someone")
            })
        })
    })
    .await;
    assert_eq!(of(GATEWAY_ACCOUNT).len(), before);
    assert_eq!(gateway.invalid.load(Ordering::Relaxed), 0);
    stack.shutdown().await;
}

/// A process belongs to the line that started it, so the user stops it first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_session_with_a_background_process_moves_once_that_is_stopped() {
    let stack = E2eStack::start().await;
    let gateway = Arc::clone(&stack.gateway.state);
    gateway.accounts.others.lock().unwrap().push(SECOND);
    let mut conn = Connection::open(&stack.client_host, "e2e-process")
        .await
        .unwrap();
    let node = session(&stack, &mut conn).await;
    let mut view = conn.attach(&node).await.unwrap();
    let reply = run_prompt_and_settle(&mut conn, &mut view, "leave a server running").await;
    assert_eq!(reply, "it is running");

    let mut wire = Wire::open(&stack).await;
    let attachment = wire.attach(&node.tree_id).await;
    let refused = wire.ask(move_to(attachment, SECOND, None)).await;
    let reason = &refused["refused"]["reason"];
    assert_eq!(reason["refusal"], "failed", "{refused}");
    // Its command can hold secrets, and the process list shows it anyway.
    assert_eq!(
        reason["reason"],
        "stop the session's background processes first"
    );

    let stop = json!({"op": "intent", "attachment": attachment, "blobs": [],
        "intent": {"kind": "stop_processes", "body": {"id": null, "interrupt": false}}});
    let stopped = wire.ask(stop).await;
    assert!(stopped["ok"].is_object(), "{stopped}");
    // Its end wakes the root, which records it.
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let outcome = wire.ask(move_to(attachment, SECOND, None)).await;
        if outcome["refused"]["reason"]["reason"] == "the session runs on openai/second now" {
            break;
        }
        assert!(Instant::now() < deadline, "never moved: {outcome}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // A client that stayed attached sees the reply stream, and one that
    // attaches during it what it streamed so far, behind everything the
    // session already held.
    gateway.hold.arm();
    conn.submit(
        &mut view,
        Mode::Prompt,
        "carry on".to_owned(),
        vec![picture()],
    )
    .await
    .unwrap();
    gateway.hold.wait_entered().await;
    while live_reply(&mut conn).await.as_deref() != Some("went ") {}
    let deadline = Instant::now() + Duration::from_secs(20);
    while transcript(&stack, &node).await.0.as_deref() != Some("went ") {
        assert!(Instant::now() < deadline, "the reply is not shown");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    gateway.hold.release_now();
    let users = replied(&stack, &node, "went on after the move").await;
    let pictured = "carry on\n[image: png 1x1 1 KB]";
    assert_eq!(users, ["leave a server running", pictured]);
    let last = gateway.accounts.requests().pop().unwrap();
    assert_eq!(last.account, SECOND);
    assert!(last.body["input"].to_string().contains("exec sleep 61"));
    assert_eq!(gateway.invalid.load(Ordering::Relaxed), 0);
    stack.shutdown().await;
}

/// Before its first record a session has nothing to move, and says so instead
/// of starting a move that fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_new_session_moves_once_it_started_and_not_once_it_is_archived() {
    let stack = E2eStack::start().await;
    let gateway = Arc::clone(&stack.gateway.state);
    gateway.accounts.others.lock().unwrap().push(SECOND);
    let mut wire = Wire::open(&stack).await;
    let mut conn = Connection::open(&stack.client_host, "e2e-new")
        .await
        .unwrap();
    let node = session(&stack, &mut conn).await;
    let attachment = wire.attach(&node.tree_id).await;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let outcome = wire.ask(move_to(attachment, SECOND, None)).await;
        if outcome["ok"]["answer"] == "accepted" {
            break;
        }
        let reason = &outcome["refused"]["reason"]["reason"];
        assert_eq!(*reason, "the session is still starting", "{outcome}");
        assert!(Instant::now() < deadline, "never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    wire.account("the new account", |body| body["account"] == SECOND)
        .await;
    let mut view = conn.attach(&node).await.unwrap();
    let reply = run_prompt_and_settle(&mut conn, &mut view, "sum it up").await;
    assert_eq!(reply, "went on after the move");
    let sent = gateway.accounts.requests();
    assert!(sent.iter().all(|request| request.account == SECOND));

    let rows = wire
        .ask(json!({"op": "list_sessions", "include_archived": true}))
        .await;
    let session = rows["ok"]["rows"][0]["session"].clone();
    let archive = json!({"op": "archive_session", "session": session, "archived": true});
    assert_eq!(wire.ask(archive).await["ok"]["answer"], "archive_updated");
    let mut back = move_to(attachment, GATEWAY_ACCOUNT, None);
    back["from"] = json!(SECOND);
    let refused = wire.ask(back).await;
    assert_eq!(
        refused["refused"]["reason"]["reason"], "the session is archived",
        "{refused}"
    );
    stack.shutdown().await;
}
