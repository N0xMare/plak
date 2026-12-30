//! Line setup on a native host: the moved `configure` runs over a native
//! database, a refusing gateway port and no runner.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use futures_util::future::LocalBoxFuture;
use plakd_wire_types::hosted_settings::{
    HostedApiSettings, HostedLineTools, HostedOrchestrationSettings, HostedProfile,
    HostedPromptVariant, HostedPrompts, HostedSettingsRevision, HostedTemplate, HostedToolPolicy,
};
use plakd_wire_types::topology::{Delegation, Tier};
use plakous::model::SystemClock;
use plakous::runtime::{
    HttpRequest, HttpResponseFuture, HttpTransport, HttpTransportError, HttpTransportErrorKind,
    TokioRuntime,
};
use plakous::sessions::{AgentSessions, OpenedSession};
use plakous::subscriptions::{CatalogKey, ShareFuture, SystemSubscriptionGateClock};

use super::*;
use crate::hosted::cloud::home::{McpListingEntry, McpListingReport};
use crate::hosted::cloud::line::actor::{LineCut, LocalFuture, SeedFailure};
use crate::hosted::cloud::line::cell_heap::CellHeap;
use crate::hosted::cloud::line::codemode::CellJournal;
use crate::hosted::cloud::runner::RunnerRoute;
use crate::hosted::cloud::sql::NativeDatabase;
use crate::hosted::cloud::tree::{HistorySeed, LineDeltas};
use crate::hosted::cloud::{Delivery, Envelope};

/// A port that refuses every exchange, as an unreachable gateway does, and
/// counts the exchanges it was asked for.
struct Refusing(Arc<AtomicU32>);

impl HttpTransport for Refusing {
    fn send(&self, _: HttpRequest) -> HttpResponseFuture {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Err(HttpTransportError::new(
            HttpTransportErrorKind::Exchange,
            "unreachable",
        ))))
    }
}

struct Host {
    db: NativeDatabase,
    sent: Arc<AtomicU32>,
    /// Cell stores the setup opened.
    cells: Cell<u32>,
}

impl LineHost for Host {
    type Database = NativeDatabase;

    fn database(&self) -> &NativeDatabase {
        &self.db
    }

    fn now_ms(&self) -> i64 {
        0
    }

    fn configure<'a>(
        &'a self,
        _: &'a LineBinding,
        _: RunnerTools,
        _: bool,
        _: &'a SetupTimes,
    ) -> LocalFuture<'a, Result<AgentBuilder, ConfigureFailure>> {
        Box::pin(async { Err(refused("not under test")) })
    }

    fn runner(&self, _: &str) -> Option<RunnerRoute> {
        None
    }

    fn seed<'a>(
        &'a self,
        _: &'a HistorySeed,
        _: &'a str,
        _: AgentBuilder,
    ) -> LocalFuture<'a, Result<(AgentSessions, OpenedSession), SeedFailure>> {
        Box::pin(async { Err(SeedFailure::Refused("not under test".into())) })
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

    fn cut(&self, _: LineCut) -> LocalFuture<'_, ()> {
        Box::pin(async {})
    }

    fn wake_flush(&self) {}

    fn delivery_failed(&self) -> u32 {
        1
    }

    fn delivery_settled(&self) {}
}

impl<S> CatalogShare<S> for Host {
    fn get<'a>(&'a self, _: &'a CatalogKey) -> ShareFuture<'a, Option<S>> {
        Box::pin(async { None })
    }

    fn put<'a>(&'a self, _: &'a CatalogKey, _: &'a S) -> ShareFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// A Home that keeps no MCP listing.
struct NoListings;

impl ListingHome for NoListings {
    fn read<'a>(&'a self, _: &'a str) -> LocalBoxFuture<'a, Option<McpListingEntry>> {
        Box::pin(async { None })
    }

    fn record(&self, _: &str, _: &McpListingReport) {}

    fn degraded(&self, _: &str) {}
}

impl SetupHost for Host {
    fn gateway(&self, _: &str) -> Transport {
        Arc::new(Refusing(Arc::clone(&self.sent)))
    }

    fn gateway_key(&self) -> SensitiveBytes {
        SensitiveBytes::new(b"plakgw1.test.key".to_vec())
    }

    fn mcp(&self, _: &str) -> Transport {
        Arc::new(Refusing(Arc::clone(&self.sent)))
    }

    fn web(&self) -> Transport {
        Arc::new(Refusing(Arc::clone(&self.sent)))
    }

    fn spawn(&self, _: LocalBoxFuture<'static, ()>) {}

    fn runtime(&self) -> Arc<dyn Runtime + Send + Sync> {
        Arc::new(TokioRuntime::new())
    }

    fn gate_clock(&self) -> Arc<dyn SubscriptionGateClock> {
        Arc::new(SystemSubscriptionGateClock::default())
    }

    fn utc(&self) -> Arc<dyn Clock> {
        Arc::new(SystemClock)
    }

    fn secret(&self, _: &str) -> Option<String> {
        None
    }

    fn cell_store(&self) -> Result<Arc<dyn CellStore>, HostError> {
        self.cells.set(self.cells.get() + 1);
        let db = NativeDatabase::hosted(rusqlite::Connection::open_in_memory()?);
        Ok(Arc::new(CellJournal::new(db)))
    }

    fn listings(&self) -> Rc<dyn ListingHome> {
        Rc::new(NoListings)
    }
}

/// A home whose `lead` template runs a Code Mode line on OpenAI Platform.
fn settings() -> HostedSettings {
    HostedSettings {
        revision: HostedSettingsRevision,
        default_profile: HostedProfile {
            root: Some("lead".to_owned()),
            working_set: Vec::new(),
            root_composition: None,
            display_name: None,
            summary: None,
            tags: Vec::new(),
        },
        profiles: BTreeMap::new(),
        templates: [(
            "lead".to_owned(),
            HostedTemplate {
                account: "openai".to_owned(),
                model: "gpt-6.3-astra".to_owned(),
                effort: Some("medium".to_owned()),
                processing_tier: None,
                composition: CompositionSelection::Direct,
                protocol: plakd_wire_types::ProtocolSelection::Auto,
                description: String::new(),
                max_tier: Tier::Mutate,
                tools: Vec::new(),
                spawns: Vec::new(),
                runner: None,
                may_adopt: false,
                delegation: Delegation::Explicit,
                cost_tier: None,
                max_turns: None,
                compaction_trigger_percent: None,
                requires_native_mint: false,
                show_model: false,
                display_name: None,
                summary: None,
                tags: Vec::new(),
            },
        )]
        .into(),
        prompts: HostedPrompts {
            variant: HostedPromptVariant::Parity,
        },
        tools: HostedToolPolicy {
            web_search_max_uses: 5,
            web_search_allowed_domains: Vec::new(),
            web_search_blocked_domains: Vec::new(),
            x_search_allowed_handles: Vec::new(),
        },
        principals: Vec::new(),
        subagents: true,
        max_model_rounds: 16,
        compaction_enabled: false,
        compaction_trigger_percent: None,
        openai_compat: None,
        api: HostedApiSettings::default(),
        orchestration: HostedOrchestrationSettings::default(),
        line_tools: None,
    }
}

/// A new root line resolves its settings, pins its Code Mode composition,
/// builds its cells over the host's cell store and reaches its route's
/// gateway; a gateway that cannot be reached defers the line instead of
/// refusing it.
#[tokio::test(flavor = "current_thread")]
async fn a_native_host_configures_a_line_up_to_its_gateway() {
    let db = NativeDatabase::hosted(rusqlite::Connection::open_in_memory().unwrap());
    crate::hosted::cloud::sql::Database::transaction(&db, |tx| {
        super::super::admit(tx, "line:test".to_owned(), 0)
    })
    .unwrap();
    let host = Host {
        db,
        sent: Arc::default(),
        cells: Cell::new(0),
    };
    let binding = LineBinding {
        composition: Some(CompositionSelection::CodeModePy),
        account: "openai".into(),
        model: "gpt-6.3-astra".into(),
        settings_revision: 1,
        template: Some("lead".into()),
        runner: Some("laptop".into()),
        spawned_child: false,
        effort: None,
        tier: Tier::Mutate,
        tools: Vec::new(),
        label: "tree:t1/agent:root".into(),
    };
    let (topology, _topology) = topology::topology_port();
    let (history, _history) = history::history_port();
    let tools =
        LineTools::resolve(HostedLineTools::default(), &|_| None, CellHeap::default()).unwrap();
    let mut invalid = settings();
    invalid.templates.get_mut("lead").unwrap().effort = Some("ultra".into());
    assert!(matches!(
        configure(
            &host,
            &binding,
            &invalid,
            &topology,
            &history,
            RunnerTools { runner: None },
            None,
            &tools,
            false,
            &SetupTimes::default()
        )
        .await,
        Err(ConfigureFailure::Refused(_))
    ));
    assert_eq!(host.sent.load(Ordering::SeqCst), 0);
    host.cells.set(0);
    let configured = configure(
        &host,
        &binding,
        &settings(),
        &topology,
        &history,
        RunnerTools { runner: None },
        None,
        &tools,
        false,
        &SetupTimes::default(),
    )
    .await;

    match configured {
        Err(ConfigureFailure::Transient(_)) => {}
        Err(other) => panic!("an unreachable gateway must defer the line: {other:?}"),
        Ok(_) => panic!("an unreachable gateway must defer the line"),
    }
    assert!(host.sent.load(Ordering::SeqCst) > 0);
    assert_eq!(
        host.cells.get(),
        1,
        "the cells were built over the host's store"
    );
    assert_eq!(
        composition::pinned(&host.db).unwrap(),
        Some(CompositionSelection::CodeModePy)
    );
}

/// What the user reads of a prompt that waits: what is wrong, and whether a
/// sign-in helps.
#[test]
fn a_subscription_account_that_cannot_serve_says_what_is_wrong() {
    use plakous::gateway::custody::{AccountFacts, CustodyError, CustodySlot, CustodyStatus};
    use plakous::subscriptions::GatewaySubscriptionError as Failure;
    let facts = |status| {
        Box::new(AccountFacts {
            status,
            ..AccountFacts::signed_out(CustodySlot::new("claude").unwrap())
        })
    };
    let not_ready = |status| {
        let facts = facts(status);
        CustodyError::NotReady { facts }.into()
    };
    for failure in [
        Failure::AcceptanceRequired,
        not_ready(CustodyStatus::SignedOut),
    ] {
        let mapped = subscription_failure(failure);
        assert!(
            matches!(mapped, ConfigureFailure::LoginRequired),
            "{mapped:?}"
        );
    }
    for (failure, reason) in [
        (
            not_ready(CustodyStatus::WrittenByNewerBuild),
            "a newer version of the gateway wrote the account's login",
        ),
        (
            CustodyError::ScopeDenied.into(),
            "this host's gateway key does not cover the session's account",
        ),
        (
            CustodyError::Disabled.into(),
            "the gateway's kill switch stops the session's account",
        ),
        (
            CustodyError::Unavailable.into(),
            "the gateway does not answer",
        ),
        (
            Failure::ModelNotOffered,
            "the session's account does not offer its model",
        ),
    ] {
        let ConfigureFailure::Transient(said) = subscription_failure(failure) else {
            panic!("{reason}: it may recover, and no sign-in helps");
        };
        assert_eq!(said.to_string(), reason);
    }
}
