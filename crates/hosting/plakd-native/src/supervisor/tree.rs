//! Tree actor platform bindings, slot state, and shard message dispatch.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::lock::Mutex as AsyncMutex;
use plakd_core::home::{DirectoryProjection, ProcessTarget};
use plakd_core::line::actor::{HostError, LocalFuture};
use plakd_core::runner::RunnerRoute;
use plakd_core::runner::channel::RelayLegOpener;
use plakd_core::tree::{DeliverOutcome, ForgetReply, TreeActor, TreePlatform, VcsHost};
use plakd_core::{Delivery, Envelope, Error, Result as CoreResult, Stream};
use plakous::runner::protocol::VersionTriple;
use serde_json::json;
use tokio::sync::oneshot;

use crate::alarms::{ActorTarget, AlarmWheel, DEFAULT_ALARM_RETRY_MS, now_unix_ms};
use crate::line_host::SharedDatabase;
use crate::runner_link::RunnerLink;
use crate::runners::LiveRunners;
use crate::storage::ActorStoreManager;

use super::bus::ActorBus;
use super::random_u64;
use super::shard::ShardState;

pub(super) enum TreeMsg {
    Deliver {
        tree_id: String,
        stream: Stream,
        batch: Vec<Envelope>,
        ack: i64,
        reply: oneshot::Sender<Result<Vec<Delivery>, String>>,
    },
    HasLine {
        tree_id: String,
        line_key: String,
        reply: oneshot::Sender<bool>,
    },
    ProcessTargets {
        tree_id: String,
        node: Option<String>,
        reply: oneshot::Sender<CoreResult<Vec<ProcessTarget>>>,
    },
    RootTurn {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    Topology {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    WireAttach {
        tree_id: String,
        agent: String,
        read_json: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    CallTarget {
        tree_id: String,
        agent: Option<String>,
        call: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    WireAgent {
        tree_id: String,
        agent: String,
        read_json: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    ForkSource {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    CloseForDelete {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<bool>>,
    },
    RootLine {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    Forget {
        tree_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    Alarm {
        tree_id: String,
    },
}

pub(super) struct NativeTreePlatform {
    pub(super) tree_id: String,
    pub(super) bus: ActorBus,
    pub(super) alarms: Arc<AlarmWheel>,
    pub(super) stores: Arc<ActorStoreManager>,
    pub(super) live_runners: Arc<LiveRunners>,
    pub(super) runner_link: Option<Arc<RunnerLink>>,
    pub(super) runner_version: VersionTriple,
}

impl TreePlatform<SharedDatabase> for NativeTreePlatform {
    fn now_ms(&self) -> i64 {
        now_unix_ms()
    }

    fn jitter_ms(&self, base_ms: u64) -> u64 {
        if base_ms == 0 {
            return 0;
        }
        random_u64() % base_ms
    }

    fn paired_runners(&self) -> LocalFuture<'_, Option<BTreeMap<String, String>>> {
        Box::pin(self.bus.home_paired_runners())
    }

    fn deliver_to_line<'a>(
        &'a self,
        line: &'a str,
        stream: &'a Stream,
        batch: &'a [Envelope],
        ack: i64,
    ) -> LocalFuture<'a, Result<Option<Delivery>, HostError>> {
        Box::pin(
            self.bus
                .line_deliver(line, stream.clone(), batch.to_vec(), ack),
        )
    }

    fn project_directory<'a>(
        &'a self,
        projection: &'a DirectoryProjection,
        closed_lines: &'a [String],
    ) -> LocalFuture<'a, Result<bool, HostError>> {
        Box::pin(
            self.bus
                .home_project_directory(projection.clone(), closed_lines.to_vec()),
        )
    }

    fn closable_for_delete<'a>(
        &'a self,
        line: &'a str,
    ) -> LocalFuture<'a, Result<Option<Vec<String>>, HostError>> {
        Box::pin(self.bus.line_closable_for_delete(line))
    }

    fn forget_line<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<bool, HostError>> {
        Box::pin(self.bus.line_forget(line))
    }

    fn get_alarm(&self) -> LocalFuture<'_, Result<Option<i64>, HostError>> {
        let alarm = self
            .alarms
            .get_alarm(&ActorTarget::Tree(self.tree_id.clone()));
        Box::pin(async move { Ok(alarm) })
    }

    fn set_alarm(&self, at_ms: Option<i64>) -> LocalFuture<'_, Result<(), HostError>> {
        self.alarms
            .set_alarm(ActorTarget::Tree(self.tree_id.clone()), at_ms);
        Box::pin(async { Ok(()) })
    }

    fn erase_storage(&self) -> LocalFuture<'_, Result<(), HostError>> {
        let result = self
            .stores
            .forget_tree(&self.tree_id)
            .map_err(|error| -> HostError { Box::new(error) });
        if result.is_ok() {
            self.alarms
                .set_alarm(ActorTarget::Tree(self.tree_id.clone()), None);
        }
        Box::pin(async move { result })
    }

    fn run_vcs<'a>(
        &'a self,
        coordinator: &'a plakd_core::tree::TreeCoordinator<SharedDatabase>,
    ) -> LocalFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let host = NativeVcsHost {
                runners: Arc::clone(&self.live_runners),
                runner_link: self.runner_link.clone(),
                version: self.runner_version.clone(),
                instance: format!(
                    "tree:{}:{}",
                    coordinator.tree_id(),
                    coordinator.generation()
                ),
            };
            coordinator
                .run_vcs(&host)
                .await
                .map_err(|error| -> HostError { Box::new(error) })
        })
    }

    fn spawn(&self, work: LocalFuture<'static, ()>) {
        tokio::task::spawn_local(work);
    }

    fn report(&self, message: &str) {
        tracing::warn!(target: "plakd_native::tree", tree = %self.tree_id, "{message}");
    }
}

struct NativeVcsHost {
    runners: Arc<LiveRunners>,
    runner_link: Option<Arc<RunnerLink>>,
    version: VersionTriple,
    instance: String,
}

impl VcsHost for NativeVcsHost {
    fn route(&self, name: &str) -> Option<RunnerRoute> {
        let opener: Rc<dyn RelayLegOpener> = self.runner_link.as_ref()?.opener();
        self.runners
            .runner_config()
            .route(opener, self.version.clone(), name)
    }

    fn instance(&self) -> String {
        self.instance.clone()
    }

    fn now_ms(&self) -> i64 {
        now_unix_ms()
    }
}

pub(super) struct TreeSlot {
    pub(super) actor: Rc<TreeActor<SharedDatabase, NativeTreePlatform>>,
    pub(super) init_gate: Rc<AsyncMutex<()>>,
    pub(super) inited: Cell<bool>,
    pub(super) deliver_gate: Rc<AsyncMutex<()>>,
    pub(super) alarm_gate: Rc<AsyncMutex<()>>,
    pub(super) last_used_ms: Cell<i64>,
    pub(super) active_calls: Cell<usize>,
}

pub(super) struct ActiveTreeCall(pub(super) Rc<TreeSlot>);

impl Drop for ActiveTreeCall {
    fn drop(&mut self) {
        self.0
            .active_calls
            .set(self.0.active_calls.get().saturating_sub(1));
        self.0.last_used_ms.set(now_unix_ms());
    }
}

pub(super) async fn handle_tree_msg(shard: &Rc<ShardState>, msg: TreeMsg) {
    match msg {
        TreeMsg::Deliver {
            tree_id,
            stream,
            batch,
            ack,
            reply,
        } => {
            let outcome = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| error.to_string())?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveTreeCall(Rc::clone(&slot));
                slot.actor.prepare_deliver().await;
                let _lock = slot.deliver_gate.lock().await;
                match slot
                    .actor
                    .deliver_serialized(&stream, &batch, ack)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    DeliverOutcome::Replies(replies) => Ok(replies),
                    DeliverOutcome::RetryLater => Err("tree retry_later".to_owned()),
                }
            }
            .await;
            let _ = reply.send(outcome);
        }
        TreeMsg::HasLine {
            tree_id,
            line_key,
            reply,
        } => {
            let ok = shard
                .ensure_tree(&tree_id)
                .await
                .ok()
                .and_then(|slot| slot.actor.has_line(&line_key).ok())
                .unwrap_or(false);
            let _ = reply.send(ok);
        }
        TreeMsg::ProcessTargets {
            tree_id,
            node,
            reply,
        } => {
            let res = shard
                .ensure_tree(&tree_id)
                .await
                .and_then(|slot| slot.actor.process_targets(node.as_deref()))
                .map(|targets| {
                    targets
                        .into_iter()
                        .map(|t| ProcessTarget {
                            line_id: t.line_id,
                            agent_id: t.agent_id,
                            parent_agent_id: t.parent_agent_id,
                            runner_id: t.runner_id,
                        })
                        .collect()
                })
                .map_err(|error| Error::Operation(error.to_string().into()));
            let _ = reply.send(res);
        }
        TreeMsg::RootTurn { tree_id, reply } => {
            let res = shard
                .ensure_tree(&tree_id)
                .await
                .and_then(|slot| slot.actor.root_turn())
                .map_err(|error| Error::Operation(error.to_string().into()));
            let _ = reply.send(res);
        }
        TreeMsg::Topology { tree_id, reply } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveTreeCall(Rc::clone(&slot));
                let view = slot
                    .actor
                    .topology()
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                view.map(|v| serde_json::to_string(&v).map_err(Error::from))
                    .transpose()
            }
            .await;
            let _ = reply.send(res);
        }
        TreeMsg::WireAttach {
            tree_id,
            agent,
            read_json,
            reply,
        } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let read = serde_json::from_str(&read_json)?;
                let view = slot
                    .actor
                    .wire_attach(&agent, &read)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                view.map(|v| serde_json::to_string(&v).map_err(Error::from))
                    .transpose()
            }
            .await;
            let _ = reply.send(res);
        }
        TreeMsg::CallTarget {
            tree_id,
            agent,
            call,
            reply,
        } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let target = slot
                    .actor
                    .call_target(agent.as_deref(), &call)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                target
                    .map(|v| serde_json::to_string(&v).map_err(Error::from))
                    .transpose()
            }
            .await;
            let _ = reply.send(res);
        }
        TreeMsg::WireAgent {
            tree_id,
            agent,
            read_json,
            reply,
        } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let read = serde_json::from_str(&read_json)?;
                let view = slot
                    .actor
                    .wire_agent(&agent, &read)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                view.map(|v| serde_json::to_string(&v).map_err(Error::from))
                    .transpose()
            }
            .await;
            let _ = reply.send(res);
        }
        TreeMsg::ForkSource { tree_id, reply } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let source = slot
                    .actor
                    .fork_source()
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                source
                    .map(|v| serde_json::to_string(&v).map_err(Error::from))
                    .transpose()
            }
            .await;
            let _ = reply.send(res);
        }
        TreeMsg::CloseForDelete { tree_id, reply } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveTreeCall(Rc::clone(&slot));
                slot.actor
                    .close_for_delete()
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))
            }
            .await;
            let _ = reply.send(res);
        }
        TreeMsg::RootLine { tree_id, reply } => {
            let res = shard
                .ensure_tree(&tree_id)
                .await
                .and_then(|slot| slot.actor.root_line())
                .map_err(|error| Error::Operation(error.to_string().into()));
            let _ = reply.send(res);
        }
        TreeMsg::Forget { tree_id, reply } => {
            let res = async {
                let slot = shard
                    .ensure_tree(&tree_id)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveTreeCall(Rc::clone(&slot));
                let ans = slot
                    .actor
                    .forget()
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let json = match ans {
                    ForgetReply::Forgetting => json!({"kind": "forgetting"}),
                    ForgetReply::Forgotten => json!({"kind": "forgotten"}),
                    ForgetReply::RetryLater {
                        revision,
                        supported_revision,
                    } => json!({
                        "kind": "retry_later",
                        "revision": revision,
                        "supportedRevision": supported_revision,
                    }),
                };
                Ok(Some(json.to_string()))
            }
            .await;
            let _ = reply.send(res);
        }
        TreeMsg::Alarm { tree_id } if shard.alarm_is_void(&ActorTarget::Tree(tree_id.clone())) => {}
        TreeMsg::Alarm { tree_id } => match shard.ensure_tree(&tree_id).await {
            Ok(slot) => {
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveTreeCall(Rc::clone(&slot));
                let _alarm_lock = slot.alarm_gate.lock().await;
                if let Err(error) = slot.actor.alarm().await {
                    tracing::warn!(target: "plakd_native::tree", tree = %tree_id, "tree alarm failed: {error}");
                    shard.ctx.alarms.arm_earliest(
                        ActorTarget::Tree(tree_id),
                        now_unix_ms().saturating_add(DEFAULT_ALARM_RETRY_MS),
                    );
                }
            }
            Err(error) => {
                tracing::warn!(target: "plakd_native::tree", tree = %tree_id, "tree alarm open failed: {error}");
                shard.ctx.alarms.arm_earliest(
                    ActorTarget::Tree(tree_id),
                    now_unix_ms().saturating_add(DEFAULT_ALARM_RETRY_MS),
                );
            }
        },
    }
}
