//! A session's move from one line to another, at each line.

use super::*;
use crate::hosted::cloud::tree::MovedSession;
use crate::orchestration::tree::{account_notice, without_account_notice};

fn sent(line: &mut Line, id: &str, control: LineControl) -> Settlement {
    let body = serde_json::to_value(control).unwrap();
    line.send(id, Expectations::default(), body)
}

fn outbox(line: &Line) -> Vec<TreeRequest> {
    line.tx(|p| p.pending(TREE, 64))
        .into_iter()
        .map(|envelope| serde_json::from_value(envelope.body).unwrap())
        .collect()
}

/// An idle root line whose failed turn left "later", edited twice, and a job
/// wake in the paused queue, and a recovered answer waiting.
fn with_queue() -> Line {
    let mut line = Line::new();
    line.create();
    line.tx(|p| record_created(p));
    line.send(
        "m1",
        Expectations::default(),
        root_effect("first", "one", None),
    );
    line.tx(|p| record_turn(p, "first", "turn-1"));
    let later = root_effect("later", "two", Some("turn-1"));
    line.send("m2", Expectations::default(), later);
    line.tx(|p| admit_host_wake(p, "jobs:1", "a job ended", 10));
    line.tx(|p| queue_line_steer(p, "recovered:00ff", "late answer", 10));
    publish(&line, 2, terminal_fact("first"));
    line.tx(|p| settle_turn(p, "first", Some("turn-1")));
    for (revision, text) in [(1, "two again"), (2, "two at last")] {
        let edit = QueueEdit::Edit {
            id: "later".to_owned(),
            revision,
            text: text.to_owned(),
        };
        assert!(line.tx(|p| edit_queue(p, &edit, 10)));
    }
    line
}

fn held() -> HoldOutcome {
    HoldOutcome::Held {
        head: "head".to_owned(),
        history_digest: "1".repeat(64),
        pinned_composition: None,
        pinned_mcp: None,
    }
}

/// What the held line of [`with_queue`] hands over, in order.
fn input() -> Vec<HeldInput> {
    let turn = |command: &str, revision, text: &str, instruction| HeldInput::Turn {
        command: command.to_owned(),
        revision,
        text: text.to_owned(),
        instruction,
        held: true,
    };
    vec![
        turn("later", 3, "two at last", false),
        turn("jobs:1", 1, "a job ended", true),
        HeldInput::Steer {
            command: "recovered:00ff".to_owned(),
            text: "late answer".to_owned(),
        },
    ]
}

#[test]
fn a_held_line_hands_over_its_queue_and_starts_nothing_until_released() {
    let mut line = with_queue();
    let accepted = applied(EffectOutcome::Accepted);
    let queue = queued(&line);
    let hold = LineControl::Hold {
        move_no: 7,
        allow_refused: false,
        discard_unstarted: false,
    };
    assert_eq!(sent(&mut line, "h", hold), accepted);
    assert!(line.state().unsettled(), "the drive must answer");
    line.restart(20);
    assert_eq!(line.state().phase, Phase::Holding(7));
    let before = outbox(&line).len();
    line.tx(|p| answer_hold(p, 6, held(), 20));
    assert_eq!(outbox(&line).len(), before, "that move is over");
    line.tx(|p| answer_hold(p, 7, held(), 20));
    line.tx(|p| answer_hold(p, 7, held(), 20));
    let mut expected: Vec<TreeRequest> = input()
        .into_iter()
        .map(|input| TreeRequest::HeldInput { move_no: 7, input })
        .collect();
    expected.push(TreeRequest::LineHeld {
        move_no: 7,
        outcome: held(),
    });
    assert_eq!(outbox(&line).split_off(before), expected);
    assert!(!line.state().unsettled());

    // It takes nothing, and the queue is still shown as the user left it.
    let next = root_effect("next", "three", None);
    let next = line.send("m3", Expectations::default(), next);
    assert_eq!(next, applied(EffectOutcome::Rejected));
    assert!(!line.tx(|p| edit_queue(p, &QueueEdit::Resume, 20)));
    assert!(!line.tx(|p| edit_queue(p, &QueueEdit::Recover, 20)));
    assert_eq!(queued(&line), queue);

    let release = LineControl::Release {
        move_no: 7,
        resume_adopted: false,
        admit: None,
    };
    assert_eq!(sent(&mut line, "r", release), accepted);
    assert_eq!(line.state().phase, Phase::Open);
    assert_eq!(queued(&line), queue);
    assert!(line.tx(|p| edit_queue(p, &QueueEdit::Resume, 20)));
    assert_eq!(line.state().turn.unwrap().command, "later");
    assert_eq!(line.tx(|p| pending_steers(p, "turn-2")).len(), 1);
}

#[test]
fn work_that_started_refuses_the_hold() {
    let mut line = open_with_turn("cmd-1");
    let hold = LineControl::Hold {
        move_no: 1,
        allow_refused: false,
        discard_unstarted: false,
    };
    let refused = sent(&mut line, "h", hold.clone());
    assert_eq!(refused, applied(EffectOutcome::Rejected));
    assert_eq!(line.state().phase, Phase::Open);

    // A job that ends while the line settles keeps its wake.
    let mut line = Line::new();
    line.create();
    line.tx(|p| record_created(p));
    sent(&mut line, "h", hold);
    assert!(line.tx(|p| admit_host_wake(p, "jobs:1", "a job ended", 10)));
    line.tx(|p| answer_hold(p, 1, held(), 10));
    assert_eq!(line.state().phase, Phase::Open);
    assert_eq!(line.state().turn.unwrap().command, "jobs:1");
    assert!(matches!(
        outbox(&line).pop(),
        Some(TreeRequest::LineHeld {
            outcome: HoldOutcome::Refused { .. },
            ..
        })
    ));
}

/// The images of what waits are still needed by the line that took it.
#[test]
fn a_retired_line_discards_nothing_but_a_closed_one_does() {
    for (control, released, withdrawn) in [(LineControl::Retire, 0, 0), (LineControl::Close, 2, 2)]
    {
        let mut line = with_queue();
        if control == LineControl::Retire {
            sent(
                &mut line,
                "h",
                LineControl::Hold {
                    move_no: 1,
                    allow_refused: false,
                    discard_unstarted: false,
                },
            );
            line.tx(|p| answer_hold(p, 1, held(), 10));
        }
        assert_eq!(
            sent(&mut line, "c", control),
            applied(EffectOutcome::Accepted)
        );
        assert_eq!(line.state().phase, Phase::Closing);
        assert_eq!(line.state().turn, None);
        assert_eq!(line.tx(|p| take_due(p, 10)).release_images.len(), released);
        let dropped = outbox(&line)
            .into_iter()
            .filter(|request| matches!(request, TreeRequest::QueueWithdrawn { .. }));
        assert_eq!(dropped.count(), withdrawn);
        assert!(line.tx(|p| settle_close(p)));
    }
}

/// The line that takes the session over, holding [`input`].
fn successor(notice: &str) -> Line {
    let mut line = Line::new();
    for (index, input) in input().into_iter().enumerate() {
        let adopt = LineControl::Adopt { input };
        assert_eq!(
            sent(&mut line, &format!("a{index}"), adopt),
            applied(EffectOutcome::Accepted)
        );
    }
    let mut control = create(OPERATION);
    if let LineControl::Create { seed, .. } = &mut control {
        *seed = Some(HistorySeed {
            source_line: NodeLineId::parse("00000000-0000-4000-8000-000000000100").unwrap(),
            source_head: line_id_head(),
            history_digest: "1".repeat(64),
            moved: Some(MovedSession {
                feed_base: 40,
                notice: notice.to_owned(),
            }),
        });
    }
    let reply = sent(&mut line, "create", control);
    assert!(matches!(reply, Settlement::Applied(body) if body["seed"]["moved"].is_object()));
    line.tx(|p| record_created(p));
    line
}

#[test]
fn the_next_line_keeps_the_queue_and_continues_the_sessions_feed() {
    let mut line = successor("");
    let shown = [
        item("later", 3, "two at last"),
        item("jobs:1", 1, "a job ended"),
    ];
    assert_eq!(queued(&line), shown);
    assert!(line.state().turn.unwrap().held, "nothing starts by itself");
    assert_eq!(line.tx(|p| pending_steers(p, "turn-1")).len(), 1);

    let mut again = root_effect("again", "one", None);
    again["root"]["queue"] = serde_json::json!("resume");
    line.send("m1", Expectations::default(), again);
    line.tx(|p| record_turn(p, "again", "turn-2"));
    publish(&line, 2, completed_fact("again"));
    publish(&line, 2, completed_fact("again"));
    assert_eq!(line.state().feed_seq, 2, "its own feed is read from here");
    let Some(TreeRequest::Facts(facts)) = outbox(&line).pop() else {
        panic!("nothing published")
    };
    assert_eq!(facts.records.len(), 1);
    assert_eq!(facts.records[0].header().seq.get(), 42);
    line.tx(|p| settle_turn(p, "again", Some("turn-2")));
    let next = line.state().turn.unwrap();
    assert_eq!((next.command.as_str(), next.instruction), ("later", false));
    publish(&line, 3, rejected_fact("later"));
    line.tx(|p| settle_turn(p, "later", None));
    assert!(line.state().turn.unwrap().instruction, "the job's wake");
}

#[test]
fn only_the_first_turn_on_the_new_account_tells_of_the_move() {
    let notice = account_notice("openai", "openai/second");
    let mut line = successor(&notice);
    let text = |line: &Line| {
        let state = line.state();
        let turn = state.turn.clone().unwrap();
        line.tx(|p| turn_text(p, &state, &turn))
    };
    let mut again = root_effect("again", "one", None);
    again["root"]["queue"] = serde_json::json!("resume");
    line.send("m1", Expectations::default(), again);
    let first = text(&line);
    assert_eq!(first, format!("one{notice}"));
    // A restart asks the runtime for the same command with the same text.
    line.tx(|p| record_turn(p, "again", "turn-2"));
    line.restart(20);
    assert_eq!(text(&line), first);
    publish(&line, 2, completed_fact("again"));
    line.tx(|p| settle_turn(p, "again", Some("turn-2")));
    assert_eq!(text(&line), "two at last");

    // The user's own words come back without it, and nothing else is cut.
    assert_eq!(without_account_notice(&first), "one");
    let quoted = format!("one{notice} and more");
    assert_eq!(without_account_notice(&quoted), quoted);
}

#[test]
fn upgrade_hold_adopts_runnable_turn_ahead_of_paused_followups_and_release_stays_refused() {
    let mut line = with_queue();
    // Submit a fresh prompt ahead of the paused queue (`later`, `jobs:1`).
    line.send(
        "m3",
        Expectations::default(),
        root_effect("fresh", "go now", None),
    );
    assert!(!line.state().turn.as_ref().unwrap().held);
    line.tx(|p| refuse_line_for_reseed(p, "incompatible build", 20));
    assert_eq!(line.state().phase, Phase::Refused);

    // Normal account hold rejects a refused line, while upgrade hold accepts it.
    let normal_hold = LineControl::Hold {
        move_no: 2,
        allow_refused: false,
        discard_unstarted: false,
    };
    // Pin composition and an MCP listing on L0 so we verify both carry over
    // across an in-place build-upgrade hold.
    composition::pin(&line.db, plakd_wire_types::CompositionSelection::CodeModeJs).unwrap();
    let mut pinned_mcp = BTreeMap::new();
    pinned_mcp.insert("lebop".to_owned(), serde_json::json!([{"name": "search"}]));
    composition::set_mcp(&line.db, &pinned_mcp).unwrap();

    // `Recover` during `Phase::Refused + HOLDING_UPGRADE` must coalesce as a
    // no-op without clearing `HOLDING_UPGRADE` or discarding queued inputs.
    assert!(!line.tx(|p| edit_queue(p, &QueueEdit::Recover, 22)));
    assert_eq!(line.state().phase, Phase::Refused);
    assert!(line.tx(|p| is_upgrade_hold(p)));

    assert_eq!(
        sent(&mut line, "h-normal", normal_hold),
        applied(EffectOutcome::Rejected)
    );
    let upgrade_hold = LineControl::Hold {
        move_no: 2,
        allow_refused: true,
        discard_unstarted: false,
    };
    assert_eq!(
        sent(&mut line, "h-upgrade", upgrade_hold),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(line.state().phase, Phase::Holding(2));
    let before = outbox(&line).len();
    line.tx(|p| answer_hold(p, 2, held(), 30));
    let sent_inputs: Vec<_> = outbox(&line)
        .split_off(before)
        .into_iter()
        .filter_map(|req| match req {
            TreeRequest::HeldInput { input, .. } => Some(input),
            _ => None,
        })
        .collect();
    assert_eq!(sent_inputs.len(), 4);
    assert!(matches!(
        &sent_inputs[0],
        HeldInput::Turn { command, held: false, .. } if command == "fresh"
    ));
    assert!(matches!(
        &sent_inputs[1],
        HeldInput::Turn { command, held: true, .. } if command == "later"
    ));
    assert!(matches!(
        &sent_inputs[2],
        HeldInput::Turn { command, held: true, .. } if command == "jobs:1"
    ));
    assert!(matches!(&sent_inputs[3], HeldInput::Steer { .. }));

    // Adopt those inputs onto a fresh successor line: EVERY adopted turn stays
    // fenced (`held == true`) until the tree commits genesis and sends
    // `LineControl::Release { resume_adopted: true, .. }`, while pinned
    // composition & MCP listings carried on `Create` are installed atomically!
    let mut next = Line::new();
    for (index, input) in sent_inputs.into_iter().enumerate() {
        assert_eq!(
            sent(
                &mut next,
                &format!("a{index}"),
                LineControl::Adopt { input }
            ),
            applied(EffectOutcome::Accepted)
        );
    }
    let mut create_next = create(OPERATION);
    if let LineControl::Create {
        pinned_composition,
        pinned_mcp: create_mcp,
        ..
    } = &mut create_next
    {
        *pinned_composition = Some(plakd_wire_types::CompositionSelection::CodeModeJs);
        *create_mcp = Some(pinned_mcp.clone());
    }
    sent(&mut next, "create", create_next);
    assert_eq!(
        composition::pinned(&next.db).unwrap(),
        Some(plakd_wire_types::CompositionSelection::CodeModeJs)
    );
    assert_eq!(composition::pinned_mcp(&next.db).unwrap(), Some(pinned_mcp));
    let fenced = next.state().turn.unwrap();
    assert_eq!(fenced.command, "fresh");
    assert!(
        fenced.held,
        "adopted prompts MUST stay fenced until Tree commits genesis and releases them"
    );
    assert!(next.state().paused);

    // Tree commits genesis and sends `Release { resume_adopted: true, admit: Some("fresh") }`:
    // `fresh` becomes runnable while `later` stays held behind it.
    assert_eq!(
        sent(
            &mut next,
            "resume-adopted",
            LineControl::Release {
                move_no: 2,
                resume_adopted: true,
                admit: Some("fresh".to_owned()),
            }
        ),
        applied(EffectOutcome::Accepted)
    );
    let active = next.state().turn.unwrap();
    assert_eq!(active.command, "fresh");
    assert!(!active.held, "admitted fresh prompt must become runnable");
    assert!(next.state().paused, "held follow-ups stay paused behind it");

    // Releasing an upgrade hold settles back to `Phase::Refused` (never loops).
    assert_eq!(
        sent(
            &mut line,
            "r-upgrade",
            LineControl::Release {
                move_no: 2,
                resume_adopted: false,
                admit: None,
            }
        ),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(line.state().phase, Phase::Refused);
    assert!(!line.state().unsettled());
}

/// Fix #2: If the tree declines a `reseed` refusal (for example an account move
/// beat it) and sends `LineControl::Release`, `L0` clears `HOLDING_UPGRADE`
/// even while `Phase::Refused` so subsequent `Recover` succeeds cleanly.
#[test]
fn release_clears_stale_holding_upgrade_in_refused_phase_so_recover_succeeds() {
    let mut line = Line::new();
    sent(&mut line, "c", create(OPERATION));
    line.tx(|p| record_created(p));
    let prompt = root_effect("p1", "hello", None);
    assert_eq!(
        line.send("m1", Expectations::default(), prompt),
        applied(EffectOutcome::Accepted)
    );
    assert!(line.tx(|p| refuse_line_for_reseed(p, "incompatible build", 15)));
    assert!(line.tx(|p| is_upgrade_hold(p)));
    // While `HOLDING_UPGRADE` is set, `Recover` coalesces (returns false).
    assert!(!line.tx(|p| edit_queue(p, &QueueEdit::Recover, 16)));
    // An unrelated account-move `Release { move_no: 1 }` arriving in
    // `Phase::Refused + HOLDING_UPGRADE` must NOT clear `HOLDING_UPGRADE` or
    // discard the accepted unstarted prompt `p1`.
    assert_eq!(
        sent(
            &mut line,
            "rel-account-move",
            LineControl::Release {
                move_no: 1,
                resume_adopted: false,
                admit: None,
            }
        ),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(line.state().phase, Phase::Refused);
    assert!(line.tx(|p| is_upgrade_hold(p)));
    assert!(line.state().turn.is_some());
    assert!(!line.tx(|p| edit_queue(p, &QueueEdit::Recover, 17)));
    // Tree declines reseed and sends `Release { move_no: 0 }` -> clears
    // `HOLDING_UPGRADE` and drops withdrawn unstarted inputs.
    assert_eq!(
        sent(
            &mut line,
            "rel-reseed",
            LineControl::Release {
                move_no: 0,
                resume_adopted: false,
                admit: None,
            }
        ),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(line.state().phase, Phase::Refused);
    assert!(!line.tx(|p| is_upgrade_hold(p)));
    // Now `Recover` succeeds cleanly!
    assert!(line.tx(|p| edit_queue(p, &QueueEdit::Recover, 20)));
    assert_eq!(line.state().phase, Phase::Open);
}

/// Fix #3: When an updated `L0` has a confirmed mid-turn active turn
/// (`turn.turn.is_some() && turn.fact.is_none()`) and receives an upgrade
/// `Hold { allow_refused: true }`, it emits `HoldOutcome::Refused { unrecoverable: true }`
/// instead of bare `Rejected`, distinguishing confirmed non-quiescence from an
/// older build ignoring `allow_refused`.
#[test]
fn confirmed_mid_turn_upgrade_hold_emits_unrecoverable_refusal() {
    let mut line = Line::new();
    sent(&mut line, "c", create(OPERATION));
    line.tx(|p| record_created(p));
    let prompt = root_effect("p1", "mid-turn", None);
    assert_eq!(
        line.send("m1", Expectations::default(), prompt),
        applied(EffectOutcome::Accepted)
    );
    line.tx(|p| record_turn(p, "p1", "turn-1"));
    let before = outbox(&line).len();
    assert_eq!(
        sent(
            &mut line,
            "h-mid",
            LineControl::Hold {
                move_no: 4,
                allow_refused: true,
                discard_unstarted: false,
            }
        ),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(line.state().phase, Phase::Refused);
    let emitted = outbox(&line).split_off(before);
    assert!(
        emitted.iter().any(|req| matches!(
            req,
            TreeRequest::LineHeld {
                move_no: 4,
                outcome: HoldOutcome::Refused {
                    unrecoverable: true,
                    ..
                }
            }
        )),
        "expected explicit unrecoverable HoldOutcome::Refused: {emitted:?}"
    );
}

#[test]
fn upgrade_hold_settles_withdrawn_unstarted_turns_before_export() {
    let mut line = Line::new();
    sent(&mut line, "c", create(OPERATION));
    line.tx(|p| record_created(p));
    let prompt = root_effect("p1", "cancel me", None);
    assert_eq!(
        line.send("m1", Expectations::default(), prompt),
        applied(EffectOutcome::Accepted)
    );
    let follow = root_effect("p2", "keep me", Some("queue"));
    assert_eq!(
        line.send("m2", Expectations::default(), follow),
        applied(EffectOutcome::Accepted)
    );
    // Refusing for reseed while `p1` is waiting; operator hits Stop (`Withdraw`)
    // during `Phase::Refused + HOLDING_UPGRADE` before `Hold` runs.
    assert!(line.tx(|p| refuse_line_for_reseed(p, "incompatible build", 15)));
    assert!(line.tx(|p| edit_queue(p, &QueueEdit::Withdraw, 16)));
    assert_eq!(
        sent(
            &mut line,
            "h",
            LineControl::Hold {
                move_no: 1,
                allow_refused: true,
                discard_unstarted: false,
            }
        ),
        applied(EffectOutcome::Accepted)
    );
    let before = outbox(&line).len();
    line.tx(|p| answer_hold(p, 1, held(), 20));
    let emitted = outbox(&line).split_off(before);
    assert!(
        emitted.iter().any(|req| matches!(
            req,
            TreeRequest::QueueWithdrawn { command, .. } if command == "p1"
        )),
        "withdrawn prompt must emit QueueWithdrawn before export: {emitted:?}"
    );
    assert!(
        !emitted.iter().any(|req| matches!(
            req,
            TreeRequest::HeldInput {
                input: HeldInput::Turn { command, .. },
                ..
            } if command == "p1"
        )),
        "withdrawn prompt must NEVER be exported to the successor line: {emitted:?}"
    );
    assert!(emitted.iter().any(|req| matches!(
        req,
        TreeRequest::HeldInput {
            input: HeldInput::Turn {
                command,
                held: false,
                ..
            },
            ..
        } if command == "p2"
    )));
}

#[test]
fn unaccepted_reseed_receipt_from_older_tree_clears_holding_upgrade_so_recover_succeeds() {
    let mut line = Line::new();
    sent(&mut line, "c", create(OPERATION));
    line.tx(|p| record_created(p));
    assert!(line.tx(|p| refuse_line_for_reseed(p, "incompatible build", 15)));
    let envelope = line
        .tx(|p| p.pending(TREE, 64))
        .into_iter()
        .find(|frame| frame.msg_id.starts_with("line-refused:"))
        .expect("line-refused envelope");

    // In-flight prompt and follow-up accepted while `HOLDING_UPGRADE` is pending.
    assert_eq!(
        line.send(
            "m-prompt",
            Expectations::default(),
            root_effect("p1", "prompt", None)
        ),
        applied(EffectOutcome::Accepted)
    );
    assert_eq!(
        line.send(
            "m-queued",
            Expectations::default(),
            root_effect("p2", "queued", Some("queue"))
        ),
        applied(EffectOutcome::Accepted)
    );

    // 1. Updated tree confirming `{"kind":"reseeding"}` keeps `HOLDING_UPGRADE`
    //    and queued inputs intact so concurrent `Recover` still coalesces
    //    before `Hold` arrives.
    let confirmed = Receipt {
        proto: envelope.proto,
        admitted_revision: LINE_REVISION,
        stream: envelope.stream.clone(),
        seq: envelope.seq,
        msg_id: envelope.msg_id.clone(),
        settlement: Settlement::Applied(serde_json::json!({"kind": "reseeding"})),
    };
    line.tx(|p| clear_unaccepted_upgrade_hold(p, &envelope, &confirmed, 16));
    assert!(!line.tx(|p| edit_queue(p, &QueueEdit::Recover, 16)));
    assert!(line.state().turn.is_some());
    assert_eq!(queued(&line).len(), 1);

    // 2. Older deployed tree ignoring `reseed` returns plain `"accepted"`
    //    without sending `Hold` or `Release`; receipt settlement clears
    //    `HOLDING_UPGRADE` and discards stale unstarted inputs immediately so
    //    future `Recover` works cleanly.
    let legacy = Receipt {
        proto: envelope.proto,
        admitted_revision: LINE_REVISION,
        stream: envelope.stream.clone(),
        seq: envelope.seq,
        msg_id: envelope.msg_id.clone(),
        settlement: applied(EffectOutcome::Accepted),
    };
    line.tx(|p| clear_unaccepted_upgrade_hold(p, &envelope, &legacy, 17));
    assert!(line.state().turn.is_none());
    assert_eq!(queued(&line).len(), 0);
    assert!(line.tx(|p| edit_queue(p, &QueueEdit::Recover, 17)));
}
