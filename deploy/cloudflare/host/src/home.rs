//! Durable Object ports for the portable Home actor.
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use base64::Engine as _;
use js_sys::{Array, Function, JSON, Promise};
use plakd_core::home::socket::{
    HomeBinding, HomeHost, NodeRequest, Opened, ProcessStop, principal_tag,
};
use plakd_core::home::{
    HomeActor, HomePlatform, HomeResponse, IngressIdentity, ProcessTarget, RunnerRelayStatus,
    SharedCatalogs, StagedImageInput, StopAnswer, process_groups, publication, stop_each_line,
};
use plakd_core::line::actor::LocalFuture;
use plakd_core::runner::channel::{RelayLegOpener, RunnerConfig};
use plakd_core::sql::Error as SqlError;
use plakd_core::{Delivery, Envelope, Error, Result};
use plakous::runner::protocol::VersionTriple;
use plakous::runtime::HttpTransport;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wasm_bindgen::JsValue;
use wasm_bindgen::prelude::{JsError, wasm_bindgen};
use wasm_bindgen_futures::{JsFuture, future_to_promise};

use crate::database::DoDatabase;
use crate::gateway::ReadTransport;

type JsResult<T> = std::result::Result<T, JsError>;
type JsCall<T> = std::result::Result<T, JsValue>;
#[wasm_bindgen]
extern "C" {
    /// The Home class's socket callbacks.
    pub type Ports;
    /// The connection saved on `socket`, as JSON text, or none.
    #[wasm_bindgen(method, catch)]
    fn attachment(this: &Ports, socket: &JsValue) -> JsCall<Option<String>>;
    #[wasm_bindgen(method, catch)]
    fn save(this: &Ports, socket: &JsValue, connection: &str) -> JsCall<()>;
    /// The bytes `socket` buffers, or none when it is not open.
    #[wasm_bindgen(method, catch)]
    fn buffered(this: &Ports, socket: &JsValue) -> JsCall<Option<f64>>;
    #[wasm_bindgen(method, catch)]
    fn send(this: &Ports, socket: &JsValue, frames: Array) -> JsCall<()>;
    #[wasm_bindgen(method, catch)]
    fn close(this: &Ports, socket: &JsValue, code: u16, reason: &str) -> JsCall<()>;
    /// Accepts the upgrade's socket under `tag`; the upgrade is answered
    /// with its peer.
    #[wasm_bindgen(method, catch)]
    fn accept(this: &Ports, tag: &str) -> JsCall<JsValue>;
    #[wasm_bindgen(method, js_name = randomId)]
    fn random_id(this: &Ports) -> String;
    /// Keeps the object running until `work` settles.
    #[wasm_bindgen(method)]
    fn keep(this: &Ports, work: Promise);
    #[wasm_bindgen(method)]
    fn sleep(this: &Ports, ms: u32) -> Promise;
    /// The object's open sockets.
    #[wasm_bindgen(method, catch)]
    fn sockets(this: &Ports) -> JsCall<Array>;
    /// Has the object's alarm run by `at`, Unix milliseconds.
    #[wasm_bindgen(method)]
    fn arm(this: &Ports, at: f64) -> Promise;
    /// What `method` of the object `name` in `binding` answered for `args`:
    /// text as it is, null, or anything else as JSON text.
    #[wasm_bindgen(method)]
    fn call(this: &Ports, binding: &str, name: &str, method: &str, args: Array) -> Promise;
    #[wasm_bindgen(method)]
    fn write(this: &Ports, at: JsValue) -> Promise;
    #[wasm_bindgen(method)]
    fn revoke(this: &Ports, tag: &str);
    #[wasm_bindgen(method)]
    fn presence(this: &Ports, name: &str, machine: &str) -> Promise;
    #[wasm_bindgen(method)]
    fn jitter(this: &Ports, base: u32) -> u32;
    #[wasm_bindgen(method, getter)]
    fn gateway(this: &Ports) -> JsValue;
}

#[derive(Deserialize)]
struct Deployment {
    owner: String,
    binary: String,
    preview: bool,
    relay: bool,
    home: String,
    edge: String,
    gateway: String,
}

struct SocketHost {
    database: DoDatabase,
    platform: Ports,
    deployment: Deployment,
    transport: ReadTransport,
    runners: Option<Arc<RunnerConfig>>,
}
impl HomeHost for SocketHost {
    type Database = DoDatabase;
    type Socket = JsValue;

    fn database(&self) -> &DoDatabase {
        &self.database
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "JavaScript wall time is an integer below 2^53"
    )]
    fn now_ms(&self) -> i64 {
        js_sys::Date::now() as i64
    }

    fn attachment(&self, socket: &JsValue) -> Result<Option<String>> {
        self.platform
            .attachment(socket)
            .map_err(|_| Error::Protocol("a socket's connection could not be read"))
    }

    fn save(&self, socket: &JsValue, connection: &str) -> Result<()> {
        self.platform
            .save(socket, connection)
            .map_err(|_| Error::Protocol("a socket's connection could not be saved"))
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a socket buffer is a non-negative integer below 2^53"
    )]
    fn buffered(&self, socket: &JsValue) -> Result<Option<u64>> {
        let bytes = self
            .platform
            .buffered(socket)
            .map_err(|_| Error::Protocol("a socket's buffer could not be read"))?;
        Ok(bytes.map(|bytes| bytes as u64))
    }

    fn send(&self, socket: &JsValue, frames: &[String]) -> Result<()> {
        let array = Array::new_with_length(u32::try_from(frames.len()).unwrap_or(u32::MAX));
        for (at, frame) in (0..).zip(frames) {
            array.set(at, JsValue::from_str(frame));
        }
        self.platform
            .send(socket, array)
            .map_err(|_| Error::Protocol("a socket's frames could not be sent"))
    }

    fn close(&self, socket: &JsValue, code: u16, reason: &str) -> Result<()> {
        self.platform
            .close(socket, code, reason)
            .map_err(|_| Error::Protocol("a socket could not be closed"))
    }

    fn accept(&self, tag: &str) -> Result<JsValue> {
        self.platform
            .accept(tag)
            .map_err(|_| Error::Protocol("a socket could not be accepted"))
    }

    fn random_id(&self) -> String {
        self.platform.random_id()
    }

    fn spawn(&self, task: LocalFuture<'static, ()>) {
        self.platform.keep(future_to_promise(async move {
            task.await;
            Ok(JsValue::UNDEFINED)
        }));
    }

    fn edit_queue<'a>(
        &'a self,
        line: &'a str,
        edit: &'a plakd_core::line::QueueEdit,
    ) -> LocalFuture<'a, Result<Option<bool>>> {
        #[derive(serde::Deserialize)]
        struct Edited {
            kind: String,
            #[serde(default)]
            applied: bool,
        }
        Box::pin(async move {
            let edit = JSON::parse(&serde_json::to_string(edit)?)
                .map_err(|_| Error::Protocol("a queue edit could not be sent"))?;
            let edited = self.call("LINE", line, "editQueue", &[edit]).await?;
            let edited: Edited = serde_json::from_str(&edited.unwrap_or_default())?;
            Ok((edited.kind == "edited").then_some(edited.applied))
        })
    }

    fn sleep(&self, ms: u32) -> LocalFuture<'_, ()> {
        let promise = self.platform.sleep(ms);
        Box::pin(async move {
            let _ = JsFuture::from(promise).await;
        })
    }

    fn topology<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(self.call("TREE", &format!("tree:{tree}"), "topology", &[]))
    }

    fn wire_agent<'a>(
        &'a self,
        tree: &'a str,
        agent: &'a str,
        read: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        let args = [agent.into(), read.into()];
        Box::pin(self.call("TREE", &format!("tree:{tree}"), "wireAgent", &args))
    }

    fn queue<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(self.call("LINE", line, "queue", &[]))
    }

    fn sockets(&self) -> Result<Vec<JsValue>> {
        let sockets = self
            .platform
            .sockets()
            .map_err(|_| Error::Protocol("the object's sockets could not be read"))?;
        Ok(sockets.iter().collect())
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "an alarm deadline in Unix milliseconds is below 2^53"
    )]
    fn arm(&self, at_ms: i64) -> LocalFuture<'_, Result<()>> {
        let armed = JsFuture::from(self.platform.arm(at_ms as f64));
        Box::pin(async move {
            armed
                .await
                .map(drop)
                .map_err(|_| Error::Protocol("the alarm could not be set"))
        })
    }

    fn wire_attach<'a>(
        &'a self,
        tree: &'a str,
        agent: &'a str,
        read: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        let args = [agent.into(), read.into()];
        Box::pin(self.call("TREE", &format!("tree:{tree}"), "wireAttach", &args))
    }

    fn call_target<'a>(
        &'a self,
        tree: &'a str,
        agent: Option<&'a str>,
        call: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        let args = [agent.map_or(JsValue::NULL, JsValue::from), call.into()];
        Box::pin(self.call("TREE", &format!("tree:{tree}"), "callTarget", &args))
    }

    fn call_detail<'a>(
        &'a self,
        line: &'a str,
        call: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(self.call("LINE", line, "callDetail", &[call.into()]))
    }

    fn fork_source<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(self.call("TREE", &format!("tree:{tree}"), "forkSource", &[]))
    }

    fn export_history<'a>(
        &'a self,
        line: &'a str,
        head: &'a str,
    ) -> LocalFuture<'a, Result<String>> {
        let exported = self.call("LINE", line, "exportHistory", &[head.into()]);
        Box::pin(async move {
            exported
                .await?
                .ok_or(Error::Protocol("a line exported nothing"))
        })
    }

    fn compact<'a>(
        &'a self,
        line: &'a str,
        operation: &'a str,
    ) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(self.call("LINE", line, "compact", &[operation.into()]))
    }

    fn close_for_delete<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<bool>> {
        let closed = self.call("TREE", &format!("tree:{tree}"), "closeForDelete", &[]);
        Box::pin(async move { Ok(closed.await?.as_deref() == Some("true")) })
    }

    fn root_line<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(self.call("TREE", &format!("tree:{tree}"), "rootLine", &[]))
    }

    fn deliver_now<'a>(&'a self, line: &'a str) -> LocalFuture<'a, Result<bool>> {
        #[derive(serde::Deserialize)]
        struct Delivered {
            #[serde(default)]
            idle: bool,
        }
        let delivered = self.call("LINE", line, "deliverNow", &[]);
        Box::pin(async move {
            let delivered = delivered.await?.unwrap_or_default();
            Ok(serde_json::from_str::<Delivered>(&delivered).is_ok_and(|delivered| delivered.idle))
        })
    }

    fn forget<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(self.call("TREE", &format!("tree:{tree}"), "forget", &[]))
    }

    fn root_turn<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<Option<String>>> {
        Box::pin(self.call("TREE", &format!("tree:{tree}"), "rootTurn", &[]))
    }
}

impl SocketHost {
    /// Calls `method` of the object `name` in `binding` with `args`.
    fn call(
        &self,
        binding: &str,
        name: &str,
        method: &str,
        args: &[JsValue],
    ) -> impl Future<Output = Result<Option<String>>> + use<> {
        let promise = self
            .platform
            .call(binding, name, method, args.iter().collect());
        async move {
            Ok(JsFuture::from(promise)
                .await
                .map_err(|_| Error::Protocol("an object call failed"))?
                .as_string())
        }
    }
}

impl HomePlatform for SocketHost {
    fn owner_principal(&self) -> &str {
        &self.deployment.owner
    }
    fn binary_id(&self) -> &str {
        &self.deployment.binary
    }
    fn test_hooks_enabled(&self) -> bool {
        self.deployment.preview
    }
    fn jitter_ms(&self, base: u32) -> u32 {
        self.platform.jitter(base)
    }
    fn close_principal_sockets(&self, principal: &str) {
        self.platform.revoke(&principal_tag(principal));
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "Unix milliseconds stay below 2^53"
    )]
    fn write_alarm(&self, at: Option<i64>) -> LocalFuture<'_, Result<()>> {
        let write = self
            .platform
            .write(at.map_or(JsValue::NULL, |ms| JsValue::from_f64(ms as f64)));
        Box::pin(async move {
            JsFuture::from(write)
                .await
                .map(drop)
                .map_err(|_| Error::Protocol("alarm publication failed"))
        })
    }
    fn gateway_transport(&self) -> Option<(&dyn HttpTransport, &str)> {
        (!self.deployment.gateway.is_empty()).then_some((&self.transport, &self.deployment.gateway))
    }
    fn runner_config(&self) -> Option<Arc<RunnerConfig>> {
        self.runners.clone()
    }
    fn runner_opener(&self) -> Option<Rc<dyn RelayLegOpener>> {
        self.deployment
            .relay
            .then(|| crate::runner::opener(self.platform.as_ref()))
    }
    fn runner_version(&self) -> VersionTriple {
        crate::runner::version()
    }
    fn pairing_endpoint(&self) -> Option<(&str, &str)> {
        let d = &self.deployment;
        (!d.home.is_empty() && !d.edge.is_empty()).then_some((&d.home, &d.edge))
    }
    fn runner_presence_query<'a>(
        &'a self,
        name: &'a str,
        machine: &'a str,
    ) -> LocalFuture<'a, Option<RunnerRelayStatus>> {
        let probe = self.platform.presence(name, machine);
        Box::pin(
            async move { RunnerRelayStatus::read(&JsFuture::from(probe).await.ok()?.as_string()?) },
        )
    }
    fn tree_has_line(&self, tree: &str, line: &str) -> LocalFuture<'static, bool> {
        let checked = self.call("TREE", tree, "hasLine", &[line.into()]);
        Box::pin(async move { matches!(checked.await,Ok(Some(value)) if value == "true") })
    }
    fn tree_process_targets<'a>(
        &'a self,
        tree: &'a str,
        node: Option<&'a str>,
    ) -> LocalFuture<'a, Result<Vec<ProcessTarget>>> {
        let call = self.call(
            "TREE",
            &format!("tree:{tree}"),
            "processTargets",
            &[node.map_or(JsValue::NULL, JsValue::from)],
        );
        Box::pin(async move { Ok(serde_json::from_str(&call.await?.unwrap_or_default())?) })
    }
    fn line_stop_processes<'a>(
        &'a self,
        line: &'a str,
        id: Option<&'a str>,
        interrupt: bool,
    ) -> LocalFuture<'a, StopAnswer> {
        Box::pin(async move {
            let Ok(arg) = JSON::parse(&json!({"id":id,"interrupt":interrupt}).to_string()) else {
                return StopAnswer::Unknown;
            };
            let result = self
                .call("LINE", &format!("line:{line}"), "stopProcesses", &[arg])
                .await;
            result
                .ok()
                .flatten()
                .and_then(|s| serde_json::from_str::<StopReply>(&s).ok())
                .map_or(StopAnswer::Unknown, |r| r.kind)
        })
    }
    fn deliver_to_tree<'a>(
        &'a self,
        frame: &'a Envelope,
        ack: i64,
    ) -> LocalFuture<'a, Result<Delivery>> {
        Box::pin(async move {
            let args = JSON::parse(&json!([frame.stream, [frame], ack]).to_string())
                .map_err(|_| Error::Protocol("invalid delivery"))?;
            let text = self
                .call(
                    "TREE",
                    &frame.stream.dst,
                    "deliver",
                    &Array::from(&args).to_vec(),
                )
                .await?
                .unwrap_or_default();
            let mut value: Value = serde_json::from_str(&text)?;
            if let Some(arr) = value.as_array_mut() {
                value = arr.first_mut().map_or(Value::Null, Value::take);
            }
            if value["body"]["settlement"]["kind"] == "applied"
                && value["body"]["settlement"].get("body").is_none()
            {
                value["body"]["settlement"]["body"] = Value::Null;
            }
            Ok(serde_json::from_value(value)?)
        })
    }
}

#[derive(Deserialize)]
struct StopReply {
    kind: StopAnswer,
}

#[wasm_bindgen]
pub struct HomeActivation(std::result::Result<Rc<HomeActor<SocketHost>>, (u64, u64)>);

impl HomeActivation {
    fn actor(&self) -> Result<&HomeActor<SocketHost>> {
        self.0
            .as_deref()
            .map_err(|_| Error::Protocol("home is not admitted"))
    }
}

#[wasm_bindgen]
impl HomeActivation {
    #[wasm_bindgen(constructor)]
    pub fn new(host: Function, platform: Ports, config: &str, routes: &str) -> JsResult<Self> {
        let deployment: Deployment = serde_json::from_str(config)?;
        let runners = Some(Arc::new(RunnerConfig::parse(
            &deployment.home,
            &deployment.edge,
            routes,
        )));
        let transport = ReadTransport(platform.gateway());
        let host = SocketHost {
            database: DoDatabase::new(host)?,
            platform,
            deployment,
            transport,
            runners,
        };
        Ok(Self(match HomeActor::admit(host) {
            Ok(actor) => Ok(actor),
            Err(Error::Sql(SqlError::NewerRevision { stored, readable })) => {
                Err((stored, readable))
            }
            Err(e) => return Err(e.into()),
        }))
    }

    pub fn admission(&self) -> JsResult<String> {
        encode(&match &self.0 {
            Ok(actor) => {
                let home = actor.admitted();
                json!({"kind":"admitted","revision":home.schema_revision().to_string(),"generation":home.generation().to_string(),"homeId":home.id()})
            }
            Err((stored, readable)) => {
                json!({"kind":"retry_later","revision":stored.to_string(),"supportedRevision":readable.to_string()})
            }
        })
    }
    pub async fn start(&self) -> JsResult<()> {
        self.actor()?.recheck_sockets()?;
        self.publish_alarm().await
    }
    pub async fn publish_alarm(&self) -> JsResult<()> {
        Ok(self.actor()?.publish_alarm().await?)
    }
    pub async fn alarm(&self) -> JsResult<()> {
        Ok(self.actor()?.alarm().await?)
    }
    /// An upgrade ticket for the verified `identity` (JSON): `refused`,
    /// `retry_later`, or `upgrade` with its ticket, as JSON.
    pub fn open(&self, identity: &str) -> JsResult<String> {
        encode(&match self.actor()?.open(identity)? {
            Opened::Refused => json!({"kind": "refused"}),
            Opened::RetryLater => json!({"kind": "retry_later"}),
            Opened::Upgrade(ticket) => json!({"kind": "upgrade", "ticket": ticket}),
        })
    }

    /// The HTTP status answering the upgrade request of `path`, `method`
    /// and `upgrade` header; on 101 the socket was accepted.
    pub async fn upgrade(
        &self,
        path: String,
        method: String,
        upgrade: Option<String>,
    ) -> JsResult<u16> {
        let sockets = self.actor()?;
        Ok(sockets
            .upgrade(&path, &method, upgrade.as_deref())
            .await?
            .status())
    }

    /// Queues one `message` from `socket` and answers the queue in order.
    pub async fn message(&self, socket: JsValue, message: JsValue) -> JsResult<()> {
        let sockets = self.actor()?;
        sockets.message(&socket, message.as_string()).await;
        Ok(())
    }

    /// The model request wait of `line` of `tree` (JSON), or `null`.
    pub fn live_wait(&self, tree: &str, line: &str) -> JsResult<String> {
        Ok(self.actor()?.live_wait(tree, line))
    }
    /// Drops what a closed `socket` was uploading.
    pub fn closed(&self, socket: &JsValue) -> JsResult<()> {
        Ok(self.actor()?.closed(socket)?)
    }
    pub fn authorizes(&self, identity: &str, admin: bool) -> JsResult<bool> {
        Ok(self
            .actor()?
            .authorizes(&serde_json::from_str(identity)?, admin)?)
    }
    pub async fn http(
        &self,
        admin: bool,
        identity: String,
        operation: String,
        body: Option<String>,
    ) -> JsResult<Array> {
        let identity = serde_json::from_str(&identity)?;
        let operation = serde_json::from_str(&operation)?;
        let actor = self.actor()?;
        let reply = if admin {
            actor.admin(&identity, &operation, body).await?
        } else {
            actor
                .browser(&identity, &operation, body.as_deref())
                .await?
        };
        let body = match &reply {
            HomeResponse::Http {
                body: Some(text), ..
            } => JsValue::from_str(text),
            _ => JsValue::NULL,
        };
        Ok(Array::of2(&encode(&reply)?.into(), &body))
    }
    pub fn staged_export(&self, line: &str, head: &str, digest: &str) -> JsResult<Option<String>> {
        Ok(self.actor()?.staged_export(line, head, digest)?)
    }
    pub async fn release_import(&self, tree: String) -> JsResult<()> {
        Ok(self.actor()?.release_import(&tree).await?)
    }
    pub fn project_directory(&self, frame: &str, closed: &str) -> JsResult<String> {
        encode(&self.actor()?.project_directory(
            &serde_json::from_str(frame)?,
            &serde_json::from_str::<Vec<String>>(closed)?,
        )?)
    }
    pub async fn project_deltas(&self, frame: String) -> JsResult<String> {
        Ok(self
            .actor()?
            .project_deltas(&serde_json::from_str(&frame)?)
            .await?
            .into())
    }
    pub fn project_queue(&self, frame: &str) -> JsResult<String> {
        Ok(self
            .actor()?
            .project_queue(&serde_json::from_str(frame)?)?
            .into())
    }
    pub fn close_live_stream(&self, tree: &str, line: &str) -> JsResult<()> {
        self.actor()?.close_live_stream(tree, Some(line));
        Ok(())
    }
    pub fn live_deltas(
        &self,
        identity: &str,
        tree: &str,
        line: &str,
        after: Option<u64>,
    ) -> JsResult<String> {
        if !self.authorizes(identity, false)? {
            return Ok(r#"{"kind":"refused"}"#.into());
        }
        Ok(self.actor()?.live_deltas(tree, line, after))
    }
    pub fn record_usage(&self, event: &str) -> JsResult<bool> {
        Ok(self.actor()?.record_usage(event)?)
    }
    pub fn index_history(&self, batch: &str) -> JsResult<usize> {
        Ok(self.actor()?.index_history(batch)?)
    }
    pub async fn history_tool(&self, call: String) -> JsResult<String> {
        Ok(self.actor()?.line_tool(&call).await?)
    }
    pub fn catalog(&self, kind: &str, key: &str) -> Option<String> {
        self.actor().ok()?.catalog(kind, key)
    }
    pub fn share_catalog(&self, kind: &str, key: &str, snapshot: &str) {
        if let Ok(actor) = self.actor() {
            actor.share_catalog(kind, key, snapshot);
        }
    }
    pub fn mcp_listing(&self, key: &str) -> Option<String> {
        self.actor().ok()?.mcp_listing(key).ok()
    }
    pub fn record_mcp_listing(&self, key: &str, report: &str) -> bool {
        self.actor()
            .and_then(|a| a.record_mcp_listing(key, report))
            .unwrap_or(false)
    }
    pub fn command_images(&self, id: &str) -> JsResult<String> {
        Ok(self.actor()?.command_images(id)?)
    }
    pub fn delete_command_images(&self, id: &str) -> JsResult<()> {
        Ok(self.actor()?.delete_command_images(id)?)
    }
    pub fn directory(&self, identity: &str) -> JsResult<String> {
        encode(&self.actor()?.directory(&serde_json::from_str(identity)?)?)
    }
    pub fn settings_at(&self, rev: u64) -> JsResult<String> {
        Ok(self.actor()?.settings_at(rev)?)
    }
    pub fn paired_runners(&self) -> JsResult<String> {
        encode(&self.actor()?.paired_runners()?)
    }
    pub async fn runner_presence(&self) -> JsResult<String> {
        encode(&self.actor()?.runner_presence().await?)
    }
    pub async fn option_accounts(&self, timeout: u32) -> JsResult<String> {
        encode(&self.actor()?.accounts_with_timeout(timeout).await?)
    }
    pub async fn request(
        &self,
        kind: String,
        identity: String,
        request: String,
        images: Option<String>,
    ) -> JsResult<String> {
        let actor = self.actor()?;
        let id: IngressIdentity = serde_json::from_str(&identity)?;
        match kind.as_str() {
            "new" => encode(
                &actor
                    .new_session(None, &id, &serde_json::from_str(&request)?)
                    .await?,
            ),
            "fork" => encode(
                &actor
                    .reserve_fork(None, &id, &serde_json::from_str(&request)?)
                    .await,
            ),
            "stop" => encode(
                &actor
                    .stop_session(&id, &serde_json::from_str(&request)?)
                    .await?,
            ),
            "processes" => encode(
                &json!({"kind":actor.stop_processes(&id,&serde_json::from_str::<ProcessStop>(&request)?).await?}),
            ),
            "submit" => {
                let staged = images
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(decode_staged_images)
                    .transpose()?
                    .unwrap_or_default();
                encode(
                    &actor
                        .submit_session(&id, &serde_json::from_str(&request)?, &staged)
                        .await?,
                )
            }
            _ => {
                let node = match kind.as_str() {
                    "close" => NodeRequest::Close,
                    "interrupt" => NodeRequest::Interrupt,
                    "all" => NodeRequest::StopAll,
                    _ => return Err(JsError::new("unknown Home request")),
                };
                encode(
                    &actor
                        .node_request(&id, node, &serde_json::from_str(&request)?)
                        .await?,
                )
            }
        }
    }
}
fn decode_staged_images(images_json: &str) -> JsResult<Vec<StagedImageInput>> {
    #[derive(serde::Deserialize)]
    struct Input {
        name: String,
        media_type: String,
        data_base64: String,
    }
    let raw: Vec<Input> = serde_json::from_str(images_json)?;
    let mut staged = Vec::with_capacity(raw.len());
    for item in raw {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&item.data_base64)
            .map_err(|_| JsError::new("invalid staged image base64"))?;
        staged.push(StagedImageInput {
            name: item.name,
            media_type: item.media_type,
            bytes,
        });
    }
    Ok(staged)
}

fn encode(value: &impl Serialize) -> JsResult<String> {
    Ok(serde_json::to_string(value)?)
}

/// The workerd Line fixture has no real Home. Use the same cache there.
#[wasm_bindgen]
#[derive(Default)]
pub struct CatalogCache(SharedCatalogs);
#[wasm_bindgen]
impl CatalogCache {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self::default()
    }
    pub fn get(&mut self, kind: &str, key: &str, now: i64) -> Option<String> {
        self.0.get(kind, key, now)
    }
    pub fn put(&mut self, kind: &str, key: &str, snapshot: &str, now: i64) {
        self.0.put(kind, key, snapshot, now);
    }
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[wasm_bindgen]
pub fn home_process_groups(
    targets: &str,
    name: &str,
    machine: &str,
    pins: &str,
) -> JsResult<String> {
    let targets: Vec<ProcessTarget> = serde_json::from_str(targets)?;
    let pins: BTreeMap<String, String> = serde_json::from_str(pins)?;
    encode(
        &process_groups(&targets, name, machine, &pins)
            .ok_or_else(|| JsError::new("missing process placement"))?,
    )
}

#[wasm_bindgen]
pub async fn home_stop_each(lines: Vec<String>, stop: Function) -> JsResult<String> {
    let result = stop_each_line(&lines, |line| {
        let answer = stop.call1(&JsValue::UNDEFINED, &line.into());
        async move {
            let Ok(answer) = answer else {
                return StopAnswer::Unknown;
            };
            let answer = JsFuture::from(Promise::resolve(&answer))
                .await
                .ok()
                .and_then(|v| v.as_string());
            answer
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(StopAnswer::Unknown)
        }
    })
    .await;
    encode(&result)
}

#[wasm_bindgen]
pub fn home_publication(result: &str, applied: &Function, notify: &Function) -> JsCall<String> {
    let result =
        serde_json::from_str(result).map_err(|_| JsValue::from_str("invalid publication"))?;
    let call = |f: &Function| f.call0(&JsValue::UNDEFINED).map(drop);
    let answer = publication(result, || call(applied), || call(notify))?;
    encode(&answer).map_err(Into::into)
}

#[wasm_bindgen]
pub fn home_probe_route(relay: &str, home: &str, machine: &str) -> JsResult<String> {
    encode(&RunnerRelayStatus::route(relay, home, machine))
}

#[wasm_bindgen]
pub fn home_probe_status(raw: &str) -> JsResult<String> {
    encode(&RunnerRelayStatus::read(raw))
}

#[wasm_bindgen]
pub fn home_body_limit(kind: &str) -> usize {
    plakd_core::home::body_limit(kind)
}
