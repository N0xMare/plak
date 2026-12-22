//! Portable Line orchestration helpers shared by Cloudflare Durable Objects
//! and native host runtimes: history export assembly, seed validation and
//! creation, alarm work driving, call-detail reads and activation liveness.

use std::future::Future;
use std::rc::Rc;

use plakous::agent::AgentBuilder;
use plakous::model::LineId;
use plakous::sessions::{
    AgentSessions, AgentSessionsError, AgentSessionsErrorKind, CreateSessionOutcome,
    CreateSessionRequest, OpenedSession, PortableSessionHistory, SessionLocator,
    SessionOperationId, SessionRuntimeBinding,
};

use super::actor::{HostError, LineActor, LineHost, LocalFuture, SeedFailure};
use super::jobs::Watched;
use super::setup::host_error;
use super::{AlarmWork, ExportReply, HISTORY_RPC_BYTES, LineExport, LineHistory, Phase};
use crate::hosted::cloud::Result as ObjectResult;
use crate::hosted::cloud::call_detail::{self, CanonicalRead};
use crate::hosted::cloud::tree::HistorySeed;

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
    )
}

/// One backend-exported line snapshot with its facade seed commitment.
pub struct ExportedLine {
    /// Facade line identity exported from the session store.
    pub line: LineId,
    /// Portable session history at the exported head.
    pub history: PortableSessionHistory,
    /// Facade seed commitment (`line_seed_digest`) for `(line, head, history)`.
    pub history_digest: String,
}

/// Exports this line's portable history at one exact quiescent head for a
/// seeded fork or rebind, encoded as an [`ExportReply`] JSON string.
///
/// `export` supplies the backend-specific export and seed commitment (for
/// example `AgentSessions::export_wasm_line` + `line_seed_digest` on
/// Cloudflare, or `AgentSessions::export_hosted_line` on native).
///
/// # Errors
/// Returns a transient or storage failure that should not be encoded as a
/// definitive export refusal.
pub async fn export_history<H, F, Fut>(
    actor: &LineActor<H>,
    head: &str,
    export: F,
) -> Result<String, HostError>
where
    H: LineHost,
    F: FnOnce(Rc<AgentSessions>, SessionLocator) -> Fut,
    Fut: Future<Output = Result<ExportedLine, AgentSessionsError>>,
{
    export_history_bounded(actor, head, HISTORY_RPC_BYTES, export).await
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
    Fut: Future<Output = Result<ExportedLine, AgentSessionsError>>,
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
    let ExportedLine {
        line,
        history,
        history_digest,
    } = match export(actor.sessions(), head).await {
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

/// Backend-specific seeded session store open and line creation seam.
pub trait SeededLineStore {
    /// Opens a session store seeded with `recorded_digest`.
    fn open_seeded(&self, recorded_digest: &str) -> Result<AgentSessions, AgentSessionsError>;

    /// Creates the seeded session on `sessions` with the admitted source line
    /// and locator.
    fn create_seeded<'a>(
        &'a self,
        sessions: &'a AgentSessions,
        request: CreateSessionRequest,
        source_line: LineId,
        source: SessionLocator,
    ) -> LocalFuture<'a, Result<CreateSessionOutcome, AgentSessionsError>>;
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
    // The store admits the tree's recorded commitment; the facade then checks
    // the delivered history against it.
    let sessions = store
        .open_seeded(&seed.history_digest)
        .map_err(|error| transient(&error))?;
    let request = CreateSessionRequest::new(operation, SessionRuntimeBinding::new(builder))
        .with_history(admitted.history);
    match store
        .create_seeded(&sessions, request, admitted.source_line, admitted.source)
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
        ) -> LocalFuture<'a, Result<AgentBuilder, super::super::actor::ConfigureFailure>> {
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
        ) -> LocalFuture<'a, Result<(AgentSessions, OpenedSession), SeedFailure>> {
            Box::pin(async { Err(SeedFailure::Refused("unused".into())) })
        }

        fn deliver<'a>(
            &'a self,
            _: &'a str,
            _: &'a [Envelope],
            _: i64,
        ) -> LocalFuture<'a, Result<Vec<Delivery>, HostError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn live(&self, _: &LineDeltas) {}
        fn alarm(&self, _: Option<i64>) {}
        fn report(&self, _: &str) {}
        fn cut(&self, _: super::super::actor::LineCut) -> LocalFuture<'_, ()> {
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
            stream: crate::hosted::cloud::Stream {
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
            &export_history(&uncreated, &head_text, |_, _| async {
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
            &export_history(&actor, "not-a-locator", |_, _| async {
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
            &export_history(&actor, &head_text, |_, _| async {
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
            &export_history(&actor, &head_text, move |_, _| async move {
                let history_digest = h_clone.line_seed_digest(fixture_line, head)?;
                Ok(ExportedLine {
                    line: fixture_line,
                    history: h_clone,
                    history_digest,
                })
            })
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
                let history_digest = h_clone.line_seed_digest(actor_line, head)?;
                Ok(ExportedLine {
                    line: actor_line,
                    history: h_clone,
                    history_digest,
                })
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

        // Happy path -> Export with matching digest.
        let expected_digest = history.line_seed_digest(actor_line, head).unwrap();
        let reply_json = export_history(&actor, &head_text, move |_, _| async move {
            let history_digest = history.line_seed_digest(actor_line, head)?;
            Ok(ExportedLine {
                line: actor_line,
                history,
                history_digest,
            })
        })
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
}
