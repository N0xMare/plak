//! What stays of a reply whose turn ends without it.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use plakd_wire_types::views::transcript::{NoticeTone, TranscriptRow};
use plakous::agent::AgentConfig;
use plakous_offline_crash_harness::gate::GateHandle;
use plakous_offline_crash_harness::protocol::CrashBoundary;
use plakous_offline_crash_harness::script::{SCRIPT_VERSION, ScriptPlan};
use plakous_offline_crash_harness::{BoundaryController, scripted_agent_builder};
use serde_json::{Value, json};

use super::*;
use crate::hosted::cloud::line::tests::{expect, submit};

/// A line whose model follows `steps`, with the command `cmd-1` to run.
fn line(directory: &std::path::Path, steps: &Value) -> LineActor<FakeHost> {
    line_that_keeps(directory, steps, 4_096)
}

/// [`line`] that loses text when more than `events` wait to be read.
fn line_that_keeps(
    directory: &std::path::Path,
    steps: &Value,
    events: usize,
) -> LineActor<FakeHost> {
    let workspace = directory.to_path_buf();
    let controller = BoundaryController::quiet_from_evidence_path(
        CrashBoundary::None,
        workspace.join("evidence.jsonl"),
    )
    .unwrap();
    let plan = json!({"version": SCRIPT_VERSION, "steps": steps});
    let plan: Arc<ScriptPlan> = Arc::new(serde_json::from_value(plan).unwrap());
    let cursor = Arc::new(AtomicU64::new(1));
    let config = AgentConfig::default()
        .with_event_capacity(events)
        .with_event_byte_capacity(16 * 1024 * 1024);
    let build = move || {
        let (plan, cursor) = (Arc::clone(&plan), Arc::clone(&cursor));
        scripted_agent_builder(&workspace, controller.clone(), plan, cursor)
            .unwrap()
            .config(config)
    };
    let (open, gate) = oneshot::channel();
    drop(open);
    let sessions = SessionBackend::sqlite(directory.join("runtime.sqlite"))
        .and_then(AgentSessions::new)
        .unwrap();
    let actor = actor_with(gate, sessions, Some(Box::new(build)));
    let start = Envelope {
        proto: LINE_REVISION,
        stream: Stream {
            src: TREE.to_owned(),
            dst: line_object(&line_id()),
        },
        seq: 2,
        msg_id: "s1".to_owned(),
        expect: expect("c1-a1", None),
        body: submit("cmd-1", "go"),
    };
    actor.receive(&start, 0).unwrap();
    actor
}

/// Waits until `done`, for as long as a loaded machine can need.
async fn until(what: &str, done: impl Fn() -> bool) {
    let wait = async {
        while !done() {
            tokio::task::yield_now().await;
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(20), wait).await;
    assert!(waited.is_ok(), "{what}");
}

/// Runs the command, and stops its turn once the model reached `gate`.
async fn stopped(actor: &LineActor<FakeHost>, gate: &GateHandle) {
    let stop = async {
        tokio::time::timeout(Duration::from_secs(20), gate.entered())
            .await
            .expect("the reply came to its gate");
        // The model can be there before the line has noted the turn.
        until("the line notes the turn", || {
            actor.running.borrow().is_some()
        })
        .await;
        let control = actor.running.borrow().as_ref().unwrap().1.clone();
        control.cancel().await.unwrap();
    };
    futures_util::future::join(actor.drive(), stop).await;
    assert!(actor.state().unwrap().unwrap().turn.is_none());
}

/// What the tree shows below the prompt.
fn shown(actor: &LineActor<FakeHost>) -> Vec<String> {
    let rows = projected(actor).into_values().skip(1);
    rows.map(|row| match row {
        TranscriptRow::Assistant { text } => text,
        TranscriptRow::Tool(_) => "[tool]".to_owned(),
        TranscriptRow::Interrupted => "[interrupted]".to_owned(),
        TranscriptRow::Notice(notice) if notice.tone == NoticeTone::Error => "[error]".to_owned(),
        row => format!("{row:?}"),
    })
    .collect()
}

/// The user stops a turn in the middle of a reply. What the reply said since
/// its last start stays, once, and nothing that the turn's history has too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_turn_keeps_what_its_last_reply_said() {
    let round = json!({"finish": "tool_calls",
        "stream": [{"text": "First."}],
        "output": {"tool": {"name": "loopback_effect", "arguments": {}}}});
    let half = json!({"text": "Half a"});
    let discard = json!("retry_discarded");
    for (first, stream, kept) in [
        (
            None,
            vec![half.clone(), json!({"text": " reply"})],
            &["Half a reply"][..],
        ),
        (
            None,
            vec![json!({"reasoning": "Hm."}), half.clone()],
            &["Half a"],
        ),
        (None, vec![json!({"reasoning": "Hm."})], &[]),
        (None, vec![half.clone(), discard.clone()], &[]),
        (
            None,
            vec![half.clone(), discard, json!({"text": "New"})],
            &["New"],
        ),
        (Some(&round), vec![], &["[tool]"]),
        (Some(&round), vec![half], &["[tool]", "Half a"]),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let gate = GateHandle::new();
        let mut events = stream.clone();
        events.push(json!({"gate": gate.script()}));
        let mut steps: Vec<_> = first.into_iter().cloned().collect();
        steps.push(json!({"stream": events, "output": {"text": "never"}}));
        let actor = line(directory.path(), &json!(steps));
        stopped(&actor, &gate).await;
        assert_eq!(
            shown(&actor),
            [kept, &["[interrupted]"]].concat(),
            "{stream:?}"
        );
        // The row names the reply that streamed, as a finished one does.
        if let Some(live) = actor
            .host()
            .live
            .borrow()
            .iter()
            .rfind(|it| it["text"] == "Half a")
        {
            let views = views(&actor);
            let half = views
                .rows
                .iter()
                .find(|(_, row)| row.text().is_some_and(|text| text.starts_with("Half a")));
            let origin = half.map(|(key, _)| serde_json::to_value(&views.origins[key]).unwrap());
            assert!(origin.is_none_or(|origin| origin == json!({"reply": live["reply"]})));
        }
    }
}

/// A provider that breaks off ends the turn as a stop does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_turn_keeps_what_its_last_reply_said() {
    let directory = tempfile::tempdir().unwrap();
    let steps = json!([{"output": {"text": "never"},
        "fault": {"kind": "quota_exceeded", "at": "in_band", "after_events": 1}}]);
    let actor = line(directory.path(), &steps);
    actor.drive().await;
    assert_eq!(shown(&actor), ["scripted delta 0\n", "[error]"]);
}

/// The turn ends while the line has read only the first event of its text. The
/// tree takes a terminal once, so that waits until the line has read the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_waits_for_the_text_before_it() {
    let directory = tempfile::tempdir().unwrap();
    let gate = GateHandle::new();
    let steps = json!([{"output": {"text": "never"},
        "stream": [{"text": "Half"}, {"text": " a"}, {"text": " reply"}, {"gate": gate.script()}]}]);
    let actor = line(directory.path(), &steps);
    actor.host().stuck.set(true);
    stopped(&actor, &gate).await;
    assert_eq!(shown(&actor), ["Half a reply", "[interrupted]"]);

    // Until then the tree gets all that came before the terminal.
    let sent = |actor: &LineActor<FakeHost>| {
        let bodies = actor.host().bodies.borrow_mut().split_off(0);
        let facts = bodies.iter().filter_map(|body| body["records"].as_array());
        let facts = facts.flatten().map(Value::to_string).collect::<Vec<_>>();
        let ends = facts.iter().filter(|fact| fact.contains("turn_terminal"));
        (facts.len(), ends.count())
    };
    let (all, ends) = sent(&actor);
    assert_eq!(ends, 1);
    let again = "UPDATE line_state SET feed_seq=0";
    actor.transaction(|p| Ok(p.sql().run(again, &[])?)).unwrap();
    actor.held.replace(Some("cmd-1".to_owned()));
    for _ in 0..2 {
        actor.publish_feed().await.unwrap();
        actor.flush().await;
    }
    let (before, ends) = sent(&actor);
    assert!(before > 0 && before < all, "{before} of {all}");
    assert_eq!(ends, 0);
    actor.held.take();
    actor.publish_feed().await.unwrap();
    actor.flush().await;
    assert_eq!(sent(&actor), (all - before, 1));
}

/// A line too far behind to have read all the text keeps none: what it has
/// would read as if the model had said it so. The turn ends all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_with_lost_text_is_not_kept() {
    let directory = tempfile::tempdir().unwrap();
    let gate = GateHandle::new();
    let begun = GateHandle::new();
    let mut events = vec![json!({"text": "word "}); 40];
    events.insert(1, json!({"gate": begun.script()}));
    events.push(json!({"gate": gate.script()}));
    let steps = json!([{"output": {"text": "never"}, "stream": events}]);
    let actor = line_that_keeps(directory.path(), &steps, 16);
    actor.host().stuck.set(true);
    // It reads the first word, and no more until the turn has ended.
    let read = async {
        until("the line reads a word", || !actor.reply.borrow().is_empty()).await;
        begun.release();
    };
    futures_util::future::join(stopped(&actor, &gate), read).await;
    assert_eq!(shown(&actor), ["[interrupted]"]);
}

/// The end of a very long reply stays, however long its text is as JSON, and
/// cut between two characters.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_very_long_reply_stays() {
    for (unit, pieces) in [("\u{1}é", 200), ("\"", 60), ("🦀", 200), ("word ", 100)] {
        let directory = tempfile::tempdir().unwrap();
        let gate = GateHandle::new();
        let piece = unit.repeat(4096 / unit.len());
        let mut events = vec![json!({"text": piece}); pieces];
        events.extend([json!({"text": "The end."}), json!({"gate": gate.script()})]);
        let steps = json!([{"output": {"text": "never"}, "stream": events}]);
        let actor = line(directory.path(), &steps);
        stopped(&actor, &gate).await;
        let bodies = actor.host().bodies.borrow();
        let left = bodies.iter().find_map(|body| body.get("unfinished"));
        let size = left.expect("a kept reply")["text"].to_string().len();
        assert!(
            (250_000..=super::super::unfinished::MAX_BYTES).contains(&size),
            "{unit:?}: {size}"
        );
        let shown = shown(&actor);
        let (marker, end) = shown[0].split_once('\n').unwrap();
        assert!(marker.starts_with("[older"), "{marker}");
        let kept = end.strip_suffix("The end.").unwrap();
        assert!(piece.repeat(pieces).ends_with(kept), "{unit:?}");
        assert_eq!(shown[1], "[interrupted]");
    }
}
