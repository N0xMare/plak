//! Portable Line orchestration helpers shared by Cloudflare Durable Objects
//! and native host runtimes: history export assembly, seed validation and
//! creation, delivery stream/envelope validation, queue-push deduplication and
//! ordering, warm-window policy, alarm work driving, call-detail reads and
//! activation liveness.

use std::future::Future;
use std::rc::Rc;

use plakous::agent::AgentBuilder;
use plakous::model::LineId;
use plakous::sessions::{
    AgentSessions, AgentSessionsError, AgentSessionsErrorKind, CreateSessionOutcome,
    CreateSessionRequest, OpenedSession, PortableSessionHistory, SessionLocator,
    SessionOperationId, SessionRuntimeBinding,
};
use serde::{Deserialize, Serialize};

use super::actor::{HostError, LineActor, LineHost, SeedFailure};
use super::jobs::Watched;
use super::setup::host_error;
use super::{AlarmWork, ExportReply, HISTORY_RPC_BYTES, LineExport, LineHistory, Phase, QueueView};
use crate::hosted::cloud::call_detail::{self, CanonicalRead};
use crate::hosted::cloud::tree::HistorySeed;
use crate::hosted::cloud::{Envelope, Result as ObjectResult, Stream};

/// Default warm window for a settled root line: 10 minutes.
pub const DEFAULT_WARM_WINDOW_MS: u64 = 600_000;
/// Maximum warm window on Cloudflare Durable Objects (14 minutes, staying under
/// the 15-minute per-pending-operation limit).
pub const CLOUDFLARE_WARM_CEILING_MS: u64 = 840_000;
/// Largest integer JavaScript represents exactly (`2^53 - 1`).
const MAX_SAFE_INTEGER: u64 = (1_u64 << 53) - 1;

/// Resolves a line's warm-window duration in milliseconds from an optional
/// deployment value (such as `LINE_WARM_MS`) and an optional platform ceiling.
///
/// - `None` returns [`DEFAULT_WARM_WINDOW_MS`] (clamped to `ceiling_ms` if set).
/// - A positive whole number of milliseconds within `MAX_SAFE_INTEGER` returns
///   that value (clamped to `ceiling_ms` if set).
/// - `"0"`, negative, empty, non-integer, or out-of-range values return `0`
///   (release immediately).
#[must_use]
pub fn warm_window_ms(value: Option<&str>, ceiling_ms: Option<u64>) -> u64 {
    let raw = match value {
        None => DEFAULT_WARM_WINDOW_MS,
        Some(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return 0;
            }
            match trimmed.parse::<u64>() {
                Ok(ms) if ms > 0 && ms <= MAX_SAFE_INTEGER => ms,
                _ => return 0,
            }
        }
    };
    ceiling_ms.map_or(raw, |ceiling| raw.min(ceiling))
}

/// Monotone ordering mark for one line's queue views across sends and
/// activations.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct QueueMark {
    /// Activation generation encoded as decimal text (matching Home's contract).
    pub generation: String,
    /// Strictly increasing sequence within `generation`, starting at 1.
    pub seq: u64,
}

/// A deduplicated queue view ready to push to Home.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct QueuePush {
    /// Ordering mark assigned to this snapshot.
    pub mark: QueueMark,
    /// Queue view to project on Home.
    pub queue: QueueView,
    /// Canonical JSON representation of `queue` used to clear dedup state if
    /// the push fails.
    pub serialized: String,
}

/// Deduplicates and orders a line's queue-view pushes to Home across sends and
/// activation generations.
#[derive(Clone, Debug, Default)]
pub struct QueueTracker {
    last_sent: Option<String>,
    generation: String,
    seq: u64,
}

impl QueueTracker {
    /// Creates an empty tracker with no prior sends.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Advances and returns the next ordering mark for `generation`, resetting
    /// `seq` to 1 whenever `generation` changes.
    pub fn next_mark(&mut self, generation: u64) -> QueueMark {
        let gen_text = generation.to_string();
        if self.generation != gen_text {
            self.generation = gen_text.clone();
            self.seq = 0;
        }
        self.seq = self.seq.saturating_add(1);
        QueueMark {
            generation: gen_text,
            seq: self.seq,
        }
    }

    /// Returns a [`QueuePush`] if `queue` differs from the last sent snapshot,
    /// recording the snapshot and advancing the ordering mark.
    pub fn prepare_push(&mut self, generation: u64, queue: QueueView) -> Option<QueuePush> {
        let serialized = serde_json::to_string(&queue).ok()?;
        if self.last_sent.as_deref() == Some(serialized.as_str()) {
            return None;
        }
        self.last_sent = Some(serialized.clone());
        let mark = self.next_mark(generation);
        Some(QueuePush {
            mark,
            queue,
            serialized,
        })
    }

    /// Clears the deduplication memory if `serialized` is still the latest
    /// snapshot sent, so the next check retries the failed push.
    pub fn send_failed(&mut self, serialized: &str) {
        if self.last_sent.as_deref() == Some(serialized) {
            self.last_sent = None;
        }
    }
}

/// Validates a line delivery's stream destination and acknowledgement watermark.
///
/// # Errors
/// Returns an error if `stream.dst != line_id` or `ack < 0`.
pub fn validate_delivery_stream(
    line_id: &str,
    stream: &Stream,
    ack: i64,
) -> Result<(), &'static str> {
    if stream.dst != line_id || ack < 0 {
        return Err("misrouted line stream");
    }
    Ok(())
}

/// Validates that `envelope` belongs to `stream`.
///
/// # Errors
/// Returns an error if `envelope.stream != *stream`.
pub fn validate_delivery_envelope(
    stream: &Stream,
    envelope: &Envelope,
) -> Result<(), &'static str> {
    if envelope.stream != *stream {
        return Err("envelope does not match its stream");
    }
    Ok(())
}

/// Validates a full delivery batch (`stream.dst == line_id`, `ack >= 0`, and
/// every `envelope.stream == stream`).
///
/// # Errors
/// Returns an error describing the first validation violation.
pub fn validate_delivery(
    line_id: &str,
    stream: &Stream,
    batch: &[Envelope],
    ack: i64,
) -> Result<(), &'static str> {
    validate_delivery_stream(line_id, stream, ack)?;
    for envelope in batch {
        validate_delivery_envelope(stream, envelope)?;
    }
    Ok(())
}

/// An export refusal that will not change by retrying the same head.
#[must_use]
pub const fn definitive_export_refusal(kind: AgentSessionsErrorKind) -> bool {
    matches!(
        kind,
        AgentSessionsErrorKind::StaleLocator
            | AgentSessionsErrorKind::NotFound
            | AgentSessionsErrorKind::Pruned
            | AgentSessionsErrorKind::InvalidInput
            | AgentSessionsErrorKind::Integrity
            | AgentSessionsErrorKind::IncompatibleBuild
    )
}

/// Exports this line's portable history at one exact quiescent head for a
/// seeded fork or rebind, computing its `line_seed_digest` commitment and
/// encoding the result as an [`ExportReply`] JSON string.
///
/// # Errors
/// Returns a transient or storage failure that should not be encoded as a
/// definitive export refusal.
pub async fn export_history<H: LineHost>(
    actor: &LineActor<H>,
    head: &str,
) -> Result<String, HostError> {
    export_history_bounded(
        actor,
        head,
        HISTORY_RPC_BYTES,
        |sessions, locator| async move { sessions.export_hosted_line(locator).await },
    )
    .await
}

async fn export_history_bounded<H, F, Fut>(
    actor: &LineActor<H>,
    head: &str,
    max_bytes: usize,
    export: F,
) -> Result<String, HostError>
where
    H: LineHost,
    F: FnOnce(Rc<AgentSessions>, SessionLocator) -> Fut,
    Fut: Future<Output = Result<(LineId, PortableSessionHistory), AgentSessionsError>>,
{
    let refused = |reason: String| -> Result<String, HostError> {
        Ok(serde_json::to_string(&ExportReply::Refused {
            reason,
            processes: false,
        })?)
    };
    let Some(state) = actor.state()? else {
        return refused("line is not created".to_owned());
    };
    let Ok(head) = head.parse::<SessionLocator>() else {
        return refused("invalid head".to_owned());
    };
    let (line, history) = match export(actor.sessions(), head).await {
        Ok(exported) => exported,
        // A job a steer or background start left running holds the head
        // until the job watch delivers its end.
        Err(error) if error.kind() == AgentSessionsErrorKind::UnsettledProcesses => {
            return Ok(serde_json::to_string(&ExportReply::Refused {
                reason: error.to_string(),
                processes: true,
            })?);
        }
        Err(error) if definitive_export_refusal(error.kind()) => {
            return refused(error.to_string());
        }
        Err(error) => return Err(Box::new(error)),
    };
    // The commitment names the facade line; it must be this object's.
    if line.to_string() != state.line.as_str() {
        return refused("exported line is not this line".to_owned());
    }
    let history_digest = history.line_seed_digest(line, head)?;
    let export = LineExport {
        line: state.line,
        head: head.to_string(),
        history: LineHistory::from_portable(&history)?,
        history_digest,
    };
    let reply = serde_json::to_string(&ExportReply::Export(Box::new(export)))?;
    if reply.len() > max_bytes {
        return refused("history exceeds the object RPC limit".to_owned());
    }
    Ok(reply)
}

/// A parsed and identity-checked seed export ready to create a seeded line.
pub struct AdmittedSeed {
    /// Source line identifier named by the export.
    pub source_line: LineId,
    /// Exact source locator admitted against the recorded seed.
    pub source: SessionLocator,
    /// Portable history to seed the destination session store.
    pub history: PortableSessionHistory,
}

/// Parses and validates a source line's [`ExportReply`] JSON document
/// against the tree's recorded `seed`.
///
/// # Errors
/// Returns [`SeedFailure::Refused`] for malformed JSON, a refused reply, a
/// mismatched source line/head, an invalid line id or unreadable named state.
pub fn admit_export_reply(reply: &str, seed: &HistorySeed) -> Result<AdmittedSeed, SeedFailure> {
    let export = match serde_json::from_str::<ExportReply>(reply)
        .map_err(|error| SeedFailure::Refused(format!("invalid export: {error}")))?
    {
        ExportReply::Export(export) => export,
        ExportReply::Refused { reason, .. } => return Err(SeedFailure::Refused(reason)),
    };
    let source = export
        .admit(seed)
        .map_err(|error| SeedFailure::Refused(error.to_string()))?;
    let source_line: LineId = export
        .line
        .as_str()
        .parse()
        .map_err(|error| SeedFailure::Refused(format!("{error}")))?;
    let history = export
        .history
        .into_portable()
        .map_err(|error| SeedFailure::Refused(error.to_string()))?;
    Ok(AdmittedSeed {
        source_line,
        source,
        history,
    })
}

/// Backend-specific seeded session store open seam.
pub trait SeededLineStore {
    /// Opens a session store seeded with `recorded_digest`.
    ///
    /// # Errors
    /// Returns an error if the session backend cannot open the seeded store.
    fn open_seeded(&self, recorded_digest: &str) -> Result<AgentSessions, AgentSessionsError>;
}

/// Validates `reply` against `seed`, opens a seeded session store through
/// `store` and creates the seeded session under `operation`.
///
/// # Errors
/// Returns [`SeedFailure::Refused`] for definitive admission or commitment
/// mismatches and [`SeedFailure::Transient`] for retryable failures.
pub async fn seed_line(
    reply: &str,
    seed: &HistorySeed,
    operation: &str,
    builder: AgentBuilder,
    store: &impl SeededLineStore,
) -> Result<(AgentSessions, OpenedSession), SeedFailure> {
    let transient =
        |error: &dyn std::fmt::Display| SeedFailure::Transient(host_error(error.to_string()));
    let admitted = admit_export_reply(reply, seed)?;
    let operation = SessionOperationId::new(operation).map_err(|error| transient(&error))?;
    let runtime = SessionRuntimeBinding::new(builder);
    if seed
        .moved
        .as_ref()
        .is_some_and(|moved| moved.notice.is_empty())
    {
        // Same-account build-upgrade continuation must never silently cross an
        // underlying provider-account binding change (spec 02 §4.6).
        let target_account =
            plakous::model::hex_lower(runtime.target_binding().account_binding().bytes());
        if admitted.history.replay_account() != target_account {
            return Err(SeedFailure::Refused(
                "the provider account changed since this session was recorded; move the session to the new account or start a new session"
                    .to_owned(),
            ));
        }
    }
    // The store admits the tree's recorded commitment; the facade then checks
    // the delivered history against it.
    let sessions = store
        .open_seeded(&seed.history_digest)
        .map_err(|error| transient(&error))?;
    let request = CreateSessionRequest::new(operation, runtime).with_history(admitted.history);
    match sessions
        .create_seeded_hosted_line(request, admitted.source_line, admitted.source)
        .await
    {
        Ok(CreateSessionOutcome::Created { session, .. }) => Ok((sessions, session)),
        Ok(_) => Err(SeedFailure::Transient(host_error(
            "seeded create did not attach",
        ))),
        Err(error)
            if matches!(
                error.kind(),
                AgentSessionsErrorKind::IdentityConflict | AgentSessionsErrorKind::InvalidInput
            ) =>
        {
            Err(SeedFailure::Refused(error.to_string()))
        }
        Err(error) => Err(transient(&error)),
    }
}

/// Drives the renewal, job-watch, drive and flush sequence claimed by
/// [`LineActor::take_alarm`].
pub async fn run_alarm_work<H: LineHost>(actor: &LineActor<H>, work: AlarmWork) {
    if work.renew {
        actor.renew().await;
    }
    // A job that ended while the line was idle admits its wake turn.
    let woke = if work.job_watch {
        match actor.job_watch().await {
            Ok(watched) => watched == Watched::Woke,
            Err(error) => {
                actor.host().report(&format!("line job watch: {error}"));
                false
            }
        }
    } else {
        false
    };
    if work.drive || woke {
        actor.drive().await;
    }
    actor.flush().await;
}

/// Reads one call from this line's committed canonical history.
///
/// # Errors
/// Returns an error if reading line state fails.
pub async fn read_call_detail<H: LineHost>(
    actor: &LineActor<H>,
    call_id: &str,
) -> ObjectResult<CanonicalRead> {
    Ok(match actor.state()? {
        None => CanonicalRead::no_session(),
        Some(state) => call_detail::read(&actor.sessions(), state.head, call_id).await,
    })
}

/// Whether releasing this activation is due: it holds an open session while
/// no background task or call holds `actor` and no runner owner is bound.
#[must_use]
pub fn is_idle<H: LineHost>(actor: &Rc<LineActor<H>>) -> bool {
    Rc::strong_count(actor) == 1 && actor.runner_owner().is_none() && actor.holds_session()
}

/// Whether a deleted session may erase this line's storage: the line was
/// never created, or it closed or was refused, and no background task or
/// call holds `actor`.
///
/// # Errors
/// Returns an error if reading line state fails.
pub fn is_ended<H: LineHost>(actor: &Rc<LineActor<H>>) -> ObjectResult<bool> {
    let ended = actor
        .state()?
        .is_none_or(|state| state.phase != Phase::Open && !state.unsettled());
    Ok(ended && Rc::strong_count(actor) == 1)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(super) mod test_support {
    use super::*;
    use crate::hosted::cloud::line::{self, LineBinding};
    use crate::hosted::cloud::sql::{Database as _, NativeDatabase};
    use crate::hosted::cloud::tree::{HistorySeed, LineDeltas};
    use crate::hosted::cloud::{Delivery, Envelope};
    use plakous::sessions::SessionBackend;

    pub(in crate::hosted::cloud::line) struct NoopHost {
        db: NativeDatabase,
    }

    impl LineHost for NoopHost {
        type Database = NativeDatabase;

        fn database(&self) -> &NativeDatabase {
            &self.db
        }

        fn now_ms(&self) -> i64 {
            1_000
        }

        fn configure<'a>(
            &'a self,
            _: &'a LineBinding,
            _: super::super::link::RunnerTools,
            _: bool,
            _: &'a super::super::actor::SetupTimes,
        ) -> super::super::actor::LocalFuture<
            'a,
            Result<AgentBuilder, super::super::actor::ConfigureFailure>,
        > {
            Box::pin(async {
                Err(super::super::actor::ConfigureFailure::Refused(
                    "unused".into(),
                ))
            })
        }

        fn runner(&self, _: &str) -> Option<crate::hosted::cloud::runner::RunnerRoute> {
            None
        }

        fn seed<'a>(
            &'a self,
            _: &'a HistorySeed,
            _: &'a str,
            _: AgentBuilder,
        ) -> super::super::actor::LocalFuture<'a, Result<(AgentSessions, OpenedSession), SeedFailure>>
        {
            Box::pin(async { Err(SeedFailure::Refused("unused".into())) })
        }

        fn deliver<'a>(
            &'a self,
            _: &'a str,
            _: &'a [Envelope],
            _: i64,
        ) -> super::super::actor::LocalFuture<'a, Result<Vec<Delivery>, HostError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn live(&self, _: &LineDeltas) {}
        fn alarm(&self, _: Option<i64>) {}
        fn report(&self, _: &str) {}
        fn cut(&self, _: super::super::actor::LineCut) -> super::super::actor::LocalFuture<'_, ()> {
            Box::pin(async {})
        }
        fn wake_flush(&self) {}
        fn delivery_failed(&self) -> u32 {
            0
        }
        fn delivery_settled(&self) {}
    }

    pub(in crate::hosted::cloud::line) fn uncreated_actor() -> Rc<LineActor<NoopHost>> {
        let db = NativeDatabase::new(rusqlite::Connection::open_in_memory().unwrap());
        let object = db
            .transaction(|tx| line::admit(tx, "line:test".to_owned(), 1_000))
            .unwrap();
        let sessions = AgentSessions::new(SessionBackend::memory().unwrap()).unwrap();
        Rc::new(LineActor::new(NoopHost { db }, object, sessions))
    }

    pub(in crate::hosted::cloud::line) fn created_actor() -> (Rc<LineActor<NoopHost>>, String) {
        let db = NativeDatabase::new(rusqlite::Connection::open_in_memory().unwrap());
        let line = line::tests::line_id();
        let object = db
            .transaction(|tx| line::admit(tx, format!("line:{}", line.as_str()), 1_000))
            .unwrap();
        let control = line::tests::create(line::tests::OPERATION);
        let envelope = Envelope {
            proto: line::LINE_REVISION,
            stream: Stream {
                src: line::tests::TREE.to_owned(),
                dst: format!("line:{}", line.as_str()),
            },
            seq: 1,
            msg_id: "msg:create".to_owned(),
            expect: crate::hosted::cloud::Expectations::default(),
            body: serde_json::to_value(&control).unwrap(),
        };
        db.transaction(|tx| {
            let protocol = object.bind(tx)?;
            line::receive(&protocol, &envelope, 0, 1_000)
        })
        .unwrap();
        let sessions = AgentSessions::new(SessionBackend::memory().unwrap()).unwrap();
        (
            Rc::new(LineActor::new(NoopHost { db }, object, sessions)),
            line.as_str().to_owned(),
        )
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::test_support::{created_actor, uncreated_actor};
    use super::*;
    use crate::hosted::cloud::line::seed_fixture;
    use crate::orchestration::tree::NodeLineId;

    #[test]
    fn definitive_export_refusal_classifies_terminal_vs_retryable_kinds() {
        assert!(definitive_export_refusal(
            AgentSessionsErrorKind::StaleLocator
        ));
        assert!(definitive_export_refusal(AgentSessionsErrorKind::NotFound));
        assert!(definitive_export_refusal(AgentSessionsErrorKind::Pruned));
        assert!(definitive_export_refusal(
            AgentSessionsErrorKind::InvalidInput
        ));
        assert!(definitive_export_refusal(AgentSessionsErrorKind::Integrity));
        assert!(definitive_export_refusal(
            AgentSessionsErrorKind::IncompatibleBuild
        ));
        assert!(!definitive_export_refusal(
            AgentSessionsErrorKind::UnsettledProcesses
        ));
        assert!(!definitive_export_refusal(
            AgentSessionsErrorKind::StorageFull
        ));
        assert!(!definitive_export_refusal(AgentSessionsErrorKind::Busy));
    }

    #[tokio::test]
    async fn export_history_handles_uncreated_invalid_mismatch_limit_and_ok() {
        let (history, fixture_line, head) = seed_fixture().unwrap();
        let head_text = head.to_string();

        // Uncreated line -> refused.
        let uncreated = uncreated_actor();
        let reply: ExportReply = serde_json::from_str(
            &export_history_bounded(&uncreated, &head_text, HISTORY_RPC_BYTES, |_, _| async {
                unreachable!("must not export uncreated line")
            })
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            reply,
            ExportReply::Refused {
                reason: "line is not created".to_owned(),
                processes: false,
            }
        );

        let (actor, actor_line_text) = created_actor();
        let actor_line: LineId = actor_line_text.parse().unwrap();

        // Invalid head -> refused.
        let reply: ExportReply = serde_json::from_str(
            &export_history_bounded(&actor, "not-a-locator", HISTORY_RPC_BYTES, |_, _| async {
                unreachable!("must not export invalid head")
            })
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            reply,
            ExportReply::Refused {
                reason: "invalid head".to_owned(),
                processes: false,
            }
        );

        // Definitive refusal (InvalidInput) -> processes: false.
        let reply: ExportReply = serde_json::from_str(
            &export_history_bounded(&actor, &head_text, HISTORY_RPC_BYTES, |_, _| async {
                Err(SessionOperationId::new("").unwrap_err())
            })
            .await
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            reply,
            ExportReply::Refused {
                processes: false,
                ..
            }
        ));

        // Exported line mismatch -> refused.
        assert_ne!(fixture_line, actor_line);
        let h_clone = history.clone();
        let reply: ExportReply = serde_json::from_str(
            &export_history_bounded(
                &actor,
                &head_text,
                HISTORY_RPC_BYTES,
                move |_, _| async move { Ok((fixture_line, h_clone)) },
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            reply,
            ExportReply::Refused {
                reason: "exported line is not this line".to_owned(),
                processes: false,
            }
        );

        // Exceeding RPC cap -> refused.
        let h_clone = history.clone();
        let reply: ExportReply = serde_json::from_str(
            &export_history_bounded(&actor, &head_text, 16, move |_, _| async move {
                Ok((actor_line, h_clone))
            })
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            reply,
            ExportReply::Refused {
                reason: "history exceeds the object RPC limit".to_owned(),
                processes: false,
            }
        );

        // Happy path -> Export with digest computed inside export_history.
        let expected_digest = history.line_seed_digest(actor_line, head).unwrap();
        let reply_json = export_history_bounded(
            &actor,
            &head_text,
            HISTORY_RPC_BYTES,
            move |_, _| async move { Ok((actor_line, history)) },
        )
        .await
        .unwrap();
        let ExportReply::Export(exported) = serde_json::from_str(&reply_json).unwrap() else {
            panic!("expected ExportReply::Export");
        };
        assert_eq!(exported.line.as_str(), actor_line_text);
        assert_eq!(exported.head, head_text);
        assert_eq!(exported.history_digest, expected_digest);

        // Admitting that reply against its seed succeeds, and refuses mismatches.
        let seed = HistorySeed {
            source_line: NodeLineId::parse(&actor_line_text).unwrap(),
            source_head: head_text.clone(),
            history_digest: expected_digest.clone(),
            moved: None,
        };
        let admitted = admit_export_reply(&reply_json, &seed).unwrap();
        assert_eq!(admitted.source_line, actor_line);
        assert_eq!(admitted.source, head);

        let wrong_seed = HistorySeed {
            source_head: "wrong".to_owned(),
            ..seed
        };
        assert!(matches!(
            admit_export_reply(&reply_json, &wrong_seed),
            Err(SeedFailure::Refused(_))
        ));
        assert!(matches!(
            admit_export_reply("not json", &wrong_seed),
            Err(SeedFailure::Refused(_))
        ));
        let refused_json = serde_json::to_string(&ExportReply::Refused {
            reason: "gone".to_owned(),
            processes: false,
        })
        .unwrap();
        assert!(matches!(
            admit_export_reply(&refused_json, &wrong_seed),
            Err(SeedFailure::Refused(reason)) if reason == "gone"
        ));
    }

    #[test]
    fn warm_window_ms_enforces_defaults_ceiling_and_zero_fallbacks() {
        assert_eq!(
            warm_window_ms(None, Some(CLOUDFLARE_WARM_CEILING_MS)),
            DEFAULT_WARM_WINDOW_MS
        );
        assert_eq!(warm_window_ms(None, Some(30_000)), 30_000);
        assert_eq!(warm_window_ms(None, None), DEFAULT_WARM_WINDOW_MS);
        assert_eq!(
            warm_window_ms(Some("45000"), Some(CLOUDFLARE_WARM_CEILING_MS)),
            45_000
        );
        assert_eq!(
            warm_window_ms(Some("999999"), Some(CLOUDFLARE_WARM_CEILING_MS)),
            CLOUDFLARE_WARM_CEILING_MS
        );
        assert_eq!(warm_window_ms(Some("999999"), None), 999_999);
        assert_eq!(warm_window_ms(Some(" 5000 "), Some(840_000)), 5_000);
        assert_eq!(warm_window_ms(Some("0"), Some(840_000)), 0);
        assert_eq!(warm_window_ms(Some("-10"), Some(840_000)), 0);
        assert_eq!(warm_window_ms(Some("1.5"), Some(840_000)), 0);
        assert_eq!(warm_window_ms(Some("abc"), Some(840_000)), 0);
        assert_eq!(warm_window_ms(Some(""), Some(840_000)), 0);
        assert_eq!(warm_window_ms(Some("9007199254740992"), None), 0);
    }

    #[test]
    fn queue_tracker_deduplicates_orders_and_resets_on_failure() {
        let mut tracker = QueueTracker::new();
        let empty = QueueView {
            items: Vec::new(),
            paused: false,
        };
        let push1 = tracker.prepare_push(1, empty.clone()).unwrap();
        assert_eq!(
            push1.mark,
            QueueMark {
                generation: "1".to_owned(),
                seq: 1
            }
        );
        // Same snapshot deduplicates.
        assert!(tracker.prepare_push(1, empty.clone()).is_none());

        // Failed send of current snapshot clears dedup so retry sends with seq 2.
        tracker.send_failed(&push1.serialized);
        let push2 = tracker.prepare_push(1, empty.clone()).unwrap();
        assert_eq!(
            push2.mark,
            QueueMark {
                generation: "1".to_owned(),
                seq: 2
            }
        );

        // Changed snapshot sends with seq 3; stale failure does not clear newer snapshot.
        let one = QueueView {
            items: vec![crate::hosted::cloud::line::QueuedTurn {
                id: "cmd-1".to_owned(),
                revision: 1,
                text: "next".to_owned(),
            }],
            paused: false,
        };
        let push3 = tracker.prepare_push(1, one.clone()).unwrap();
        assert_eq!(
            push3.mark,
            QueueMark {
                generation: "1".to_owned(),
                seq: 3
            }
        );
        tracker.send_failed(&push2.serialized);
        assert!(tracker.prepare_push(1, one).is_none());

        // New generation resets seq to 1.
        let mark = tracker.next_mark(2);
        assert_eq!(
            mark,
            QueueMark {
                generation: "2".to_owned(),
                seq: 1
            }
        );
    }

    #[test]
    fn validate_delivery_checks_stream_ack_and_envelope() {
        let stream = Stream {
            src: "tree:t1".to_owned(),
            dst: "line:l1".to_owned(),
        };
        let envelope = Envelope {
            proto: 1,
            stream: stream.clone(),
            seq: 1,
            msg_id: "m1".to_owned(),
            expect: crate::hosted::cloud::Expectations::default(),
            body: serde_json::json!({}),
        };
        assert!(validate_delivery("line:l1", &stream, std::slice::from_ref(&envelope), 0).is_ok());
        assert_eq!(
            validate_delivery("line:other", &stream, std::slice::from_ref(&envelope), 0),
            Err("misrouted line stream")
        );
        assert_eq!(
            validate_delivery("line:l1", &stream, std::slice::from_ref(&envelope), -1),
            Err("misrouted line stream")
        );
        let mut bad_env = envelope;
        bad_env.stream.src = "tree:wrong".to_owned();
        assert_eq!(
            validate_delivery("line:l1", &stream, &[bad_env], 0),
            Err("envelope does not match its stream")
        );
    }
}
