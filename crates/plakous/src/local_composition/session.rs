//! The driver's session seam over an in-process cell session: verdicts and
//! losses map one to one onto the local-composition types. The engine behind
//! a session decides only how cells start, stop and are observed.

#![allow(
    clippy::wildcard_imports,
    reason = "a split of the local composition module that shares its vocabulary"
)]

use super::*;

use super::cell::{
    CellClient, CellPrelude, CellResponse, CellSession, CellSessionEvent, CellSessionEvents,
    CellStartError, NestedDeliveryOutcome, NestedResponder, NotificationResponder, ObservationMode,
    OutputItem, WaitOutcome,
};
use crate::codemode::{JavaScriptTool, JavaScriptToolKind};
use crate::composition::javascript_globals;
use plakous_agent::internal::{
    LocalCompositionEvent, LocalCompositionEventReceiver, LocalCompositionExecuteRequest,
    LocalCompositionNestedCall, LocalCompositionNestedDelivery, LocalCompositionNestedResponder,
    LocalCompositionNotification, LocalCompositionNotificationResponder, LocalCompositionResponse,
    LocalCompositionSession, LocalCompositionSessionFuture, LocalCompositionSessionLoss,
    LocalCompositionStartedCell, LocalCompositionTerminateResult, LocalCompositionWaitOutcome,
    LocalCompositionWaitRequest,
};

/// A future the session seam returns, borrowing the session.
pub(super) type SessionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The engine behind one session: how its cells start, how long an
/// observation may wait, and how its evaluator stops.
pub(super) trait SessionEngine: Send + Sync {
    fn events(
        &self,
        events: CellSessionEvents,
        exec_call: Arc<std::sync::Mutex<String>>,
    ) -> Box<dyn LocalCompositionEventReceiver> {
        Box::new(CellEventsAdapter { events, exec_call })
    }
    fn mode(&self) -> ObservationMode;

    fn start<'a>(
        &'a self,
        core: &'a SessionCore,
        request: LocalCompositionExecuteRequest,
    ) -> LocalCompositionSessionFuture<'a, LocalCompositionStartedCell>;

    /// The observation window a `wait` asks for, as this engine bounds it.
    fn wait_window(&self, requested: u64) -> u64 {
        requested
    }

    fn terminate<'a>(
        &'a self,
        core: &'a SessionCore,
        cell_id: String,
    ) -> SessionFuture<'a, LocalCompositionTerminateResult>;

    fn shutdown<'a>(
        &'a self,
        core: &'a SessionCore,
    ) -> SessionFuture<'a, LocalCompositionShutdownResult>;
}

/// JavaScript: engine-parked yields; one evaluator per root turn. A thread
/// that does not join remains a sticky error; only a joined stop reaches a
/// joined receipt.
pub(super) struct JavaScript;

impl SessionEngine for JavaScript {
    fn mode(&self) -> ObservationMode {
        ObservationMode::EngineParked
    }

    fn start<'a>(
        &'a self,
        core: &'a SessionCore,
        request: LocalCompositionExecuteRequest,
    ) -> LocalCompositionSessionFuture<'a, LocalCompositionStartedCell> {
        Box::pin(async move {
            let prelude = javascript_prelude(&request);
            core.start(request, prelude).await
        })
    }

    fn terminate<'a>(
        &'a self,
        core: &'a SessionCore,
        cell_id: String,
    ) -> SessionFuture<'a, LocalCompositionTerminateResult> {
        Box::pin(async move {
            match core.stop().await {
                Ok(()) => LocalCompositionTerminateResult::Joined(
                    LocalCompositionWaitOutcome::Live(LocalCompositionResponse::Terminated {
                        cell_id,
                        items: Vec::new(),
                    }),
                ),
                Err(loss) => LocalCompositionTerminateResult::Lost(loss),
            }
        })
    }

    fn shutdown<'a>(
        &'a self,
        core: &'a SessionCore,
    ) -> SessionFuture<'a, LocalCompositionShutdownResult> {
        Box::pin(async move {
            match core.stop().await {
                Ok(()) => LocalCompositionShutdownResult::Joined { child_exit: None },
                Err(loss) => LocalCompositionShutdownResult::Lost(loss),
            }
        })
    }
}

fn javascript_prelude(request: &LocalCompositionExecuteRequest) -> CellPrelude {
    let globals = javascript_globals(request.enabled_tools.iter().map(|tool| tool.name.as_str()));
    let tools = request
        .enabled_tools
        .iter()
        .zip(globals)
        .map(|(tool, global)| JavaScriptTool {
            name: global,
            tool: tool.name.clone(),
            kind: JavaScriptToolKind::Function,
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
        })
        .collect();
    CellPrelude::JavaScript {
        tools,
        stored: std::collections::BTreeMap::new(),
    }
}

/// The session bundle over one evaluator.
pub(crate) fn session_bundle(
    client: CellClient,
    engine: Box<dyn SessionEngine>,
) -> LocalCompositionSessionBundle {
    let (session, events) = CellSession::new(Arc::new(client), engine.mode());
    let exec_call = Arc::new(std::sync::Mutex::new(String::new()));
    let events = engine.events(events, Arc::clone(&exec_call));
    LocalCompositionSessionBundle {
        session: Box::new(CellSessionAdapter {
            core: SessionCore {
                session,
                exec_call: Arc::clone(&exec_call),
            },
            engine,
        }),
        events,
    }
}

/// What every engine shares: the cell session, its evaluator, and the tool
/// call that started the running cell.
pub(super) struct SessionCore {
    pub(super) session: CellSession,
    /// The tool call that started the running cell; its notifications name it.
    exec_call: Arc<std::sync::Mutex<String>>,
}

struct CellSessionAdapter {
    core: SessionCore,
    engine: Box<dyn SessionEngine>,
}

struct CellEventsAdapter {
    events: CellSessionEvents,
    exec_call: Arc<std::sync::Mutex<String>>,
}

fn content_item(item: OutputItem) -> LocalCompositionContentItem {
    match item {
        OutputItem::Text { text } | OutputItem::Notify { text } => {
            LocalCompositionContentItem::Text(text)
        }
        OutputItem::Image { url, .. } => LocalCompositionContentItem::Image {
            url,
            detail: Some(LocalCompositionImageDetail::High),
        },
        OutputItem::Audio { url } => LocalCompositionContentItem::Audio(url),
    }
}

pub(super) fn response(response: CellResponse) -> LocalCompositionResponse {
    match response {
        CellResponse::Yielded { cell, items } => LocalCompositionResponse::Yielded {
            cell_id: cell.to_string(),
            items: items.into_iter().map(content_item).collect(),
        },
        CellResponse::Result { cell, items, error } => LocalCompositionResponse::Result {
            cell_id: cell.to_string(),
            items: items.into_iter().map(content_item).collect(),
            error,
        },
    }
}

impl SessionCore {
    /// Starts one cell with `prelude` and maps its observations.
    pub(super) async fn start(
        &self,
        request: LocalCompositionExecuteRequest,
        prelude: CellPrelude,
    ) -> Result<LocalCompositionStartedCell, LocalCompositionSessionLoss> {
        let tool_call_id = request.tool_call_id.clone();
        let started = self
            .session
            .execute(
                &request.source,
                prelude,
                request.yield_time_ms,
                request.start_admission.admit(),
            )
            .await
            .map_err(|error| match error {
                CellStartError::Refused(loss) => loss,
                CellStartError::Lost(message) => LocalCompositionSessionLoss::HostLost(message),
            })?;
        // Only a started cell's notifications name this call.
        *self
            .exec_call
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = tool_call_id;
        let initial = started.initial;
        Ok(LocalCompositionStartedCell {
            cell_id: started.cell.to_string(),
            initial_response: Box::pin(async move {
                initial
                    .await
                    .map(response)
                    .map_err(LocalCompositionSessionLoss::HostLost)
            }),
        })
    }

    /// Stops the running cell and joins the evaluator.
    pub(super) async fn stop(&self) -> Result<(), LocalCompositionSessionLoss> {
        self.session
            .stop()
            .await
            .map_err(LocalCompositionSessionLoss::HostLost)
    }
}

impl LocalCompositionSession for CellSessionAdapter {
    fn buffered(
        &self,
        cell_id: String,
    ) -> LocalCompositionFuture<'_, Option<LocalCompositionWaitOutcome>> {
        Box::pin(async move {
            Ok(self
                .core
                .session
                .try_take(&cell_id)
                .await
                .map(|outcome| match outcome {
                    WaitOutcome::Live(live) => LocalCompositionWaitOutcome::Live(response(live)),
                    WaitOutcome::Lost(loss) => LocalCompositionWaitOutcome::Lost(
                        LocalCompositionSessionLoss::HostLost(loss),
                    ),
                    WaitOutcome::Missing { error } => {
                        LocalCompositionWaitOutcome::Missing(LocalCompositionResponse::Result {
                            cell_id,
                            items: Vec::new(),
                            error,
                        })
                    }
                }))
        })
    }

    fn expedite(&self, cell_id: String) -> LocalCompositionSessionFuture<'_, ()> {
        Box::pin(async move {
            self.core
                .session
                .expedite(&cell_id)
                .await
                .map_err(LocalCompositionSessionLoss::HostLost)
        })
    }

    fn execute(
        &self,
        request: LocalCompositionExecuteRequest,
    ) -> LocalCompositionSessionFuture<'_, LocalCompositionStartedCell> {
        self.engine.start(&self.core, request)
    }

    fn wait(
        &self,
        request: LocalCompositionWaitRequest,
    ) -> LocalCompositionFuture<'_, LocalCompositionWaitOutcome> {
        Box::pin(async move {
            let window = self.engine.wait_window(request.yield_time_ms);
            Ok(
                match self.core.session.wait(&request.cell_id, window).await {
                    WaitOutcome::Live(live) => LocalCompositionWaitOutcome::Live(response(live)),
                    WaitOutcome::Missing { error } => {
                        LocalCompositionWaitOutcome::Missing(LocalCompositionResponse::Result {
                            cell_id: request.cell_id,
                            items: Vec::new(),
                            error,
                        })
                    }
                    WaitOutcome::Lost(loss) => LocalCompositionWaitOutcome::Lost(
                        LocalCompositionSessionLoss::HostLost(loss),
                    ),
                },
            )
        })
    }

    fn terminate(
        &self,
        cell_id: String,
    ) -> Pin<Box<dyn Future<Output = LocalCompositionTerminateResult> + Send + '_>> {
        self.engine.terminate(&self.core, cell_id)
    }

    fn shutdown(
        &self,
    ) -> Pin<Box<dyn Future<Output = LocalCompositionShutdownResult> + Send + '_>> {
        self.engine.shutdown(&self.core)
    }

    fn generation_lost(&self) -> bool {
        self.core.session.generation_lost()
    }
}

impl LocalCompositionEventReceiver for CellEventsAdapter {
    fn receive(&mut self) -> LocalCompositionSessionFuture<'_, Option<LocalCompositionEvent>> {
        Box::pin(async move {
            let event = self.events.receive().await;
            Ok(event.map(|event| match event {
                CellSessionEvent::NestedCall {
                    cell,
                    call,
                    name,
                    input,
                    responder,
                } => LocalCompositionEvent::NestedCall {
                    call: LocalCompositionNestedCall {
                        cell_id: cell.to_string(),
                        runtime_call_id: call.to_string(),
                        tool_name: name,
                        input: Some(input),
                    },
                    responder: Box::new(NestedAdapter(responder)),
                },
                CellSessionEvent::Notification {
                    cell,
                    text,
                    responder,
                } => LocalCompositionEvent::Notification {
                    notification: LocalCompositionNotification {
                        call_id: self
                            .exec_call
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone(),
                        cell_id: cell.to_string(),
                        text,
                    },
                    responder: Box::new(NotificationAdapter(std::sync::Mutex::new(Some(
                        responder,
                    )))),
                },
            }))
        })
    }
}

/// Reports the evaluator's own answer. A refusal names no pending request and
/// leaves the cell undisturbed. A non-delivery or non-observation proves the
/// result never reached the evaluator, so the cell cannot have acted on it
/// and nothing is unknown. Only a loss with the result already handed over
/// leaves acceptance undetermined.
pub(super) fn delivery(outcome: NestedDeliveryOutcome) -> LocalCompositionNestedDelivery {
    match outcome {
        NestedDeliveryOutcome::Accepted => LocalCompositionNestedDelivery::Accepted,
        NestedDeliveryOutcome::Refused(refusal) => LocalCompositionNestedDelivery::Refused(refusal),
        NestedDeliveryOutcome::NotDelivered(reason) => {
            LocalCompositionNestedDelivery::NotDelivered(reason)
        }
        NestedDeliveryOutcome::NotObserved(reason) => {
            LocalCompositionNestedDelivery::NotObserved(reason)
        }
        NestedDeliveryOutcome::Lost(_) => LocalCompositionNestedDelivery::HostLost,
    }
}

struct NestedAdapter(NestedResponder);

impl LocalCompositionNestedResponder for NestedAdapter {
    fn resolve(
        self: Box<Self>,
        value: serde_json::Value,
    ) -> LocalCompositionFuture<'static, LocalCompositionNestedDelivery> {
        Box::pin(async move { Ok(delivery(self.0.resolve(value).await)) })
    }

    fn reject(
        self: Box<Self>,
        reason: String,
    ) -> LocalCompositionFuture<'static, LocalCompositionNestedDelivery> {
        Box::pin(async move { Ok(delivery(self.0.reject(reason).await)) })
    }
}

struct NotificationAdapter(std::sync::Mutex<Option<NotificationResponder>>);

impl LocalCompositionNotificationResponder for NotificationAdapter {
    fn acknowledge(self: Box<Self>) -> bool {
        self.0
            .lock()
            .ok()
            .and_then(|mut responder| responder.take())
            .is_some_and(NotificationResponder::acknowledge)
    }

    fn reject(self: Box<Self>, _reason: String) -> bool {
        self.acknowledge()
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "persistent Python session regression")]
mod python_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn terminating_a_buffered_result_preserves_persistent_globals() {
        let client =
            Arc::new(CellClient::spawn(crate::codemode::Language::Python).expect("evaluator"));
        let engine = python::Python::new(None, Duration::from_secs(90));
        let (session, _events) = CellSession::new(client, engine.mode());
        let core = SessionCore {
            session,
            exec_call: Arc::new(std::sync::Mutex::new(String::new())),
        };
        let request = |source: &str| LocalCompositionExecuteRequest {
            start_admission: plakous_agent::internal::LocalCompositionStartAdmission::new(|| {
                Box::pin(async { Ok(()) })
            }),
            tool_call_id: "buffered".into(),
            enabled_tools: Vec::new(),
            source: source.into(),
            yield_time_ms: 30_000,
            max_output_tokens: 100,
        };
        let started = engine
            .start(&core, request("counter = 41\ncounter"))
            .await
            .expect("start");
        let id = started.cell_id;
        drop(started.initial_response);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !core.session.terminal_ready(1).await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("terminal buffered without observation");
        let terminal = engine.terminate(&core, id).await;
        assert!(
            matches!(terminal, LocalCompositionTerminateResult::Joined(LocalCompositionWaitOutcome::Live(LocalCompositionResponse::Result { error: None, ref items, .. })) if items.iter().any(|item| matches!(item, LocalCompositionContentItem::Text(text) if text == "41")))
        );
        assert!(!core.session.generation_lost());
        let next = engine
            .start(&core, request("counter + 1"))
            .await
            .expect("next cell")
            .initial_response
            .await
            .expect("result");
        assert!(
            matches!(next, LocalCompositionResponse::Result { error: None, ref items, .. } if items.iter().any(|item| matches!(item, LocalCompositionContentItem::Text(text) if text == "42")))
        );
        assert!(matches!(
            engine.shutdown(&core).await,
            LocalCompositionShutdownResult::Joined { .. }
        ));
    }
}
