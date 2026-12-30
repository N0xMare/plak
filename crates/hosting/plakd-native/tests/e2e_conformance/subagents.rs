//! People watching and messaging sub-agents from several devices, over raw
//! sockets of the real host.

use futures_util::{SinkExt as _, StreamExt as _};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use super::*;

/// What the user writes to the sub-agent, in the order it is sent.
const WORDS: [&str; 3] = ["check the lexer", "and the docs", "one more thing"];
/// What the sub-agent streams while the first two messages arrive.
pub(super) const READING: &str = "Reading the parser from the top, one rule after the other.";

/// The scripted reply of this scenario's root and sub-agent, if it is one of
/// them.
pub(super) fn script(users: &str, prompt: &str, calls: usize) -> Option<ScriptStep> {
    let call = |name: &str, args: Value| {
        Some(ScriptStep::ToolCall {
            text: None,
            name: name.to_owned(),
            args,
        })
    };
    let bash = |command: String| call("bash", json!({ "command": command }));
    if users.contains("pair-child") {
        // The user's words in the order the model reads them.
        let mut heard: Vec<_> = WORDS
            .iter()
            .flat_map(|words| users.match_indices(words))
            .collect();
        heard.sort_unstable();
        return match (heard.is_empty(), calls) {
            (true, 0) => bash(
                "echo >> ran; for i in $(seq 3000); do [ -e go ] && break; sleep 0.02; done"
                    .to_owned(),
            ),
            (true, _) => Some(ScriptStep::Text(READING.to_owned())),
            (false, _) => {
                let heard: Vec<_> = heard.into_iter().map(|(_, words)| words).collect();
                Some(ScriptStep::Text(format!("heard: {}", heard.join(", "))))
            }
        };
    }
    if users.contains("pair up") {
        if prompt == "pair up" && calls == 0 {
            return call(
                "spawn_agent",
                json!({"template": "helper", "description": "reader",
                    "prompt": "pair-child: read the parser", "tier": "mutate"}),
            );
        }
        // Each notice this root has read, in order.
        let told: Vec<_> = users
            .split("The user wrote this to your sub-agent c1.")
            .skip(1)
            .map(|notice| {
                let quoted = WORDS.iter().filter(|words| notice.contains(*words));
                *quoted.min_by_key(|words| notice.find(*words)).unwrap()
            })
            .collect();
        return Some(ScriptStep::Text(format!("told: {}", told.join(", "))));
    }
    None
}

/// The sub-agent's transcript as one device shows it, and what its socket said
/// beside it.
struct Screen {
    socket: WebSocketStream<TcpStream>,
    /// The last request's id.
    asked: u64,
    rows: BTreeMap<String, Value>,
    /// Live text chunks applied.
    chunks: usize,
    answers: HashMap<u64, Value>,
    /// Turns of the root this device saw start.
    root_turns: usize,
    /// The root's rows, from its newest baseline.
    root: Vec<Value>,
    /// The kinds of observation this device was sent.
    kinds: BTreeSet<String>,
}

/// A row key that sorts as the wire orders it.
fn key(key: &Value) -> String {
    let number = |field: &str| key[field].as_u64().unwrap_or_default();
    let lane = key["lane"].to_string();
    format!(
        "{:020}{lane:>12}{:010}",
        number("anchor"),
        number("ordinal")
    )
}

impl Screen {
    /// Attaches to the root `node` as a device that knows `caps` and opens the
    /// transcript of c1.
    async fn open(stack: &E2eStack, node: &wire::NodeAddress, caps: &[&str]) -> Self {
        let address = stack.host_cfg.listen;
        let mut request = format!("ws://{address}/wire")
            .into_client_request()
            .unwrap();
        let root = stack.host_cfg.state_dir.parent().unwrap();
        let token = fs::read_to_string(root.join("client-bearer.token")).unwrap();
        let bearer = format!("Bearer {}", token.trim());
        let headers = request.headers_mut();
        headers.insert("origin", format!("http://{address}").parse().unwrap());
        headers.insert("authorization", bearer.parse().unwrap());
        let tcp = TcpStream::connect(address).await.unwrap();
        let (socket, _) = tokio_tungstenite::client_async(request, tcp).await.unwrap();
        let mut screen = Self {
            socket,
            asked: 0,
            rows: BTreeMap::new(),
            chunks: 0,
            answers: HashMap::new(),
            root_turns: 0,
            root: Vec::new(),
            kinds: BTreeSet::new(),
        };
        let caps = json!(caps);
        screen
            .say(&json!({"frame": "hello", "proto": 14, "binary_id": "device", "caps": caps}))
            .await;
        assert_eq!(screen.frame().await["caps"], caps);
        screen.ask(json!({"op": "attach", "node": node})).await;
        screen
            .until("the attachment", |screen| screen.answers.contains_key(&1))
            .await;
        let open = json!({"kind": "open_agent_transcript", "body": {"agent_id": "c1"}});
        screen.intent(&open, None).await;
        let tree = json!({"kind": "refresh_topology_tree"});
        screen.intent(&tree, None).await;
        screen.root_turns = 0;
        screen
            .until("the transcript and the tree", |screen| {
                !screen.rows.is_empty() && screen.kinds.contains("topology_navigator_snapshot")
            })
            .await;
        screen
    }

    async fn say(&mut self, frame: &Value) {
        let text = Message::Text(frame.to_string().into());
        self.socket.send(text).await.unwrap();
    }

    async fn ask(&mut self, op: Value) -> u64 {
        self.asked += 1;
        self.say(&json!({"frame": "request", "id": self.asked, "op": op}))
            .await;
        self.asked
    }

    async fn frame(&mut self) -> Value {
        loop {
            let message = self.socket.next().await.expect("the socket stays open");
            if let Message::Text(text) = message.unwrap() {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    async fn intent(&mut self, intent: &Value, draft: Option<&str>) -> u64 {
        let mut op = json!({"op": "intent", "attachment": 1, "intent": intent, "blobs": []});
        if let Some(draft) = draft {
            op["client_id"] = json!(draft);
        }
        self.ask(op).await
    }

    /// Writes `words` to c1 as the message `draft`.
    async fn write(&mut self, words: &str, draft: &str) -> u64 {
        let mail = json!({"kind": "mail_topology_node",
            "body": {"agent_id": "c1", "message": words, "urgent": false}});
        self.intent(&mail, Some(draft)).await
    }

    /// The answer to request `id`.
    async fn answer(&mut self, id: u64) -> Value {
        self.until("an answer", |screen| screen.answers.contains_key(&id))
            .await;
        self.answers.remove(&id).unwrap()
    }

    async fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let wait = async {
            while !done(self) {
                let frame = self.frame().await;
                self.apply(&frame);
            }
        };
        let waited = tokio::time::timeout(Duration::from_secs(20), wait).await;
        assert!(
            waited.is_ok(),
            "no {what}: {:#?} {:#?}",
            self.shown(),
            self.root
        );
    }

    fn apply(&mut self, frame: &Value) {
        let body = &frame["observation"]["body"];
        if let Some(kind) = frame["observation"]["kind"].as_str() {
            self.kinds.insert(kind.to_owned());
        }
        match (
            frame["frame"].as_str(),
            frame["observation"]["kind"].as_str(),
        ) {
            (Some("response"), _) => {
                let id = frame["id"].as_u64().unwrap();
                self.answers.insert(id, frame["outcome"].clone());
            }
            (Some("snapshot"), _) => {
                let items = frame["items"].as_array().unwrap();
                if frame["scope"] == json!({"agent": "c1"}) {
                    let rows = items
                        .iter()
                        .map(|item| (key(&item["key"]), item["row"].clone()));
                    self.rows = rows.collect();
                } else {
                    self.root = items.iter().map(|item| item["row"].clone()).collect();
                }
            }
            (_, Some("transcript_patch")) => {
                for gone in body["deletes"].as_array().unwrap() {
                    self.rows.remove(&key(gone));
                }
                for item in body["upserts"].as_array().unwrap() {
                    self.rows.insert(key(&item["key"]), item["row"].clone());
                }
            }
            (_, Some("agent_transcript_stream")) => {
                self.chunks += 1;
                let row = self
                    .rows
                    .entry(key(&body["row"]))
                    .or_insert_with(|| json!({"kind": "live", "text": ""}));
                let text = row["text"].as_str().unwrap().to_owned();
                assert_eq!(body["offset"], text.len(), "a gap in the live text");
                row["text"] = json!(text + body["text"].as_str().unwrap());
            }
            (_, Some("turn_lifecycle")) if body["phase"] == "admitted" => self.root_turns += 1,
            _ => {}
        }
    }

    /// Each row with text, as its kind and text.
    fn shown(&self) -> Vec<(String, String)> {
        let text = |field: &Value| field.as_str().unwrap_or_default().to_owned();
        self.rows
            .values()
            .filter(|row| !text(&row["text"]).is_empty())
            .map(|row| (text(&row["kind"]), text(&row["text"])))
            .collect()
    }

    /// The user's own messages, which alone say when they were sent.
    fn user_words(&self) -> Vec<String> {
        let rows = self.rows.values().filter(|row| row["sent_at_ms"].is_u64());
        rows.map(|row| row["text"].as_str().unwrap().to_owned())
            .collect()
    }

    fn root_says(&self, text: &str) -> bool {
        self.root.iter().any(|row| row["text"] == text)
    }

    /// Whether the sub-agent said `text`, all of it and stored.
    fn says(&self, text: &str) -> bool {
        let said = ("assistant".to_owned(), text.to_owned());
        self.shown().contains(&said)
    }
}

/// The frames a client gets only when it names `agent_updates`.
const UPDATES: [&str; 2] = ["agent_activity", "agent_transcript_stream"];

/// Two devices watch one sub-agent stream and both write to it. One loses its
/// connection before it reads the answer and sends the message again. The
/// sub-agent reads each message once, in the order they arrived; one more
/// starts it again after it finished. Its parent reads a notice of each and
/// is not started by any. A device that names no optional function gets none
/// of the new frames and still ends with the same transcript.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_devices_watch_and_message_a_sub_agent() {
    let settings = subagents_settings_json(&["alice@example.test"], false);
    let stack = E2eStack::start_with(WorkspaceInit::Git, settings).await;
    let mut conn = Connection::open(&stack.client_host, "pair").await.unwrap();
    let node = session(&stack, &mut conn).await;
    let mut view = conn.attach(&node).await.unwrap();
    let hold = &stack.gateway.state.hold;
    assert_eq!(
        run_prompt_and_settle(&mut conn, &mut view, "pair up").await,
        "told: "
    );

    // Both devices show the reply as far as it streamed.
    let caps = ["agent_updates"];
    let mut phone = Screen::open(&stack, &node, &caps).await;
    let mut laptop = Screen::open(&stack, &node, &caps).await;
    let mut old = Screen::open(&stack, &node, &[]).await;
    laptop
        .until("the sub-agent's first call", |screen| {
            screen.rows.values().any(|row| row["kind"] == "tool")
        })
        .await;
    hold.arm();
    fs::write(stack.workspace.join("go"), "").unwrap();
    tokio::time::timeout(Duration::from_secs(20), hold.wait_entered())
        .await
        .expect("the sub-agent replies");
    for device in [&mut phone, &mut laptop] {
        device.until("live text", |screen| screen.chunks > 0).await;
        let (kind, text) = device.shown().pop().unwrap();
        assert_eq!(kind, "live");
        assert!(READING.starts_with(&text) && text != READING, "{text:?}");
        device
            .until("what the sub-agent does now", |screen| {
                UPDATES.iter().all(|kind| screen.kinds.contains(*kind))
            })
            .await;
    }

    // The phone's connection drops with the answer unread.
    let (first, second) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    phone.write(WORDS[0], &first).await;
    laptop
        .until("the message", |screen| {
            screen
                .root
                .iter()
                .any(|row| row.to_string().contains(WORDS[0]))
        })
        .await;
    drop(phone);
    let id = laptop.write(WORDS[1], &second).await;
    assert_eq!(laptop.answer(id).await["ok"]["duplicate"], false);
    let mut phone = Screen::open(&stack, &node, &caps).await;
    let id = phone.write(WORDS[0], &first).await;
    assert_eq!(phone.answer(id).await["ok"]["duplicate"], true);
    assert_eq!(laptop.root_turns, 0, "a notice starts no turn");

    // The turn that was running takes both.
    hold.release_now();
    let reply = format!("heard: {}, {}", WORDS[0], WORDS[1]);
    for device in [&mut phone, &mut laptop] {
        device
            .until("the reply", |screen| screen.says(&reply))
            .await;
        assert_eq!(device.user_words(), WORDS[..2]);
        assert!(device.says(READING), "{:?}", device.shown());
    }

    // The sub-agent finished, which starts its parent; it reads both notices.
    let told = |count: usize| format!("told: {}", WORDS[..count].join(", "));
    laptop
        .until("the parent's turn", |screen| screen.root_says(&told(2)))
        .await;
    let turns = laptop.root_turns;
    let last = uuid::Uuid::new_v4().to_string();
    let id = laptop.write(WORDS[2], &last).await;
    assert!(laptop.answer(id).await["ok"].is_object());
    let reply = format!("heard: {}", WORDS.join(", "));
    for device in [&mut phone, &mut laptop] {
        device
            .until("the next turn", |screen| screen.says(&reply))
            .await;
        assert_eq!(device.user_words(), WORDS);
    }
    assert_eq!(phone.shown(), laptop.shown());
    old.until("the same transcript", |screen| {
        screen.shown() == laptop.shown()
    })
    .await;
    for kind in UPDATES {
        assert!(!old.kinds.contains(kind), "{:?}", old.kinds);
    }
    laptop
        .until("the parent's next turn", |screen| {
            screen.root_says(&told(3))
        })
        .await;
    assert_eq!(
        laptop.root_turns,
        turns + 1,
        "only the finished agent starts it"
    );
    let notices = laptop.root.iter().filter(|row| row["kind"] == "notice");
    let notices: Vec<_> = notices
        .filter_map(|row| row["text"].as_str())
        .filter(|text| text.starts_with("message from the user to c1"))
        .collect();
    assert_eq!(notices.len(), 3, "{notices:?}");
    // Each result that started the parent is told once, also after a reload.
    let results = |screen: &Screen| -> Vec<_> {
        let text = screen.root.iter().filter_map(|row| row["text"].as_str());
        let told = text.filter(|text| text.starts_with("result · #c1"));
        told.map(str::to_owned).collect()
    };
    let told = results(&laptop);
    let answers = [&WORDS[..2], &WORDS].map(|words| format!("heard: {}", words.join(", ")));
    assert_eq!(told.len(), 2, "{told:?}");
    for ((line, answer), attempt) in told.iter().zip(answers).zip(1..) {
        assert_eq!(
            *line,
            format!("result · #c1 · a{attempt} · completed · said: {answer}")
        );
    }
    let mut fresh = Screen::open(&stack, &node, &[]).await;
    let last = |screen: &Screen| screen.root_says(&format!("told: {}", WORDS.join(", ")));
    fresh.until("the parent's last turn", last).await;
    assert_eq!(results(&fresh), results(&laptop));
    stack.shutdown().await;
}

/// A sub-agent whose runner restarts under its command says that its turn needs
/// a recovery. The user's next message starts it again and it answers. The
/// command never runs again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sub_agent_cut_short_by_its_runner_goes_on_with_the_next_message() {
    let settings = subagents_settings_json(&["alice@example.test"], false);
    let mut stack = E2eStack::start_with(WorkspaceInit::Git, settings).await;
    let mut conn = Connection::open(&stack.client_host, "cut").await.unwrap();
    let node = session(&stack, &mut conn).await;
    let mut view = conn.attach(&node).await.unwrap();
    run_prompt_and_settle(&mut conn, &mut view, "pair up").await;
    let mut screen = Screen::open(&stack, &node, &["agent_updates"]).await;
    recovery::cut_short(&mut stack, 1).await;
    screen
        .until("the end of its turn", |screen| {
            screen
                .rows
                .values()
                .any(|row| row["remedy"]["code"] == "recover_session")
        })
        .await;

    let draft = uuid::Uuid::new_v4().to_string();
    let id = screen.write(WORDS[0], &draft).await;
    assert!(screen.answer(id).await["ok"].is_object());
    let reply = format!("heard: {}", WORDS[0]);
    screen
        .until("the reply", |screen| screen.says(&reply))
        .await;
    assert_eq!(recovery::ran(&stack), 1);
    let mut fresh = Screen::open(&stack, &node, &["agent_updates"]).await;
    fresh.until("the reply", |screen| screen.says(&reply)).await;
    assert_eq!(fresh.shown(), screen.shown());
    stack.shutdown().await;
}

/// A new session on the stack's runner and workspace.
pub(super) async fn session(stack: &E2eStack, conn: &mut Connection) -> wire::NodeAddress {
    let runner = conn.runner("devbox").await.unwrap();
    let session = NewSession {
        request_id: uuid::Uuid::new_v4().to_string(),
        runner,
        workspace: stack.workspace.display().to_string(),
        profile: None,
        template: Some("coder".to_owned()),
        model: None,
        accounts: Vec::new(),
    };
    conn.create(session).await.unwrap().1
}
