//! Line actor slot state, wake helpers, and shard message dispatch.

use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use plakd_core::home::StopAnswer;
use plakd_core::line::actor::LineActor;
use plakd_core::line::ops::{self, QueueTracker};
use plakd_core::line::{self, QueueEdit};
use plakd_core::{Delivery, Envelope, Error, Result as CoreResult, Stream};
use serde_json::json;
use tokio::sync::oneshot;

use crate::alarms::{ActorTarget, DEFAULT_ALARM_RETRY_MS, now_unix_ms};
use crate::line_host::{NativeLineHost, push_queue_snapshot};
use crate::storage::StorageError;

use super::shard::ShardState;
use super::{SupervisorCounters, TreeLineLease, strip_actor_prefix};

pub(super) enum LineMsg {
    Deliver {
        line_id: String,
        stream: Stream,
        batch: Vec<Envelope>,
        ack: i64,
        reply: oneshot::Sender<Result<Option<Delivery>, String>>,
    },
    ClosableForDelete {
        line_id: String,
        reply: oneshot::Sender<Result<Option<Vec<String>>, String>>,
    },
    Forget {
        line_id: String,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    EditQueue {
        line_id: String,
        edit: QueueEdit,
        reply: oneshot::Sender<CoreResult<Option<bool>>>,
    },
    Queue {
        line_id: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    CallDetail {
        line_id: String,
        call: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    ExportHistory {
        line_id: String,
        head: String,
        reply: oneshot::Sender<CoreResult<String>>,
    },
    Compact {
        line_id: String,
        operation: String,
        reply: oneshot::Sender<CoreResult<Option<String>>>,
    },
    DeliverNow {
        line_id: String,
        reply: oneshot::Sender<CoreResult<bool>>,
    },
    StopProcesses {
        line_id: String,
        id: Option<String>,
        interrupt: bool,
        reply: oneshot::Sender<StopAnswer>,
    },
    Alarm {
        line_id: String,
    },
}

pub(super) enum LineSlotState {
    Admitted(Rc<LineActor<NativeLineHost>>),
    RetryLater,
    Refused,
}

pub(super) struct LineSlot {
    pub(super) state: LineSlotState,
    pub(super) queue_tracker: Rc<RefCell<QueueTracker>>,
    pub(super) warm_deadline_ms: Cell<Option<i64>>,
    pub(super) last_used_ms: Cell<i64>,
    pub(super) active_calls: Cell<usize>,
    pub(super) tree_lease: OnceCell<TreeLineLease>,
}

impl LineSlot {
    pub(super) fn bind_tree(&self, counters: &Arc<SupervisorCounters>, tree_id: &str) {
        if !tree_id.is_empty() {
            let _ = self
                .tree_lease
                .get_or_init(|| TreeLineLease::acquire(Arc::clone(counters), tree_id.to_owned()));
        }
    }
}

pub(super) struct ActiveLineCall(pub(super) Rc<LineSlot>);

impl Drop for ActiveLineCall {
    fn drop(&mut self) {
        self.0
            .active_calls
            .set(self.0.active_calls.get().saturating_sub(1));
        self.0.last_used_ms.set(now_unix_ms());
    }
}

pub(super) fn line_slot_evictable(slot: &LineSlot) -> bool {
    match &slot.state {
        LineSlotState::Admitted(actor) => {
            Rc::strong_count(actor) == 1 && actor.runner_owner().is_none()
        }
        LineSlotState::RetryLater | LineSlotState::Refused => true,
    }
}

fn wake_line(actor: &Rc<LineActor<NativeLineHost>>) -> CoreResult<()> {
    if let Some(control) = actor.interrupt_target()? {
        tokio::task::spawn_local(async move {
            let _ = control.cancel().await;
        });
    }
    let work = Rc::clone(actor);
    NativeLineHost::spawn_background(Rc::clone(actor), async move {
        work.drive().await;
    });
    Ok(())
}

pub(super) async fn handle_line_msg(shard: &Rc<ShardState>, msg: LineMsg) {
    match msg {
        LineMsg::Deliver {
            line_id,
            stream,
            batch,
            ack,
            reply,
        } => {
            let res = (|| -> Result<Option<Delivery>, String> {
                let line_key = format!("line:{line_id}");
                ops::validate_delivery(&line_key, &stream, &batch, ack).map_err(str::to_owned)?;
                let slot = shard.ensure_line(&line_id).map_err(|e| e.to_string())?;
                if let Some(tree_id) = stream.src.strip_prefix("tree:") {
                    slot.bind_tree(&shard.counters, tree_id);
                }
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveLineCall(Rc::clone(&slot));
                match &slot.state {
                    LineSlotState::Refused => Ok(batch.first().map(line::refused_delivery)),
                    LineSlotState::RetryLater => Ok(None),
                    LineSlotState::Admitted(actor) => {
                        let mut first = None;
                        for envelope in &batch {
                            let delivery = actor
                                .receive(envelope, ack)
                                .map_err(|error| error.to_string())?;
                            if first.is_none() {
                                first = Some(delivery);
                            }
                        }
                        if slot.tree_lease.get().is_none()
                            && let Ok(Some(state)) = actor.state()
                        {
                            slot.bind_tree(
                                &shard.counters,
                                strip_actor_prefix(&state.tree, "tree:"),
                            );
                        }
                        if let Err(error) = wake_line(actor) {
                            tracing::warn!(target: "plakd_native::line", line = %line_id, "wake failed: {error}");
                        }
                        push_queue_snapshot(&shard.ctx.bus, actor, &slot.queue_tracker);
                        Ok(first)
                    }
                }
            })();
            let _ = reply.send(res);
        }
        LineMsg::ClosableForDelete { line_id, reply } => {
            let res = (|| -> Result<Option<Vec<String>>, String> {
                let slot = shard.ensure_line(&line_id).map_err(|e| e.to_string())?;
                match &slot.state {
                    LineSlotState::Admitted(actor) => actor
                        .closable_for_delete()
                        .map(Some)
                        .map_err(|error| error.to_string()),
                    LineSlotState::RetryLater | LineSlotState::Refused => Ok(None),
                }
            })();
            let _ = reply.send(res);
        }
        LineMsg::Forget { line_id, reply } => {
            let res = (|| -> Result<bool, String> {
                let can_forget = {
                    let slot = shard.ensure_line(&line_id).map_err(|e| e.to_string())?;
                    if slot.active_calls.get() > 0 {
                        false
                    } else {
                        match &slot.state {
                            LineSlotState::Admitted(actor) => {
                                ops::is_ended(actor).map_err(|error| error.to_string())?
                            }
                            LineSlotState::Refused => true,
                            LineSlotState::RetryLater => false,
                        }
                    }
                };
                if !can_forget {
                    return Ok(false);
                }
                shard
                    .ctx
                    .alarms
                    .set_alarm(ActorTarget::Line(line_id.clone()), None);
                if let Some(slot) = shard.lines.borrow_mut().remove(&line_id) {
                    shard.counters.open_lines.fetch_sub(1, Ordering::AcqRel);
                    drop(slot);
                }
                match shard.ctx.stores.forget_line(&line_id) {
                    Ok(()) => Ok(true),
                    Err(StorageError::Busy(_)) => Ok(false),
                    Err(error) => Err(error.to_string()),
                }
            })();
            let _ = reply.send(res);
        }
        LineMsg::EditQueue {
            line_id,
            edit,
            reply,
        } => {
            let res = (|| -> CoreResult<Option<bool>> {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Ok(None);
                };
                let applied = actor.edit_queue(&edit)?;
                if applied {
                    push_queue_snapshot(&shard.ctx.bus, actor, &slot.queue_tracker);
                }
                Ok(Some(applied))
            })();
            let _ = reply.send(res);
        }
        LineMsg::Queue { line_id, reply } => {
            let res = (|| -> CoreResult<Option<String>> {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Ok(None);
                };
                let view = actor.queue()?;
                let mark = slot
                    .queue_tracker
                    .borrow_mut()
                    .next_mark(actor.object().generation());
                let payload = json!({
                    "items": view.items,
                    "paused": view.paused,
                    "mark": mark,
                });
                Ok(Some(payload.to_string()))
            })();
            let _ = reply.send(res);
        }
        LineMsg::CallDetail {
            line_id,
            call,
            reply,
        } => {
            let res = async {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveLineCall(Rc::clone(&slot));
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Ok(None);
                };
                let read = ops::read_call_detail(actor, &call).await?;
                Ok(Some(serde_json::to_string(&read)?))
            }
            .await;
            let _ = reply.send(res);
        }
        LineMsg::ExportHistory {
            line_id,
            head,
            reply,
        } => {
            let res = async {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveLineCall(Rc::clone(&slot));
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Err(Error::Protocol("line is not admitted"));
                };
                ops::export_history(actor, &head)
                    .await
                    .map_err(|error| Error::Operation(error.to_string().into()))
            }
            .await;
            let _ = reply.send(res);
        }
        LineMsg::Compact {
            line_id,
            operation,
            reply,
        } => {
            let res = (|| -> CoreResult<Option<String>> {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Ok(None);
                };
                let admission = actor.request_compaction(&operation)?;
                if admission == line::CompactAdmission::Accepted {
                    wake_line(actor)?;
                }
                Ok(Some(json!({ "kind": admission }).to_string()))
            })();
            let _ = reply.send(res);
        }
        LineMsg::DeliverNow { line_id, reply } => {
            let res = async {
                let slot = shard
                    .ensure_line(&line_id)
                    .map_err(|error| Error::Operation(error.to_string().into()))?;
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveLineCall(Rc::clone(&slot));
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return Ok(false);
                };
                let idle = actor.deliver_now().await?;
                push_queue_snapshot(&shard.ctx.bus, actor, &slot.queue_tracker);
                Ok(idle)
            }
            .await;
            let _ = reply.send(res);
        }
        LineMsg::StopProcesses {
            line_id,
            id,
            interrupt,
            reply,
        } => {
            let answer = async {
                let Ok(slot) = shard.ensure_line(&line_id) else {
                    return StopAnswer::Unknown;
                };
                slot.active_calls.set(slot.active_calls.get() + 1);
                let _guard = ActiveLineCall(Rc::clone(&slot));
                let LineSlotState::Admitted(actor) = &slot.state else {
                    return StopAnswer::Unknown;
                };
                match actor.stop_processes(id.as_deref(), interrupt).await {
                    Ok(stopped) => serde_json::from_value::<StopAnswer>(
                        line::jobs::stopped_reply(stopped)["kind"].clone(),
                    )
                    .unwrap_or(StopAnswer::Unknown),
                    Err(_) => StopAnswer::Unknown,
                }
            }
            .await;
            let _ = reply.send(answer);
        }
        LineMsg::Alarm { line_id } if shard.alarm_is_void(&ActorTarget::Line(line_id.clone())) => {}
        LineMsg::Alarm { line_id } => match shard.ensure_line(&line_id) {
            Ok(slot) => match &slot.state {
                LineSlotState::Admitted(actor) => match actor.take_alarm() {
                    Ok(mut work) => {
                        let release = std::mem::take(&mut work.release_images);
                        if !release.is_empty() {
                            let release_actor = Rc::clone(actor);
                            NativeLineHost::spawn_background(Rc::clone(actor), async move {
                                release_actor.release_images(release).await;
                            });
                        }
                        let run_actor = Rc::clone(actor);
                        let tracker = Rc::clone(&slot.queue_tracker);
                        let bus = shard.ctx.bus.clone();
                        NativeLineHost::spawn_background(Rc::clone(actor), async move {
                            ops::run_alarm_work(&run_actor, work).await;
                            push_queue_snapshot(&bus, &run_actor, &tracker);
                        });
                    }
                    Err(error) => {
                        tracing::warn!(target: "plakd_native::line", line = %line_id, "line take_alarm failed: {error}");
                        shard.ctx.alarms.arm_earliest(
                            ActorTarget::Line(line_id),
                            now_unix_ms().saturating_add(DEFAULT_ALARM_RETRY_MS),
                        );
                    }
                },
                LineSlotState::RetryLater | LineSlotState::Refused => {}
            },
            Err(error) => {
                tracing::warn!(target: "plakd_native::line", line = %line_id, "line alarm open failed: {error}");
                shard.ctx.alarms.arm_earliest(
                    ActorTarget::Line(line_id),
                    now_unix_ms().saturating_add(DEFAULT_ALARM_RETRY_MS),
                );
            }
        },
    }
}
