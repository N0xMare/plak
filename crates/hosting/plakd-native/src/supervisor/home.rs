//! Dedicated Home OS thread, `HomeMsg` mailbox, and dispatch loop.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::lock::Mutex as AsyncMutex;
use plakd_core::home::socket::{HomeHost as _, Opened, Upgrade};
use plakd_core::home::{
    DirectoryProjection, HistoryBatch, HistoryToolCall, HistoryToolReply, HomeActor,
    HomePlatform as _, HomeResponse, IngressIdentity, McpListingEntry, McpListingReport,
    ProjectionResult, StoredImage, UsageEvent,
};
use plakd_core::sql::{Database as _, Error as SqlError};
use plakd_core::{Error, Result as CoreResult};
use plakd_wire_types::HostedSettings;
use plakous::runner::protocol::VersionTriple;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::LocalSet;
use zeroize::Zeroizing;

use crate::alarms::{ActorTarget, AlarmWheel, DEFAULT_ALARM_RETRY_MS, now_unix_ms};
use crate::http_client::NativeHttpPorts;
use crate::line_host::SharedDatabase;
use crate::runner_link::RunnerLink;
use crate::runners::LiveRunners;
use crate::storage::ActorStoreManager;

use super::bus::ActorBus;
use super::home_platform::{NativeHomePlatform, RunnerConfigSlot};
use super::socket::{NativeSocket, NativeSocketStreams};
use super::{SupervisorCounters, SupervisorError};

pub(super) enum HomeMsg {
    Authorizes {
        identity: IngressIdentity,
        admin: bool,
        reply: oneshot::Sender<CoreResult<bool>>,
    },
    Admin {
        identity: IngressIdentity,
        operation: Value,
        body: Option<String>,
        reply: oneshot::Sender<CoreResult<HomeResponse>>,
    },
    Browser {
        identity: IngressIdentity,
        operation: Value,
        body: Option<String>,
        reply: oneshot::Sender<CoreResult<HomeResponse>>,
    },
    StoredSettings {
        reply: oneshot::Sender<Option<String>>,
    },
    OpenWire {
        identity_json: String,
        reply: oneshot::Sender<CoreResult<Opened>>,
    },
    UpgradeWire {
        ticket: String,
        reply: oneshot::Sender<CoreResult<Result<NativeSocketStreams, Upgrade>>>,
    },
    WireMessage {
        socket: NativeSocket,
        text: Option<String>,
        reply: oneshot::Sender<()>,
    },
    WireClosed {
        socket: NativeSocket,
        reply: oneshot::Sender<()>,
    },
    CloseAllSockets {
        code: u16,
        reason: String,
        reply: oneshot::Sender<usize>,
    },
    ClosePrincipalSockets {
        principal: String,
        reply: oneshot::Sender<()>,
    },
    PairedRunners {
        reply: oneshot::Sender<Option<BTreeMap<String, String>>>,
    },
    ReloadRunners {
        reply: oneshot::Sender<()>,
    },
    RunnerPins {
        reply: oneshot::Sender<BTreeMap<String, String>>,
    },
    ProjectDirectory {
        projection: DirectoryProjection,
        closed_lines: Vec<String>,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    ProjectDeltas {
        frame: Value,
    },
    ProjectQueue {
        frame: Value,
        reply: oneshot::Sender<bool>,
    },
    SettingsAt {
        revision: u64,
        reply: oneshot::Sender<Result<Option<HostedSettings>, String>>,
    },
    StagedExport {
        line: String,
        head: String,
        digest: String,
        reply: oneshot::Sender<Result<Option<String>, String>>,
    },
    CommandImages {
        command_id: String,
        reply: oneshot::Sender<Result<Vec<StoredImage>, String>>,
    },
    DeleteCommandImages {
        command_id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    RecordUsage {
        event: UsageEvent,
    },
    IndexHistory {
        batch: HistoryBatch,
    },
    HistoryTool {
        call: HistoryToolCall,
        reply: oneshot::Sender<Result<HistoryToolReply, String>>,
    },
    CatalogGet {
        kind: &'static str,
        key: String,
        reply: oneshot::Sender<Option<String>>,
    },
    CatalogPut {
        kind: &'static str,
        key: String,
        snapshot: String,
    },
    McpListingGet {
        key: String,
        reply: oneshot::Sender<Option<McpListingEntry>>,
    },
    McpListingRecord {
        key: String,
        report: McpListingReport,
    },
    Alarm,
    Shutdown,
}

pub(super) struct HomeThreadConfig {
    pub(super) stores: Arc<ActorStoreManager>,
    pub(super) bus: ActorBus,
    pub(super) alarms: Arc<AlarmWheel>,
    pub(super) counters: Arc<SupervisorCounters>,
    pub(super) http_ports: NativeHttpPorts,
    pub(super) gateway_key: Arc<Zeroizing<String>>,
    pub(super) runner_edge_key: Option<Arc<Zeroizing<String>>>,
    pub(super) runner_link: Option<Arc<RunnerLink>>,
    pub(super) runner_version: VersionTriple,
    pub(super) live_runners: Arc<LiveRunners>,
    pub(super) binary_id: String,
    pub(super) test_hooks: bool,
}

pub(super) fn run_home_thread(
    mut rx: mpsc::Receiver<HomeMsg>,
    ready_tx: oneshot::Sender<Result<String, SupervisorError>>,
    config: HomeThreadConfig,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            let _ = ready_tx.send(Err(SupervisorError::Runtime(error.to_string())));
            return;
        }
    };

    let local = LocalSet::new();
    local.block_on(&rt, async move {
        let db = match config.stores.open_home() {
            Ok(db) => SharedDatabase(db),
            Err(error) => {
                let _ = ready_tx.send(Err(SupervisorError::Storage(error)));
                return;
            }
        };
        let platform = NativeHomePlatform {
            db,
            bus: config.bus,
            alarms: config.alarms,
            counters: config.counters,
            binary_id: config.binary_id,
            test_hooks: config.test_hooks,
            gateway_transport: config.http_ports.gateway_read(),
            gateway_key: config.gateway_key,
            runner_edge_key: config.runner_edge_key,
            runner_link: config.runner_link,
            runner_version: config.runner_version,
            live_runners: config.live_runners,
            home_id: OnceCell::new(),
            runner_config: RunnerConfigSlot::new(),
            next_socket_id: Cell::new(0),
            sockets: RefCell::new(BTreeMap::new()),
            pending_accept: RefCell::new(None),
        };
        let actor = match HomeActor::admit(platform) {
            Ok(actor) => actor,
            Err(Error::Sql(SqlError::NewerRevision { stored, readable })) => {
                let _ = ready_tx.send(Err(SupervisorError::NewerHomeRevision { stored, readable }));
                return;
            }
            Err(error) => {
                let _ = ready_tx.send(Err(SupervisorError::HomeAdmission(error.to_string())));
                return;
            }
        };
        let home_id = actor.admitted().id().to_owned();
        actor.host().set_home_id(home_id.clone());
        let _ = actor.recheck_sockets();
        let _ = actor.publish_alarm().await;
        let _ = ready_tx.send(Ok(home_id));

        let upgrade_gate = Rc::new(AsyncMutex::new(()));
        let alarm_gate = Rc::new(AsyncMutex::new(()));

        while let Some(msg) = rx.recv().await {
            if matches!(msg, HomeMsg::Shutdown) {
                break;
            }
            let actor = Rc::clone(&actor);
            let upgrade_gate = Rc::clone(&upgrade_gate);
            let alarm_gate = Rc::clone(&alarm_gate);
            tokio::task::spawn_local(async move {
                handle_home_msg(&actor, &upgrade_gate, &alarm_gate, msg).await;
            });
        }
        // Drop HomeActor before exiting so its SharedDatabase clone is released.
        drop(actor);
    });
}

async fn handle_home_msg(
    actor: &Rc<HomeActor<NativeHomePlatform>>,
    upgrade_gate: &Rc<AsyncMutex<()>>,
    alarm_gate: &Rc<AsyncMutex<()>>,
    msg: HomeMsg,
) {
    match msg {
        HomeMsg::Authorizes {
            identity,
            admin,
            reply,
        } => {
            let _ = reply.send(actor.authorizes(&identity, admin));
        }
        HomeMsg::Admin {
            identity,
            operation,
            body,
            reply,
        } => {
            let _ = reply.send(actor.admin(&identity, &operation, body).await);
        }
        HomeMsg::Browser {
            identity,
            operation,
            body,
            reply,
        } => {
            let _ = reply.send(actor.browser(&identity, &operation, body.as_deref()).await);
        }
        HomeMsg::StoredSettings { reply } => {
            let res = actor
                .host()
                .database()
                .transaction(|tx| actor.admitted().bind(tx)?.stored_settings())
                .ok()
                .and_then(|(_, text)| text);
            let _ = reply.send(res);
        }
        HomeMsg::OpenWire {
            identity_json,
            reply,
        } => {
            let _ = reply.send(actor.open(&identity_json));
        }
        HomeMsg::UpgradeWire { ticket, reply } => {
            let _guard = upgrade_gate.lock().await;
            let path = format!("/wire/{ticket}");
            let outcome = match actor.upgrade(&path, "GET", Some("websocket")).await {
                Ok(Upgrade::Accepted) => {
                    let _ = actor.publish_alarm().await;
                    match actor.host().take_pending_accept() {
                        Some(streams) => Ok(Ok(streams)),
                        None => Ok(Err(Upgrade::Unavailable)),
                    }
                }
                Ok(other) => Ok(Err(other)),
                Err(error) => Err(error),
            };
            let _ = reply.send(outcome);
        }
        HomeMsg::WireMessage {
            socket,
            text,
            reply,
        } => {
            actor.message(&socket, text).await;
            let _ = reply.send(());
        }
        HomeMsg::WireClosed { socket, reply } => {
            socket.mark_closed();
            actor.host().unregister_socket(&socket);
            let _ = actor.closed(&socket);
            let _ = actor.publish_alarm().await;
            let _ = reply.send(());
        }
        HomeMsg::CloseAllSockets {
            code,
            reason,
            reply,
        } => {
            let count = actor.host().close_all_sockets(code, &reason);
            let _ = reply.send(count);
        }
        HomeMsg::ClosePrincipalSockets { principal, reply } => {
            actor.host().close_principal_sockets(&principal);
            let _ = reply.send(());
        }
        HomeMsg::PairedRunners { reply } => {
            let _ = reply.send(actor.paired_runners().ok());
        }
        HomeMsg::ReloadRunners { reply } => {
            actor.host().reload_runner_config();
            let _ = reply.send(());
        }
        HomeMsg::RunnerPins { reply } => {
            let pins = actor
                .host()
                .database()
                .transaction(|tx| actor.admitted().bind(tx)?.runner_pins())
                .unwrap_or_default()
                .into_iter()
                .map(|(name, pin)| (name, pin.machine))
                .collect();
            let _ = reply.send(pins);
        }
        HomeMsg::ProjectDirectory {
            projection,
            closed_lines,
            reply,
        } => {
            let outcome = actor
                .project_directory(&projection, &closed_lines)
                .map(|result| {
                    matches!(
                        result,
                        ProjectionResult::Applied | ProjectionResult::Unchanged
                    )
                })
                .map_err(|error| error.to_string());
            let _ = reply.send(outcome);
        }
        HomeMsg::ProjectDeltas { frame } => {
            let _ = actor.project_deltas(&frame).await;
        }
        HomeMsg::ProjectQueue { frame, reply } => {
            let ok = actor
                .project_queue(&frame)
                .is_ok_and(|res| matches!(res, "applied" | "unchanged"));
            let _ = reply.send(ok);
        }
        HomeMsg::SettingsAt { revision, reply } => {
            let res = actor
                .settings_at(revision)
                .map_err(|error| error.to_string())
                .and_then(|json| {
                    serde_json::from_str::<Option<HostedSettings>>(&json)
                        .map_err(|error| error.to_string())
                });
            let _ = reply.send(res);
        }
        HomeMsg::StagedExport {
            line,
            head,
            digest,
            reply,
        } => {
            let res = actor
                .staged_export(&line, &head, &digest)
                .map_err(|error| error.to_string());
            let _ = reply.send(res);
        }
        HomeMsg::CommandImages { command_id, reply } => {
            let res = actor
                .command_images(&command_id)
                .map_err(|error| error.to_string())
                .and_then(|json| {
                    serde_json::from_str::<Vec<StoredImage>>(&json)
                        .map_err(|error| error.to_string())
                });
            let _ = reply.send(res);
        }
        HomeMsg::DeleteCommandImages { command_id, reply } => {
            let res = actor
                .delete_command_images(&command_id)
                .map_err(|error| error.to_string());
            let _ = reply.send(res);
        }
        HomeMsg::RecordUsage { event } => {
            if let Ok(encoded) = serde_json::to_string(&event) {
                let _ = actor.record_usage(&encoded);
            }
        }
        HomeMsg::IndexHistory { batch } => {
            if let Ok(encoded) = serde_json::to_string(&batch) {
                let _ = actor.index_history(&encoded);
            }
        }
        HomeMsg::HistoryTool { call, reply } => {
            let res = serde_json::to_string(&call)
                .map_err(|error| error.to_string())
                .and_then(|encoded| {
                    actor
                        .history_tool(&encoded)
                        .map_err(|error| error.to_string())
                })
                .and_then(|json| {
                    serde_json::from_str::<HistoryToolReply>(&json)
                        .map_err(|error| error.to_string())
                });
            let _ = reply.send(res);
        }
        HomeMsg::CatalogGet { kind, key, reply } => {
            let _ = reply.send(actor.catalog(kind, &key));
        }
        HomeMsg::CatalogPut {
            kind,
            key,
            snapshot,
        } => {
            actor.share_catalog(kind, &key, &snapshot);
        }
        HomeMsg::McpListingGet { key, reply } => {
            let entry = actor
                .mcp_listing(&key)
                .ok()
                .and_then(|json| serde_json::from_str::<Option<McpListingEntry>>(&json).ok())
                .flatten();
            let _ = reply.send(entry);
        }
        HomeMsg::McpListingRecord { key, report } => {
            if let Ok(encoded) = serde_json::to_string(&report) {
                let _ = actor.record_mcp_listing(&key, &encoded);
            }
        }
        HomeMsg::Alarm => {
            let _guard = alarm_gate.lock().await;
            if let Err(error) = actor.alarm().await {
                tracing::warn!(target: "plakd_native::home", "home alarm failed: {error}");
                actor.host().alarms.arm_earliest(
                    ActorTarget::Home,
                    now_unix_ms().saturating_add(DEFAULT_ALARM_RETRY_MS),
                );
            }
        }
        HomeMsg::Shutdown => {}
    }
}
