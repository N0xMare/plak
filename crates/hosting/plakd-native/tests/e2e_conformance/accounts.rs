//! Scenario 10: a session goes on after its root's account reached its limit.

use futures_util::{SinkExt as _, StreamExt as _};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::{WebSocketStream, client_async};

use super::*;

/// What the gateway serves beside [`GATEWAY_ACCOUNT`], which accounts are at
/// their limit, and every model request it was sent.
#[derive(Default)]
pub(super) struct Accounts {
    others: Mutex<Vec<&'static str>>,
    limits: Mutex<HashMap<&'static str, u64>>,
    requests: Mutex<Vec<Relayed>>,
}

#[derive(Clone, Debug)]
struct Relayed {
    account: String,
    at_ms: u64,
    refused: bool,
    body: Value,
}

impl Relayed {
    /// The user messages the model was sent.
    fn users(&self) -> Vec<String> {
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

    fn requests(&self) -> Vec<Relayed> {
        self.requests.lock().unwrap().clone()
    }

    /// Limits `account` for the next `seconds`; answers when that ends.
    fn limit(&self, account: &'static str, seconds: u64) -> u64 {
        let resets_at = gw_now_ms() / 1000 + seconds;
        self.limits.lock().unwrap().insert(account, resets_at);
        resets_at
    }
}

/// The scripted replies of this scenario.
pub(super) fn script(
    _prompt: &str,
    _calls: &[&Value],
    _output_of: impl Fn(&str) -> Option<String>,
) -> Option<ScriptStep> {
    None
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
async fn restart(stack: &mut E2eStack) {
    let host = stack.host.take().unwrap();
    host.drain(Duration::from_secs(10), true).await.unwrap();
    stack.host = Some(NativeHost::start(stack.host_cfg.clone()).await.unwrap());
    stack.runner.as_mut().unwrap().redial().await;
}

const SECOND: &str = "openai/second";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_limited_session_goes_on_once_at_the_reset_across_a_restart() {
    let mut stack = E2eStack::start().await;
    let gateway = Arc::clone(&stack.gateway.state);
    gateway.accounts.others.lock().unwrap().push(SECOND);
    let mut conn = Connection::open(&stack.client_host, "e2e-old")
        .await
        .unwrap();
    let node = session(&stack, &mut conn).await;
    let view = conn.attach(&node).await.unwrap();
    let mut wire = Wire::open(&stack).await;
    let attachment = wire.attach(&node.tree_id).await;
    let first = wire.account("the account", |_| true).await;
    assert_eq!(first, json!({"kind": "openai", "account": GATEWAY_ACCOUNT}));
    let mut list = Wire::open(&stack).await;
    list.watch().await;
    let mut old = Wire::open_with(&stack, json!([])).await;
    old.watch().await;

    let resets_at = gateway.accounts.limit(GATEWAY_ACCOUNT, 12);
    conn.submit(&view, Mode::Prompt, "sum it up".to_owned(), Vec::new())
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
