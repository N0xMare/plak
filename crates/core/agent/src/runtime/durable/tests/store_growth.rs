//! A long turn's persisted bytes grow with what each round adds, not with
//! rounds times history.

use super::*;
use crate::session::rows::{AttemptPhase, RowDelta};

const ROUNDS: usize = 128;
const WINDOW: usize = 16;

/// Bytes of one round of the turn, at the last checkpoint holding that many
/// finished provider rounds.
#[derive(Clone, Copy, Default)]
struct RoundBytes {
    /// Serialized history segment bytes at that checkpoint.
    head: usize,
    /// The round's own prepared-call record.
    record: usize,
    /// The same record with its wire-input list embedded (the old encoding).
    embedded_record: usize,
    /// Body bytes in the changed operation and history rows.
    written: usize,
    /// The round's new context writes (the superseded request anchor).
    written_context: usize,
}

fn embedded_record_bytes(record: &PreparedCallRecord) -> TestResult<usize> {
    let mut value = serde_json::to_value(record)?;
    let tokens = value["projection"]["token_projection"]
        .as_object_mut()
        .ok_or("token projection object")?;
    tokens.remove("wire_input_identity").ok_or("reference")?;
    tokens.insert(
        "wire_input".to_owned(),
        serde_json::to_value(record.projection().token_projection().wire_input())?,
    );
    Ok(serde_json::to_vec(&value)?.len())
}

fn mean(values: &[usize]) -> usize {
    values.iter().sum::<usize>() / values.len().max(1)
}

/// Bytes per finished round, from every commit the store accepted.
fn round_bytes(store: &TestCreateStore, model: &ArtifactModel) -> TestResult<Vec<RoundBytes>> {
    let live = model
        .prepared_records()
        .into_iter()
        .map(|record| (record.identity().to_string(), record))
        .collect::<BTreeMap<_, _>>();
    let stored = lock_mutex(&store.state);
    let mut bytes = vec![RoundBytes::default(); ROUNDS + 2];
    let mut round = 0;
    let mut head = 0;
    let mut segments = BTreeMap::new();
    for (_, _, changes) in &stored.changes {
        // The prepared row assigns each round exactly once. The closed
        // root's retained operations no longer enumerate the whole turn.
        for change in changes {
            if let RowDelta::Attempt(row) = change
                && let AttemptPhase::Prepared {
                    round: Some(number),
                    ..
                } = row.phase
            {
                round += 1;
                assert_eq!(round, usize::try_from(number)?);
                let (projection, request, _): (
                    plakous_model::PreparedRoundRecord,
                    ReconstructiveComponent,
                    serde::de::IgnoredAny,
                ) = serde_json::from_slice(row.body.as_deref().ok_or("missing prepared row")?)?;
                let prepared: PreparedCallRecord = serde_json::from_slice(request.bytes())?;
                assert_eq!(prepared.round_record(), projection);
                assert!(
                    prepared
                        .projection()
                        .token_projection()
                        .wire_input()
                        .is_none()
                );
                let live = live
                    .get(&prepared.identity().to_string())
                    .ok_or("attempt was not prepared live")?;
                assert_eq!(prepared, *live);
                bytes[round].record = request.bytes().len();
                bytes[round].embedded_record = embedded_record_bytes(live)?;
            }
        }
        let entry = &mut bytes[round];
        for change in changes {
            match change {
                RowDelta::Context(value) => entry.written_context += value.len(),
                RowDelta::Command(row) => entry.written += row.record.len(),
                RowDelta::Attempt(row) => entry.written += row.body.as_ref().map_or(0, Vec::len),
                RowDelta::Call(row) => entry.written += row.body.as_ref().map_or(0, Vec::len),
                RowDelta::AppendItems(items) | RowDelta::RewriteItems(items) => {
                    for item in items {
                        let size = serde_json::to_vec(&item.segment)?.len();
                        entry.written += size;
                        head += size;
                        head -= segments.insert(item.ordinal, size).unwrap_or_default();
                    }
                }
                RowDelta::OpenEpoch { .. } => return Err("unexpected history replacement".into()),
                _ => {}
            }
        }
        entry.head = head;
    }
    assert_eq!(round, ROUNDS + 1);
    Ok(bytes)
}

/// Reports early and late rounds and asserts that neither a round's record
/// nor what it adds to the head grows with the history before it.
fn assert_rounds_track_new_items(bytes: &[RoundBytes]) {
    let per_round = &bytes[1..=ROUNDS];
    let early = &per_round[..WINDOW];
    let late = &per_round[ROUNDS - WINDOW..];
    let growth = |window: &[RoundBytes], pick: fn(&RoundBytes) -> usize| {
        window
            .windows(2)
            .map(|pair| pick(&pair[1]).saturating_sub(pick(&pair[0])))
            .collect::<Vec<_>>()
    };
    let field = |window: &[RoundBytes], pick: fn(&RoundBytes) -> usize| {
        window.iter().map(pick).collect::<Vec<_>>()
    };
    let report = [
        (
            "prepared record",
            field(early, |b| b.record),
            field(late, |b| b.record),
        ),
        (
            "embedded record (old)",
            field(early, |b| b.embedded_record),
            field(late, |b| b.embedded_record),
        ),
        (
            "head growth",
            growth(early, |b| b.head),
            growth(late, |b| b.head),
        ),
        (
            "written",
            field(early, |b| b.written),
            field(late, |b| b.written),
        ),
        (
            "written context state",
            field(early, |b| b.written_context),
            field(late, |b| b.written_context),
        ),
    ];
    for (label, early, late) in &report {
        eprintln!(
            "store-growth {label}: rounds 1-{WINDOW} mean {} B, rounds {}-{ROUNDS} mean {} B",
            mean(early),
            ROUNDS - WINDOW + 1,
            mean(late)
        );
    }
    eprintln!(
        "store-growth head after round {ROUNDS}: {} B; prepared records {} B (old encoding {} B)",
        per_round[ROUNDS - 1].head,
        per_round.iter().map(|b| b.record).sum::<usize>(),
        per_round.iter().map(|b| b.embedded_record).sum::<usize>(),
    );

    // Each round adds the same items. A record that embedded its list grew
    // with the history; the reference does not.
    let (records_early, records_late) = (mean(&report[0].1), mean(&report[0].2));
    let (embedded_early, embedded_late) = (mean(&report[1].1), mean(&report[1].2));
    assert!(
        records_late <= records_early + 64,
        "{records_early} -> {records_late}"
    );
    assert!(
        embedded_late > 4 * embedded_early,
        "{embedded_early} -> {embedded_late}"
    );
    // What the head retains, and every round writes besides the one
    // superseded anchor, tracks the round's new items: the head exactly, the
    // writes up to the encoded row overhead.
    let (head_early, head_late) = (mean(&report[2].1), mean(&report[2].2));
    assert!(head_late <= head_early + 256, "{head_early} -> {head_late}");
    let (written_early, written_late) = (mean(&report[3].1), mean(&report[3].2));
    assert!(
        written_late <= written_early + written_early / 2,
        "{written_early} -> {written_late}"
    );
}

async fn long_turn() -> TestResult<(Arc<TestCreateStore>, Arc<ArtifactModel>, Agent)> {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let rounds = (0..ROUNDS).collect::<Vec<_>>();
    let (builder, model) = placeholder_fixture(
        workspace,
        0x5701_0000,
        500_000_000,
        &[200; ROUNDS],
        &rounds,
        false,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    model.item_context.store(true, Ordering::Release);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:store-growth",
            builder.config(
                AgentConfig::default()
                    .with_max_model_rounds(ROUNDS + 1)
                    .with_event_capacity(16_384)
                    .with_event_byte_capacity(256 * 1024 * 1024),
            ),
        )
        .await?;
    let result = agent.prompt("probe every round").await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(result.model_rounds(), ROUNDS + 1);
    Ok((store, model, agent))
}

#[tokio::test]
async fn long_turn_persists_each_round_in_proportion_to_its_new_items() -> TestResult {
    let (store, model, agent) = long_turn().await?;
    assert_eq!(
        crate::test_hooks::working_prune_before_provider(),
        0,
        "a turn's first round is not a prune point"
    );
    let prunes = lock_mutex(&store.prune_log).clone();
    assert!(
        prunes.len() >= ROUNDS / 20,
        "{} prunes over {ROUNDS} rounds",
        prunes.len()
    );
    assert!(prunes.windows(2).all(|pair| pair[0].below < pair[1].below));
    let reopened = store.open(agent.session_id()).await?;
    assert!(reopened.open_root.is_none());
    assert_eq!(
        DriverState::from_rows(&reopened)?.canonical().history(),
        agent.checkpoint().canonical().history()
    );
    let bytes = round_bytes(&store, &model)?;
    assert_rounds_track_new_items(&bytes);
    agent.shutdown().await?;
    Ok(())
}
