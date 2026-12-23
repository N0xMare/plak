//! The Tree Durable Object binding: thin wasm-bindgen shim over
//! `plakd_core::tree::TreeActor<DoDatabase, CfTreePlatform>`.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use js_sys::{Function, Promise};
use plakd_core::home::DirectoryProjection;
use plakd_core::line::actor::{HostError, LocalFuture};
use plakd_core::runner::RunnerRoute;
use plakd_core::runner::channel::RunnerConfig;
use plakd_core::tree::{
    AttachOutcome, DeliverOutcome, ForgetReply, TreeActor, TreeAdmission, TreeCoordinator,
    TreePlatform, VcsHost,
};
use plakd_core::{Delivery, Envelope, Stream};
use plakous::runtime::{WasmRuntime, WasmUtcClock};
use wasm_bindgen::JsValue;
use wasm_bindgen::prelude::{JsError, wasm_bindgen};
use wasm_bindgen_futures::{JsFuture, future_to_promise};

use crate::database::DoDatabase;

#[wasm_bindgen]
extern "C" {
    /// The Tree class's platform callbacks.
    pub type TreePlatformJs;

    #[wasm_bindgen(method, catch, js_name = pairedRunners)]
    fn paired_runners(this: &TreePlatformJs) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = deliverToLine)]
    fn deliver_to_line(
        this: &TreePlatformJs,
        line: &str,
        stream: &str,
        batch: &str,
        ack: f64,
    ) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = projectDirectory)]
    fn project_directory(
        this: &TreePlatformJs,
        projection: &str,
        closed_lines: &str,
    ) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = closableForDelete)]
    fn closable_for_delete(this: &TreePlatformJs, line: &str) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = forgetLine)]
    fn forget_line(this: &TreePlatformJs, line: &str) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = getAlarm)]
    fn get_alarm(this: &TreePlatformJs) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = setAlarm)]
    fn set_alarm(this: &TreePlatformJs, at: Option<f64>) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch, js_name = eraseStorage)]
    fn erase_storage(this: &TreePlatformJs) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, js_name = waitUntil)]
    fn wait_until(this: &TreePlatformJs, promise: Promise);

    #[wasm_bindgen(method)]
    fn report(this: &TreePlatformJs, message: &str);
}

struct CfTreePlatform {
    js: TreePlatformJs,
    runners: RunnerConfig,
}

impl TreePlatform<DoDatabase> for CfTreePlatform {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a millisecond timestamp fits i64"
    )]
    fn now_ms(&self) -> i64 {
        js_sys::Date::now() as i64
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "bounded millisecond backoff jitter fits u64 and f64"
    )]
    fn jitter_ms(&self, base_ms: u64) -> u64 {
        (js_sys::Math::random() * (base_ms as f64)).floor() as u64
    }

    fn paired_runners(&self) -> LocalFuture<'_, Option<BTreeMap<String, String>>> {
        Box::pin(async move {
            let promise = self.js.paired_runners().ok()?;
            let value = JsFuture::from(promise).await.ok()?;
            let text = value.as_string()?;
            serde_json::from_str(&text).ok().flatten()
        })
    }

    fn deliver_to_line<'a>(
        &'a self,
        line: &'a str,
        stream: &'a Stream,
        batch: &'a [Envelope],
        ack: i64,
    ) -> LocalFuture<'a, Result<Option<Delivery>, HostError>> {
        Box::pin(async move {
            let stream_json = serde_json::to_string(stream)?;
            let batch_json = serde_json::to_string(batch)?;
            #[expect(
                clippy::cast_precision_loss,
                reason = "JavaScript numbers carry these integers exactly below 2^53"
            )]
            let promise = self
                .js
                .deliver_to_line(line, &stream_json, &batch_json, ack as f64)
                .map_err(|e| js_host_error(&e))?;
            let value = JsFuture::from(promise)
                .await
                .map_err(|e| js_host_error(&e))?;
            let Some(text) = value.as_string() else {
                return Ok(None);
            };
            Ok(Some(serde_json::from_str(&text)?))
        })
    }

    fn project_directory<'a>(
        &'a self,
        projection: &'a DirectoryProjection,
        closed_lines: &'a [String],
    ) -> LocalFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            let projection_json = serde_json::to_string(projection)?;
            let closed_json = serde_json::to_string(closed_lines)?;
            let promise = self
                .js
                .project_directory(&projection_json, &closed_json)
                .map_err(|e| js_host_error(&e))?;
            let value = JsFuture::from(promise)
                .await
                .map_err(|e| js_host_error(&e))?;
            Ok(value.as_bool() == Some(true))
        })
    }

    fn closable_for_delete<'a>(
        &'a self,
        line: &'a str,
    ) -> LocalFuture<'a, Result<Option<Vec<String>>, HostError>> {
        Box::pin(async move {
            let promise = self
                .js
                .closable_for_delete(line)
                .map_err(|e| js_host_error(&e))?;
            let value = JsFuture::from(promise)
                .await
                .map_err(|e| js_host_error(&e))?;
            let Some(text) = value.as_string() else {
                return Ok(None);
            };
            Ok(Some(serde_json::from_str(&text)?))
        })
    }

    fn forget_line<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<bool, HostError>> {
        Box::pin(async move {
            let promise = self.js.forget_line(line).map_err(|e| js_host_error(&e))?;
            let value = JsFuture::from(promise)
                .await
                .map_err(|e| js_host_error(&e))?;
            Ok(value.as_bool() == Some(true))
        })
    }

    fn get_alarm(&self) -> LocalFuture<'_, Result<Option<i64>, HostError>> {
        Box::pin(async move {
            let promise = self.js.get_alarm().map_err(|e| js_host_error(&e))?;
            let value = JsFuture::from(promise)
                .await
                .map_err(|e| js_host_error(&e))?;
            if value.is_null() || value.is_undefined() {
                return Ok(None);
            }
            #[expect(
                clippy::cast_possible_truncation,
                reason = "a millisecond timestamp fits i64"
            )]
            Ok(value.as_f64().map(|ms| ms as i64))
        })
    }

    fn set_alarm(&self, at_ms: Option<i64>) -> LocalFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            #[expect(
                clippy::cast_precision_loss,
                reason = "JavaScript numbers carry these integers exactly below 2^53"
            )]
            let promise = self
                .js
                .set_alarm(at_ms.map(|ms| ms as f64))
                .map_err(|e| js_host_error(&e))?;
            JsFuture::from(promise)
                .await
                .map_err(|e| js_host_error(&e))?;
            Ok(())
        })
    }

    fn erase_storage(&self) -> LocalFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let promise = self.js.erase_storage().map_err(|e| js_host_error(&e))?;
            JsFuture::from(promise)
                .await
                .map_err(|e| js_host_error(&e))?;
            Ok(())
        })
    }

    fn run_vcs<'a>(
        &'a self,
        coordinator: &'a TreeCoordinator<DoDatabase>,
    ) -> LocalFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let host = RelayVcs {
                runners: &self.runners,
                opener: &self.js,
                instance: format!(
                    "tree:{}:{}",
                    coordinator.tree_id(),
                    coordinator.generation()
                ),
            };
            plakous::runtime::scope(
                WasmRuntime::new(),
                Arc::new(WasmUtcClock),
                coordinator.run_vcs(&host),
            )
            .await
            .map_err(|error| -> HostError { Box::new(error) })
        })
    }

    fn spawn(&self, work: LocalFuture<'static, ()>) {
        let promise = future_to_promise(async move {
            work.await;
            Ok(JsValue::UNDEFINED)
        });
        self.js.wait_until(promise);
    }

    fn report(&self, message: &str) {
        self.js.report(message);
    }
}

/// The tree's runner routes over the deployment's relay.
struct RelayVcs<'a> {
    runners: &'a RunnerConfig,
    opener: &'a JsValue,
    instance: String,
}

impl VcsHost for RelayVcs<'_> {
    fn route(&self, name: &str) -> Option<RunnerRoute> {
        self.runners.route(
            crate::runner::opener(self.opener),
            crate::runner::version(),
            name,
        )
    }

    fn instance(&self) -> String {
        self.instance.clone()
    }

    fn now_ms(&self) -> i64 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a millisecond timestamp fits i64"
        )]
        let now = js_sys::Date::now() as i64;
        now
    }
}

#[wasm_bindgen]
pub struct TreeBinding(Rc<TreeActor<DoDatabase, CfTreePlatform>>);

#[wasm_bindgen]
impl TreeBinding {
    #[wasm_bindgen(constructor)]
    pub fn open(
        host: &Function,
        platform: TreePlatformJs,
        id: &str,
        home: &str,
        edge_key: &str,
        runners: &str,
    ) -> Result<Self, JsError> {
        let cf_platform = CfTreePlatform {
            js: platform,
            runners: RunnerConfig::parse(home, edge_key, runners),
        };
        let actor = TreeActor::open(
            id.to_owned(),
            || {
                DoDatabase::new(host.clone()).map_err(|error| {
                    plakd_core::tree::TreeStoreError::unavailable(error.to_string())
                })
            },
            cf_platform,
        )?;
        Ok(Self(Rc::new(actor)))
    }

    pub async fn init(&self) {
        let actor = Rc::clone(&self.0);
        actor.init().await;
    }

    pub fn admission(&self) -> AdmissionReply {
        match self.0.admission() {
            TreeAdmission::Admitted {
                revision,
                generation,
            } => AdmissionReply {
                kind: "admitted",
                revision: Some(revision),
                generation: Some(generation),
                supported_revision: None,
                refusal: None,
            },
            TreeAdmission::RetryLater {
                revision,
                supported_revision,
            } => AdmissionReply {
                kind: "retry_later",
                revision: Some(revision),
                generation: None,
                supported_revision: Some(supported_revision),
                refusal: None,
            },
            TreeAdmission::Refused { revision, reason } => AdmissionReply {
                kind: "refused",
                revision: Some(revision),
                generation: None,
                supported_revision: None,
                refusal: Some(reason),
            },
            TreeAdmission::Forgotten => AdmissionReply {
                kind: "forgotten",
                revision: None,
                generation: None,
                supported_revision: None,
                refusal: None,
            },
        }
    }

    #[expect(clippy::unused_self, reason = "the worker holds only the binding")]
    pub fn refused_deliveries(&self, batch: &str) -> Result<String, JsError> {
        let batch: Vec<Envelope> = decode(batch)?;
        encode(TreeActor::<DoDatabase, CfTreePlatform>::refused_deliveries(
            &batch,
        ))
    }

    pub async fn prepare_deliver(&self) {
        let actor = Rc::clone(&self.0);
        actor.prepare_deliver().await;
    }

    /// Commits `batch` inside the DO concurrency barrier, owes/spawns
    /// directory publication, and schedules the alarm. Returns `None` when
    /// the caller should `retry_later`.
    pub async fn deliver(
        &self,
        stream: String,
        batch: String,
        ack: i64,
    ) -> Result<Option<String>, JsError> {
        let actor = Rc::clone(&self.0);
        let stream: Stream = decode(&stream)?;
        let batch: Vec<Envelope> = decode(&batch)?;
        match actor.deliver_serialized(&stream, &batch, ack).await? {
            DeliverOutcome::Replies(replies) => Ok(Some(encode(replies)?)),
            DeliverOutcome::RetryLater => Ok(None),
        }
    }

    pub fn attach(&self, node: &str, cursor: Option<u64>) -> Result<Option<String>, JsError> {
        match self.0.attach(node, cursor)? {
            AttachOutcome::RetryLater => Ok(None),
            AttachOutcome::Frame(frame) => Ok(Some(encode(frame)?)),
        }
    }

    pub fn directory(&self) -> Result<String, JsError> {
        encode(self.0.directory()?)
    }

    pub fn wire_attach(&self, node: &str, read: &str) -> Result<String, JsError> {
        encode(self.0.wire_attach(node, &decode(read)?)?)
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "wasm_bindgen passes exported arguments by value"
    )]
    pub fn call_target(&self, agent: Option<String>, call_id: &str) -> Result<String, JsError> {
        encode(self.0.call_target(agent.as_deref(), call_id)?)
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "wasm_bindgen passes exported arguments by value"
    )]
    pub fn process_targets(&self, node: Option<String>) -> Result<String, JsError> {
        encode(self.0.process_targets(node.as_deref())?)
    }

    pub fn wire_agent(&self, agent: &str, read: &str) -> Result<String, JsError> {
        encode(self.0.wire_agent(agent, &decode(read)?)?)
    }

    pub async fn topology(&self) -> Result<String, JsError> {
        let actor = Rc::clone(&self.0);
        encode(actor.topology().await?)
    }

    pub fn root_turn(&self) -> Result<Option<String>, JsError> {
        Ok(self.0.root_turn()?)
    }

    pub fn fork_source(&self) -> Result<String, JsError> {
        encode(self.0.fork_source()?)
    }

    pub fn root_line(&self) -> Result<Option<String>, JsError> {
        Ok(self.0.root_line()?)
    }

    pub async fn close_for_delete(&self) -> Result<bool, JsError> {
        let actor = Rc::clone(&self.0);
        Ok(actor.close_for_delete().await?)
    }

    pub async fn forget(&self) -> Result<ForgetBindingReply, JsError> {
        let actor = Rc::clone(&self.0);
        Ok(match actor.forget().await? {
            ForgetReply::Forgetting => ForgetBindingReply {
                kind: "forgetting",
                revision: None,
                supported_revision: None,
            },
            ForgetReply::Forgotten => ForgetBindingReply {
                kind: "forgotten",
                revision: None,
                supported_revision: None,
            },
            ForgetReply::RetryLater {
                revision,
                supported_revision,
            } => ForgetBindingReply {
                kind: "retry_later",
                revision: Some(revision),
                supported_revision: Some(supported_revision),
            },
        })
    }

    pub fn has_line(&self, source: &str) -> Result<bool, JsError> {
        Ok(self.0.has_line(source)?)
    }

    pub async fn alarm(&self) -> Result<(), JsError> {
        let actor = Rc::clone(&self.0);
        actor.alarm().await?;
        Ok(())
    }
}

fn js_host_error(value: &JsValue) -> HostError {
    let message = js_sys::Reflect::get(value, &JsValue::from_str("message"))
        .ok()
        .and_then(|v| v.as_string())
        .or_else(|| value.as_string())
        .unwrap_or_else(|| format!("{value:?}"));
    Box::new(std::io::Error::other(message))
}

fn decode<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, JsError> {
    serde_json::from_str(json).map_err(Into::into)
}

fn encode<T: serde::Serialize>(value: T) -> Result<String, JsError> {
    serde_json::to_string(&value).map_err(Into::into)
}

/// Result of the core admission transaction. JavaScript maps it to an RPC reply.
#[wasm_bindgen]
pub struct AdmissionReply {
    kind: &'static str,
    #[wasm_bindgen(readonly)]
    pub revision: Option<u64>,
    #[wasm_bindgen(readonly)]
    pub generation: Option<u64>,
    #[wasm_bindgen(readonly)]
    pub supported_revision: Option<u64>,
    refusal: Option<String>,
}

#[wasm_bindgen]
impl AdmissionReply {
    #[wasm_bindgen(getter)]
    pub fn kind(&self) -> String {
        self.kind.to_owned()
    }

    /// Why this build refused the tree's store for good. The session must
    /// be deleted.
    #[wasm_bindgen(getter)]
    pub fn refusal(&self) -> Option<String> {
        self.refusal.clone()
    }
}

/// Result of [`TreeBinding::forget`].
#[wasm_bindgen]
pub struct ForgetBindingReply {
    kind: &'static str,
    #[wasm_bindgen(readonly)]
    pub revision: Option<u64>,
    #[wasm_bindgen(readonly)]
    pub supported_revision: Option<u64>,
}

#[wasm_bindgen]
impl ForgetBindingReply {
    #[wasm_bindgen(getter)]
    pub fn kind(&self) -> String {
        self.kind.to_owned()
    }
}
