#![allow(
    clippy::expect_used,
    reason = "unit tests use expect for fixture construction"
)]

use crate::runtime::compaction::request::{
    apply_completed_model_round_occupancy, compaction_fence_base_tokens, occupancy_gauge_percent,
    tool_group_fence_occupied_tokens, tool_group_fence_verdict, total_context_window_tokens,
};
use plakous_model::{
    CapacityRule, ContextAnchor, ContextHeadroom, ContextOverflow, ContextStatusKind,
    QualifiedTokens,
};

fn fixture_overflow() -> ContextOverflow {
    serde_json::from_value(serde_json::json!({
        "shared": {
            "required": 900_000,
            "available": 850_000
        }
    }))
    .expect("valid fixture overflow")
}

#[test]
fn compact_empty_diagnostic_is_not_unavailable() {
    let error = crate::AgentError::new(crate::AgentErrorKind::Internal, "");
    assert_eq!(
        super::request::compact_runtime_endpoint_error(&error),
        crate::AgentSessionEndpointError::OutcomeUnknown,
    );
}

#[test]
fn compact_unknown_error_with_diagnostic_stays_unknown() {
    let error = crate::AgentError::new(crate::AgentErrorKind::OutcomeUnknown, "reply lost");
    assert_eq!(
        super::request::compact_runtime_endpoint_error(&error),
        crate::AgentSessionEndpointError::OutcomeUnknown,
    );
}

#[test]
fn occupancy_gauge_percent_rounds_to_nearest_whole_percent() {
    assert_eq!(occupancy_gauge_percent(850_000, 1_000_000), Some(85));
    assert_eq!(occupancy_gauge_percent(849_999, 1_000_000), Some(85));
    assert_eq!(occupancy_gauge_percent(840_000, 1_000_000), Some(84));
    assert_eq!(occupancy_gauge_percent(0, 0), None);
}

/// While the measure is unanchored (before a session's first completed
/// round, which includes a session carried forward from another build, and
/// after a compaction or branch transition) the whole-request
/// estimate is presentation only: it never schedules a compaction, however
/// high, while an overflow disposition still does.
#[test]
fn an_unanchored_measure_never_schedules_the_tool_group_fence() {
    let unanchored = tool_group_fence_occupied_tokens(Some(950_000), None);
    assert_eq!(unanchored, None);
    let fits = ContextStatusKind::Fits {
        headroom: ContextHeadroom::Shared(QualifiedTokens::Exact(10_000)),
    };
    assert!(!tool_group_fence_verdict(&fits, unanchored, Some(800_000), false, 0).is_due());
    let overflow = ContextStatusKind::WouldOverflow(fixture_overflow());
    assert!(tool_group_fence_verdict(&overflow, unanchored, None, false, 0).is_due());
}

#[test]
fn estimated_headroom_never_schedules_the_tool_group_reserve() {
    let fits = ContextStatusKind::Fits {
        headroom: ContextHeadroom::Shared(QualifiedTokens::Exact(0)),
    };
    assert!(!tool_group_fence_verdict(&fits, None, None, true, 0).is_due());
    assert!(tool_group_fence_verdict(&fits, None, None, false, 0).observation_headroom());
}

/// The telemetry case: the provider counted 298,468 input tokens for a
/// request whose `bytes÷4` estimate was 850,715. The fence measures that
/// count plus only what was appended since, not the whole estimate.
#[test]
fn tool_group_fence_is_anchored_on_the_last_provider_input() {
    let anchor = ContextAnchor::new(298_468, 850_715);
    // A 40 KiB tool result and 4 KiB of assistant text since the request.
    let estimate = 850_715 + 10_240 + 1_024;
    assert_eq!(
        tool_group_fence_occupied_tokens(Some(estimate), anchor),
        Some(298_468 + 10_240 + 1_024)
    );
    // The 400k trigger of a 500k window: the whole estimate would fire it,
    // the anchored measure does not.
    let trigger = Some(400_000);
    let fits = ContextStatusKind::Fits {
        headroom: ContextHeadroom::Shared(QualifiedTokens::Exact(10_000)),
    };
    let anchored = tool_group_fence_occupied_tokens(Some(estimate), anchor);
    assert!(!tool_group_fence_verdict(&fits, anchored, trigger, false, 0).is_due());
    // The same estimate on the anchor's own scale would have fired it.
    let identity = ContextAnchor::new(850_715, 850_715);
    let whole = tool_group_fence_occupied_tokens(Some(estimate), identity);
    assert!(tool_group_fence_verdict(&fits, whole, trigger, false, 0).is_due());
    // Growth past the trigger on the anchored scale still fires it.
    let grown = tool_group_fence_occupied_tokens(Some(850_715 + 110_000), anchor);
    assert!(tool_group_fence_verdict(&fits, grown, trigger, false, 0).is_due());
}

/// The actionable meter uses the tighter of the reported window and the admitted
/// input ceiling. Grok's 500k window / 400k envelope is the case that
/// overflowed every round when the fence was the window.
#[test]
fn fence_base_is_the_tighter_of_window_and_admitted_ceiling() {
    use plakous_model::SafeLimit;
    assert_eq!(
        total_context_window_tokens(CapacityRule::ProviderReservedInput {
            reported_context_window: Some(272_000),
            maximum_projected_input: 258_400,
            auto_compact_input: None,
        }),
        Some(272_000)
    );
    assert_eq!(
        compaction_fence_base_tokens(CapacityRule::ProviderReservedInput {
            reported_context_window: Some(272_000),
            maximum_projected_input: 258_400,
            auto_compact_input: None,
        }),
        Some(258_400)
    );
    assert_eq!(
        compaction_fence_base_tokens(CapacityRule::ProviderReservedInput {
            reported_context_window: Some(500_000),
            maximum_projected_input: 500_000,
            auto_compact_input: Some(400_000),
        }),
        Some(500_000)
    );
    assert_eq!(
        compaction_fence_base_tokens(CapacityRule::ProviderReservedInput {
            reported_context_window: None,
            maximum_projected_input: 64_000,
            auto_compact_input: None,
        }),
        Some(64_000)
    );
    assert_eq!(
        CapacityRule::ProviderReservedInput {
            reported_context_window: Some(500_000),
            maximum_projected_input: 500_000,
            auto_compact_input: Some(400_000),
        }
        .compaction_trigger_tokens(0, 0, 8192),
        400_000
    );
    assert_eq!(
        compaction_fence_base_tokens(CapacityRule::SharedWindowWithOutputCap {
            total: SafeLimit::Exact(1_000_000),
            output: SafeLimit::Exact(128_000),
        }),
        Some(1_000_000)
    );
    assert_eq!(
        compaction_fence_base_tokens(CapacityRule::Separate {
            input: SafeLimit::GuaranteedLowerBound(90_000),
            output: SafeLimit::Exact(10_000),
        }),
        Some(90_000)
    );
    assert_eq!(occupancy_gauge_percent(219_640, 258_400), Some(85));
    assert_eq!(occupancy_gauge_percent(216_000, 258_400), Some(84));
    assert_eq!(occupancy_gauge_percent(340_000, 400_000), Some(85));
    assert_eq!(occupancy_gauge_percent(850_000, 1_000_000), Some(85));
}

#[test]
fn should_schedule_mid_turn_compaction_matches_spec_thresholds() {
    let overflow = fixture_overflow();
    for status in [
        ContextStatusKind::WouldOverflow(overflow),
        ContextStatusKind::ProtectedOverflow(overflow),
    ] {
        assert!(tool_group_fence_verdict(&status, None, None, false, 0).is_due());
    }
    let fits = ContextStatusKind::Fits {
        headroom: ContextHeadroom::Shared(QualifiedTokens::Exact(10_000)),
    };
    for (occupied, trigger, due) in [
        (None, None, false),
        (Some(400_000), Some(400_000), true),
        (Some(399_000), Some(400_000), false),
    ] {
        assert_eq!(
            tool_group_fence_verdict(&fits, occupied, trigger, false, 0).is_due(),
            due
        );
    }
}

#[test]
fn exhausted_admission_headroom_fences_even_below_anchored_occupancy() {
    for remaining in [0, 4_096, 4_097] {
        let fits = ContextStatusKind::Fits {
            headroom: ContextHeadroom::ProviderReservedInput {
                input: QualifiedTokens::GuaranteedMinimum(remaining),
            },
        };
        for occupied in [None, Some(346_950)] {
            assert_eq!(
                tool_group_fence_verdict(&fits, occupied, Some(850_000), false, 0).is_due(),
                remaining <= 4_096,
            );
        }
    }
}

#[test]
fn a_round_re_anchors_only_on_a_positive_provider_count_with_its_request_estimate() {
    let previous = ContextAnchor::new(163_173, 400_000);
    let mut anchor = previous;
    apply_completed_model_round_occupancy(&mut anchor, Some(0), Some(410_000));
    assert_eq!(anchor, previous);
    apply_completed_model_round_occupancy(&mut anchor, None, Some(410_000));
    assert_eq!(anchor, previous);
    apply_completed_model_round_occupancy(&mut anchor, Some(170_000), None);
    assert_eq!(anchor, previous);
    apply_completed_model_round_occupancy(&mut anchor, Some(170_000), Some(410_000));
    assert_eq!(anchor, ContextAnchor::new(170_000, 410_000));
}

mod placeholders {
    use crate::SessionWorkflowId;
    use crate::runtime::compaction::instruction::CompactionInstruction;
    use crate::runtime::compaction::placeholder::{
        PLACEHOLDER_HARNESS_NOTE_MARKER, PlaceholderCandidate, REPLACED_TOOL_RESULT_MARKER,
        collect_placeholder_candidates, placeholder_successor,
    };
    use plakous_model::{
        Actor, CallId, CanonicalHistory, CompactionBlock, ContentBlock, ConversationItem, EntryId,
        HistorySegment, HistorySegmentKind, Provenance, TextBlock, ToolCallBlock, ToolCallState,
        ToolCorrelation, ToolExecutionOwner, ToolName, ToolResultBlock, ToolResultKind,
        ToolResultPart,
    };
    use uuid::Uuid;

    fn workflow() -> SessionWorkflowId {
        SessionWorkflowId::new([7_u8; 32]).expect("workflow identity")
    }

    fn pass(
        history: &CanonicalHistory,
        count: usize,
        id: SessionWorkflowId,
    ) -> super::super::placeholder::PlaceholderSuccessor {
        placeholder_successor(history, &collect_placeholder_candidates(history), count, id)
            .expect("placeholder pass")
    }

    #[test]
    fn placeholder_notice_pins_reason_neutral_context_and_size_wording() {
        let successor = pass(&fixture(), 1, workflow());
        let ContentBlock::Compaction(block) = &successor.notice.items()[0].blocks()[0] else {
            panic!("notice");
        };
        assert_eq!(
            block.summary(),
            "Tool result placeholders: tool result bodies and images in this conversation may have been replaced with bounded placeholders to fit this request's context and size limits. Every tool call and its result remain paired; ask for a new attachment or safely reissue the identified tool to see removed content again."
        );
    }

    #[test]
    fn zero_result_placeholder_pass_requires_a_distinct_replay_projection() {
        let history = CanonicalHistory::new(vec![
            HistorySegment::new(
                HistorySegmentKind::RecentIntent,
                vec![user(980_001, "retain intent")],
            )
            .expect("segment"),
        ])
        .expect("history");
        assert!(placeholder_successor(&history, &[], 0, workflow()).is_err());
        assert!(
            crate::runtime::compaction::placeholder::replay_omission_successor(
                &history,
                &history,
                workflow(),
            )
            .is_err()
        );
    }

    #[test]
    fn placeholders_drop_native_reasoning_invalidated_by_the_new_prefix() {
        use plakous_model::{
            DataClassification, ProtocolId, ReasoningBlock, ReasoningVisibility, ReplayEnvelope,
            ReplayKindId, ReplayScope,
        };
        let source = fixture();
        let replay = ReplayEnvelope::new(
            ProtocolId::new("fixture.protocol").expect("protocol"),
            None,
            ReplayScope::Protocol,
            ReplayKindId::new("fixture.reasoning").expect("kind"),
            1,
            DataClassification::Sensitive,
            serde_json::value::RawValue::from_string("\"synthetic\"".into()).expect("payload"),
        )
        .expect("replay");
        let assistant = ConversationItem::new(
            EntryId::try_from(Uuid::from_u128(980_002)).expect("entry"),
            Actor::Assistant,
            vec![
                ContentBlock::Reasoning(
                    ReasoningBlock::new(ReasoningVisibility::Omitted, None, Some(replay))
                        .expect("reasoning"),
                ),
                ContentBlock::Text(TextBlock::new("synthetic answer", None).expect("text")),
            ],
            Provenance::ModelOutput,
        )
        .expect("assistant");
        let source = source
            .append(
                HistorySegment::new(HistorySegmentKind::ReasoningReplay, vec![assistant])
                    .expect("segment"),
            )
            .expect("append");
        let successor = pass(&source, 1, workflow());
        assert!(
            !successor
                .history
                .segments()
                .iter()
                .flat_map(HistorySegment::items)
                .flat_map(ConversationItem::blocks)
                .any(|block| matches!(block, ContentBlock::Reasoning(_)))
        );
        assert_eq!(placeholder_bodies(&successor.history).len(), 1);
        assert_eq!(
            source.segments().len() + 2,
            successor.history.segments().len()
        );
    }

    /// Pins the projection that the Responses wire family's
    /// `fresh_codex_body_matches_portable_reasoning_projection` reproduces:
    /// reasoning is dropped and an item left without blocks is elided.
    #[test]
    fn portable_history_drops_reasoning_and_elides_reasoning_only_items() {
        use plakous_model::{ReasoningBlock, ReasoningVisibility};
        let reasoning = || {
            ContentBlock::Reasoning(
                ReasoningBlock::new(
                    ReasoningVisibility::Visible,
                    Some("thinking".to_owned()),
                    None,
                )
                .expect("reasoning"),
            )
        };
        let assistant = |entry: u128, blocks: Vec<ContentBlock>| {
            ConversationItem::new(
                EntryId::try_from(Uuid::from_u128(entry)).expect("entry"),
                Actor::Assistant,
                blocks,
                Provenance::ModelOutput,
            )
            .expect("assistant item")
        };
        let mut mixed_blocks = vec![
            reasoning(),
            ContentBlock::Text(TextBlock::new("answer", None).expect("text")),
        ];
        mixed_blocks.extend(
            call(990_003, 990_004, "exec_command", "{}")
                .blocks()
                .iter()
                .cloned(),
        );
        let history = CanonicalHistory::new(vec![
            HistorySegment::new(HistorySegmentKind::RecentIntent, vec![user(990_000, "go")])
                .expect("intent segment"),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![
                    assistant(990_001, vec![reasoning()]),
                    assistant(990_002, mixed_blocks),
                    result(990_005, 990_004, "ok"),
                ],
            )
            .expect("exchange segment"),
        ])
        .expect("history");
        let portable = crate::runtime::compaction::request::portable_compaction_history(&history)
            .expect("portable history");
        let items = portable
            .segments()
            .iter()
            .flat_map(|segment| segment.items().iter())
            .collect::<Vec<_>>();
        assert_eq!(items.len(), 3, "the reasoning-only item is elided");
        assert!(matches!(
            items[1].blocks(),
            [ContentBlock::Text(_), ContentBlock::ToolCall(_)]
        ));
        assert!(items.iter().all(|item| {
            !item
                .blocks()
                .iter()
                .any(|block| matches!(block, ContentBlock::Reasoning(_)))
        }));
    }

    fn correlation() -> ToolCorrelation {
        ToolCorrelation::new(None, None, plakous_model::ToolCallerLineage::Direct)
            .expect("correlation")
    }

    fn user(entry: u128, text: &str) -> ConversationItem {
        ConversationItem::new(
            EntryId::try_from(Uuid::from_u128(entry)).expect("entry"),
            Actor::User,
            vec![ContentBlock::Text(
                TextBlock::new(text, None).expect("text"),
            )],
            Provenance::UserInput,
        )
        .expect("user item")
    }

    fn call(entry: u128, call_id: u128, tool: &str, arguments: &str) -> ConversationItem {
        ConversationItem::new(
            EntryId::try_from(Uuid::from_u128(entry)).expect("entry"),
            Actor::Assistant,
            vec![ContentBlock::ToolCall(
                ToolCallBlock::new(
                    CallId::try_from(Uuid::from_u128(call_id)).expect("call"),
                    ToolName::new(tool).expect("tool name"),
                    ToolExecutionOwner::Local,
                    ToolCallState::Completed,
                    correlation(),
                    arguments.to_owned(),
                )
                .expect("call block"),
            )],
            Provenance::ModelOutput,
        )
        .expect("call item")
    }

    fn result(entry: u128, call_id: u128, body: &str) -> ConversationItem {
        result_with(
            entry,
            call_id,
            ToolResultKind::Success,
            vec![ToolResultPart::Text(
                TextBlock::new(body, None).expect("text"),
            )],
        )
    }

    fn result_with(
        entry: u128,
        call_id: u128,
        kind: ToolResultKind,
        parts: Vec<ToolResultPart>,
    ) -> ConversationItem {
        ConversationItem::new(
            EntryId::try_from(Uuid::from_u128(entry)).expect("entry"),
            Actor::Tool,
            vec![ContentBlock::ToolResult(
                ToolResultBlock::new(
                    CallId::try_from(Uuid::from_u128(call_id)).expect("call"),
                    ToolExecutionOwner::Local,
                    kind,
                    parts,
                    correlation(),
                )
                .expect("result block"),
            )],
            Provenance::ToolExecution,
        )
        .expect("result item")
    }

    /// Every replaced placeholder body, in history order.
    fn placeholder_bodies(history: &CanonicalHistory) -> Vec<String> {
        let mut bodies = Vec::new();
        for segment in history.segments() {
            for item in segment.items() {
                for block in item.blocks() {
                    if let ContentBlock::ToolResult(outcome) = block {
                        for part in outcome.parts() {
                            if let ToolResultPart::Text(text) = part
                                && text.text().starts_with(REPLACED_TOOL_RESULT_MARKER)
                            {
                                bodies.push(text.text().to_owned());
                            }
                        }
                    }
                }
            }
        }
        bodies
    }

    /// Every harness note the history carries.
    fn harness_notes(history: &CanonicalHistory) -> Vec<String> {
        history
            .segments()
            .iter()
            .filter(|segment| segment.kind() == HistorySegmentKind::Steering)
            .flat_map(|segment| segment.items().iter())
            .flat_map(ConversationItem::blocks)
            .filter_map(|block| match block {
                ContentBlock::Text(text)
                    if text.text().starts_with(PLACEHOLDER_HARNESS_NOTE_MARKER) =>
                {
                    Some(text.text().to_owned())
                }
                _ => None,
            })
            .collect()
    }

    fn compaction_segments(history: &CanonicalHistory) -> usize {
        history
            .segments()
            .iter()
            .filter(|segment| segment.kind() == HistorySegmentKind::Compaction)
            .count()
    }

    /// The text of the history's sole compaction segment.
    fn notice_text(history: &CanonicalHistory) -> String {
        history
            .segments()
            .iter()
            .filter(|segment| segment.kind() == HistorySegmentKind::Compaction)
            .flat_map(|segment| segment.items().iter())
            .flat_map(ConversationItem::blocks)
            .find_map(|block| match block {
                ContentBlock::Compaction(compaction) => Some(compaction.summary().to_owned()),
                _ => None,
            })
            .expect("a compaction segment with summary text")
    }

    /// Three tool exchanges under one user intent.
    ///
    /// The newest is the current round's batch and is never replaceable, so the
    /// two older ones are the candidates.
    fn fixture() -> CanonicalHistory {
        CanonicalHistory::new(vec![
            HistorySegment::new(HistorySegmentKind::RecentIntent, vec![user(1, "read them")])
                .expect("intent"),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![
                    call(
                        2,
                        20,
                        "read_file",
                        r#"{"path":"a.txt","offset":0,"limit":200}"#,
                    ),
                    result(3, 20, &"a".repeat(4_000)),
                ],
            )
            .expect("first exchange"),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![
                    call(4, 21, "exec_command", r#"{"command":"wc -l b.txt"}"#),
                    result(5, 21, &"b".repeat(6_000)),
                ],
            )
            .expect("second exchange"),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![
                    call(6, 22, "read_file", r#"{"path":"c.txt"}"#),
                    result(7, 22, &"c".repeat(1_000)),
                ],
            )
            .expect("current round batch"),
        ])
        .expect("history")
    }

    #[test]
    fn only_superseded_cold_reads_can_bypass_the_size_floor() {
        use super::super::placeholder::{OBSERVATION_HOT_TAIL_RESULTS, PlaceholderPass};
        use ToolResultKind::{Failure, Success};
        let small = "x".repeat(512);
        let large = "y".repeat(1024);
        let clipped = format!("{small}\n\n[Showing lines 1-3. Use offset=4 to continue.]");
        let short = "z".repeat(128);
        let calls = [
            (
                "read",
                r#"{"path":"a","offset":5,"limit":6}"#,
                Success,
                &small,
            ),
            (
                "read",
                r#"{"path":"a","offset":5,"limit":7}"#,
                Success,
                &small,
            ),
            (
                "read",
                r#"{"path":"a","offset":1,"limit":9}"#,
                Success,
                &small,
            ),
            ("read", r#"{"path":"b"}"#, Success, &small),
            ("read", r#"{"path":"c"}"#, Success, &small),
            ("read", r#"{"path":"d"}"#, Success, &small),
            ("read", r#"{"path":"e"}"#, Success, &small),
            ("read", r#"{"path":"other"}"#, Success, &large),
            ("read", r#"{"path":"f"}"#, Success, &short),
            ("read", r#"{"path":"g","limit":4}"#, Success, &small),
            ("read", r#"{"path":"g","limit":3}"#, Success, &small),
            ("read", r#"{"path":"g"}"#, Success, &clipped),
            // The warm tail supplies evidence but is never rewritten.
            ("read", r#"{"path":"f"}"#, Success, &small),
            ("read", r#"{"path":"f"}"#, Success, &small),
            (
                "read",
                r#"{"path":"a","offset":2,"limit":9}"#,
                Success,
                &small,
            ),
            ("edit", r#"{"path":"b"}"#, Success, &small),
            ("write", r#"{"path":"c"}"#, Success, &small),
            ("edit", r#"{"path":"d"}"#, Failure, &small),
            ("read", r#"{"path":"d"}"#, Failure, &small),
            ("write", r#"{"path":"E"}"#, Success, &small),
            ("read", r#"{"path":"e","limit":1999}"#, Success, &small),
            ("read", r#"{"path":"a","offset":20}"#, Success, &large),
        ];
        let history = CanonicalHistory::new(
            (1_u128..)
                .zip(calls)
                .map(|(i, (tool, args, kind, body))| {
                    HistorySegment::new(
                        HistorySegmentKind::ToolExchange,
                        vec![
                            call(2 * i, i, tool, args),
                            result_with(
                                2 * i + 1,
                                i,
                                kind,
                                vec![ToolResultPart::Text(
                                    TextBlock::new(body, None).expect("text"),
                                )],
                            ),
                        ],
                    )
                    .expect("exchange")
                })
                .collect(),
        )
        .expect("history");
        for (pass, ids) in [
            (PlaceholderPass::Observation, &[1_u128, 4, 5, 8, 9, 11][..]),
            (PlaceholderPass::SizeOnlyObservation, &[8][..]),
        ] {
            let candidates = pass.candidates(&history);
            let masked = pass
                .successor(&history, &candidates, candidates.len(), workflow())
                .expect("mask")
                .history;
            let bodies = placeholder_bodies(&masked);
            assert_eq!(bodies.len(), ids.len());
            for (body, id) in bodies.iter().zip(ids) {
                assert!(
                    body.contains(&format!(
                        "call_id: {}",
                        CallId::try_from(Uuid::from_u128(*id)).expect("id")
                    )),
                    "{body}"
                );
            }
            assert_eq!(
                masked
                    .segments()
                    .to_vec()
                    .last_chunk::<OBSERVATION_HOT_TAIL_RESULTS>(),
                history
                    .segments()
                    .to_vec()
                    .last_chunk::<OBSERVATION_HOT_TAIL_RESULTS>()
            );
        }
    }

    #[test]
    fn observation_masking_keeps_the_hot_tail_and_small_results() {
        use crate::runtime::compaction::placeholder::{
            OBSERVATION_HOT_TAIL_RESULTS, PlaceholderPass, collect_observation_candidates,
        };
        // Oldest first: cold 4000, cold 800, cold 1024, cold 1023, then the
        // eleventh-newest 5000 just outside the hot tail, then ten 5000s.
        let sizes = [4_000, 800, 1_024, 1_023]
            .into_iter()
            .chain([5_000; 1 + OBSERVATION_HOT_TAIL_RESULTS])
            .collect::<Vec<usize>>();
        // The oldest cold result also carries an image: only text reads back
        // by call id, so Stage 1 never masks it.
        let image = ToolResultPart::Image(
            plakous_model::ImageBlock::new(
                "image/png",
                plakous_model::MediaSource::data_url("data:image/png;base64,AQID").expect("data"),
            )
            .expect("image"),
        );
        let mixed = result_with(
            97,
            499,
            ToolResultKind::Success,
            vec![
                ToolResultPart::Text(TextBlock::new("m".repeat(6_000), None).expect("text")),
                image.clone(),
            ],
        );
        let mut segments = vec![
            HistorySegment::new(HistorySegmentKind::RecentIntent, vec![user(1, "read them")])
                .expect("intent"),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![call(96, 499, "view_image", r#"{"path":"m.png"}"#), mixed],
            )
            .expect("image exchange"),
        ];
        for (index, size) in (0_u128..).zip(&sizes) {
            segments.push(
                HistorySegment::new(
                    HistorySegmentKind::ToolExchange,
                    vec![
                        call(
                            100 + 2 * index,
                            500 + index,
                            "read_file",
                            &format!(r#"{{"path":"f{index}.txt"}}"#),
                        ),
                        result(101 + 2 * index, 500 + index, &"r".repeat(*size)),
                    ],
                )
                .expect("exchange"),
            );
        }
        let history = CanonicalHistory::new(segments).expect("history");
        let candidates = collect_observation_candidates(&history);
        let successor = PlaceholderPass::Observation
            .successor(&history, &candidates, candidates.len(), workflow())
            .expect("successor");
        let bodies = placeholder_bodies(&successor.history);
        assert_eq!(bodies.len(), 3, "the 4000, 1024 and eleventh-newest 5000");
        for (body, (index, size)) in bodies.iter().zip([(0_u128, 4_000), (2, 1_024), (4, 5_000)]) {
            let call_id = CallId::try_from(Uuid::from_u128(500 + index)).expect("call");
            for expected in [
                "tool: read_file\n".to_owned(),
                format!("arguments: {{\"path\":\"f{index}.txt\"}}\n"),
                format!("call_id: {call_id}\n"),
                format!("removed_bytes: {size}\n"),
                "Inspect the original by call_id if session history tools are available, or call \
                 read_file again with the same arguments."
                    .to_owned(),
            ] {
                assert!(body.contains(&expected), "{expected:?} missing from {body}");
            }
        }
        let images = successor
            .history
            .segments()
            .iter()
            .flat_map(HistorySegment::items)
            .flat_map(ConversationItem::blocks)
            .filter(|block| {
                matches!(block, ContentBlock::ToolResult(result)
                    if result.parts().contains(&image) && result.parts().len() == 2)
            })
            .count();
        assert_eq!(images, 1, "the image result stays whole");
        let kept = successor
            .history
            .segments()
            .iter()
            .flat_map(HistorySegment::items)
            .flat_map(ConversationItem::blocks)
            .filter_map(|block| match block {
                ContentBlock::ToolResult(result) => match result.parts() {
                    [ToolResultPart::Text(text)]
                        if !text.text().starts_with(REPLACED_TOOL_RESULT_MARKER) =>
                    {
                        Some(text.text().len())
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            kept,
            [&[800, 1_023][..], &[5_000; OBSERVATION_HOT_TAIL_RESULTS]].concat()
        );
        assert!(
            harness_notes(&successor.history).is_empty(),
            "Stage 1 adds no rescue note"
        );
        assert_eq!(compaction_segments(&successor.history), 1);
        assert!(
            collect_observation_candidates(&successor.history).is_empty(),
            "a second pass finds nothing left to mask"
        );
    }

    fn reduction_cut() -> plakous_model::SemanticCompactionCut {
        use plakous_model::{
            ContextHistoryPlan, ConversationView, ReasoningBlock, ReasoningVisibility,
            SemanticCompactionCut, WorkingProjection,
        };
        let summary = HistorySegment::new(
            HistorySegmentKind::Compaction,
            vec![
                ConversationItem::new(
                    EntryId::try_from(Uuid::from_u128(99)).expect("entry"),
                    Actor::Assistant,
                    vec![ContentBlock::Compaction(
                        CompactionBlock::new("prior summary").expect("summary"),
                    )],
                    Provenance::ModelOutput,
                )
                .expect("summary item"),
            ],
        )
        .expect("summary segment");
        let prose = HistorySegment::new(
            HistorySegmentKind::ReasoningReplay,
            vec![
                ConversationItem::new(
                    EntryId::try_from(Uuid::from_u128(100)).expect("entry"),
                    Actor::Assistant,
                    vec![
                        ContentBlock::Text(TextBlock::new("assistant text", None).expect("text")),
                        ContentBlock::Reasoning(
                            ReasoningBlock::new(
                                ReasoningVisibility::Visible,
                                Some("reasoning text".to_owned()),
                                None,
                            )
                            .expect("reasoning"),
                        ),
                    ],
                    Provenance::ModelOutput,
                )
                .expect("prose item"),
            ],
        )
        .expect("prose segment");
        let history = fixture();
        let mut segments = vec![summary];
        segments.extend(history.segments().iter().take(3).cloned());
        segments.push(prose);
        segments.push(history.segments()[3].clone());
        let source = ConversationView::from_shared(
            CanonicalHistory::new(segments).expect("source"),
            WorkingProjection::default(),
        );
        let plan = ContextHistoryPlan::new(&source).expect("plan");
        SemanticCompactionCut::seal(&source, &plan).expect("cut")
    }

    #[test]
    fn recovery_accepts_exactly_both_instruction_variants_at_every_depth() {
        use crate::runtime::compaction::request::{
            harness_compaction_input_at_depth, harness_compaction_reduction_count,
            validate_harness_compaction_input,
        };
        let cut = reduction_cut();
        for instruction in CompactionInstruction::ALL {
            for depth in 0..=harness_compaction_reduction_count(&cut) {
                let input = harness_compaction_input_at_depth(&cut, workflow(), depth, instruction)
                    .expect("closed input");
                assert_eq!(
                    validate_harness_compaction_input(&cut, workflow(), &input).expect("validate"),
                    Some(depth)
                );
            }
        }
    }

    #[test]
    fn summary_reductions_preserve_r0_and_everything_but_selected_bodies() {
        use crate::runtime::compaction::request::{
            harness_compaction_input, harness_compaction_input_at_depth,
            harness_compaction_reduction_count, validate_harness_compaction_input,
        };
        let cut = reduction_cut();
        let original = harness_compaction_input(&cut, workflow(), CompactionInstruction::Standard)
            .expect("R0");
        let zero =
            harness_compaction_input_at_depth(&cut, workflow(), 0, CompactionInstruction::Standard)
                .expect("depth zero");
        assert_eq!(
            serde_json::to_vec(&zero).expect("bytes"),
            serde_json::to_vec(&original).expect("original bytes")
        );
        assert_eq!(harness_compaction_reduction_count(&cut), 3);
        let retained = cut.retained_segments().to_vec();
        for depth in 0_usize..=3 {
            let input = harness_compaction_input_at_depth(
                &cut,
                workflow(),
                depth,
                CompactionInstruction::Standard,
            )
            .expect("input");
            assert_eq!(
                validate_harness_compaction_input(&cut, workflow(), &input).expect("validate"),
                Some(depth)
            );
            assert_eq!(
                placeholder_bodies(input.history()).len(),
                depth.saturating_sub(1)
            );
            assert_eq!(
                input.history().segments().len(),
                original.history().segments().len()
            );
            assert_eq!(
                input.history().segments()[0],
                original.history().segments()[0],
                "prior summary"
            );
            assert_eq!(
                input.history().segments()[1],
                original.history().segments()[1],
                "copied latest intent"
            );
            assert_eq!(
                input.history().segments()[4].items()[0].blocks()[0],
                original.history().segments()[4].items()[0].blocks()[0],
                "assistant prose"
            );
            assert_eq!(
                input.history().segments()[4].items()[0].blocks().len(),
                if depth == 0 { 2 } else { 1 },
                "private reasoning is portable-first"
            );
            assert_eq!(
                input.history().segments().iter().last(),
                original.history().segments().iter().last(),
                "instruction"
            );
            for index in 2..=3 {
                let before = &original.history().segments()[index];
                let after = &input.history().segments()[index];
                assert_eq!(before.items()[0], after.items()[0], "call metadata");
                let ContentBlock::ToolResult(old) = &before.items()[1].blocks()[0] else {
                    panic!("result")
                };
                let ContentBlock::ToolResult(new) = &after.items()[1].blocks()[0] else {
                    panic!("result")
                };
                assert_eq!(old.call_id(), new.call_id());
                assert_eq!(old.owner(), new.owner());
                assert_eq!(old.kind(), new.kind());
                assert_eq!(old.correlation(), new.correlation());
                if index - 2 >= depth.saturating_sub(1) {
                    assert_eq!(before, after);
                }
            }
        }
        assert_eq!(
            cut.retained_segments(),
            retained,
            "fresh exchange and retained intent"
        );
        assert!(
            harness_compaction_input_at_depth(&cut, workflow(), 4, CompactionInstruction::Standard)
                .is_err()
        );
        let first =
            harness_compaction_input_at_depth(&cut, workflow(), 2, CompactionInstruction::Standard)
                .expect("portable R1");
        assert!(placeholder_bodies(first.history())[0].contains("tool: read_file"));
        assert_eq!(harness_notes(first.history()), [] as [String; 0]);
    }

    #[test]
    fn portable_summary_precedes_tool_elision_but_keeps_the_closed_result_order() {
        use crate::runtime::compaction::placeholder::{
            collect_compaction_reduction_candidates, replace_compaction_results,
        };
        use crate::runtime::compaction::request::{
            harness_compaction_input_at_depth, portable_compaction_history,
            validate_harness_compaction_input,
        };
        use plakous_model::{ConversationView, WorkingProjection};
        let cut = reduction_cut();
        let retained = cut.retained_segments().to_vec();
        let deepest =
            harness_compaction_input_at_depth(&cut, workflow(), 0, CompactionInstruction::Standard)
                .expect("original input");
        let portable =
            harness_compaction_input_at_depth(&cut, workflow(), 1, CompactionInstruction::Standard)
                .expect("portable candidate");
        assert_eq!(
            validate_harness_compaction_input(&cut, workflow(), &portable).expect("validate"),
            Some(1)
        );
        assert_eq!(placeholder_bodies(portable.history()).len(), 0);
        for index in 0..=3 {
            assert_eq!(
                portable.history().segments()[index],
                deepest.history().segments()[index],
                "prior summary, intent and paired exchanges stay exact"
            );
        }
        let prose = &portable.history().segments()[4];
        assert_eq!(prose.kind(), HistorySegmentKind::Conversation);
        assert!(
            matches!(prose.items()[0].blocks(), [ContentBlock::Text(text)] if text.text() == "assistant text")
        );
        assert_eq!(
            portable.history().segments().iter().last(),
            deepest.history().segments().iter().last(),
            "instruction"
        );
        assert_eq!(cut.retained_segments(), retained);
        let full =
            harness_compaction_input_at_depth(&cut, workflow(), 0, CompactionInstruction::Standard)
                .expect("full input");
        let candidates = collect_compaction_reduction_candidates(&cut);
        let second_only =
            replace_compaction_results(full.history(), &candidates[1..2]).expect("second only");
        let skipped = ConversationView::from_shared(
            portable_compaction_history(&second_only).expect("portable non-prefix input"),
            WorkingProjection::default(),
        );
        assert_eq!(
            validate_harness_compaction_input(&cut, workflow(), &skipped).expect("validate"),
            None,
            "portable projection does not authorize non-prefix result elision"
        );
    }

    #[test]
    fn summary_reduction_validation_rejects_non_prefix_and_tampered_inputs() {
        use crate::runtime::compaction::placeholder::{
            collect_compaction_reduction_candidates, replace_compaction_results,
        };
        use crate::runtime::compaction::request::{
            harness_compaction_input, harness_compaction_input_at_depth,
            validate_harness_compaction_input,
        };
        use plakous_model::{ConversationView, WorkingProjection};
        let cut = reduction_cut();
        let zero = harness_compaction_input(&cut, workflow(), CompactionInstruction::Standard)
            .expect("R0");
        let candidates = collect_compaction_reduction_candidates(&cut);
        let subset = ConversationView::from_shared(
            replace_compaction_results(zero.history(), &candidates[1..2]).expect("second only"),
            WorkingProjection::default(),
        );
        assert_eq!(
            validate_harness_compaction_input(&cut, workflow(), &subset).expect("validate"),
            None
        );
        let one =
            harness_compaction_input_at_depth(&cut, workflow(), 2, CompactionInstruction::Standard)
                .expect("portable R1");
        for (from, to) in [
            ("removed_bytes: 4000", "removed_bytes: 3999"),
            (REPLACED_TOOL_RESULT_MARKER, "[plak: forged marker]"),
            ("prior summary", "tampered prior summary"),
            ("read them", "different user intent"),
            ("assistant text", "tampered assistant text"),
            ("reasoning text", "tampered reasoning"),
        ] {
            // Rebuild identities so rejection is by the closed candidate
            // validator, not by the history codec's integrity check.
            let mut changed = false;
            let base = if from == "reasoning text" {
                &zero
            } else {
                &one
            };
            let segments = base
                .history()
                .segments()
                .iter()
                .map(|segment| {
                    let items = segment
                        .items()
                        .iter()
                        .map(|item| {
                            let blocks = item
                                .blocks()
                                .iter()
                                .map(|block| {
                                    let encoded =
                                        serde_json::to_string(block).expect("block bytes");
                                    changed |= encoded.contains(from);
                                    serde_json::from_str(&encoded.replace(from, to)).expect("block")
                                })
                                .collect();
                            ConversationItem::new(
                                item.id(),
                                item.actor(),
                                blocks,
                                item.provenance(),
                            )
                            .expect("item")
                        })
                        .collect();
                    HistorySegment::new(segment.kind(), items).expect("segment")
                })
                .collect();
            assert!(changed);
            let tampered = ConversationView::from_shared(
                CanonicalHistory::new(segments).expect("history"),
                WorkingProjection::default(),
            );
            assert_eq!(
                validate_harness_compaction_input(&cut, workflow(), &tampered).expect("validate"),
                None,
                "{from}"
            );
        }
        let mut segments = one.history().segments().to_vec();
        segments.swap(2, 3);
        let reordered = ConversationView::from_shared(
            CanonicalHistory::new(segments).expect("reordered"),
            WorkingProjection::default(),
        );
        assert_eq!(
            validate_harness_compaction_input(&cut, workflow(), &reordered).expect("validate"),
            None
        );
        let mut segments = one.history().segments().to_vec();
        let _ = segments.pop();
        segments.push(
            HistorySegment::new(
                HistorySegmentKind::RecentIntent,
                vec![user(900, "forged instruction")],
            )
            .expect("instruction"),
        );
        let instruction = ConversationView::from_shared(
            CanonicalHistory::new(segments).expect("instruction history"),
            WorkingProjection::default(),
        );
        assert_eq!(
            validate_harness_compaction_input(&cut, workflow(), &instruction).expect("validate"),
            None
        );
        assert_eq!(
            validate_harness_compaction_input(
                &cut,
                SessionWorkflowId::new([8; 32]).expect("workflow"),
                &one
            )
            .expect("validate"),
            None
        );
    }

    #[test]
    fn summary_reductions_include_older_turns_and_skip_existing_placeholders() {
        use crate::runtime::compaction::placeholder::{
            collect_compaction_reduction_candidates, replace_compaction_results,
        };
        use crate::runtime::compaction::request::{
            harness_compaction_input_at_depth, harness_compaction_reduction_count,
            validate_harness_compaction_input,
        };
        use plakous_model::{
            ContextHistoryPlan, ConversationView, SemanticCompactionCut, WorkingProjection,
        };
        let mut segments = fixture().segments().to_vec();
        segments.push(
            HistorySegment::new(
                HistorySegmentKind::RecentIntent,
                vec![user(101, "next turn")],
            )
            .expect("latest intent"),
        );
        segments.push(
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![call(102, 103, "probe", "{}"), result(104, 103, "fresh")],
            )
            .expect("fresh"),
        );
        let history = CanonicalHistory::new(segments).expect("history");
        assert!(
            collect_placeholder_candidates(&history).is_empty(),
            "current-turn rung has no eligible bodies"
        );
        let source = ConversationView::from_shared(history.clone(), WorkingProjection::default());
        let plan = ContextHistoryPlan::new(&source).expect("plan");
        let cut = SemanticCompactionCut::seal(&source, &plan).expect("cut");
        assert_eq!(harness_compaction_reduction_count(&cut), 4);
        let reduced =
            harness_compaction_input_at_depth(&cut, workflow(), 4, CompactionInstruction::Standard)
                .expect("portable R3");
        assert_eq!(placeholder_bodies(reduced.history()).len(), 3);
        assert_eq!(cut.retained_segments().len(), 2);
        assert_eq!(cut.retained_segments()[1], history.segments()[5]);
        // The cut's summary positions are the original source positions in
        // this older-turn-only shape, so rewrite the first source result.
        let candidates = collect_compaction_reduction_candidates(&cut);
        let history = replace_compaction_results(&history, &candidates[..1])
            .expect("already replaced source");
        let source = ConversationView::from_shared(history, WorkingProjection::default());
        let plan = ContextHistoryPlan::new(&source).expect("plan");
        let cut = SemanticCompactionCut::seal(&source, &plan).expect("cut");
        assert_eq!(harness_compaction_reduction_count(&cut), 3);
        let reduced =
            harness_compaction_input_at_depth(&cut, workflow(), 3, CompactionInstruction::Standard)
                .expect("portable R2");
        assert_eq!(placeholder_bodies(reduced.history()).len(), 3);
        assert_eq!(
            validate_harness_compaction_input(&cut, workflow(), &reduced).expect("validate"),
            Some(3)
        );
    }

    #[test]
    fn candidates_are_oldest_first_and_carry_their_tool_name_and_size() {
        let history = fixture();
        let candidates = collect_placeholder_candidates(&history);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].segment_index(), 1);
        assert_eq!(candidates[1].segment_index(), 2);
        let successor =
            placeholder_successor(&history, &candidates, 1, workflow()).expect("successor");
        assert_eq!(successor.replaced_results, 1);
        assert_eq!(successor.replaced_bytes, 4_000);
    }

    /// At the idle fence the turn's final reply has already answered its
    /// newest batch, so that batch is consumed and replaceable like any older
    /// one. Without this, a session whose last turn was one oversized batch
    /// had nothing to replace before the next prompt.
    #[test]
    fn an_answered_newest_batch_is_a_candidate_but_an_unanswered_one_is_not() {
        let unanswered = fixture();
        let mut segments = unanswered.segments().to_vec();
        segments.push(
            HistorySegment::new(
                HistorySegmentKind::Conversation,
                vec![
                    ConversationItem::new(
                        EntryId::try_from(Uuid::from_u128(8)).expect("entry"),
                        Actor::Assistant,
                        vec![ContentBlock::Text(
                            TextBlock::new("the final answer", None).expect("text"),
                        )],
                        Provenance::ModelOutput,
                    )
                    .expect("answer item"),
                ],
            )
            .expect("final answer"),
        );
        let answered = CanonicalHistory::new(segments).expect("answered history");
        let indexes = |history: &CanonicalHistory| {
            collect_placeholder_candidates(history)
                .iter()
                .map(PlaceholderCandidate::segment_index)
                .collect::<Vec<_>>()
        };
        assert_eq!(indexes(&unanswered), vec![1, 2]);
        assert_eq!(indexes(&answered), vec![1, 2, 3]);
        // A harness note after the batch is not a model round: still unanswered.
        let noted = pass(&unanswered, 2, workflow()).history;
        assert_eq!(
            collect_placeholder_candidates(&noted),
            [] as [PlaceholderCandidate; 0]
        );
    }

    #[test]
    fn a_small_result_plus_notices_can_expand_the_successor() {
        let history = CanonicalHistory::new(vec![
            HistorySegment::new(HistorySegmentKind::RecentIntent, vec![user(40, "read")])
                .expect("intent"),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![call(41, 41, "probe", "{}"), result(42, 41, "ok")],
            )
            .expect("old exchange"),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![call(43, 43, "probe", "{}"), result(44, 43, "fresh")],
            )
            .expect("fresh exchange"),
        ])
        .expect("history");
        let successor = pass(&history, 1, workflow());
        assert!(
            successor.history.retained_bytes_upper_bound() > history.retained_bytes_upper_bound(),
            "the placeholder and notices cost more than the two-byte result"
        );
    }

    #[test]
    fn placeholders_keeps_every_call_and_result_paired_and_only_replaces_the_body() {
        let history = fixture();
        let successor = pass(&history, 1, workflow());
        // Four source segments, the notice placed immediately after the first
        // replaced exchange (index 2, leaving position 0 intact), and the
        // harness note at the tail.
        assert_eq!(successor.history.segments().len(), 6);
        assert_eq!(
            successor.history.segments().get(0).expect("intent").kind(),
            HistorySegmentKind::RecentIntent
        );
        assert_eq!(
            successor.history.segments().get(2).expect("notice").kind(),
            HistorySegmentKind::Compaction
        );
        assert_eq!(compaction_segments(&successor.history), 1);
        let first = successor.history.segments().get(1).expect("first exchange");
        assert_eq!(first.items().len(), 2, "the call must survive its result");
        let ContentBlock::ToolResult(replaced) = first
            .items()
            .get(1)
            .expect("result item")
            .blocks()
            .first()
            .expect("result block")
        else {
            panic!("expected a tool result");
        };
        let [ToolResultPart::Text(text)] = replaced.parts() else {
            panic!("expected one placeholder part");
        };
        assert!(text.text().starts_with(REPLACED_TOOL_RESULT_MARKER));
        assert!(text.text().contains("tool: read_file"));
        assert!(text.text().contains("removed_bytes: 4000"));
        assert!(text.text().len() < 4_000);
        // The newer exchange is untouched at depth one.
        let second = successor
            .history
            .segments()
            .get(3)
            .expect("second exchange");
        let ContentBlock::ToolResult(kept) = second
            .items()
            .get(1)
            .expect("result item")
            .blocks()
            .first()
            .expect("result block")
        else {
            panic!("expected a tool result");
        };
        let [ToolResultPart::Text(text)] = kept.parts() else {
            panic!("expected the original part");
        };
        assert_eq!(text.text().len(), 6_000);
    }

    #[test]
    fn placeholder_successor_preserves_reasoning_before_first_replaced_result() {
        use plakous_model::{
            DataClassification, ProtocolId, ReasoningBlock, ReasoningVisibility, ReplayEnvelope,
            ReplayKindId, ReplayScope, ToolCallBlock, ToolCallState, ToolCallerLineage,
            ToolCorrelation, ToolExecutionOwner, ToolName,
        };
        let replay = |tag: &str| {
            ContentBlock::Reasoning(
                ReasoningBlock::new(
                    ReasoningVisibility::Omitted,
                    None,
                    Some(
                        ReplayEnvelope::new(
                            ProtocolId::new("fixture.protocol").expect("protocol"),
                            None,
                            ReplayScope::Protocol,
                            ReplayKindId::new("fixture.reasoning").expect("kind"),
                            1,
                            DataClassification::Sensitive,
                            serde_json::value::RawValue::from_string(format!("\"{tag}\""))
                                .expect("payload"),
                        )
                        .expect("replay"),
                    ),
                )
                .expect("reasoning"),
            )
        };
        let call_with_reasoning = |entry: u128, id: u128, tag: &str| {
            ConversationItem::new(
                EntryId::try_from(Uuid::from_u128(entry)).expect("entry"),
                Actor::Assistant,
                vec![
                    replay(tag),
                    ContentBlock::ToolCall(
                        ToolCallBlock::new(
                            CallId::try_from(Uuid::from_u128(id)).expect("call id"),
                            ToolName::new("read_file").expect("tool"),
                            ToolExecutionOwner::Local,
                            ToolCallState::Completed,
                            ToolCorrelation::new(None, None, ToolCallerLineage::Direct)
                                .expect("correlation"),
                            r#"{"path":"a.txt"}"#,
                        )
                        .expect("tool call"),
                    ),
                ],
                Provenance::ModelOutput,
            )
            .expect("assistant call")
        };
        let earlier_reasoning = HistorySegment::new(
            HistorySegmentKind::ReasoningReplay,
            vec![
                ConversationItem::new(
                    EntryId::try_from(Uuid::from_u128(60)).expect("entry"),
                    Actor::Assistant,
                    vec![
                        replay("before-first-exchange"),
                        ContentBlock::Text(TextBlock::new("thinking first", None).expect("text")),
                    ],
                    Provenance::ModelOutput,
                )
                .expect("earlier reasoning item"),
            ],
        )
        .expect("earlier reasoning");
        let history = CanonicalHistory::new(vec![
            HistorySegment::new(HistorySegmentKind::RecentIntent, vec![user(59, "inspect")])
                .expect("intent"),
            earlier_reasoning.clone(),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![
                    call_with_reasoning(61, 61, "inside-first-call"),
                    result(62, 61, &"a".repeat(4_000)),
                ],
            )
            .expect("first exchange"),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![
                    call_with_reasoning(63, 63, "after-first-result"),
                    result(64, 63, &"b".repeat(4_000)),
                ],
            )
            .expect("second exchange"),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![call(65, 65, "read_file", "{}"), result(66, 65, "fresh")],
            )
            .expect("current batch"),
        ])
        .expect("history");
        let successor = pass(&history, 1, workflow());
        assert_eq!(
            successor.history.segments()[0],
            history.segments()[0],
            "leading user intent stays untouched for prefix cache"
        );
        assert_eq!(
            successor.history.segments()[1],
            earlier_reasoning,
            "native reasoning before the first replaced exchange must survive"
        );
        assert!(
            successor.history.segments()[2].items()[0]
                .blocks()
                .iter()
                .any(|block| matches!(block, ContentBlock::Reasoning(_))),
            "reasoning inside the first exchange preceding its replaced tool result must survive"
        );
        assert_eq!(
            successor.history.segments()[3].kind(),
            HistorySegmentKind::Compaction
        );
        assert!(
            !successor.history.segments()[4].items()[0]
                .blocks()
                .iter()
                .any(|block| matches!(block, ContentBlock::Reasoning(_))),
            "reasoning after the replaced tool result must be invalidated"
        );
    }

    #[test]
    fn a_second_pass_skips_bodies_already_replaced() {
        let history = fixture();
        let first = pass(&history, 1, workflow());
        let next = collect_placeholder_candidates(&first.history);
        assert_eq!(
            next.len(),
            1,
            "an already-replaced body is not a candidate again"
        );
        // Position 3 in the successor: the notice inserted right after the
        // first replaced exchange shifted later segments by one.
        assert_eq!(next[0].segment_index(), 3);
    }

    /// The placeholder names the call in the model's own vocabulary.
    ///
    /// Live growth runs are the reason this is pinned. A
    /// model whose reads had been replaced wrote one invented line count for
    /// every file rather than re-reading. A placeholder saying only that
    /// "something was removed" cannot be acted on; the tool name plus the
    /// arguments as the model sent them can be reissued verbatim.
    #[test]
    fn the_placeholder_names_the_tool_and_the_arguments_the_model_sent() {
        let history = fixture();
        let successor = pass(&history, 2, workflow());
        let bodies = placeholder_bodies(&successor.history);
        assert_eq!(bodies.len(), 2);

        // The rescue wording is exactly 0.0.6's, so its receipts replay.
        assert_eq!(
            bodies[0],
            format!(
                "{REPLACED_TOOL_RESULT_MARKER}\nThis is not the tool's output. The output of this \
             call was removed from the conversation to fit the context window; it is no \
             longer available to you here.\ntool: read_file\narguments: \
             {{\"path\":\"a.txt\",\"offset\":0,\"limit\":200}}\ncall_id: {}\n\
             removed_bytes: 4000\nIf you still need this content, call read_file again with \
             the same arguments. Do not guess or reconstruct what it said.",
                CallId::try_from(Uuid::from_u128(20)).expect("call")
            )
        );
        // A read_file shape: the path, offset and limit come back verbatim.
        let read = &bodies[0];
        assert!(read.starts_with(REPLACED_TOOL_RESULT_MARKER));
        assert!(
            read.contains("This is not the tool's output."),
            "a placeholder must not read as a tool that returned nothing: {read}"
        );
        assert!(read.contains("tool: read_file"));
        assert!(read.contains(r#"arguments: {"path":"a.txt","offset":0,"limit":200}"#));
        assert!(read.contains("removed_bytes: 4000"));
        assert!(read.contains("call read_file again with the same arguments"));
        assert!(read.contains("Do not guess"));

        // An exec_command shape: the command line itself.
        let exec = &bodies[1];
        assert!(exec.contains("tool: exec_command"));
        assert!(exec.contains(r#"arguments: {"command":"wc -l b.txt"}"#));
        assert!(exec.contains("removed_bytes: 6000"));
        assert!(exec.contains("call exec_command again with the same arguments"));
    }

    /// Arguments are bounded so a placeholder never costs what it saves.
    #[test]
    fn placeholder_arguments_are_bounded() {
        let long = "x".repeat(4_000);
        let history = CanonicalHistory::new(vec![
            HistorySegment::new(HistorySegmentKind::RecentIntent, vec![user(1, "go")])
                .expect("intent"),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![
                    call(2, 30, "exec_command", &format!(r#"{{"command":"{long}"}}"#)),
                    result(3, 30, &"a".repeat(9_000)),
                ],
            )
            .expect("exchange"),
            HistorySegment::new(
                HistorySegmentKind::ToolExchange,
                vec![call(4, 31, "read_file", "{}"), result(5, 31, "tiny")],
            )
            .expect("current batch"),
        ])
        .expect("history");
        let successor = pass(&history, 1, workflow());
        let body = &placeholder_bodies(&successor.history)[0];
        assert!(body.contains('…'), "over-long arguments are truncated");
        assert!(
            body.len() < 1_200,
            "the placeholder stays bounded: {}",
            body.len()
        );
    }

    /// One harness note per pass, naming what went, at the tail.
    #[test]
    fn each_pass_leaves_exactly_one_harness_note_naming_what_it_removed() {
        let history = fixture();
        let first = pass(&history, 1, workflow());
        let notes = harness_notes(&first.history);
        assert_eq!(notes.len(), 1, "exactly one note per pass");
        assert!(notes[0].contains("read_file"));
        assert!(notes[0].contains(r#"{"path":"a.txt","offset":0,"limit":200}"#));
        assert!(
            notes[0].contains("write down in your own words"),
            "the note must ask the model to carry forward what it still needs"
        );
        // The note is the last segment, where the model is working, and it is
        // steering rather than user intent so it does not move the turn
        // boundary or make the current turn's own work foldable.
        let segments = first.history.segments();
        let last = segments
            .get(segments.len().saturating_sub(1))
            .expect("a tail segment");
        assert_eq!(last.kind(), HistorySegmentKind::Steering);

        // A second pass supersedes the first note rather than stacking.
        let second = pass(
            &first.history,
            1,
            SessionWorkflowId::new([9_u8; 32]).expect("workflow"),
        );
        let notes = harness_notes(&second.history);
        assert_eq!(notes.len(), 1, "the stale note is replaced, not stacked");
        assert!(
            notes[0].contains("exec_command"),
            "the note names this pass's loss, not the previous one"
        );
    }

    /// A second pass merges into the first pass's notice.
    ///
    /// Two compaction segments make `analyze_context_history` return
    /// `NoncanonicalCompaction`, which makes the whole context status
    /// `Unavailable` before the fit rule is evaluated. Stacking notices would
    /// leave the rung able to act exactly once per session and would block
    /// every later compaction too.
    #[test]
    fn a_second_pass_keeps_exactly_one_compaction_segment() {
        let history = fixture();
        let first = pass(&history, 1, workflow());
        let second = pass(
            &first.history,
            1,
            SessionWorkflowId::new([9_u8; 32]).expect("second workflow"),
        );
        assert_eq!(
            compaction_segments(&second.history),
            1,
            "the second pass must merge, not stack"
        );
        assert_eq!(
            second.history.segments().len(),
            first.history.segments().len(),
            "merging adds no segment"
        );
        // Both older bodies are placeholders now. The only live result left is
        // the batch the current round received, which is never offered: the
        // model has not consumed it yet, and replacing it would cause rereads.
        let remaining = collect_placeholder_candidates(&second.history);
        assert!(
            remaining.is_empty(),
            "a repeated pass must retain the fresh newest exchange"
        );
        // The notice stays one line however many passes run; the per-pass
        // counts live in provenance and the `context.placeholders` records.
        assert_eq!(notice_text(&second.history).lines().count(), 1);
    }

    /// A placeholder pass refuses to merge into a native compaction item.
    ///
    /// Merging builds a fresh `CompactionBlock`, which carries no
    /// `native_item`, so a merge would silently drop ciphertext the Codex
    /// family contract requires to be replayed byte-exactly. Prepending a
    /// second compaction segment instead would make the history unplannable,
    /// so failing closed is the only correct answer. Unreachable today: a
    /// route with the facet takes the facet branch before this rung.
    #[test]
    fn a_placeholder_pass_refuses_to_merge_into_a_native_compaction_item() {
        let native = HistorySegment::new(
            HistorySegmentKind::Compaction,
            vec![
                ConversationItem::new(
                    EntryId::try_from(Uuid::from_u128(98)).expect("entry"),
                    Actor::Assistant,
                    vec![ContentBlock::Compaction(
                        CompactionBlock::new("opaque-ciphertext")
                            .expect("summary")
                            .with_native_item(
                                r#"{"type":"compaction","encrypted_content":"opaque-ciphertext"}"#
                                    .to_owned(),
                            ),
                    )],
                    Provenance::ModelOutput,
                )
                .expect("native item"),
            ],
        )
        .expect("native segment");
        let history = CanonicalHistory::new(
            std::iter::once(native)
                .chain(fixture().segments().iter().cloned())
                .collect(),
        )
        .expect("history with a native summary");
        let candidates = collect_placeholder_candidates(&history);
        assert!(!candidates.is_empty(), "there is a body to replace");
        let Err(error) = placeholder_successor(&history, &candidates, 1, workflow()) else {
            panic!("merging into native replay material must fail closed");
        };
        assert!(
            error.message().contains("native compaction item"),
            "unexpected diagnostic: {}",
            error.message()
        );
    }

    /// The harness note is marked as harness-authored, not as typed input.
    ///
    /// It must stay `Actor::User` in a `Steering` segment: that is the only
    /// shape that lowers as a user-role message on every protocol while the
    /// history planner still ignores it for intent. `Actor::Harness` and
    /// `Actor::Developer` are refused in history by the Messages protocol. So
    /// provenance is the one field left that can tell the note apart from
    /// something the operator typed, and surfaces label it from that.
    #[test]
    fn the_harness_note_is_instruction_provenance_in_a_steering_segment() {
        let history = fixture();
        let successor = pass(&history, 1, workflow());
        let segments = successor.history.segments();
        let note = segments
            .get(segments.len().saturating_sub(1))
            .expect("a tail segment");
        assert_eq!(note.kind(), HistorySegmentKind::Steering);
        let item = note.items().first().expect("a note item");
        assert_eq!(
            item.actor(),
            Actor::User,
            "steering must lower as a user-role message on every protocol"
        );
        assert_eq!(
            item.provenance(),
            Provenance::Instruction,
            "the operator did not type this"
        );
        // Nothing else the placeholder pass publishes claims to be typed input either.
        assert!(
            successor
                .history
                .segments()
                .iter()
                .flat_map(|segment| segment.items().iter())
                .filter(|candidate| candidate.id() == item.id())
                .count()
                == 1,
            "exactly one note"
        );
    }

    /// The note does not become the turn's intent, for the planner or for us.
    ///
    /// `is_semantic_user_intent` ignores `Steering`, and the placeholder rung
    /// mirrors that predicate. If either counted the note, the next pass would
    /// find nothing to replace and the rung would work once per turn.
    #[test]
    fn the_harness_note_does_not_move_the_turn_boundary() {
        let history = fixture();
        let before = collect_placeholder_candidates(&history).len();
        let successor = pass(&history, 1, workflow());
        let after = collect_placeholder_candidates(&successor.history).len();
        assert_eq!(
            after,
            before.saturating_sub(1),
            "the note must not hide the remaining candidates behind a new turn boundary"
        );
    }

    #[test]
    fn placeholder_notice_is_constant_across_pass_depths() {
        let history = fixture();
        let candidates = collect_placeholder_candidates(&history);
        let shallow =
            placeholder_successor(&history, &candidates, 1, workflow()).expect("shallow successor");
        let deep =
            placeholder_successor(&history, &candidates, 2, workflow()).expect("deep successor");
        assert_ne!(shallow.replaced_results, deep.replaced_results);
        assert_ne!(shallow.replaced_bytes, deep.replaced_bytes);
        assert_eq!(notice_text(&shallow.history), notice_text(&deep.history));
    }

    /// A placeholder pass after a fold merges into the fold's summary and keeps it.
    #[test]
    fn a_placeholder_pass_after_a_fold_merges_into_the_existing_summary() {
        let summary = HistorySegment::new(
            HistorySegmentKind::Compaction,
            vec![
                ConversationItem::new(
                    EntryId::try_from(Uuid::from_u128(99)).expect("entry"),
                    Actor::Assistant,
                    vec![ContentBlock::Compaction(
                        CompactionBlock::new("earlier turns, summarised").expect("summary"),
                    )],
                    Provenance::ModelOutput,
                )
                .expect("summary item"),
            ],
        )
        .expect("summary segment");
        let folded = CanonicalHistory::new(
            std::iter::once(summary)
                .chain(fixture().segments().iter().cloned())
                .collect(),
        )
        .expect("folded history");
        let successor = pass(&folded, 1, workflow());
        assert_eq!(compaction_segments(&successor.history), 1);
        assert_eq!(
            successor.history.segments().len(),
            folded.segments().len().saturating_add(1),
            "merging into the fold summary adds only the harness note"
        );
        let notice = notice_text(&successor.history);
        assert!(
            notice.contains("earlier turns, summarised"),
            "the paid summary must survive verbatim"
        );
        assert!(notice.contains("Tool result placeholders:"));
    }

    #[test]
    fn selection_evidence_spans_exactly_the_touched_segments() {
        let history = fixture();
        let successor = pass(&history, 2, workflow());
        assert_eq!(successor.selected_start, 1);
        assert_eq!(successor.selected_end, 3);
        assert_eq!(successor.replaced_results, 2);
        assert_eq!(successor.replaced_bytes, 10_000);
    }
}
