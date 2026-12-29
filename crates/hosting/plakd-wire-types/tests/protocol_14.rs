//! Offline protocol 14 example and strict-decoding contracts.

use plakd_wire_types::v14::{ClientFrame, HostFrame, PINNED_SCHEMA, SessionPreview};
use plakd_wire_types::wire;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[path = "protocol_14/schema.rs"]
mod schema;

const CLIENT: &str = include_str!("fixtures/protocol-14-client.jsonl");
const HOST: &str = include_str!("fixtures/protocol-14-host.jsonl");

#[test]
fn every_example_matches_the_pinned_schema() -> Result<(), Box<dyn std::error::Error>> {
    schema::validate("client_frame", CLIENT)?;
    schema::validate("host_frame", HOST)
}

/// Clients generate their wire types from `plak-wire-schema` (or
/// `plak-wire-schema wire schema`); both print exactly the reviewed schema.
#[cfg(feature = "schema")]
#[test]
fn the_schema_emitter_prints_the_pinned_schema() -> Result<(), Box<dyn std::error::Error>> {
    let emitter = env!("CARGO_BIN_EXE_plak-wire-schema");
    for arguments in [&[][..], &["wire", "schema"]] {
        let output = std::process::Command::new(emitter)
            .args(arguments)
            .output()?;
        assert!(output.status.success(), "{arguments:?}");
        assert_eq!(
            String::from_utf8(output.stdout)?,
            PINNED_SCHEMA,
            "{arguments:?}"
        );
    }
    let refused = std::process::Command::new(emitter).arg("schema").output()?;
    assert!(!refused.status.success());
    assert_eq!(refused.stdout.len(), 0);
    assert!(String::from_utf8(refused.stderr)?.contains("usage: plak-wire-schema"));
    Ok(())
}

fn round_trip<T: DeserializeOwned + Serialize>(
    fixture: &str,
) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    fixture
        .lines()
        .enumerate()
        .map(|(index, line)| {
            let decoded: T = serde_json::from_str(line)
                .map_err(|error| format!("fixture line {}: {error}", index + 1))?;
            let value = serde_json::from_str::<Value>(line)?;
            assert_eq!(serde_json::to_value(decoded)?, value, "line {}", index + 1);
            Ok(value)
        })
        .collect()
}

#[test]
fn opt_in_extensions_round_trip_without_changing_legacy_frames()
-> Result<(), Box<dyn std::error::Error>> {
    let requests = r#"{"frame":"request","id":1,"op":{"op":"enable_extensions"}}
{"frame":"request","id":2,"op":{"op":"session_lookup","session":"s1"}}
{"frame":"request","id":3,"op":{"op":"queue_item_read","attachment":7,"id":"q","revision":2,"offset":0}}
{"frame":"request","id":4,"op":{"op":"agent_history","attachment":7,"agent":"child","cursor":"older"}}
{"frame":"request","id":5,"op":{"op":"agent_transcript_row","attachment":7,"agent":"child","row":{"anchor":31,"lane":"runtime","ordinal":0},"offset":0}}
{"frame":"request","id":6,"op":{"op":"new_project_session","runner":{"name":"studio","runner_id":"runner-1"},"project":"00000000-0000-4000-8000-000000000002","request_id":"00000000-0000-4000-8000-000000000003"}}"#;
    let replies = r#"{"frame":"response","id":3,"outcome":{"ok":{"answer":"queue_item","id":"q","revision":2,"offset":0,"end":3,"text":"abc","last":true}}}
{"frame":"response","id":6,"outcome":{"refused":{"refusal":"queue_item_changed"}}}
{"frame":"response","id":7,"outcome":{"refused":{"refusal":"creation_pending"}}}
{"frame":"event","attachment":7,"seq":1,"class":"state","observation":{"kind":"queue_snapshot","body":{"items":[{"id":"q","revision":2,"rejected":false,"text":"a…","images":[],"truncated":true,"image_count":2}],"drain":"restored_paused"}},"blobs":[]}
{"frame":"event","attachment":7,"seq":2,"class":"state","observation":{"kind":"transcript_admission","body":{"row":{"anchor":31,"lane":"runtime","ordinal":0},"client_id":"00000000-0000-4000-8000-000000000001"}},"blobs":[]}"#;
    round_trip::<ClientFrame>(requests)?;
    round_trip::<HostFrame>(replies)?;
    schema::validate("client_frame", requests)?;
    schema::validate("host_frame", replies)
}

#[test]
fn examples_round_trip_as_complete_frames() -> Result<(), Box<dyn std::error::Error>> {
    let client = round_trip::<ClientFrame>(CLIENT)?;
    let host = round_trip::<HostFrame>(HOST)?;
    assert_eq!(client[0]["proto"], 14);
    assert_eq!(wire::WIRE_VERSION, 14);

    let (first, last) = (&host[1], &host[2]);
    assert_eq!(
        (first["part"].as_u64(), last["part"].as_u64()),
        (Some(0), Some(1))
    );
    assert_eq!(first["last"], false);
    assert_eq!(last["last"], true);
    for field in [
        "revision",
        "has_older",
        "older_cursor",
        "older_rows",
        "older_bytes",
    ] {
        assert_eq!(first[field], last[field]);
    }
    assert_eq!(host[3]["attachment"], first["attachment"]);
    assert_eq!(host[3]["class"], "state");
    assert!(host[3]["observation"]["body"]["session_profile"]["root"]["template"].is_string());
    assert_eq!(client[2]["op"]["cursor"], first["older_cursor"]);
    assert_eq!(host[5]["last"], false);
    assert_eq!(host[6]["last"], true);
    assert_eq!(host[5]["id"], host[6]["id"]);
    assert_eq!(host[5]["id"], client[2]["id"]);
    assert_eq!(host[5]["items"][1]["truncated_bytes"], 2);

    let append = &host[7]["observation"]["body"];
    let baseline = &host[8];
    let original = last["items"][0]["row"]["text"].as_str().unwrap_or_default();
    let text = append["text"].as_str().unwrap_or_default();
    assert_eq!(append["row"], last["live_rows"][0]["row"]);
    assert_eq!(append["offset"], last["live_rows"][0]["len"]);
    assert_eq!(append["offset"], original.len());
    assert_eq!(append["end"], original.len() + text.len());
    assert_eq!(baseline["live_rows"][0]["len"], append["end"]);
    assert_eq!(
        baseline["items"][1]["row"]["text"],
        format!("{original}{text}"),
    );
    assert_eq!(host[11]["request_id"], client[4]["id"]);
    assert!(host.iter().any(|frame| {
        frame["frame"] == "attachment_status" && frame.get("request_id").is_none()
    }));
    assert_eq!(
        host[12]["outcome"]["ok"]["transcript"]["from"],
        first["revision"]
    );
    assert_eq!(
        host[12]["outcome"]["ok"]["transcript"]["to"],
        baseline["revision"]
    );
    Ok(())
}

#[test]
fn draft_replaces_legacy_cases_instead_of_accepting_both() -> Result<(), serde_json::Error> {
    let legacy = [
        json!({"frame":"response","id":1,"outcome":{"ok":{"answer":"attached","attachment":7}}}),
        json!({"frame":"snapshot","attachment":7,"schema":1,"scope":"root","revision":10,"page":0,
            "items":[],"last":true}),
        json!({"frame":"event","attachment":7,"seq":1,"class":{"event":"droppable"},
            "observation":{"kind":"assistant_delta","body":"hello"},"blobs":[]}),
        json!({"frame":"response","id":1,"outcome":{"refused":{"refusal":"placement_refused",
            "runner":{"name":"paired","runner_id":"runner-1"},
            "reason":{"reason":"runner_unreachable","phase":"reconcile","timed_out":true}}}}),
    ];
    for frame in legacy {
        serde_json::from_value::<wire::HostFrame>(frame.clone())?;
        assert!(
            serde_json::from_value::<HostFrame>(frame.clone()).is_err(),
            "{frame}"
        );
    }
    for frame in HOST.lines().filter(|line| {
        line.contains("\"frame\":\"blob_refused\"") || line.contains("\"frame\":\"history_page\"")
    }) {
        assert!(
            serde_json::from_str::<wire::HostFrame>(frame).is_err(),
            "{frame}"
        );
    }
    Ok(())
}

#[test]
fn preview_bound_counts_bytes_not_characters() {
    assert!(SessionPreview::try_from("é".repeat(80)).is_ok());
    assert!(SessionPreview::try_from("é".repeat(81)).is_err());
    assert!(SessionPreview::try_from("two\nlines".to_owned()).is_err());
}

#[test]
fn profile_reads_do_not_accept_legacy_tiers() -> Result<(), Box<dyn std::error::Error>> {
    let named = HOST
        .lines()
        .find(|line| line.contains("\"profiles\"") && line.contains("\"service_tier\""))
        .ok_or("profile fixture")?;
    let mut old: Value = serde_json::from_str(named)?;
    let profile = &mut old["observation"]["body"]["profiles"]["rows"][0];
    profile["root"] = json!({
        "label":"root","account":"codex","model":"gpt-6.2-sol","effort":"low","fast":true,"depth":0
    });
    profile["cards"][0] = json!({
        "label":"worker","account":"codex","model":"gpt-6.2-sol","effort":"low","fast":false,"depth":0
    });
    serde_json::from_value::<wire::HostFrame>(old.clone())?;
    assert!(serde_json::from_value::<HostFrame>(old).is_err());
    Ok(())
}
