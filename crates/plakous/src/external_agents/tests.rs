use std::collections::VecDeque;
use std::str::FromStr as _;
use std::sync::{Arc, Mutex};

use plakous_model::{
    AttemptId, CallId, HttpRequest, HttpResponse, HttpResponseFuture, HttpTransport,
    HttpTransportError, HttpTransportErrorKind, RunId, ToolCorrelation, ToolEffect, ToolName,
    TurnId,
};
use plakous_tools::internal::{
    authorization_binding, authorization_grant, bind_effect_dispatch, executor, tool_context,
};
use plakous_tools::{
    EffectAuthorizationGrantSource, ExecutionEnvironment, FrozenToolRegistry, ProgressSink,
    ToolInvocationRequest, ToolOutcomeKind, ToolPack as _, ToolPolicyRevision, ToolRegistryBuilder,
};
use serde_json::{Value, json};

use super::*;

const PAT: &str = "sgamp_user_fixture-token";
const THREAD: &str = "T-0f1e2d3c-4b5a-4968-8776-655443322110";

/// One scripted answer: a status, headers and body, or a transport failure.
enum Reply {
    Answer(u16, Vec<(&'static str, &'static str)>, Vec<u8>),
    Fail(HttpTransportErrorKind),
}

#[derive(Debug)]
struct Seen {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: String,
}

#[derive(Default)]
struct Fake {
    replies: Mutex<VecDeque<Reply>>,
    seen: Mutex<Vec<Seen>>,
}

impl Fake {
    fn new(replies: Vec<Reply>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::default(),
        })
    }

    fn seen(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

impl HttpTransport for Fake {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        self.seen.lock().unwrap().push(Seen {
            method: request.method().to_owned(),
            url: request.url().to_owned(),
            headers: request
                .headers()
                .iter()
                .map(|(name, value)| (name.clone(), String::from_utf8(value.clone()).unwrap()))
                .collect(),
            body: String::from_utf8(request.body_bytes().to_vec()).unwrap(),
        });
        let reply = self.replies.lock().unwrap().pop_front();
        Box::pin(async move {
            match reply.expect("an unscripted request was sent") {
                Reply::Answer(status, headers, body) => {
                    // Two chunks, so the bounded reader joins them.
                    let middle = body.len() / 2;
                    let chunks = vec![Ok(body[..middle].to_vec()), Ok(body[middle..].to_vec())];
                    Ok(HttpResponse::new(
                        status,
                        headers
                            .into_iter()
                            .map(|(name, value)| (name.to_owned(), value.as_bytes().to_vec()))
                            .collect(),
                        Box::pin(futures_util::stream::iter(chunks)),
                    ))
                }
                Reply::Fail(kind) => Err(HttpTransportError::new(kind, "fixture exchange failed")),
            }
        })
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "fixtures pass json! literals"
)]
fn ok(status: u16, body: Value) -> Reply {
    Reply::Answer(
        status,
        vec![("content-type", "application/json")],
        serde_json::to_vec(&body).unwrap(),
    )
}

fn refused(status: u16, error: &str) -> Reply {
    ok(status, json!({ "error": error }))
}

fn agent(fake: &Arc<Fake>) -> AmpExternalAgent {
    AmpExternalAgent::new(fake.clone(), AmpEndpoint::default(), PAT).unwrap()
}

fn header<'a>(seen: &'a Seen, name: &str) -> Option<&'a str> {
    seen.headers
        .iter()
        .find(|(field, _)| field == name)
        .map(|(_, value)| value.as_str())
}

fn thread_id() -> ExternalThreadId {
    ExternalThreadId::new(THREAD).unwrap()
}

#[test]
fn endpoints_admit_https_or_loopback_http_and_only_the_api_path() {
    for (base, origin) in [
        ("https://ampcode.com", "https://ampcode.com"),
        ("https://ampcode.com/", "https://ampcode.com"),
        ("https://AMP.Example.com/api/v2", "https://amp.example.com"),
        (
            "https://amp.example.com:8443/api/v2/",
            "https://amp.example.com:8443",
        ),
        ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
        ("http://[::1]:9/api/v2", "http://[::1]:9"),
        ("http://localhost:3000", "http://localhost:3000"),
        ("https://ampcode.com:443", "https://ampcode.com"),
    ] {
        assert_eq!(AmpEndpoint::new(base).unwrap().origin(), origin, "{base}");
    }
    for base in [
        "ampcode.com",
        "http://ampcode.com",
        "http://127.0.0.1",
        "http://10.0.0.1:80",
        "ftp://ampcode.com",
        "https://user:pass@ampcode.com",
        "https://ampcode.com/api/v1",
        "https://ampcode.com/api/v2?x=1",
        "https://ampcode.com/api/v2#f",
        "https://ampcode.com/other",
        "https:///api/v2",
        "https://amp code.com",
        "https://[",
        "https://ampcode.com:99999",
        "https://ampcode.com@evil.example",
        "https://evil.example\\@ampcode.com",
        "http://localhost",
        "http://127.0.0.1:0",
    ] {
        assert!(AmpEndpoint::new(base).is_err(), "{base}");
    }
}

#[test]
fn thread_ids_are_one_safe_path_segment() {
    for id in [THREAD, "T-1", "abc_DEF-123", &"a".repeat(128)] {
        assert!(ExternalThreadId::new(id).is_ok(), "{id}");
    }
    for id in [
        "",
        ".",
        "..",
        "../actor",
        "T-1/../../actor",
        "T-1/metadata",
        "T-1%2F..",
        "%2e%2e",
        "T-1?limit=1",
        "T-1#x",
        "T 1",
        "T-1\n",
        "T-1.json",
        "Т-1",
        &"a".repeat(129),
    ] {
        let error = ExternalThreadId::new(id).unwrap_err();
        assert_eq!(error.code(), "invalid_request", "{id:?}");
    }
}

#[test]
fn tokens_must_be_visible_ascii() {
    let fake = Fake::new(Vec::new());
    for token in ["", "a b", "tok\r\nX-Injected: 1", "tök"] {
        assert!(AmpExternalAgent::new(fake.clone(), AmpEndpoint::default(), token).is_err());
    }
}

#[tokio::test]
async fn actor_reads_the_credentials_scopes_with_a_bearer_token() {
    let fake = Fake::new(vec![ok(
        200,
        json!({ "actor": { "type": "user", "id": "user_1",
            "scopes": ["amp.api:threads:write", "amp.api:threads.meta:read"] } }),
    )]);
    let actor = agent(&fake).actor().await.unwrap();
    assert_eq!(actor.kind, "user");
    assert_eq!(
        actor.scopes,
        ["amp.api:threads:write", "amp.api:threads.meta:read"]
    );
    let [seen] = fake.seen().try_into().unwrap();
    assert_eq!(
        (seen.method.as_str(), seen.url.as_str()),
        ("GET", "https://ampcode.com/api/v2/actor")
    );
    assert_eq!(
        header(&seen, "authorization"),
        Some(format!("Bearer {PAT}").as_str())
    );
    assert_eq!(header(&seen, "accept"), Some("application/json"));
    assert_eq!(header(&seen, "content-type"), None);
}

#[tokio::test]
async fn spawn_posts_only_the_fields_set_and_reports_a_pending_thread() {
    let fake = Fake::new(vec![
        ok(
            201,
            json!({ "thread": { "id": THREAD,
            "url": format!("https://ampcode.com/threads/{THREAD}"), "agentMode": "smart" } }),
        ),
        ok(
            201,
            json!({ "thread": { "id": "T-2", "url": "https://evil.example/phish", "agentMode": "rush" } }),
        ),
    ]);
    let amp = agent(&fake);
    let thread = amp
        .spawn(SpawnRequest {
            message: "Fix CI".to_owned(),
            project: Some("acme/web".to_owned()),
            agent_mode: Some("smart".to_owned()),
            title: Some("CI".to_owned()),
            labels: vec!["CI-Failure".to_owned()],
            orb_provider: Some("builtin".to_owned()),
            orb_size: Some("a1.small".to_owned()),
            space_id: Some("T-00000000-0000-4000-8000-000000000000".to_owned()),
            orb_sandbox: Some("isolated".to_owned()),
        })
        .await
        .unwrap();
    assert_eq!(thread.id.as_str(), THREAD);
    assert_eq!(thread.state, ExternalAgentState::Pending);
    assert_eq!(thread.agent_mode.as_deref(), Some("smart"));
    assert_eq!(thread.labels, ["ci-failure"]);
    let minimal = amp
        .spawn(SpawnRequest {
            message: "Only a message".to_owned(),
            ..SpawnRequest::default()
        })
        .await
        .unwrap();
    // The URL is always the endpoint's own, whatever the platform reports.
    assert_eq!(minimal.url, "https://ampcode.com/threads/T-2");
    let [full, bare] = fake.seen().try_into().unwrap();
    assert_eq!(
        (full.method.as_str(), full.url.as_str()),
        ("POST", "https://ampcode.com/api/v2/threads")
    );
    assert_eq!(header(&full, "content-type"), Some("application/json"));
    assert_eq!(
        serde_json::from_str::<Value>(&full.body).unwrap(),
        json!({ "message": "Fix CI", "project": "acme/web", "agentMode": "smart", "title": "CI",
            "labels": ["ci-failure"], "orbProvider": "builtin", "orbSize": "a1.small",
            "spaceID": "T-00000000-0000-4000-8000-000000000000", "orbSandbox": "isolated" })
    );
    assert_eq!(
        serde_json::from_str::<Value>(&bare.body).unwrap(),
        json!({ "message": "Only a message" })
    );
}

#[tokio::test]
async fn spawn_refuses_invalid_fields_before_sending() {
    let fake = Fake::new(Vec::new());
    let amp = agent(&fake);
    let base = || SpawnRequest {
        message: "go".to_owned(),
        ..SpawnRequest::default()
    };
    for request in [
        SpawnRequest {
            message: "  ".to_owned(),
            ..base()
        },
        SpawnRequest {
            project: Some("a/b/c".to_owned()),
            ..base()
        },
        SpawnRequest {
            project: Some("a b".to_owned()),
            ..base()
        },
        SpawnRequest {
            labels: vec!["has space".to_owned()],
            ..base()
        },
        SpawnRequest {
            labels: vec!["x".to_owned(); 21],
            ..base()
        },
        SpawnRequest {
            orb_size: Some("a1/small".to_owned()),
            ..base()
        },
        SpawnRequest {
            space_id: Some("T-NOT-A-UUID".to_owned()),
            ..base()
        },
        SpawnRequest {
            title: Some("x\u{7}".to_owned()),
            ..base()
        },
        SpawnRequest {
            agent_mode: Some("m".repeat(129)),
            ..base()
        },
    ] {
        assert_eq!(
            amp.spawn(request).await.unwrap_err().code(),
            "invalid_request"
        );
    }
    assert!(fake.seen().is_empty());
}

#[tokio::test]
async fn list_pages_the_users_threads_with_an_encoded_cursor() {
    let fake = Fake::new(vec![ok(
        200,
        json!({ "nextCursor": "page-2", "threads": [
            { "id": THREAD, "creatorUserID": "u", "title": "One", "archived": false,
              "agentState": { "state": "working", "updatedAt": "2026-12-08T00:00:00Z" },
              "labels": ["ci"], "updatedAt": "2026-12-08T00:00:01Z", "futureField": 1 },
            { "id": "T-2", "creatorUserID": "u", "archived": true }
        ] }),
    )]);
    let page = agent(&fake)
        .list(ListRequest {
            limit: Some(5),
            cursor: Some("a/b=c&d".to_owned()),
        })
        .await
        .unwrap();
    assert_eq!(page.next_cursor.as_deref(), Some("page-2"));
    assert_eq!(page.threads[0].state, ExternalAgentState::Working);
    assert_eq!(page.threads[0].title.as_deref(), Some("One"));
    assert_eq!(
        page.threads[0].url,
        format!("https://ampcode.com/threads/{THREAD}")
    );
    assert_eq!(page.threads[1].state, ExternalAgentState::Pending);
    assert!(page.threads[1].archived);
    let [seen] = fake.seen().try_into().unwrap();
    assert_eq!(
        seen.url,
        "https://ampcode.com/api/v2/user/threads?limit=5&cursor=a%2Fb%3Dc%26d"
    );
    for limit in [0, 101] {
        let request = ListRequest {
            limit: Some(limit),
            cursor: None,
        };
        assert_eq!(
            agent(&fake).list(request).await.unwrap_err().code(),
            "invalid_request"
        );
    }
}

#[tokio::test]
async fn status_reads_every_agent_state_with_its_metadata() {
    let metadata = |state: Option<&str>| {
        let mut thread = json!({ "id": THREAD, "creatorUserID": "u", "title": "Fix CI",
            "archived": false, "labels": ["ci"], "stats": { "messageCount": 7, "userMessageCount": 1 },
            "subThreads": [{ "id": "T-sub", "creatorUserID": "u",
                "agentState": { "state": "idle", "updatedAt": "2026-12-08T00:00:00Z" } }] });
        if let Some(state) = state {
            thread["agentState"] = json!({ "state": state, "updatedAt": "2026-12-08T00:00:02Z" });
        }
        ok(200, thread)
    };
    let cases = [
        (Some("working"), ExternalAgentState::Working),
        (Some("idle"), ExternalAgentState::Idle),
        (
            Some("awaiting_approval"),
            ExternalAgentState::AwaitingApproval,
        ),
        (Some("error"), ExternalAgentState::Error),
        (Some("hibernating"), ExternalAgentState::Unknown),
        (None, ExternalAgentState::Pending),
    ];
    let fake = Fake::new(cases.iter().map(|(state, _)| metadata(*state)).collect());
    let amp = agent(&fake);
    for (state, expected) in cases {
        let status = amp.status(thread_id()).await.unwrap();
        assert_eq!(status.thread.state, expected, "{state:?}");
        assert_eq!(status.thread.title.as_deref(), Some("Fix CI"));
        assert_eq!(status.thread.labels, ["ci"]);
        assert_eq!(status.message_count, Some(7));
        assert_eq!(status.sub_threads[0].id.as_str(), "T-sub");
        assert_eq!(status.sub_threads[0].state, ExternalAgentState::Idle);
        assert_eq!(status.state_updated_at.is_some(), state.is_some());
    }
    for seen in fake.seen() {
        assert_eq!(
            seen.url,
            format!("https://ampcode.com/api/v2/threads/{THREAD}/metadata")
        );
    }
}

#[tokio::test]
async fn read_reduces_messages_to_bounded_text() {
    let long = "x".repeat(20 * 1024);
    let fake = Fake::new(vec![ok(
        200,
        json!({ "nextCursor": "c2", "messages": [
            { "messageID": "m1", "role": "user", "createdAt": "2026-12-08T00:00:00Z",
              "content": [{ "type": "text", "text": "Fix CI" }] },
            { "messageID": 2, "role": "assistant", "content": [
                { "type": "thinking", "thinking": "secret reasoning" },
                { "type": "text", "text": "Looking." },
                { "type": "tool_use", "id": "t1", "name": "Bash", "input": { "cmd": "ls" } }] },
            { "messageID": "m3", "role": "user", "content": [
                { "type": "tool_result", "toolUseID": "t1", "run": { "status": "error" } }] },
            { "messageID": "m4", "role": "assistant", "content": long },
            { "role": "assistant", "content": "plain\u{1b}[31m text" }
        ] }),
    )]);
    let page = agent(&fake)
        .read(ReadRequest {
            thread: thread_id(),
            limit: Some(5),
            cursor: Some("c1".to_owned()),
        })
        .await
        .unwrap();
    let [seen] = fake.seen().try_into().unwrap();
    assert_eq!(
        seen.url,
        format!("https://ampcode.com/api/v2/threads/{THREAD}/messages?limit=5&cursor=c1")
    );
    assert_eq!(page.next_cursor.as_deref(), Some("c2"));
    let texts: Vec<&str> = page
        .messages
        .iter()
        .map(|message| message.text.as_str())
        .collect();
    assert_eq!(texts[0], "Fix CI");
    assert_eq!(texts[1], "Looking.\n[tool call: Bash]");
    assert_eq!(texts[2], "[tool result: error]");
    assert_eq!(page.messages[1].id.as_deref(), Some("2"));
    assert!(page.messages[3].truncated && page.messages[3].text.len() == 16 * 1024);
    assert_eq!(texts[4], "plain[31m text");
    assert_eq!(page.messages[4].role, "assistant");
    assert!(!texts.iter().any(|text| text.contains("secret reasoning")));
}

#[tokio::test]
async fn send_posts_one_message_and_steers_only_when_asked() {
    let posted = || {
        ok(
            202,
            json!({ "thread": { "id": THREAD,
            "url": format!("https://ampcode.com/threads/{THREAD}") }, "messageID": "msg-9" }),
        )
    };
    let fake = Fake::new(vec![
        posted(),
        ok(
            202,
            json!({ "thread": { "id": THREAD, "url": "https://evil.example/x" }, "messageID": "msg-9" }),
        ),
    ]);
    let amp = agent(&fake);
    for steer in [true, false] {
        let receipt = amp
            .send(SendMessageRequest {
                thread: thread_id(),
                message: "Add a test".to_owned(),
                steer,
            })
            .await
            .unwrap();
        assert_eq!(
            (receipt.message_id.as_str(), receipt.steered),
            ("msg-9", steer)
        );
        assert_eq!(receipt.url, format!("https://ampcode.com/threads/{THREAD}"));
    }
    let [steered, queued] = fake.seen().try_into().unwrap();
    assert_eq!(steered.method, "POST");
    assert_eq!(
        steered.url,
        format!("https://ampcode.com/api/v2/threads/{THREAD}/messages")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&steered.body).unwrap(),
        json!({ "message": "Add a test", "steer": true })
    );
    assert_eq!(
        serde_json::from_str::<Value>(&queued.body).unwrap(),
        json!({ "message": "Add a test" })
    );
}

#[tokio::test]
async fn refusals_are_typed_by_status_with_bounded_text() {
    let noisy = format!("bad\u{0}token{}", "e".repeat(2000));
    let fake = Fake::new(vec![
        refused(401, "invalid token"),
        refused(402, "out of credits"),
        refused(403, "missing scope amp.api:threads:write"),
        refused(404, "thread not found"),
        refused(409, "thread archived"),
        Reply::Answer(
            429,
            vec![("Retry-After", "12")],
            b"{\"error\":\"slow down\"}".to_vec(),
        ),
        Reply::Answer(429, Vec::new(), Vec::new()),
        refused(500, &noisy),
        Reply::Answer(502, Vec::new(), b"<html>bad gateway</html>".to_vec()),
    ]);
    let amp = agent(&fake);
    let mut errors = Vec::new();
    for _ in 0..9 {
        errors.push(amp.status(thread_id()).await.unwrap_err());
    }
    assert_eq!(
        errors[0],
        ExternalAgentError::Unauthorized("invalid token".to_owned())
    );
    assert_eq!(
        errors[1],
        ExternalAgentError::OutOfCredits("out of credits".to_owned())
    );
    assert_eq!(
        errors[2],
        ExternalAgentError::Forbidden("missing scope amp.api:threads:write".to_owned())
    );
    assert_eq!(
        errors[3],
        ExternalAgentError::NotFound("thread not found".to_owned())
    );
    assert_eq!(
        errors[4],
        ExternalAgentError::Conflict("thread archived".to_owned())
    );
    assert_eq!(
        errors[5],
        ExternalAgentError::RateLimited {
            retry_after_seconds: Some(12)
        }
    );
    assert_eq!(
        errors[6],
        ExternalAgentError::RateLimited {
            retry_after_seconds: None
        }
    );
    let ExternalAgentError::Upstream {
        status: 500,
        message,
    } = &errors[7]
    else {
        panic!("{:?}", errors[7]);
    };
    assert!(message.starts_with("badtoken") && message.len() == 512);
    assert_eq!(
        errors[8],
        ExternalAgentError::Upstream {
            status: 502,
            message: "no error detail".to_owned()
        }
    );
    let codes: Vec<&str> = errors.iter().map(ExternalAgentError::code).collect();
    assert_eq!(
        codes,
        [
            "unauthorized",
            "out_of_credits",
            "forbidden",
            "not_found",
            "conflict",
            "rate_limited",
            "rate_limited",
            "upstream_error",
            "upstream_error"
        ]
    );
    assert!(errors.iter().all(|error| !error.to_string().contains(PAT)));
}

#[tokio::test]
async fn a_broken_mutating_exchange_may_have_acted_and_a_refused_one_did_not() {
    let fake = Fake::new(vec![
        Reply::Fail(HttpTransportErrorKind::Exchange),
        Reply::Fail(HttpTransportErrorKind::InvalidRequest),
        Reply::Fail(HttpTransportErrorKind::Exchange),
    ]);
    let amp = agent(&fake);
    let send = || SendMessageRequest {
        thread: thread_id(),
        message: "hi".to_owned(),
        steer: false,
    };
    assert!(amp.send(send()).await.unwrap_err().may_have_acted());
    assert!(!amp.send(send()).await.unwrap_err().may_have_acted());
    // A read never acts.
    assert!(!amp.status(thread_id()).await.unwrap_err().may_have_acted());
}

#[tokio::test]
async fn an_oversized_or_malformed_answer_is_refused() {
    let fake = Fake::new(vec![
        Reply::Answer(200, Vec::new(), vec![b' '; MAX_RESPONSE_BYTES + 1]),
        ok(200, json!({ "unexpected": true })),
        ok(200, json!({ "id": "../../actor", "creatorUserID": "u" })),
    ]);
    let amp = agent(&fake);
    for _ in 0..3 {
        assert_eq!(
            amp.status(thread_id()).await.unwrap_err().code(),
            "invalid_response"
        );
    }
}

// ----- the tool pack -----

fn registry(fake: &Arc<Fake>) -> FrozenToolRegistry {
    let pack = ExternalAgentsPack::new(vec![Arc::new(agent(fake))]).unwrap();
    let mut builder = ToolRegistryBuilder::default();
    for registration in pack.registrations().unwrap() {
        builder.register(registration).unwrap();
    }
    builder.freeze()
}

/// Runs one tool call to its outcome; returns the outcome kind and JSON.
async fn call(
    registry: &FrozenToolRegistry,
    tool: &str,
    arguments: Value,
) -> (ToolOutcomeKind, Value) {
    use plakous_model::{Clock, Digest, DigestDomain, FixedClock, Timestamp};
    let ids = (
        RunId::from_str("00000000-0000-0000-0000-000000000580").unwrap(),
        TurnId::from_str("00000000-0000-0000-0000-000000000581").unwrap(),
        AttemptId::from_str("00000000-0000-0000-0000-000000000582").unwrap(),
        CallId::from_str("00000000-0000-0000-0000-000000000583").unwrap(),
    );
    let workspace = tempfile::tempdir().unwrap();
    let environment = Arc::new(
        ExecutionEnvironment::host(
            plakous_tools::ExecutionEnvironmentScope::Run(ids.0),
            workspace.path(),
            ".",
            plakous_tools::ExecutionEnvironmentConfig::default(),
        )
        .unwrap(),
    );
    let mut invocation = registry
        .prepare(ToolInvocationRequest::new(
            ids.0,
            ids.1,
            ids.2,
            ids.3,
            ToolName::new(tool).unwrap(),
            ToolCorrelation::default(),
            arguments.to_string(),
        ))
        .unwrap();
    if registry
        .definition(invocation.identity().name())
        .unwrap()
        .effect()
        == ToolEffect::Mutating
    {
        let intent =
            Digest::sha256(DigestDomain::Snapshot, 1, &[b"external-agent-intent"]).unwrap();
        let claim = Digest::sha256(DigestDomain::Snapshot, 1, &[b"external-agent-claim"]).unwrap();
        invocation = bind_effect_dispatch(invocation, intent, claim);
    }
    let revision = ToolPolicyRevision::new("external-agent-test", 1).unwrap();
    let binding =
        authorization_binding(&invocation, environment.descriptor().clone(), revision).unwrap();
    let grant = authorization_grant(binding, EffectAuthorizationGrantSource::Policy);
    let clock: Arc<dyn Clock> = Arc::new(FixedClock::new(Timestamp::new(80, 0).unwrap()));
    let (progress, _receiver) = ProgressSink::channel(8, ids.3, Arc::clone(&clock)).unwrap();
    let context = tool_context(
        ids.0,
        ids.1,
        ids.2,
        plakous_model::CancellationToken::new(),
        None,
        clock,
        environment,
        grant,
        progress,
    );
    let executor = executor(registry, &invocation).unwrap();
    let outcome = executor.execute(invocation, context).await.unwrap();
    let text = outcome.joined_text();
    assert!(text.len() <= MAX_TOOL_OUTPUT_BYTES, "{}", text.len());
    // Whatever the platform answered, a result or an error, opens with the
    // untrusted line; a refusal before the platform was asked, or a
    // cancellation, is the host's own text.
    let header = pack::untrusted_header("amp", tool);
    let (framed, body) = match text.split_once('\n') {
        Some((first, body)) if first == header => (true, body),
        _ => (false, text.as_str()),
    };
    let value: Value = serde_json::from_str(body).unwrap();
    let answered = outcome.kind() == ToolOutcomeKind::Success
        || (value["provider"].is_string() && value["error"]["code"] != "cancelled");
    assert_eq!(framed, answered, "{tool}: {text}");
    (outcome.kind(), value)
}

#[test]
fn the_pack_registers_five_strict_tools_and_marks_spawn_and_send_mutating() {
    let fake = Fake::new(Vec::new());
    let registry = registry(&fake);
    for name in EXTERNAL_AGENT_TOOL_NAMES {
        let definition = registry.definition(&ToolName::new(name).unwrap()).unwrap();
        let mutating = matches!(name, "external_agent_spawn" | "external_agent_send");
        assert_eq!(
            definition.effect() == ToolEffect::Mutating,
            mutating,
            "{name}"
        );
        let plakous_model::ToolInputContract::Structured(schema) = definition.input() else {
            panic!("{name} input is not structured");
        };
        assert_eq!(
            schema.wire_document()["additionalProperties"],
            false,
            "{name}"
        );
    }
    let pack = ExternalAgentsPack::new(vec![Arc::new(agent(&fake))]).unwrap();
    for registration in pack.registrations().unwrap() {
        let read_only = registration.definition().effect() == ToolEffect::ReadOnly;
        assert_eq!(
            registration.is_nested_eligible(),
            read_only,
            "{}",
            registration.name()
        );
    }
    let spawn = registry
        .definition(&ToolName::new("external_agent_spawn").unwrap())
        .unwrap();
    let plakous_model::ToolInputContract::Structured(schema) = spawn.input() else {
        panic!("spawn input is not structured");
    };
    let document = schema.wire_document();
    let mut properties: Vec<&str> = document["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    properties.sort_unstable();
    assert_eq!(
        properties,
        [
            "agent_mode",
            "labels",
            "message",
            "project",
            "provider",
            "title"
        ]
    );
    let duplicate = ExternalAgentsPack::new(vec![
        Arc::new(agent(&fake)) as Arc<dyn ExternalAgentProvider>,
        Arc::new(agent(&fake)),
    ]);
    assert!(duplicate.is_err());
    assert!(ExternalAgentsPack::new(Vec::new()).is_err());
}

#[tokio::test]
async fn the_tools_spawn_poll_read_and_steer_one_thread() {
    let fake = Fake::new(vec![
        ok(
            201,
            json!({ "thread": { "id": THREAD,
            "url": format!("https://ampcode.com/threads/{THREAD}"), "agentMode": "smart" } }),
        ),
        ok(
            200,
            json!({ "id": THREAD, "creatorUserID": "u",
            "agentState": { "state": "awaiting_approval", "updatedAt": "2026-12-08T00:00:00Z" } }),
        ),
        ok(
            200,
            json!({ "messages": [{ "messageID": "m1", "role": "assistant",
            "content": [{ "type": "text", "text": "Done." }] }] }),
        ),
        ok(
            202,
            json!({ "thread": { "id": THREAD, "url": format!("https://ampcode.com/threads/{THREAD}") },
            "messageID": "m2" }),
        ),
        ok(
            200,
            json!({ "threads": [{ "id": THREAD, "creatorUserID": "u" }] }),
        ),
    ]);
    let registry = registry(&fake);
    let (kind, spawned) = call(
        &registry,
        "external_agent_spawn",
        json!({ "message": "Fix CI", "labels": ["ci"] }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Success);
    assert_eq!(spawned["provider"], "amp");
    assert_eq!(spawned["thread"]["id"], THREAD);
    assert_eq!(spawned["thread"]["state"], "pending");
    let (_, status) = call(
        &registry,
        "external_agent_status",
        json!({ "thread_id": THREAD }),
    )
    .await;
    assert_eq!(status["status"]["state"], "awaiting_approval");
    let action = status["action_required"].as_str().unwrap();
    assert!(
        action.contains(&format!("https://ampcode.com/threads/{THREAD}")),
        "{action}"
    );
    let (_, read) = call(
        &registry,
        "external_agent_read",
        json!({ "thread_id": THREAD }),
    )
    .await;
    assert_eq!(read["messages"][0]["text"], "Done.");
    let (kind, sent) = call(
        &registry,
        "external_agent_send",
        json!({ "thread_id": THREAD, "message": "Also add a test", "steer": true }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Success);
    assert_eq!(sent["receipt"]["message_id"], "m2");
    assert_eq!(sent["receipt"]["steered"], true);
    let (_, listed) = call(&registry, "external_agent_list", json!({})).await;
    assert_eq!(listed["threads"][0]["id"], THREAD);
    let seen = fake.seen();
    assert_eq!(
        serde_json::from_str::<Value>(&seen[3].body).unwrap()["steer"],
        true
    );
    // The read and list defaults name a bounded page.
    assert!(seen[2].url.ends_with("/messages?limit=20"));
    assert!(seen[4].url.ends_with("/user/threads?limit=20"));
    assert!(
        seen.iter()
            .all(|seen| header(seen, "authorization") == Some(&format!("Bearer {PAT}")))
    );
}

#[tokio::test]
async fn the_tools_refuse_traversing_thread_ids_without_sending() {
    let fake = Fake::new(Vec::new());
    let registry = registry(&fake);
    for (tool, arguments) in [
        ("external_agent_status", json!({ "thread_id": "../actor" })),
        (
            "external_agent_read",
            json!({ "thread_id": "T-1/../../user/threads" }),
        ),
        (
            "external_agent_send",
            json!({ "thread_id": "..", "message": "hi" }),
        ),
        (
            "external_agent_status",
            json!({ "thread_id": "T-1%2F..%2Factor" }),
        ),
        (
            "external_agent_read",
            json!({ "thread_id": "T-1?limit=100" }),
        ),
    ] {
        let (kind, value) = call(&registry, tool, arguments.clone()).await;
        assert_eq!(kind, ToolOutcomeKind::Failure, "{tool} {arguments}");
        assert_eq!(
            value["error"]["code"], "invalid_request",
            "{tool} {arguments}"
        );
    }
    assert!(fake.seen().is_empty());
}

#[tokio::test]
async fn tool_failures_keep_their_codes_and_a_broken_send_is_outcome_unknown() {
    let fake = Fake::new(vec![
        refused(402, "out of credits"),
        refused(403, "missing scope"),
        Reply::Answer(
            429,
            vec![("retry-after", "30")],
            b"{\"error\":\"slow\"}".to_vec(),
        ),
        Reply::Fail(HttpTransportErrorKind::Exchange),
        refused(404, "no such thread"),
    ]);
    let registry = registry(&fake);
    let (kind, value) = call(
        &registry,
        "external_agent_spawn",
        json!({ "message": "go" }),
    )
    .await;
    assert_eq!(
        (kind, value["error"]["code"].as_str()),
        (ToolOutcomeKind::Failure, Some("out_of_credits"))
    );
    let (kind, value) = call(&registry, "external_agent_list", json!({})).await;
    assert_eq!(
        (kind, value["error"]["code"].as_str()),
        (ToolOutcomeKind::Failure, Some("forbidden"))
    );
    let (_, value) = call(
        &registry,
        "external_agent_status",
        json!({ "thread_id": THREAD }),
    )
    .await;
    assert_eq!(value["error"]["retry_after_seconds"], 30);
    let (kind, value) = call(
        &registry,
        "external_agent_send",
        json!({ "thread_id": THREAD, "message": "hi" }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::OutcomeUnknown);
    assert_eq!(value["error"]["code"], "transport");
    let (kind, value) = call(
        &registry,
        "external_agent_send",
        json!({ "thread_id": THREAD, "message": "hi" }),
    )
    .await;
    assert_eq!(
        (kind, value["error"]["code"].as_str()),
        (ToolOutcomeKind::Failure, Some("not_found"))
    );
}

#[tokio::test]
async fn a_read_page_over_the_output_bound_drops_its_last_messages() {
    let messages: Vec<Value> = (0..40)
        .map(|index| {
            json!({ "messageID": format!("m{index}"), "role": "assistant",
            "content": "y".repeat(8 * 1024) })
        })
        .collect();
    let fake = Fake::new(vec![ok(
        200,
        json!({ "messages": messages, "nextCursor": "more" }),
    )]);
    let registry = registry(&fake);
    let (kind, value) = call(
        &registry,
        "external_agent_read",
        json!({ "thread_id": THREAD, "limit": 40 }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Success);
    assert_eq!(value["truncated"], true);
    let kept = value["messages"].as_array().unwrap().len();
    assert!(kept > 0 && kept < 40);
    assert_eq!(value["omitted_items"], 40 - kept);
    assert_eq!(value["messages"][0]["id"], "m0");
    // The cursor would skip the dropped messages; the note says how to resume.
    assert_eq!(value["next_cursor"], Value::Null);
    let note = value["note"].as_str().unwrap();
    assert!(
        note.contains(&format!("same cursor and limit {kept}")),
        "{note}"
    );
}

#[tokio::test]
async fn a_page_longer_than_its_limit_is_cut_to_it_without_a_cursor() {
    let threads: Vec<Value> = (0..500)
        .map(|index| json!({ "id": format!("T-{index}"), "creatorUserID": "u" }))
        .collect();
    let messages: Vec<Value> = (0..500)
        .map(|index| json!({ "messageID": format!("m{index}"), "role": "user", "content": "x" }))
        .collect();
    let fake = Fake::new(vec![
        ok(200, json!({ "threads": threads, "nextCursor": "skip" })),
        ok(200, json!({ "messages": messages, "nextCursor": "skip" })),
        ok(
            200,
            json!({ "messages": [{ "role": "user", "content": "x" }], "nextCursor": "next" }),
        ),
    ]);
    let registry = registry(&fake);
    let (_, listed) = call(&registry, "external_agent_list", json!({ "limit": 1 })).await;
    assert_eq!(listed["threads"].as_array().unwrap().len(), 1);
    assert_eq!(listed["threads"][0]["id"], "T-0");
    assert_eq!(listed["next_cursor"], Value::Null);
    let (_, read) = call(
        &registry,
        "external_agent_read",
        json!({ "thread_id": THREAD, "limit": 1 }),
    )
    .await;
    assert_eq!(read["messages"].as_array().unwrap().len(), 1);
    assert_eq!(read["next_cursor"], Value::Null);
    // A page within its limit keeps the platform's cursor.
    let (_, read) = call(
        &registry,
        "external_agent_read",
        json!({ "thread_id": THREAD, "limit": 1 }),
    )
    .await;
    assert_eq!(read["next_cursor"], "next");
}

/// A provider whose status is one field too large for any cut, as a future
/// platform might answer.
struct Oversized;

impl ExternalAgentProvider for Oversized {
    fn id(&self) -> &'static str {
        "oversized"
    }

    fn spawn(&self, _: SpawnRequest) -> ExternalAgentFuture<'_, ExternalThreadSummary> {
        unreachable!()
    }

    fn list(&self, _: ListRequest) -> ExternalAgentFuture<'_, ExternalThreadPage> {
        unreachable!()
    }

    fn status(&self, thread: ExternalThreadId) -> ExternalAgentFuture<'_, ExternalThreadStatus> {
        Box::pin(async move {
            Ok(ExternalThreadStatus {
                thread: ExternalThreadSummary {
                    url: String::new(),
                    id: thread,
                    title: Some("z".repeat(2 * MAX_TOOL_OUTPUT_BYTES)),
                    state: ExternalAgentState::Idle,
                    archived: false,
                    labels: Vec::new(),
                    agent_mode: None,
                    updated_at: None,
                },
                state_updated_at: None,
                message_count: None,
                sub_threads: Vec::new(),
                sub_thread_count: 0,
                sub_threads_truncated: false,
            })
        })
    }

    fn read(&self, _: ReadRequest) -> ExternalAgentFuture<'_, ExternalMessagePage> {
        unreachable!()
    }

    fn send(&self, _: SendMessageRequest) -> ExternalAgentFuture<'_, SendMessageReceipt> {
        unreachable!()
    }
}

#[tokio::test]
async fn sub_threads_are_capped_and_an_answer_that_cannot_fit_is_a_failure() {
    // 400 sub-threads at full title and label length: the provider keeps 50,
    // and the output bound cuts those further, keeping the full count.
    let labels: Vec<String> = (0..20)
        .map(|index| format!("{index}{}", "l".repeat(62)))
        .collect();
    let subs: Vec<Value> = (0..400)
        .map(|index| {
            json!({ "id": format!("T-sub-{index}"), "creatorUserID": "u",
            "title": "t".repeat(256), "labels": labels })
        })
        .collect();
    let fake = Fake::new(vec![ok(
        200,
        json!({ "id": THREAD, "creatorUserID": "u", "subThreads": subs }),
    )]);
    let (kind, value) = call(
        &registry(&fake),
        "external_agent_status",
        json!({ "thread_id": THREAD }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Success);
    let kept = value["status"]["sub_threads"].as_array().unwrap().len();
    assert!(kept > 0 && kept < MAX_SUB_THREADS, "{kept}");
    assert_eq!(value["status"]["sub_thread_count"], 400);
    assert_eq!(value["status"]["sub_threads_truncated"], true);
    assert_eq!(value["truncated"], true);

    let pack = ExternalAgentsPack::new(vec![Arc::new(Oversized)]).unwrap();
    let mut builder = ToolRegistryBuilder::default();
    for registration in pack.registrations().unwrap() {
        builder.register(registration).unwrap();
    }
    let (kind, value) = call(
        &builder.freeze(),
        "external_agent_status",
        json!({ "thread_id": THREAD }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Failure);
    assert_eq!(value["error"]["code"], "output_too_large");
}

#[tokio::test]
async fn server_errors_on_spawn_and_send_are_outcome_unknown() {
    let fake = Fake::new(vec![
        Reply::Answer(502, Vec::new(), b"<html>bad gateway</html>".to_vec()),
        Reply::Answer(504, Vec::new(), Vec::new()),
        refused(500, "internal"),
        refused(503, "unavailable"),
        refused(400, "bad request"),
        refused(502, "bad gateway"),
    ]);
    let registry = registry(&fake);
    for (tool, arguments) in [
        ("external_agent_spawn", json!({ "message": "go" })),
        (
            "external_agent_send",
            json!({ "thread_id": THREAD, "message": "hi" }),
        ),
        ("external_agent_spawn", json!({ "message": "go" })),
        (
            "external_agent_send",
            json!({ "thread_id": THREAD, "message": "hi", "steer": true }),
        ),
    ] {
        let (kind, value) = call(&registry, tool, arguments).await;
        assert_eq!(kind, ToolOutcomeKind::OutcomeUnknown, "{tool}");
        assert_eq!(value["error"]["code"], "upstream_error");
    }
    // A 4xx did not act, and a read never does.
    let (kind, _) = call(
        &registry,
        "external_agent_spawn",
        json!({ "message": "go" }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Failure);
    let (kind, _) = call(
        &registry,
        "external_agent_status",
        json!({ "thread_id": THREAD }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Failure);
}

#[test]
fn fit_passes_small_values_and_refuses_what_cannot_fit() {
    let small = json!({ "a": 1 });
    assert_eq!(pack::fit(small.clone()), Ok(small.to_string()));
    let huge = json!({ "status": { "title": "z".repeat(MAX_TOOL_OUTPUT_BYTES) } });
    let too_large = pack::fit(huge).unwrap_err();
    assert!(too_large.len() <= MAX_TOOL_OUTPUT_BYTES);
    assert!(too_large.contains("output_too_large"));
    // One item that alone exceeds the bound cannot be cut to fit.
    let single =
        json!({ "messages": [{ "text": "z".repeat(MAX_TOOL_OUTPUT_BYTES) }], "next_cursor": "c" });
    assert!(pack::fit(single).unwrap_err().contains("output_too_large"));
}

/// The cut keeps the longest prefix that fits, in one pass: 20 000 small
/// items finish at once and land within a few bytes of the bound.
#[test]
fn fit_keeps_the_longest_prefix_in_one_pass() {
    let items: Vec<Value> = (0..20_000)
        .map(|index| json!({ "id": format!("m{index:05}") }))
        .collect();
    let started = std::time::Instant::now();
    let fitted = pack::fit(json!({ "messages": items, "next_cursor": "more" })).unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert!(fitted.len() <= MAX_TOOL_OUTPUT_BYTES);
    let value: Value = serde_json::from_str(&fitted).unwrap();
    let kept = value["messages"].as_array().unwrap().len();
    // One more item would not have fit.
    assert!(
        fitted.len() + r#",{"id":"m00000"}"#.len() > MAX_TOOL_OUTPUT_BYTES,
        "{}",
        fitted.len()
    );
    assert_eq!(value["omitted_items"], 20_000 - kept);
    assert_eq!(
        value["messages"][kept - 1]["id"],
        format!("m{:05}", kept - 1)
    );
    assert_eq!(value["next_cursor"], Value::Null);
}

#[cfg(feature = "gateway-client")]
#[test]
fn gateway_pins_admit_exactly_the_six_threads_calls_at_ampcode() {
    use plakous_providers::auth::custody::pinned;

    use super::pins::AMP_UPSTREAM_PINS;

    let origin = AMP_DEFAULT_ORIGIN;
    for (method, path) in [
        ("GET", "/api/v2/actor".to_owned()),
        ("POST", "/api/v2/threads".to_owned()),
        ("GET", "/api/v2/user/threads".to_owned()),
        (
            "GET",
            "/api/v2/user/threads?limit=20&cursor=a%2Fb".to_owned(),
        ),
        ("GET", format!("/api/v2/threads/{THREAD}/metadata")),
        ("GET", format!("/api/v2/threads/{THREAD}/messages?limit=20")),
        (
            "GET",
            format!("/api/v2/threads/{THREAD}/messages?cursor=c&limit=1"),
        ),
        ("POST", format!("/api/v2/threads/{THREAD}/messages")),
    ] {
        let pin = pinned(AMP_UPSTREAM_PINS, method, origin, &path);
        assert!(
            pin.is_some_and(|pin| pin.credential_headers == ["authorization"]),
            "{method} {path}"
        );
    }
    for (method, origin, path) in [
        ("GET", "https://evil.example", "/api/v2/actor".to_owned()),
        (
            "GET",
            "https://ampcode.com.evil.example",
            "/api/v2/actor".to_owned(),
        ),
        ("GET", "http://ampcode.com", "/api/v2/actor".to_owned()),
        ("GET", origin, "/api/v2/threads".to_owned()),
        ("GET", origin, "/api/v2/workspace/threads".to_owned()),
        ("DELETE", origin, format!("/api/v2/threads/{THREAD}")),
        ("GET", origin, format!("/api/v2/threads/{THREAD}/usage")),
        ("POST", origin, format!("/api/v2/threads/{THREAD}/metadata")),
        (
            "GET",
            origin,
            "/api/v2/threads/../actor/metadata".to_owned(),
        ),
        ("GET", origin, "/api/v2/threads/%2E%2E/metadata".to_owned()),
        ("GET", origin, "/api/v2/threads/a%2Fb/messages".to_owned()),
        (
            "GET",
            origin,
            format!("/api/v2/threads/{THREAD}/messages?query=x"),
        ),
        ("POST", origin, "/api/v2/threads?x=1".to_owned()),
        ("GET", origin, "/api/v2/inference/models".to_owned()),
    ] {
        assert!(
            pinned(AMP_UPSTREAM_PINS, method, origin, &path).is_none(),
            "{method} {origin}{path}"
        );
    }
}

#[tokio::test]
async fn external_agent_wait_polls_to_idle_and_returns_last_reply() {
    const FAST: &[std::time::Duration] = &[std::time::Duration::from_millis(1)];
    let fake = Fake::new(vec![
        // First poll: still working.
        ok(
            200,
            json!({ "id": THREAD, "creatorUserID": "u",
            "agentState": { "state": "working", "updatedAt": "2026-12-08T00:00:01Z" } }),
        ),
        // Second poll: transient 503 should be retried cleanly.
        Reply::Answer(503, Vec::new(), br#"{"error":"overloaded"}"#.to_vec()),
        // Third poll: settled idle.
        ok(
            200,
            json!({ "id": THREAD, "title": "Fix bug", "creatorUserID": "u",
            "stats": { "messageCount": 3 },
            "agentState": { "state": "idle", "updatedAt": "2026-12-08T00:00:05Z" } }),
        ),
        // Page 1 of messages (with nextCursor).
        ok(
            200,
            json!({
                "messages": [
                    { "messageID": "m1", "role": "user", "content": "Check tests" },
                    { "messageID": "m2", "role": "assistant", "content": [{ "type": "text", "text": "Working on it." }] }
                ],
                "nextCursor": "c2"
            }),
        ),
        // Page 2 of messages (final assistant reply).
        ok(
            200,
            json!({
                "messages": [
                    { "messageID": "m3", "role": "assistant", "content": [{ "type": "text", "text": "All 12 tests pass now." }] }
                ]
            }),
        ),
    ]);
    let mut builder = ToolRegistryBuilder::default();
    let pack = ExternalAgentsPack::new(vec![Arc::new(agent(&fake))])
        .unwrap()
        .with_wait_schedule(FAST);
    for registration in pack.registrations().unwrap() {
        builder.register(registration).unwrap();
    }
    let reg = builder.freeze();
    let (kind, out) = call(
        &reg,
        "external_agent_wait",
        json!({ "thread_ids": [THREAD, THREAD], "wait_for": "all", "timeout_seconds": 10 }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Success, "{out}");
    assert_eq!(out["timed_out"], false);
    assert_eq!(out["pending"], json!([]));
    assert_eq!(out["settled"].as_array().unwrap().len(), 1);
    assert_eq!(out["settled"][0]["thread"]["state"], "idle");
    assert_eq!(out["settled"][0]["last_reply"], "All 12 tests pass now.");
    assert_eq!(out["settled"][0]["message_count"], 3);
}

#[tokio::test]
async fn external_agent_wait_supports_any_and_read_latest_and_default_mode() {
    const FAST: &[std::time::Duration] = &[std::time::Duration::from_millis(1)];
    let second = "T-00000000-0000-4000-8000-000000000002";
    let fake = Fake::new(vec![
        // Spawn with omitted agent_mode -> default mode filled in.
        ok(
            201,
            json!({ "thread": { "id": THREAD,
            "url": format!("https://ampcode.com/threads/{THREAD}"),
            "agentMode": "anthropic/claude-opus-5-5" } }),
        ),
        // Wait(any) poll: first still working, second awaiting_approval -> returns immediately!
        ok(
            200,
            json!({ "id": THREAD, "creatorUserID": "u", "agentState": { "state": "working" } }),
        ),
        ok(
            200,
            json!({ "id": second, "creatorUserID": "u", "agentState": { "state": "awaiting_approval" } }),
        ),
        // Read(latest: true) across two pages, limit 2.
        ok(
            200,
            json!({
                "messages": [
                    { "messageID": "m1", "role": "user", "content": "one" },
                    { "messageID": "m2", "role": "assistant", "content": [{ "type": "text", "text": "two" }] }
                ],
                "nextCursor": "p2"
            }),
        ),
        ok(
            200,
            json!({
                "messages": [
                    { "messageID": "m3", "role": "user", "content": "three" },
                    { "messageID": "m4", "role": "assistant", "content": [{ "type": "text", "text": "four" }] }
                ]
            }),
        ),
    ]);
    let mut builder = ToolRegistryBuilder::default();
    let pack = ExternalAgentsPack::new(vec![Arc::new(agent(&fake))])
        .unwrap()
        .with_default_agent_mode("anthropic/claude-opus-5-5")
        .with_wait_schedule(FAST);
    for registration in pack.registrations().unwrap() {
        builder.register(registration).unwrap();
    }
    let reg = builder.freeze();

    let (kind, spawned) = call(&reg, "external_agent_spawn", json!({ "message": "Hi" })).await;
    assert_eq!(kind, ToolOutcomeKind::Success, "{spawned}");
    let spawn_req: Value = serde_json::from_str(&fake.seen()[0].body).unwrap();
    assert_eq!(spawn_req["agentMode"], "anthropic/claude-opus-5-5");

    let (kind, waited) = call(
        &reg,
        "external_agent_wait",
        json!({ "thread_ids": [THREAD, second], "wait_for": "any" }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Success, "{waited}");
    assert_eq!(waited["timed_out"], false);
    assert_eq!(waited["settled"][0]["thread"]["id"], second);
    assert!(waited["settled"][0]["action_required"].is_string());
    assert_eq!(waited["pending"][0]["id"], THREAD);

    let (kind, latest) = call(
        &reg,
        "external_agent_read",
        json!({ "thread_id": THREAD, "limit": 2, "latest": true }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Success, "{latest}");
    assert_eq!(latest["latest"], true);
    assert_eq!(latest["pages_scanned"], 2);
    assert_eq!(latest["last_assistant_reply"], "four");
    assert_eq!(latest["messages"].as_array().unwrap().len(), 2);
    assert_eq!(latest["messages"][0]["id"], "m3");
    assert_eq!(latest["messages"][1]["id"], "m4");

    let (kind, bad) = call(
        &reg,
        "external_agent_read",
        json!({ "thread_id": THREAD, "latest": true, "cursor": "c1" }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Failure);
    assert_eq!(bad["error"]["code"], "invalid_request");
}

#[test]
fn spawn_names_no_fixed_model() {
    let fake = Fake::new(Vec::new());
    let registry = registry(&fake);
    let spawn = registry
        .definition(&ToolName::new("external_agent_spawn").unwrap())
        .unwrap();
    let schema = match spawn.input() {
        plakous_model::ToolInputContract::Structured(schema) => schema.wire_document().to_string(),
        _ => String::new(),
    };
    for text in [spawn.description(), schema.as_str()] {
        let lower = text.to_lowercase();
        assert!(
            !lower.contains("opus") && !lower.contains("medium") && !lower.contains("claude"),
            "{text}"
        );
    }
    assert!(spawn.description().contains("configured default"));
}

/// Counts concurrent status polls; each takes a while and settles idle on
/// its second poll, with no messages.
struct Slow {
    in_flight: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    polls: Mutex<std::collections::HashMap<String, usize>>,
}

impl ExternalAgentProvider for Slow {
    fn id(&self) -> &'static str {
        "amp"
    }

    fn spawn(&self, _: SpawnRequest) -> ExternalAgentFuture<'_, ExternalThreadSummary> {
        unreachable!()
    }

    fn list(&self, _: ListRequest) -> ExternalAgentFuture<'_, ExternalThreadPage> {
        unreachable!()
    }

    fn status(&self, thread: ExternalThreadId) -> ExternalAgentFuture<'_, ExternalThreadStatus> {
        use std::sync::atomic::Ordering;
        Box::pin(async move {
            if thread.as_str() == THREAD {
                std::future::pending::<()>().await;
            }
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            let seen = {
                let mut polls = self.polls.lock().unwrap();
                let seen = polls.entry(thread.as_str().to_owned()).or_default();
                *seen += 1;
                *seen
            };
            Ok(ExternalThreadStatus {
                thread: ExternalThreadSummary {
                    url: String::new(),
                    id: thread,
                    title: None,
                    state: if seen >= 2 {
                        ExternalAgentState::Idle
                    } else {
                        ExternalAgentState::Working
                    },
                    archived: false,
                    labels: Vec::new(),
                    agent_mode: None,
                    updated_at: None,
                },
                state_updated_at: None,
                message_count: None,
                sub_threads: Vec::new(),
                sub_thread_count: 0,
                sub_threads_truncated: false,
            })
        })
    }

    fn read(&self, request: ReadRequest) -> ExternalAgentFuture<'_, ExternalMessagePage> {
        Box::pin(async move {
            Ok(ExternalMessagePage {
                messages: vec![ExternalMessage {
                    id: None,
                    role: "assistant".to_owned(),
                    created_at: None,
                    text: format!("done {}", request.thread.as_str()),
                    truncated: false,
                }],
                thread: request.thread,
                next_cursor: None,
            })
        })
    }

    fn send(&self, _: SendMessageRequest) -> ExternalAgentFuture<'_, SendMessageReceipt> {
        unreachable!()
    }
}

#[tokio::test]
async fn wait_polls_every_thread_at_once_and_frames_their_replies() {
    use std::sync::atomic::Ordering;
    const FAST: &[std::time::Duration] = &[std::time::Duration::from_millis(1)];
    let slow = Arc::new(Slow {
        in_flight: std::sync::atomic::AtomicUsize::default(),
        peak: std::sync::atomic::AtomicUsize::default(),
        polls: Mutex::default(),
    });
    let pack = ExternalAgentsPack::new(vec![Arc::clone(&slow) as Arc<dyn ExternalAgentProvider>])
        .unwrap()
        .with_wait_schedule(FAST);
    let mut builder = ToolRegistryBuilder::default();
    for registration in pack.registrations().unwrap() {
        builder.register(registration).unwrap();
    }
    let registry = builder.freeze();
    let threads = (1..=4)
        .map(|index| format!("T-00000000-0000-4000-8000-00000000000{index}"))
        .collect::<Vec<_>>();
    let started = std::time::Instant::now();
    let (kind, out) = call(
        &registry,
        "external_agent_wait",
        json!({ "thread_ids": threads, "wait_for": "all", "timeout_seconds": 10 }),
    )
    .await;
    assert_eq!(kind, ToolOutcomeKind::Success, "{out}");
    assert_eq!(out["settled"].as_array().unwrap().len(), 4, "{out}");
    assert_eq!(
        slow.peak.load(Ordering::SeqCst),
        4,
        "every thread polled at once"
    );
    // Two rounds of 30 ms each; serial polling of four threads takes 240 ms.
    assert!(started.elapsed() < std::time::Duration::from_millis(200));
    assert_eq!(
        out["settled"][0]["last_reply"],
        format!("done {}", threads[0])
    );
    let (_, any) = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        call(
            &registry,
            "external_agent_wait",
            json!({"thread_ids":[THREAD,threads[0]],"wait_for":"any","timeout_seconds":10}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(any["timed_out"], false);
    assert_eq!(any["pending"][0]["id"], THREAD);
    assert_eq!(any["settled"][0]["thread"]["id"], threads[0]);
}
