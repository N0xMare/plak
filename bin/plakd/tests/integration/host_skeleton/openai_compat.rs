use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::DirBuilderExt as _;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{
    Answer, Client, Draft, Fixture, HostFrame, Op, Outcome, RequestId, SessionIntent, WAIT,
    await_serving_host, new_session, spawn_host, stop, write_private,
};
use crate::gateway_process::GatewayProcess;

#[test]
fn compatible_chat_binds_templates_spawns_and_reopens_through_the_gateway() {
    let fixture = Fixture::new(&json!({"version": 1, "steps": []}));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    fixture.write_config(&format!(
        "[root]\nagent = \"lead\"\n[roster]\nworking_set = [\"worker\"]\n\
         [orchestration]\nsubagents = true\n[openai_compat]\n\
         base_url = \"http://127.0.0.1:{port}/v1\"\ncontext_window = 200000\n\
         max_output_tokens = 512\napi_key_secret = \"inference\"\n"
    ));
    for (card, model) in [("lead", "example/lead"), ("worker", "example/worker")] {
        write_private(
            &fixture.home().join(format!("agents/{card}.toml")),
            &format!(
                "account = \"openai-compat\"\nmodel = {model:?}\ndescription = \"loopback fixture\"\n"
            ),
        );
    }
    for dir in ["secrets", "secrets/named"] {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(fixture.home().join(dir))
            .unwrap();
    }
    write_private(
        &fixture.home().join("secrets/named/inference.secret"),
        "fixture-only",
    );
    let socket = fixture.gateway_socket();
    write_private(
        &fixture.home().join("gateway.toml"),
        &format!("socket = {:?}\n", socket.to_str().unwrap()),
    );
    let _gateway = GatewayProcess::start(
        &mut fixture.base_command(),
        &socket,
        &fixture.root.join("gateway.log"),
    );
    let start = || {
        await_serving_host(spawn_host(
            fixture
                .base_command()
                .env_remove("PLAK_TEST_MODEL")
                .arg("host"),
        ))
        .unwrap()
    };
    let (sent, seen) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + WAIT * 3;
        let mut spawned = false;
        while Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(accepted) => accepted,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("Chat accept: {error}"),
            };
            // Accepted sockets can inherit the listener's nonblocking mode.
            stream.set_nonblocking(false).unwrap();
            let body = request(&mut stream);
            let model = body["model"].as_str().unwrap();
            assert_eq!(body["max_tokens"], 512);
            let tools = body["tools"].as_array().unwrap();
            let has = |name| tools.iter().any(|tool| tool["function"]["name"] == name);
            assert!(has("read") && has("edit") && has("write") && has("bash"));
            let messages = body["messages"].as_array().unwrap();
            let reopen = messages.iter().any(|message| {
                message["role"] == "user" && message["content"].to_string().contains("second turn")
            });
            let (delta, finish) = if model == "example/worker" {
                (json!({"content": "child answered"}), "stop")
            } else if reopen {
                assert!(messages.iter().any(|message| message["role"] == "assistant"
                    && message["content"].to_string().contains("root answered")));
                (json!({"content": "reopened answer"}), "stop")
            } else if spawned {
                (json!({"content": "root answered"}), "stop")
            } else {
                assert_eq!(model, "example/lead");
                assert!(has("spawn_agent"));
                spawned = true;
                let args = json!({
                    "template": "worker", "tier": "mutate", "workspace": "inherit",
                    "description": "loopback child", "prompt": "answer from the child",
                    "output_schema_json": r#"{"type":"object","properties":{},"additionalProperties":false}"#
                });
                (
                    json!({"tool_calls": [{"index": 0, "id": "call_child", "type": "function",
                    "function": {"name": "spawn_agent", "arguments": args.to_string()}}]}),
                    "tool_calls",
                )
            };
            sse(&mut stream, model, delta, finish);
            sent.send(model.to_owned()).unwrap();
            if reopen && model == "example/lead" {
                return;
            }
        }
        panic!("compatible Chat fixture did not see a reopened turn");
    });
    let mut host = start();
    let mut client = Client::connect(&host);
    let created = client.request(1, new_session(&fixture.workspace()));
    let Outcome::Ok(Answer::Created { node, session, .. }) = created else {
        panic!("compatible Chat session: {created:?}");
    };
    let attachment = client.attach(2, &node);
    prompt(&mut client, 3, attachment, "first turn", "root answered");
    while seen.recv_timeout(WAIT).unwrap() != "example/worker" {}
    super::profiles::wait_idle(&mut client, &session);
    drop(client);
    stop(&mut host);
    let mut host = start();
    let mut client = Client::connect(&host);
    let attachment = client.attach(1, &node);
    prompt(&mut client, 2, attachment, "second turn", "reopened answer");
    super::profiles::wait_idle(&mut client, &session);
    drop(client);
    stop(&mut host);
    server.join().unwrap();
}

fn prompt(client: &mut Client, id: RequestId, attachment: u64, text: &str, answer: &str) {
    use plakous_host_protocol::observation::{SessionObservation, TurnPhase};
    let accepted = client.request(
        id,
        Op::Intent {
            client_id: Some(uuid::Uuid::new_v4().to_string().parse().unwrap()),
            attachment,
            intent: SessionIntent::Prompt(Draft::from(text)),
            blobs: Vec::new(),
        },
    );
    assert_eq!(accepted, Outcome::Ok(Answer::Accepted { duplicate: false }));
    let mut seen = false;
    let mut current = false;
    let mut last_notice = None;
    loop {
        let HostFrame::Event {
            attachment: observed,
            observation,
            ..
        } = client.next()
        else {
            continue;
        };
        if observed != attachment {
            continue;
        }
        match &observation {
            SessionObservation::DraftAccepted(SessionIntent::Prompt(draft))
                if draft.text == text =>
            {
                current = true;
            }
            SessionObservation::Row(plakous_hosted::sessions::TranscriptRow::Notice(notice)) => {
                last_notice = Some(notice.text.clone());
            }
            SessionObservation::TurnLifecycle(lifecycle)
                if current && lifecycle.phase != TurnPhase::Admitted =>
            {
                assert_eq!(
                    lifecycle.phase,
                    TurnPhase::Completed,
                    "{text}: {last_notice:?}"
                );
                assert!(seen, "{text}: missing answer; {last_notice:?}");
                return;
            }
            SessionObservation::DraftRejected(SessionIntent::Prompt(draft))
                if draft.text == text =>
            {
                panic!("{text}: {last_notice:?}");
            }
            observation => seen |= current && format!("{observation:?}").contains(answer),
        }
    }
}

fn request(stream: &mut TcpStream) -> Value {
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "POST /v1/chat/completions HTTP/1.1\r\n");
    let (mut length, mut authorized) = (0, false);
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
            if name.eq_ignore_ascii_case("authorization") {
                authorized = value.trim() == "Bearer fixture-only";
            }
        }
    }
    assert!(authorized, "gateway did not inject the configured bearer");
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn sse(stream: &mut TcpStream, model: &str, delta: Value, finish: &str) {
    let mut body = String::new();
    for (delta, reason) in [
        (json!({"role": "assistant", "content": ""}), None),
        (delta, None),
        (json!({}), Some(finish)),
    ] {
        use std::fmt::Write as _;
        write!(
            body,
            "data: {}\n\n",
            json!({
                "id": "response-fixture", "object": "chat.completion.chunk",
                "created": 1_700_000_000, "model": model,
                "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]
            })
        )
        .unwrap();
    }
    body.push_str("data: [DONE]\n\n");
    write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
}
