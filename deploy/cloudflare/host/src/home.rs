use std::collections::BTreeMap;
use std::rc::Rc;

use base64::Engine as _;
use js_sys::{Array, Function, JSON, Promise};
use plakd_core::home::socket::{
    ForkRequest, HomeBinding, HomeHost, HomeSockets, NodeRequest, Opened, ProcessStop, Submitted,
};
use plakd_core::home::wire;
use plakd_core::home::{
    CloseNode, DirectoryProjection, DocumentRefusal, ForkSession, HistoryBatch, HistoryToolCall,
    Home, HomeTransaction, IngressIdentity, McpListingReport, NewSession, PairingChange,
    PairingProof, RunnerPin, SessionCreation, SessionExport, SessionStop, SettingsUpdate,
    StagedImageInput, StopSession, SubmitSession, UsageEvent,
};
use plakd_core::line::actor::LocalFuture;
use plakd_core::runner::workspace::WorkspaceVerdict;
use plakd_core::sql::{Database, Error as SqlError};
use plakd_core::tree::ForkSource;
use plakd_core::{Acknowledgement, DueTimer, Error, Result};
use plakd_wire_types::HostedSettings;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use wasm_bindgen::JsValue;
use wasm_bindgen::prelude::{JsError, wasm_bindgen};
use wasm_bindgen_futures::{JsFuture, future_to_promise};

use crate::database::{DoDatabase, DoTransaction};

type JsResult<T> = std::result::Result<T, JsError>;
/// What a platform import answered, or what it threw.
type JsCall<T> = std::result::Result<T, JsValue>;

enum Request {
    New(NewSession, WorkspaceVerdict, String, String),
    Fork(ForkSession, String, String),
    Import(String, Box<SessionExport>, WorkspaceVerdict, String, String),
    Stop(StopSession),
    Submit(SubmitSession, Vec<StagedImageInput>),
    Close(CloseNode),
    Interrupt(CloseNode),
    StopAll(CloseNode),
}

/// Parsed input, ready to reserve without decoding client input inside the barrier.
#[wasm_bindgen]
pub struct HomeTreeRequest {
    identity: IngressIdentity,
    request: Request,
}

#[wasm_bindgen]
impl HomeTreeRequest {
    /// `workspace` is the runner's verdict on the request's workspace,
    /// read before the reservation.
    pub fn create(
        identity: &str,
        request: &str,
        tree: String,
        session: String,
        workspace: &str,
    ) -> JsResult<Self> {
        let request = checked(request, NewSession::valid, "creation")?;
        let workspace = serde_json::from_str(workspace)?;
        Self::new(identity, Request::New(request, workspace, tree, session))
    }

    pub fn fork(identity: &str, request: &str, tree: String, session: String) -> JsResult<Self> {
        let request = checked(request, ForkSession::valid, "fork")?;
        Self::new(identity, Request::Fork(request, tree, session))
    }

    /// An owner's restore of `import` under the fresh `request_id`;
    /// `workspace` is the runner's verdict on its workspace.
    pub fn import(
        identity: &str,
        request_id: String,
        import: SessionImport,
        workspace: &str,
        tree: String,
        session: String,
    ) -> JsResult<Self> {
        let document = Box::new(import.document);
        let workspace = serde_json::from_str(workspace)?;
        Self::new(
            identity,
            Request::Import(request_id, document, workspace, tree, session),
        )
    }

    pub fn stop(identity: &str, request: &str) -> JsResult<Self> {
        Self::new(
            identity,
            Request::Stop(checked(request, StopSession::valid, "stop")?),
        )
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "wasm_bindgen passes exported arguments by value"
    )]
    pub fn submit(identity: &str, request: &str, images_json: Option<String>) -> JsResult<Self> {
        let request = checked(request, SubmitSession::valid, "submit")?;
        let images = match images_json.as_deref() {
            Some(raw) if !raw.is_empty() => decode_staged_images(raw)?,
            _ => Vec::new(),
        };
        Self::new(identity, Request::Submit(request, images))
    }

    pub fn close_node(identity: &str, request: &str) -> JsResult<Self> {
        Self::new(
            identity,
            Request::Close(checked(request, CloseNode::valid, "close")?),
        )
    }

    pub fn interrupt_node(identity: &str, request: &str) -> JsResult<Self> {
        let request = checked(request, CloseNode::valid, "interrupt")?;
        Self::new(identity, Request::Interrupt(request))
    }

    pub fn stop_all(identity: &str, request: &str) -> JsResult<Self> {
        let valid = |request: &CloseNode| request.valid() && request.caller == request.target;
        Self::new(
            identity,
            Request::StopAll(checked(request, valid, "stop-all")?),
        )
    }
}

impl HomeTreeRequest {
    fn new(identity: &str, request: Request) -> JsResult<Self> {
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request,
        })
    }
}

/// Decodes a client request and refuses one that is not `valid`.
fn checked<T: DeserializeOwned>(
    request: &str,
    valid: impl FnOnce(&T) -> bool,
    what: &str,
) -> JsResult<T> {
    let request = serde_json::from_str(request)?;
    if valid(&request) {
        Ok(request)
    } else {
        Err(JsError::new(&format!("invalid {what} request")))
    }
}

/// Bind the Rust activation to one DO context. No operation repeats admission.
#[wasm_bindgen]
pub struct HomeActivation {
    database: Rc<DoDatabase>,
    home: std::result::Result<Rc<Home>, (u64, u64)>,
}

#[wasm_bindgen]
impl HomeActivation {
    #[wasm_bindgen(constructor)]
    pub fn new(host: Function, candidate_id: &str, now: i64) -> JsResult<Self> {
        let database = DoDatabase::new(host)?;
        let home = match Home::open(&database, candidate_id, now) {
            Ok(home) => Ok(Rc::new(home)),
            Err(Error::Sql(SqlError::NewerRevision { stored, readable })) => {
                Err((stored, readable))
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            database: Rc::new(database),
            home,
        })
    }

    /// The admitted Home's connections over `platform`; `binary` is the
    /// build's binary id.
    pub fn sockets(&self, platform: HomePlatform, binary: String) -> JsResult<HomeWire> {
        let home = self.admitted()?.clone();
        let host = SocketHost {
            database: self.database.clone(),
            platform,
        };
        Ok(HomeWire(HomeSockets::new(home, host, binary)))
    }

    pub fn admission(&self) -> JsResult<String> {
        let result = match &self.home {
            Ok(home) => json!({
                "kind": "admitted",
                "revision": home.schema_revision().to_string(),
                "generation": home.generation().to_string(),
                "homeId": home.id(),
            }),
            Err((stored, readable)) => json!({
                "kind": "retry_later",
                "revision": stored.to_string(),
                "supportedRevision": readable.to_string(),
            }),
        };
        encode(&result)
    }

    pub fn is_owner(identity: &str, owner: &str, now: i64) -> JsResult<bool> {
        let identity: IngressIdentity = serde_json::from_str(identity)?;
        Ok(identity.is_owner(owner, now))
    }

    pub fn allows(&self, identity: &str, now: i64) -> JsResult<bool> {
        let identity = serde_json::from_str(identity)?;
        Ok(self.run(|home| home.allows(&identity, now))?)
    }

    pub fn principal_tag(principal: &str) -> String {
        plakd_core::home::socket::principal_tag(principal)
    }

    pub fn settings(&self) -> JsResult<String> {
        let settings = self.run(|home| home.settings())?;
        encode(&json!({"revision": settings.revision.to_string(), "document": settings.document}))
    }

    pub fn stored_settings(&self) -> JsResult<String> {
        let (revision, text) = self.run(|home| home.stored_settings())?;
        encode(&json!({"revision": revision.to_string(), "text": text}))
    }

    pub fn settings_at(&self, revision: u64) -> JsResult<String> {
        encode(&self.run(|home| home.settings_at(revision))?)
    }

    /// Writes `body` under CAS. Only the owner may change `line_tools`,
    /// which names deployment secrets and the servers they are sent to; any
    /// other writer that changes them is `refused`. An `invalid` answer
    /// carries the refusal's `reason` for the writer.
    pub fn put_settings(&self, expected: &str, body: &str, owner: bool) -> JsResult<String> {
        let Ok(expected) = expected.parse::<u64>() else {
            return encode(&json!({"kind":"invalid","reason":"the expected revision is invalid"}));
        };
        let document = serde_json::from_str::<HostedSettings>(body);
        match self.run(|home| {
            let current = if owner { None } else { Some(home.settings()?) };
            if current
                .as_ref()
                .is_some_and(|stored| stored.revision != expected)
            {
                return Ok(Some(SettingsUpdate::Stale));
            }
            let document = document.map_err(|error| Error::Operation(Box::new(error)))?;
            if let Some(current) = current {
                let Some(stored) = current.document else {
                    return Ok(None);
                };
                if !crate::same_principals(&stored.principals, &document.principals) {
                    return Err(Error::Operation(
                        "only the owner may change principals".into(),
                    ));
                }
                if stored.line_tools != document.line_tools {
                    return Ok(None);
                }
            }
            home.put_settings(expected, &document).map(Some)
        }) {
            Ok(None) => encode(&json!({"kind":"refused"})),
            Ok(Some(SettingsUpdate::Updated { revision, removed })) => {
                encode(&json!({"kind":"updated","revision":revision.to_string(),"removed":removed}))
            }
            Ok(Some(SettingsUpdate::Stale)) => encode(&json!({"kind":"stale"})),
            Err(Error::Operation(error)) => {
                encode(&json!({"kind":"invalid","reason":error.to_string()}))
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn runner_pin(&self, name: &str) -> JsResult<String> {
        encode(&self.run(|home| home.runner_pin(name))?)
    }

    pub fn runner_roots(&self) -> JsResult<String> {
        encode(&self.run(|home| home.runner_roots())?)
    }

    pub fn set_runner_roots(&self, name: &str, machine: &str, roots: &str) -> JsResult<bool> {
        let roots: Vec<String> = serde_json::from_str(roots)?;
        Ok(self.run(|home| home.set_runner_roots(name, machine, &roots))?)
    }

    pub fn apply_pair_proof(&self, name: &str, expected: &str, pin: &str) -> JsResult<bool> {
        let expected: Option<RunnerPin> = serde_json::from_str(expected)?;
        let pin: RunnerPin = serde_json::from_str(pin)?;
        Ok(self.run(|home| {
            home.apply_pairing_proof(
                PairingChange::Pair(name),
                expected.as_ref(),
                &PairingProof::Bound(pin),
            )
        })?)
    }

    /// Removes runner `name`'s pin with the hosted terminal-job evidence:
    /// `{"kind":"unpaired"}`, `{"kind":"unknown"}` without a pin, or
    /// `{"kind":"busy"}` while a session placed on it has live work.
    pub fn unpair_runner(&self, name: &str) -> JsResult<String> {
        let kind = self.run(|home| {
            let Some(pin) = home.runner_pin(name)? else {
                return Ok("unknown");
            };
            if home.runner_has_live_sessions(name)? {
                return Ok("busy");
            }
            let removed = home.apply_pairing_proof(
                PairingChange::Unpair(name),
                Some(&pin),
                &PairingProof::TerminalJobs(pin.clone()),
            )?;
            Ok(if removed { "unpaired" } else { "busy" })
        })?;
        encode(&json!({ "kind": kind }))
    }

    pub fn directory(&self) -> JsResult<String> {
        encode(&self.run(|home| home.directory())?)
    }

    /// The request id of one message, `null` for `hello` and frames
    /// without one.
    /// Prunes aged control replay fences and staged blobs.
    pub fn sweep(&self, now: i64) -> JsResult<()> {
        Ok(self.run(|home| home.sweep(now))?)
    }

    /// The owner's diagnostics from Home's own store, with this
    /// activation's identity and the protocols this build speaks.
    pub fn diagnostics(&self) -> JsResult<String> {
        let home = self.admitted()?;
        let own = self.run(|home| home.diagnostics())?;
        encode(&json!({
            "home_id": home.id(),
            "generation": home.generation().to_string(),
            "schema_revision": home.schema_revision(),
            "wire_proto": plakd_wire_types::v14::WIRE_VERSION,
            "runner_protocol": plakous::runner::protocol::PROTOCOL_VERSION,
            "export_version": plakd_wire_types::session_export::VERSION,
            "settings_revision": own.settings_revision.to_string(),
            "sessions": own.sessions,
        }))
    }

    /// The session export document of `session` from its root's fork
    /// source (JSON) and its root line's export reply (JSON).
    pub fn export_document(
        &self,
        session: &str,
        title: Option<String>,
        source: &str,
        reply: &str,
    ) -> JsResult<ExportedSession> {
        let home = self.admitted()?;
        let source: ForkSource = serde_json::from_str(source)?;
        Ok(
            match SessionExport::assemble(home.id(), session, title, source, reply)? {
                Ok(document) => ExportedSession {
                    document: Some(document),
                    refusal: None,
                    processes: false,
                },
                Err(refusal) => refused_export(refusal),
            },
        )
    }

    /// Reassembles the staged root history for `(line, head, digest)`, or
    /// `None` when nothing is staged for it.
    pub fn read_import_stage(
        &self,
        line: &str,
        head: &str,
        digest: &str,
    ) -> JsResult<Option<String>> {
        let key = plakd_core::home::stage_key(line, head, digest);
        Ok(self.run(|home| home.read_import_stage(&key))?)
    }

    /// Drops `tree`'s hold on its staged import history, removing the chunks
    /// when the last hold is released.
    pub fn release_import(&self, tree: &str) -> JsResult<bool> {
        Ok(self.run(|home| home.release_import(tree))?)
    }

    /// Counts one failed redelivery to `dst` and returns the consecutive count.
    pub fn delivery_failed(&self, dst: &str) -> JsResult<u32> {
        Ok(self.run(|home| home.delivery_failed(dst))?)
    }

    /// Every destination's consecutive redelivery failure count, as JSON.
    pub fn redelivery_failure_counts(&self) -> JsResult<String> {
        encode(&self.run(|home| home.redelivery_failure_counts())?)
    }

    pub fn find_session_tree(&self, session: &str) -> JsResult<Option<String>> {
        Ok(self.run(|home| Ok(home.find_session(session)?.map(|(_, tree_id, _)| tree_id)))?)
    }

    pub fn record_usage(&self, event: &str, now: i64) -> JsResult<bool> {
        let event: UsageEvent = serde_json::from_str(event)?;
        Ok(self.run(|home| home.record_usage(&event, now))?)
    }

    /// Indexes one line's committed prose; returns how many entries were new.
    pub fn index_history(&self, batch: &str) -> JsResult<u32> {
        let batch: HistoryBatch = serde_json::from_str(batch)?;
        let inserted = self.run(|home| home.index_history(&batch))?;
        Ok(u32::try_from(inserted).unwrap_or(u32::MAX))
    }

    /// Answers one history tool call in a transaction that rolls back.
    pub fn history_tool(&self, call: &str) -> JsResult<String> {
        let call: HistoryToolCall = serde_json::from_str(call)?;
        let home = self.admitted()?;
        encode(&home.history_tool(self.database.as_ref(), &call)?)
    }

    /// The MCP listing a line offered under `key`, judged at `now`, as JSON
    /// text: `null` when Home keeps none.
    pub fn mcp_listing(&self, key: &str, now: i64) -> JsResult<String> {
        encode(&self.run(|home| home.mcp_listing(key, now))?)
    }

    /// Records a line's report on one MCP server's listing; returns whether
    /// Home kept it.
    pub fn record_mcp_listing(&self, key: &str, report: &str, now: i64) -> JsResult<bool> {
        let report: McpListingReport = serde_json::from_str(report)?;
        Ok(self.run(|home| home.record_mcp_listing(key, &report, now))?)
    }

    pub fn usage_rollups(&self, now: i64) -> JsResult<String> {
        encode(&self.run(|home| home.usage_rollups(now))?)
    }

    pub fn delete_command_images(&self, command_id: &str) -> JsResult<()> {
        Ok(self.run(|home| home.delete_command_images(command_id))?)
    }

    pub fn read_command_images(&self, command_id: &str) -> JsResult<String> {
        encode(&self.run(|home| home.read_command_images(command_id))?)
    }

    pub fn owns_tree(&self, id: &str) -> JsResult<bool> {
        Ok(self.run(|home| home.owns_tree(id))?)
    }

    pub fn project_directory(&self, frame: &str) -> JsResult<String> {
        let frame: DirectoryProjection = serde_json::from_str(frame)?;
        encode(&self.run(|home| home.project_directory(&frame))?)
    }

    pub fn reserve(&self, input: &HomeTreeRequest, now: i64) -> JsResult<String> {
        match &input.request {
            Request::New(request, workspace, tree, session) => encode(&self.run(|home| {
                home.new_session(&input.identity, request, workspace, tree, session, now)
            })?),
            Request::Fork(request, tree, session) => {
                encode(&self.run(|home| home.fork(&input.identity, request, tree, session, now))?)
            }
            Request::Import(request_id, document, workspace, tree, session) => {
                encode(&self.run(|home| {
                    home.import_session(
                        &input.identity,
                        request_id,
                        document,
                        workspace,
                        tree,
                        session,
                        now,
                    )
                })?)
            }
            Request::Stop(request) => {
                encode(&self.run(|home| home.stop_session(&input.identity, request, now))?)
            }
            Request::Submit(request, images) => encode(&self.run(|home| {
                home.submit_session_with_images(&input.identity, request, images, now)
            })?),
            Request::Close(request) => {
                encode(&self.run(|home| home.close_node(&input.identity, request, now))?)
            }
            Request::Interrupt(request) => {
                encode(&self.run(|home| home.interrupt_node(&input.identity, request, now))?)
            }
            Request::StopAll(request) => {
                encode(&self.run(|home| home.stop_all(&input.identity, request, now))?)
            }
        }
    }

    pub fn pending_delivery(&self, dst: &str) -> JsResult<String> {
        let (batch, ack) = self.run(|home| {
            let protocol = home.protocol();
            Ok((protocol.pending(dst, 1)?, protocol.ack_watermark(dst)?))
        })?;
        encode(&json!({"batch":batch,"ack":ack}))
    }

    pub fn settle_delivery(&self, receipt: &str, now: i64) -> JsResult<String> {
        let receipt = serde_json::from_str(receipt)?;
        let (acknowledgement, invalid_applied) =
            self.run(|home| home.settle_delivery(&receipt, now))?;
        encode(&json!({
            "settled": acknowledgement == Acknowledgement::Settled,
            "invalid_applied": invalid_applied,
        }))
    }

    pub fn retry_delivery(&self, dst: &str, seq: i64, deadline: i64) -> JsResult<()> {
        self.run(|home| home.protocol().retry_at(dst, seq, deadline))?;
        Ok(())
    }

    pub fn due_deliveries(&self, now: i64) -> JsResult<String> {
        let timers = self.run(|home| home.protocol().due_timers(now, 32))?;
        let due: Vec<_> = timers
            .into_iter()
            .filter_map(|timer| match timer.effect {
                DueTimer::Redelivery { dst, .. } => Some(dst),
                DueTimer::Local { .. } => None,
            })
            .collect();
        encode(&due)
    }

    pub fn schedule_socket_expiry(&self, deadline: Option<i64>) -> JsResult<Option<i64>> {
        Ok(self.run(|home| home.schedule_socket_expiry(deadline))?)
    }
}

/// An export: the document, or why there is none.
#[wasm_bindgen]
pub struct ExportedSession {
    document: Option<String>,
    refusal: Option<String>,
    processes: bool,
}

#[wasm_bindgen]
impl ExportedSession {
    /// The document's JSON text.
    pub fn document(&mut self) -> Option<String> {
        self.document.take()
    }

    /// Why the session cannot be exported now.
    #[wasm_bindgen(getter)]
    pub fn refusal(&self) -> Option<String> {
        self.refusal.clone()
    }

    /// Background processes hold the root's head; a later head may export.
    #[wasm_bindgen(getter)]
    pub fn processes(&self) -> bool {
        self.processes
    }
}

fn refused_export(refusal: DocumentRefusal) -> ExportedSession {
    let (refusal, processes) = match refusal {
        DocumentRefusal::Invalid(message) => (message, false),
        DocumentRefusal::Unexportable { reason, processes } => (reason, processes),
    };
    ExportedSession {
        document: None,
        refusal: Some(refusal),
        processes,
    }
}

/// A document the owner asked to restore, read once.
#[wasm_bindgen]
pub struct SessionImport {
    document: SessionExport,
}

#[wasm_bindgen]
impl SessionImport {
    /// Reads `text`.
    ///
    /// # Errors
    /// Throws the refusal's message for a document this Home cannot restore.
    pub fn read(text: &str) -> JsResult<Self> {
        match SessionExport::read(text) {
            Ok(document) => Ok(Self { document }),
            Err(DocumentRefusal::Invalid(message)) => Err(JsError::new(&message)),
            Err(DocumentRefusal::Unexportable { reason, .. }) => Err(JsError::new(&reason)),
        }
    }

    #[wasm_bindgen(getter)]
    pub fn runner(&self) -> String {
        self.document.source.runner.name.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn machine(&self) -> String {
        self.document.source.runner.runner_id.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn workspace(&self) -> String {
        self.document
            .source
            .runner
            .workspace_root
            .to_string_lossy()
            .into_owned()
    }

    /// Verifies that the encoded root export reply fits within the object RPC
    /// limit before Home reserves a session for it, without allocating a full
    /// copy of the serialized export in Wasm linear memory.
    pub fn check_rpc_limit(&self) -> JsResult<()> {
        let len = self.document.staged_reply_len()?;
        if len > plakd_core::line::HISTORY_RPC_BYTES {
            return Err(JsError::new("history exceeds the object RPC limit"));
        }
        Ok(())
    }
}

#[wasm_bindgen]
extern "C" {
    /// The Home class's socket callbacks.
    pub type HomePlatform;
    /// The connection saved on `socket`, as JSON text, or none.
    #[wasm_bindgen(method, catch)]
    fn attachment(this: &HomePlatform, socket: &JsValue) -> JsCall<Option<String>>;
    #[wasm_bindgen(method, catch)]
    fn save(this: &HomePlatform, socket: &JsValue, connection: &str) -> JsCall<()>;
    /// The bytes `socket` buffers, or none when it is not open.
    #[wasm_bindgen(method, catch)]
    fn buffered(this: &HomePlatform, socket: &JsValue) -> JsCall<Option<f64>>;
    #[wasm_bindgen(method, catch)]
    fn send(this: &HomePlatform, socket: &JsValue, frames: Array) -> JsCall<()>;
    #[wasm_bindgen(method, catch)]
    fn close(this: &HomePlatform, socket: &JsValue, code: u16, reason: &str) -> JsCall<()>;
    /// Accepts the upgrade's socket under `tag`; the upgrade is answered
    /// with its peer.
    #[wasm_bindgen(method, catch)]
    fn accept(this: &HomePlatform, tag: &str) -> JsCall<JsValue>;
    #[wasm_bindgen(method, js_name = randomId)]
    fn random_id(this: &HomePlatform) -> String;
    /// Keeps the object running until `work` settles.
    #[wasm_bindgen(method)]
    fn keep(this: &HomePlatform, work: Promise);
    /// Each runner's presence by name, as JSON text.
    #[wasm_bindgen(method, js_name = runnerPresence)]
    fn runner_presence(this: &HomePlatform) -> Promise;
    /// The gateway's accounts as JSON text, `null` when unknown.
    #[wasm_bindgen(method, js_name = optionAccounts)]
    fn option_accounts(this: &HomePlatform) -> Promise;
    /// The receipt of a submission (JSON) with its staged images (JSON or
    /// null), as JSON text.
    #[wasm_bindgen(method, js_name = submitSession)]
    fn submit_session(
        this: &HomePlatform,
        identity: &str,
        request: &str,
        images: Option<String>,
    ) -> Promise;
    #[wasm_bindgen(method)]
    fn sleep(this: &HomePlatform, ms: u32) -> Promise;
    /// The object's open sockets.
    #[wasm_bindgen(method, catch)]
    fn sockets(this: &HomePlatform) -> JsCall<Array>;
    /// Has the object's alarm run by `at`, Unix milliseconds.
    #[wasm_bindgen(method)]
    fn arm(this: &HomePlatform, at: f64) -> Promise;
    /// What `method` of the object `name` in `binding` answered for `args`:
    /// text as it is, null, or anything else as JSON text.
    #[wasm_bindgen(method)]
    fn call(this: &HomePlatform, binding: &str, name: &str, method: &str, args: Array) -> Promise;
    /// Home's receipt (JSON text) of one Tree request (JSON): `new_session`,
    /// `stop_session`, `close_node`, `interrupt_node`, `stop_all` or
    /// `fork_session`.
    #[wasm_bindgen(method, js_name = treeRequest)]
    fn tree_request(this: &HomePlatform, kind: &str, identity: &str, request: &str) -> Promise;
    /// The wire reply kind of a process stop (JSON).
    #[wasm_bindgen(method, js_name = stopProcesses)]
    fn stop_processes(this: &HomePlatform, identity: &str, stop: &str) -> Promise;
    #[wasm_bindgen(method, js_name = releaseImport)]
    fn release_import(this: &HomePlatform, tree: &str) -> Promise;
}

struct SocketHost {
    database: Rc<DoDatabase>,
    platform: HomePlatform,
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

impl HomeBinding for SocketHost {
    fn runner_presence(&self) -> LocalFuture<'_, Result<BTreeMap<String, wire::RunnerPresence>>> {
        Box::pin(read_json(self.platform.runner_presence()))
    }

    fn option_accounts(&self) -> LocalFuture<'_, Result<Option<Vec<wire::GatewayAccount>>>> {
        Box::pin(read_json(self.platform.option_accounts()))
    }

    fn submit_session<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a SubmitSession,
        images: &'a [StagedImageInput],
    ) -> LocalFuture<'a, Result<Submitted>> {
        Box::pin(async move {
            let images = if images.is_empty() {
                None
            } else {
                Some(encode_staged_images(images)?)
            };
            let identity = serde_json::to_string(identity)?;
            let request = serde_json::to_string(request)?;
            read_json(self.platform.submit_session(&identity, &request, images)).await
        })
    }

    fn new_session<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a NewSession,
    ) -> LocalFuture<'a, Result<SessionCreation>> {
        Box::pin(self.tree_request("new_session", identity, request))
    }

    fn stop_session<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a StopSession,
    ) -> LocalFuture<'a, Result<SessionStop>> {
        Box::pin(self.tree_request("stop_session", identity, request))
    }

    fn node_request<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        kind: NodeRequest,
        request: &'a CloseNode,
    ) -> LocalFuture<'a, Result<SessionStop>> {
        let kind = match kind {
            NodeRequest::Close => "close_node",
            NodeRequest::Interrupt => "interrupt_node",
            NodeRequest::StopAll => "stop_all",
        };
        Box::pin(self.tree_request(kind, identity, request))
    }

    fn stop_processes<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        stop: &'a ProcessStop,
    ) -> LocalFuture<'a, Result<String>> {
        Box::pin(async move {
            let identity = serde_json::to_string(identity)?;
            let stop = serde_json::to_string(stop)?;
            JsFuture::from(self.platform.stop_processes(&identity, &stop))
                .await
                .map_err(|_| Error::Protocol("the process stop failed"))?
                .as_string()
                .ok_or(Error::Protocol("a process stop answered no kind"))
        })
    }

    fn fork<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a ForkRequest,
    ) -> LocalFuture<'a, Result<SessionCreation>> {
        Box::pin(self.tree_request("fork_session", identity, request))
    }

    fn release_import<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<()>> {
        let released = JsFuture::from(self.platform.release_import(tree));
        Box::pin(async move {
            released
                .await
                .map(drop)
                .map_err(|_| Error::Protocol("the import hold could not be dropped"))
        })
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

    async fn tree_request<T: DeserializeOwned>(
        &self,
        kind: &str,
        identity: &IngressIdentity,
        request: &impl Serialize,
    ) -> Result<T> {
        let identity = serde_json::to_string(identity)?;
        let request = serde_json::to_string(request)?;
        read_json(self.platform.tree_request(kind, &identity, &request)).await
    }
}

/// Awaits a platform promise of JSON text and decodes it.
async fn read_json<T: DeserializeOwned>(promise: Promise) -> Result<T> {
    let text = JsFuture::from(promise)
        .await
        .map_err(|_| Error::Protocol("a platform read failed"))?
        .as_string()
        .ok_or(Error::Protocol("a platform read is not text"))?;
    Ok(serde_json::from_str(&text)?)
}

/// The Home's protocol 14 connections.
#[wasm_bindgen]
pub struct HomeWire(Rc<HomeSockets<SocketHost>>);

#[wasm_bindgen]
impl HomeWire {
    /// An upgrade ticket for the verified `identity` (JSON): `refused`,
    /// `retry_later`, or `upgrade` with its ticket, as JSON.
    pub fn open(&self, identity: &str) -> JsResult<String> {
        encode(&match self.0.open(identity)? {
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
        let sockets = self.0.clone();
        Ok(sockets
            .upgrade(&path, &method, upgrade.as_deref())
            .await?
            .status())
    }

    /// Queues one `message` from `socket` and answers the queue in order.
    pub async fn message(&self, socket: JsValue, message: JsValue) {
        let sockets = self.0.clone();
        sockets.message(&socket, message.as_string()).await;
    }

    /// Keeps a line's live batch (`deltas`, JSON) of `revision`; answers
    /// the Line's reply kind.
    pub fn deltas_changed(
        &self,
        tree: &str,
        line: &str,
        revision: u64,
        deltas: &str,
    ) -> JsResult<String> {
        Ok(self
            .0
            .deltas_changed(tree, line, revision, deltas)?
            .to_owned())
    }

    /// Keeps a root line's queue `view` (JSON) at `mark` (JSON); answers
    /// the Line's reply kind.
    pub fn queue_changed(
        &self,
        tree: &str,
        line: &str,
        mark: &str,
        view: &str,
    ) -> JsResult<String> {
        Ok(self.0.queue_changed(tree, line, mark, view)?.to_owned())
    }

    /// Refreshes the sockets after `tree`'s topology or directory entry
    /// changed.
    pub fn tree_changed(&self, tree: &str) -> JsResult<()> {
        Ok(self.0.tree_changed(tree)?)
    }

    /// What `line` of `tree` streamed past `after` (JSON).
    pub fn live_deltas(&self, tree: &str, line: &str, after: Option<u64>) -> String {
        self.0.live_deltas(tree, line, after)
    }

    /// The model request wait of `line` of `tree` (JSON), or `null`.
    pub fn live_wait(&self, tree: &str, line: &str) -> String {
        self.0.live_wait(tree, line)
    }

    /// Forgets what a closed `line` of `tree`, or the closed tree, sent.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "wasm_bindgen passes exported arguments by value"
    )]
    pub fn forget_live(&self, tree: &str, line: Option<String>) {
        self.0.forget_live(tree, line.as_deref());
    }

    /// Drops what a closed `socket` was uploading.
    pub fn closed(&self, socket: &JsValue) -> JsResult<()> {
        Ok(self.0.closed(socket)?)
    }

    /// Drops lapsed tickets and uploads and closes lapsed sockets.
    pub fn sweep(&self) -> JsResult<()> {
        Ok(self.0.sweep()?)
    }

    /// Answers the sockets whose retry is due.
    pub async fn retry(&self) -> JsResult<()> {
        let sockets = self.0.clone();
        Ok(sockets.retry().await?)
    }

    /// When the object's alarm must next run, Unix milliseconds, with the
    /// earliest socket expiry scheduled; none for no alarm.
    #[expect(
        clippy::cast_precision_loss,
        reason = "Unix milliseconds stay below 2^53"
    )]
    pub fn alarm(&self) -> JsResult<Option<f64>> {
        Ok(self.0.alarm()?.map(|at| at as f64))
    }

    /// Forgets admissions after a committed settings write.
    pub fn settings_changed(&self) {
        self.0.settings_changed();
    }
}

impl HomeActivation {
    fn admitted(&self) -> Result<&Rc<Home>> {
        self.home
            .as_ref()
            .map_err(|_| Error::Protocol("home is not admitted"))
    }

    fn run<T>(
        &self,
        operation: impl FnOnce(HomeTransaction<'_, DoTransaction<'_>>) -> Result<T>,
    ) -> Result<T> {
        let home = self.admitted()?;
        self.database.transaction(|tx| operation(home.bind(tx)?))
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

/// The JSON `decode_staged_images` reads.
fn encode_staged_images(images: &[StagedImageInput]) -> Result<String> {
    let images: Vec<_> = images
        .iter()
        .map(|image| {
            json!({
                "name": image.name,
                "media_type": image.media_type,
                "data_base64": base64::engine::general_purpose::STANDARD.encode(&image.bytes),
            })
        })
        .collect();
    Ok(serde_json::to_string(&images)?)
}

fn encode(value: &impl Serialize) -> JsResult<String> {
    Ok(serde_json::to_string(value)?)
}
