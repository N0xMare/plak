use base64::Engine as _;
use js_sys::Function;
use plakd_core::hosted::cloud::home::wire;
use plakd_core::hosted::cloud::home::{
    CloseNode, DirectoryProjection, DocumentRefusal, ForkSession, HistoryBatch, HistoryToolCall,
    Home, HomeTransaction, IngressIdentity, McpListingReport, NewSession, PairingChange,
    PairingProof, RunnerPin, SessionExport, SettingsUpdate, StagedImageInput, StopSession,
    SubmitMode, SubmitSession, UsageEvent,
};
use plakd_core::hosted::cloud::runner::workspace::WorkspaceVerdict;
use plakd_core::hosted::cloud::sql::{Database, Error as SqlError};
use plakd_core::hosted::cloud::tree::ForkSource;
use plakd_core::hosted::cloud::{Acknowledgement, DueTimer, Error, Result};
use plakd_core::hosted::sessions::digest_parts;
use plakd_wire_types::HostedSettings;
use serde::Serialize;
use serde_json::json;
use wasm_bindgen::prelude::{JsError, wasm_bindgen};

use crate::database::{DoDatabase, DoTransaction};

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
    ) -> std::result::Result<Self, JsError> {
        let request: NewSession = serde_json::from_str(request)?;
        if !request.valid() {
            return Err(JsError::new("invalid creation request"));
        }
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::New(request, serde_json::from_str(workspace)?, tree, session),
        })
    }

    pub fn fork(
        identity: &str,
        request: &str,
        tree: String,
        session: String,
    ) -> std::result::Result<Self, JsError> {
        let request: ForkSession = serde_json::from_str(request)?;
        if !request.valid() {
            return Err(JsError::new("invalid fork request"));
        }
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::Fork(request, tree, session),
        })
    }

    /// An owner's restore of `import` under the fresh `request_id`;
    /// `workspace` is the runner's verdict on its workspace.
    pub fn import(
        identity: &str,
        request_id: String,
        import: &SessionImport,
        workspace: &str,
        tree: String,
        session: String,
    ) -> std::result::Result<Self, JsError> {
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::Import(
                request_id,
                Box::new(import.document.clone()),
                serde_json::from_str(workspace)?,
                tree,
                session,
            ),
        })
    }

    pub fn stop(identity: &str, request: &str) -> std::result::Result<Self, JsError> {
        let request: StopSession = serde_json::from_str(request)?;
        if !request.valid() {
            return Err(JsError::new("invalid stop request"));
        }
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::Stop(request),
        })
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "wasm_bindgen passes exported arguments by value"
    )]
    pub fn submit(
        identity: &str,
        request: &str,
        images_json: Option<String>,
    ) -> std::result::Result<Self, JsError> {
        let request: SubmitSession = serde_json::from_str(request)?;
        if !request.valid() {
            return Err(JsError::new("invalid submit request"));
        }
        let images = match images_json.as_deref() {
            Some(raw) if !raw.is_empty() => decode_staged_images(raw)?,
            _ => Vec::new(),
        };
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::Submit(request, images),
        })
    }

    pub fn close_node(identity: &str, request: &str) -> std::result::Result<Self, JsError> {
        let request: CloseNode = serde_json::from_str(request)?;
        if !request.valid() {
            return Err(JsError::new("invalid close request"));
        }
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::Close(request),
        })
    }

    pub fn interrupt_node(identity: &str, request: &str) -> std::result::Result<Self, JsError> {
        let request: CloseNode = serde_json::from_str(request)?;
        if !request.valid() {
            return Err(JsError::new("invalid interrupt request"));
        }
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::Interrupt(request),
        })
    }

    pub fn stop_all(identity: &str, request: &str) -> std::result::Result<Self, JsError> {
        let request: CloseNode = serde_json::from_str(request)?;
        if !request.valid() || request.caller != request.target {
            return Err(JsError::new("invalid stop-all request"));
        }
        Ok(Self {
            identity: serde_json::from_str(identity)?,
            request: Request::StopAll(request),
        })
    }
}

/// Bind the Rust activation to one DO context. No operation repeats admission.
#[wasm_bindgen]
pub struct HomeActivation {
    database: DoDatabase,
    home: std::result::Result<Home, (u64, u64)>,
}

#[wasm_bindgen]
impl HomeActivation {
    #[wasm_bindgen(constructor)]
    pub fn new(host: Function, candidate_id: &str, now: i64) -> std::result::Result<Self, JsError> {
        let database = DoDatabase::new(host)?;
        let home = match Home::open(&database, candidate_id, now) {
            Ok(home) => Ok(home),
            Err(Error::Sql(SqlError::NewerRevision { stored, readable })) => {
                Err((stored, readable))
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Self { database, home })
    }

    pub fn admission(&self) -> std::result::Result<String, JsError> {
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

    pub fn is_owner(identity: &str, owner: &str, now: i64) -> std::result::Result<bool, JsError> {
        let identity: IngressIdentity = serde_json::from_str(identity)?;
        Ok(identity.is_owner(owner, now))
    }

    pub fn allows(&self, identity: &str, now: i64) -> std::result::Result<bool, JsError> {
        let identity = serde_json::from_str(identity)?;
        Ok(self.run(|home| home.allows(&identity, now))?)
    }

    pub fn principal_tag(principal: &str) -> String {
        digest_parts(&["home-socket", principal])
    }

    pub fn settings(&self) -> std::result::Result<String, JsError> {
        let settings = self.run(|home| home.settings())?;
        encode(&json!({"revision": settings.revision.to_string(), "document": settings.document}))
    }

    pub fn settings_at(&self, revision: u64) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.settings_at(revision))?)
    }

    /// Writes `body` under CAS. Only the owner may change `line_tools`,
    /// which names deployment secrets and the servers they are sent to; any
    /// other writer that changes them is `refused`.
    pub fn put_settings(
        &self,
        expected: &str,
        body: &str,
        owner: bool,
    ) -> std::result::Result<String, JsError> {
        let (Ok(expected), Ok(document)): (_, std::result::Result<HostedSettings, _>) =
            (expected.parse::<u64>(), serde_json::from_str(body))
        else {
            return encode(&json!({"kind":"invalid"}));
        };
        match self.run(|home| {
            if !owner
                && home
                    .settings()?
                    .document
                    .and_then(|stored| stored.line_tools)
                    != document.line_tools
            {
                return Ok(None);
            }
            home.put_settings(expected, &document).map(Some)
        }) {
            Ok(None) => encode(&json!({"kind":"refused"})),
            Ok(Some(SettingsUpdate::Updated { revision, removed })) => {
                encode(&json!({"kind":"updated","revision":revision.to_string(),"removed":removed}))
            }
            Ok(Some(SettingsUpdate::Stale)) => encode(&json!({"kind":"stale"})),
            Err(Error::Operation(_)) => encode(&json!({"kind":"invalid"})),
            Err(error) => Err(error.into()),
        }
    }

    pub fn runner_pin(&self, name: &str) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.runner_pin(name))?)
    }

    pub fn apply_pair_proof(
        &self,
        name: &str,
        expected: &str,
        pin: &str,
    ) -> std::result::Result<bool, JsError> {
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
    pub fn unpair_runner(&self, name: &str) -> std::result::Result<String, JsError> {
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

    pub fn directory(&self) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.directory())?)
    }

    pub fn wire_input(
        &self,
        line: &str,
        hello: bool,
        binary: &str,
    ) -> std::result::Result<String, JsError> {
        let home = self
            .home
            .as_ref()
            .map_err(|_| JsError::new("home is not admitted"))?;
        encode(&if hello {
            wire::hello(home, line, binary)?
        } else {
            wire::dispatch(line)?
        })
    }

    pub fn wire_reply(id: u64, reply: &str) -> std::result::Result<String, JsError> {
        Ok(wire::reply(id, reply)?)
    }

    pub fn wire_list(&self, id: u64, filter: &str) -> std::result::Result<String, JsError> {
        Ok(wire::list(
            id,
            self.run(|home| home.directory())?,
            &serde_json::from_str(filter)?,
        )?)
    }

    pub fn wire_watch(&self, watch: &str) -> std::result::Result<String, JsError> {
        Ok(wire::watch(
            self.run(|home| home.directory())?,
            &serde_json::from_str(watch)?,
        )?)
    }

    pub fn wire_options(
        &self,
        id: u64,
        workspace: &str,
        now_secs: u64,
        presence: &str,
        accounts: &str,
    ) -> std::result::Result<String, JsError> {
        let presence: std::collections::BTreeMap<String, bool> = serde_json::from_str(presence)?;
        let accounts: Option<Vec<wire::GatewayAccount>> = serde_json::from_str(accounts)?;
        let (settings, pins, directory) = self.run(|home| {
            Ok((
                home.settings()?.document,
                home.runner_pins()?,
                home.directory()?,
            ))
        })?;
        let probe: Option<wire::WorkspaceProbe> = serde_json::from_str(workspace)?;
        Ok(wire::options(
            id,
            settings.as_ref(),
            &pins,
            &presence,
            accounts.as_deref(),
            directory,
            probe.as_ref(),
            now_secs,
        )?)
    }

    pub fn wire_live(
        attachment: u64,
        seq: u64,
        deltas: &str,
    ) -> std::result::Result<String, JsError> {
        encode(&wire::live(attachment, seq, serde_json::from_str(deltas)?)?)
    }

    pub fn wire_live_text(
        attachment: u64,
        seq: u64,
        offset: u64,
        delta: &str,
    ) -> std::result::Result<String, JsError> {
        Ok(wire::live_text(
            attachment,
            seq,
            offset,
            serde_json::from_str(delta)?,
        )?)
    }

    pub fn wire_request_wait(
        attachment: u64,
        seq: u64,
        slots: Option<String>,
    ) -> std::result::Result<String, JsError> {
        Ok(wire::request_wait(attachment, seq, slots)?)
    }

    pub fn wire_moved(
        attachment: u64,
        tree: String,
        request_id: Option<String>,
    ) -> std::result::Result<String, JsError> {
        Ok(wire::moved(attachment, tree, request_id)?)
    }

    pub fn wire_detached(attachment: u64) -> std::result::Result<String, JsError> {
        Ok(wire::detached(attachment)?)
    }

    pub fn wire_draft_accepted(
        attachment: u64,
        seq: u64,
        client_id: &str,
        draft: &str,
        mode: &str,
    ) -> std::result::Result<String, JsError> {
        let mode = match mode {
            "follow_up" => SubmitMode::FollowUp,
            "steer" => SubmitMode::Steer,
            _ => SubmitMode::Prompt,
        };
        Ok(wire::draft_accepted(
            attachment,
            seq,
            client_id.parse()?,
            draft,
            mode,
        )?)
    }

    pub fn wire_queue(
        attachment: u64,
        seq: u64,
        items: &str,
    ) -> std::result::Result<String, JsError> {
        Ok(wire::queue_snapshot(attachment, seq, items)?)
    }

    pub fn wire_prompt_correlation_reset(
        attachment: u64,
        seq: u64,
    ) -> std::result::Result<String, JsError> {
        Ok(wire::prompt_correlation_reset(attachment, seq)?)
    }

    pub fn wire_queue_edit(
        attachment: u64,
        seq: u64,
        id: String,
        applied: bool,
    ) -> std::result::Result<String, JsError> {
        Ok(wire::queue_edit(attachment, seq, id, applied)?)
    }

    pub fn wire_topology(
        attachment: u64,
        seq: u64,
        tree: &str,
    ) -> std::result::Result<String, JsError> {
        Ok(wire::topology_snapshot(attachment, seq, tree)?)
    }

    /// The `call_detail` event for one request's Tree target and Line read.
    pub fn wire_call_detail(
        attachment: u64,
        seq: u64,
        answer: &str,
    ) -> std::result::Result<String, JsError> {
        Ok(wire::call_detail(attachment, seq, answer)?)
    }

    pub fn wire_blob_refused(id: String, reason: &str) -> std::result::Result<String, JsError> {
        Ok(wire::blob_refused(id, reason)?)
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "wasm_bindgen passes exported arguments by value"
    )]
    pub fn rename_session(
        &self,
        session: &str,
        title: Option<String>,
        now: i64,
    ) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.rename_session(session, title.as_deref(), now))?)
    }

    pub fn archive_session(
        &self,
        session: &str,
        archived: bool,
        now: i64,
    ) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.archive_session(session, archived, now))?)
    }

    pub fn delete_session(&self, session: &str, now: i64) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.delete_session(session, now))?)
    }

    /// Prunes aged control replay fences and staged blobs.
    pub fn sweep(&self, now: i64) -> std::result::Result<(), JsError> {
        Ok(self.run(|home| home.sweep(now))?)
    }

    /// The owner's diagnostics from Home's own store, with this
    /// activation's identity and the protocols this build speaks.
    pub fn diagnostics(&self) -> std::result::Result<String, JsError> {
        let home = self
            .home
            .as_ref()
            .map_err(|_| JsError::new("home is not admitted"))?;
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
    #[expect(
        clippy::needless_pass_by_value,
        reason = "wasm_bindgen passes exported arguments by value"
    )]
    pub fn export_document(
        &self,
        session: &str,
        title: Option<String>,
        source: &str,
        reply: &str,
    ) -> std::result::Result<ExportedSession, JsError> {
        let home = self
            .home
            .as_ref()
            .map_err(|_| JsError::new("home is not admitted"))?;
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

    /// The storage key of the history staged for the seed
    /// `(line, head, digest)`.
    pub fn import_stage_key(line: &str, head: &str, digest: &str) -> String {
        plakd_core::hosted::cloud::home::stage_key(line, head, digest)
    }

    pub fn find_session_tree(&self, session: &str) -> std::result::Result<Option<String>, JsError> {
        Ok(self.run(|home| Ok(home.find_session(session)?.map(|(_, tree_id, _)| tree_id)))?)
    }

    pub fn has_pending_tree_outbox(&self, tree_id: &str) -> std::result::Result<bool, JsError> {
        Ok(self.run(|home| home.has_pending_tree_outbox(tree_id))?)
    }

    pub fn record_usage(&self, event: &str, now: i64) -> std::result::Result<bool, JsError> {
        let event: UsageEvent = serde_json::from_str(event)?;
        Ok(self.run(|home| home.record_usage(&event, now))?)
    }

    /// Indexes one line's committed prose; returns how many entries were new.
    pub fn index_history(&self, batch: &str) -> std::result::Result<u32, JsError> {
        let batch: HistoryBatch = serde_json::from_str(batch)?;
        let inserted = self.run(|home| home.index_history(&batch))?;
        Ok(u32::try_from(inserted).unwrap_or(u32::MAX))
    }

    /// Answers one history tool call in a transaction that rolls back.
    pub fn history_tool(&self, call: &str) -> std::result::Result<String, JsError> {
        let call: HistoryToolCall = serde_json::from_str(call)?;
        let home = self
            .home
            .as_ref()
            .map_err(|_| JsError::new("home is not admitted"))?;
        encode(&home.history_tool(&self.database, &call)?)
    }

    /// The MCP listing a line offered under `key`, judged at `now`, as JSON
    /// text: `null` when Home keeps none.
    pub fn mcp_listing(&self, key: &str, now: i64) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.mcp_listing(key, now))?)
    }

    /// Records a line's report on one MCP server's listing; returns whether
    /// Home kept it.
    pub fn record_mcp_listing(
        &self,
        key: &str,
        report: &str,
        now: i64,
    ) -> std::result::Result<bool, JsError> {
        let report: McpListingReport = serde_json::from_str(report)?;
        Ok(self.run(|home| home.record_mcp_listing(key, &report, now))?)
    }

    pub fn usage_rollups(&self, now: i64) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.usage_rollups(now))?)
    }

    pub fn stage_command_images(
        &self,
        command_id: &str,
        images_json: &str,
        now: i64,
    ) -> std::result::Result<bool, JsError> {
        let Ok(staged) = decode_staged_images(images_json) else {
            return Ok(false);
        };
        Ok(self.run(|home| home.stage_command_images(command_id, &staged, now))?)
    }

    pub fn delete_command_images(&self, command_id: &str) -> std::result::Result<(), JsError> {
        Ok(self.run(|home| home.delete_command_images(command_id))?)
    }

    pub fn read_command_images(&self, command_id: &str) -> std::result::Result<String, JsError> {
        encode(&self.run(|home| home.read_command_images(command_id))?)
    }

    pub fn wire_status(
        id: u64,
        attachment: u64,
        baselines_sent: u64,
    ) -> std::result::Result<String, JsError> {
        encode(&wire::status(id, attachment, baselines_sent)?)
    }

    pub fn owns_tree(&self, id: &str) -> std::result::Result<bool, JsError> {
        Ok(self.run(|home| home.owns_tree(id))?)
    }

    pub fn project_directory(&self, frame: &str) -> std::result::Result<String, JsError> {
        let frame: DirectoryProjection = serde_json::from_str(frame)?;
        encode(&self.run(|home| home.project_directory(&frame))?)
    }

    pub fn reserve(
        &self,
        input: &HomeTreeRequest,
        now: i64,
    ) -> std::result::Result<String, JsError> {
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

    pub fn pending_delivery(&self, dst: &str) -> std::result::Result<String, JsError> {
        let (batch, ack) = self.run(|home| {
            let protocol = home.protocol();
            Ok((protocol.pending(dst, 1)?, protocol.ack_watermark(dst)?))
        })?;
        encode(&json!({"batch":batch,"ack":ack}))
    }

    pub fn settle_delivery(&self, receipt: &str, now: i64) -> std::result::Result<String, JsError> {
        let receipt = serde_json::from_str(receipt)?;
        let (acknowledgement, invalid_applied) =
            self.run(|home| home.settle_delivery(&receipt, now))?;
        encode(&json!({
            "settled": acknowledgement == Acknowledgement::Settled,
            "invalid_applied": invalid_applied,
        }))
    }

    pub fn retry_delivery(
        &self,
        dst: &str,
        seq: i64,
        deadline: i64,
    ) -> std::result::Result<(), JsError> {
        self.run(|home| home.protocol().retry_at(dst, seq, deadline))?;
        Ok(())
    }

    pub fn due_deliveries(&self, now: i64) -> std::result::Result<String, JsError> {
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

    pub fn schedule_socket_expiry(
        &self,
        deadline: Option<i64>,
    ) -> std::result::Result<Option<i64>, JsError> {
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
    pub fn read(text: &str) -> std::result::Result<Self, JsError> {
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

    #[wasm_bindgen(getter)]
    pub fn stage_key(&self) -> String {
        self.document.stage_key()
    }

    /// The root line's export reply its restored line seeds from.
    pub fn staged_reply(&self) -> std::result::Result<String, JsError> {
        Ok(self.document.staged_reply()?)
    }
}

impl HomeActivation {
    fn run<T>(
        &self,
        operation: impl FnOnce(HomeTransaction<'_, DoTransaction<'_>>) -> Result<T>,
    ) -> Result<T> {
        let home = self
            .home
            .as_ref()
            .map_err(|_| Error::Protocol("home is not admitted"))?;
        self.database.transaction(|tx| operation(home.bind(tx)?))
    }
}

fn decode_staged_images(images_json: &str) -> std::result::Result<Vec<StagedImageInput>, JsError> {
    #[derive(serde::Deserialize)]
    struct Input {
        name: String,
        media_type: String,
        data_base64: String,
    }
    let raw: Vec<Input> = serde_json::from_str(images_json)?;
    let mut staged = Vec::with_capacity(raw.len());
    for item in raw {
        let bytes = base64_decode(&item.data_base64)
            .map_err(|_| JsError::new("invalid staged image base64"))?;
        staged.push(StagedImageInput {
            name: item.name,
            media_type: item.media_type,
            bytes,
        });
    }
    Ok(staged)
}

fn base64_decode(input: &str) -> std::result::Result<Vec<u8>, base64::DecodeError> {
    base64::engine::general_purpose::STANDARD.decode(input)
}

fn encode(value: &impl Serialize) -> std::result::Result<String, JsError> {
    Ok(serde_json::to_string(value)?)
}
