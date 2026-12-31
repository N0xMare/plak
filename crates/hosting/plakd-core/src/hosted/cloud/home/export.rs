//! The session export document the hosted Home writes and restores
//! (chapter 02 section 2.5.1): one session's root conversation, its frozen
//! binding and placement, and its projected root transcript rows.
//!
//! Only the root line is carried. A restored session is a new tree whose
//! root line is seeded from the document through the same seeded creation a
//! fork uses; subagents, their histories and the tree's waits are not kept.

use std::borrow::Cow;

use plakd_wire_types::HostedSettings;
use plakd_wire_types::session_export::{FORMAT, PORTABLE_SESSION, PREVIOUS_VERSION, VERSION};
use serde::{Deserialize, Serialize};

use super::super::line::{ExportReply, HISTORY_RPC_BYTES, LineExport};
use super::super::runner::workspace::WorkspaceVerdict;
use super::super::sql::Bind::{Blob, I64, Text};
use super::super::sql::{Sql, sql_i64};
use super::super::tree::ForkSource;
use super::super::{Error, Result};
use super::sessions::{SessionCreation, request_uuid, workspace_refusal};
use super::{HomeTransaction, IngressIdentity};
use crate::hosted::account::{AccountRef, Vertical};
use crate::hosted::sessions::digest_parts;
use crate::orchestration::epoch::OrchestrationSnapshot;

/// Maximum bytes stored in one `home_import_chunk` BLOB row (well under DO SQLite cell limits).
pub const IMPORT_CHUNK_BYTES: usize = 128 * 1024;

/// Home staged-import tables added in schema revision 6.
pub(super) const V6_SCHEMA: &[(&str, &str)] = &[
    (
        "home_import_stage",
        "CREATE TABLE home_import_stage(stage_key TEXT PRIMARY KEY, chunks INTEGER NOT NULL,
         size INTEGER NOT NULL) WITHOUT ROWID",
    ),
    (
        "home_import_chunk",
        "CREATE TABLE home_import_chunk(stage_key TEXT NOT NULL, chunk_idx INTEGER NOT NULL,
         data BLOB NOT NULL, PRIMARY KEY(stage_key,chunk_idx)) WITHOUT ROWID",
    ),
    (
        "home_import_hold",
        "CREATE TABLE home_import_hold(tree_id TEXT PRIMARY KEY, stage_key TEXT NOT NULL) WITHOUT ROWID",
    ),
];

/// Home staged-import indexes added in schema revision 6.
pub(super) const V6_INDEXES: &[&str] =
    &["CREATE INDEX IF NOT EXISTS home_import_hold_stage ON home_import_hold(stage_key)"];

/// One exported session, version [`VERSION`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionExport {
    /// [`FORMAT`].
    pub format: String,
    /// [`VERSION`].
    pub version: u32,
    /// [`PORTABLE_SESSION`].
    pub kind: String,
    /// The home that wrote it. Default import restores it only on that home,
    /// since the binding names that home's settings revision; owner-authorized
    /// adoption rebinds the session to the target home, runner and latest
    /// compatible settings revision.
    pub home_id: String,
    /// The exported session.
    pub session: String,
    /// The title the user gave the session; an import does not restore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The root's committed head, frozen binding, placement and transcript.
    pub source: ForkSource,
    /// The root line's history at that head, with its seed commitment.
    pub export: LineExport,
}

/// Why a session could not be exported or a document cannot be restored.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DocumentRefusal {
    /// The document is not a restorable export of this build.
    Invalid(String),
    /// The root line refused to export its head.
    Unexportable {
        /// The line's redacted reason.
        reason: String,
        /// Background processes hold the head; a later head may export.
        processes: bool,
    },
}

impl SessionExport {
    /// Assembles the document from the root's fork source and its line's
    /// export reply, as JSON text.
    ///
    /// # Errors
    /// Refuses an export of another line or head, or a line that refused;
    /// returns an error when either input does not decode.
    pub fn assemble(
        home_id: &str,
        session: &str,
        title: Option<String>,
        source: ForkSource,
        reply: &str,
    ) -> Result<std::result::Result<String, DocumentRefusal>> {
        let export = match serde_json::from_str::<ExportReply>(reply)? {
            ExportReply::Export(export) => *export,
            ExportReply::Refused { reason, processes } => {
                return Ok(Err(DocumentRefusal::Unexportable { reason, processes }));
            }
        };
        if export.line != source.source_line || export.head != source.source_head {
            return Ok(Err(DocumentRefusal::Invalid(
                "the root line exported another head".to_owned(),
            )));
        }
        let document = Self {
            format: FORMAT.to_owned(),
            version: VERSION,
            kind: PORTABLE_SESSION.to_owned(),
            home_id: home_id.to_owned(),
            session: session.to_owned(),
            title,
            source,
            export,
        };
        Ok(Ok(serde_json::to_string(&document)?))
    }

    /// Reads a document this Home may restore: format, version and kind,
    /// and a history that is the export of the head the binding names. The
    /// history itself is admitted later by its seed commitment.
    ///
    /// # Errors
    /// Returns the refusal, naming what is wrong.
    pub fn read(text: &str) -> std::result::Result<Self, DocumentRefusal> {
        let invalid = |message: String| DocumentRefusal::Invalid(message);
        let envelope = plakd_wire_types::session_export::Envelope::read(text.as_bytes())
            .map_err(|error| invalid(format!("not a session export document: {error}")))?;
        if !envelope.admitted() {
            return Err(invalid(format!(
                "not a portable session export of version {VERSION} or {PREVIOUS_VERSION}"
            )));
        }
        if envelope.version == PREVIOUS_VERSION {
            return Err(invalid(format!(
                "version {PREVIOUS_VERSION} documents were written before the runtime format \
                 cut, and this host cannot restore them"
            )));
        }
        let document: Self = serde_json::from_str(text)
            .map_err(|error| invalid(format!("invalid version {VERSION} document: {error}")))?;
        let digest = &document.export.history_digest;
        if document.export.line != document.source.source_line
            || document.export.head != document.source.source_head
            || digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(invalid(
                "the history is not the export of the head the document names".to_owned(),
            ));
        }
        Ok(document)
    }

    /// The Home storage key its staged history is kept under while the
    /// restored root line seeds from it.
    #[must_use]
    pub fn stage_key(&self) -> String {
        stage_key(
            self.export.line.as_str(),
            &self.export.head,
            &self.export.history_digest,
        )
    }

    /// The root line's export reply, as the restored line's seed reads it.
    ///
    /// # Errors
    /// Returns an error if it cannot be encoded.
    pub fn staged_reply(&self) -> Result<String> {
        Ok(serde_json::to_string(&StagedReply {
            export: &self.export,
        })?)
    }

    /// Exact serialized UTF-8 byte length of [`Self::staged_reply`] without
    /// allocating a buffer for the encoded JSON.
    ///
    /// # Errors
    /// Returns an error if the export cannot be encoded.
    pub fn staged_reply_len(&self) -> Result<usize> {
        let mut counter = CountingWriter(0);
        serde_json::to_writer(
            &mut counter,
            &StagedReply {
                export: &self.export,
            },
        )?;
        Ok(counter.0)
    }
}

#[derive(Serialize)]
struct StagedReply<'a> {
    export: &'a LineExport,
}

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The key of a staged history for the seed `(line, head, digest)`.
#[must_use]
pub fn stage_key(line: &str, head: &str, digest: &str) -> String {
    digest_parts(&["home-import", line, head, digest])
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// Stages chunked root-history `bytes` under `stage_key` and records a
    /// refcounted hold for `tree_id` inside the current SQLite transaction.
    /// If `stage_key` is already staged, its chunks are reused and only the
    /// hold for `tree_id` is added.
    pub(crate) fn stage_import(&self, tree_id: &str, stage_key: &str, bytes: &[u8]) -> Result<()> {
        if tree_id.is_empty()
            || tree_id.len() > 128
            || stage_key.is_empty()
            || stage_key.len() > 128
            || bytes.is_empty()
        {
            return Err(Error::Protocol("malformed import stage"));
        }
        if bytes.len() > HISTORY_RPC_BYTES {
            return Err(Error::Protocol("history exceeds the object RPC limit"));
        }
        let tx = self.object.sql();
        let existing = tx.optional(
            concat!(
                "SELECT ",
                sql_i64!("chunks"),
                ",",
                sql_i64!("size"),
                " FROM home_import_stage WHERE stage_key=?1"
            ),
            &[Text(stage_key)],
            |row| Ok((row.i64(0)?, row.i64(1)?)),
        )?;
        let size = i64::try_from(bytes.len()).map_err(|_| Error::CounterExhausted)?;
        if let Some((_, existing_size)) = existing {
            if existing_size != size {
                return Err(Error::Protocol("conflicting staged import size"));
            }
        } else {
            let chunks = bytes.chunks(IMPORT_CHUNK_BYTES);
            let chunk_count = i64::try_from(chunks.len()).map_err(|_| Error::CounterExhausted)?;
            tx.run(
                "INSERT INTO home_import_stage(stage_key,chunks,size) VALUES(?1,?2,?3)",
                &[Text(stage_key), I64(chunk_count), I64(size)],
            )?;
            for (index, chunk) in chunks.enumerate() {
                let chunk_idx = i64::try_from(index).map_err(|_| Error::CounterExhausted)?;
                tx.run(
                    "INSERT INTO home_import_chunk(stage_key,chunk_idx,data) VALUES(?1,?2,?3)",
                    &[Text(stage_key), I64(chunk_idx), Blob(chunk)],
                )?;
            }
        }
        tx.run(
            "INSERT OR IGNORE INTO home_import_hold(tree_id,stage_key) VALUES(?1,?2)",
            &[Text(tree_id), Text(stage_key)],
        )?;
        Ok(())
    }

    /// Reassembles the staged root-history export reply for `stage_key`, or
    /// `None` when nothing is staged for it.
    pub fn read_import_stage(&self, stage_key: &str) -> Result<Option<String>> {
        if stage_key.is_empty() || stage_key.len() > 128 {
            return Err(Error::Protocol("malformed import stage key"));
        }
        let tx = self.object.sql();
        let Some((chunks, size)) = tx.optional(
            concat!(
                "SELECT ",
                sql_i64!("chunks"),
                ",",
                sql_i64!("size"),
                " FROM home_import_stage WHERE stage_key=?1"
            ),
            &[Text(stage_key)],
            |row| Ok((row.i64(0)?, row.i64(1)?)),
        )?
        else {
            return Ok(None);
        };
        let has_hold = tx
            .optional(
                "SELECT tree_id FROM home_import_hold WHERE stage_key=?1 LIMIT 1",
                &[Text(stage_key)],
                |_| Ok(()),
            )?
            .is_some();
        if chunks <= 0 || size <= 0 || !has_hold {
            return Err(Error::Protocol("incomplete import"));
        }
        let expected_size =
            usize::try_from(size).map_err(|_| Error::Protocol("incomplete import"))?;
        if expected_size > HISTORY_RPC_BYTES {
            return Err(Error::Protocol("history exceeds the object RPC limit"));
        }
        let mut assembled = Vec::with_capacity(expected_size);
        let mut next_idx: i64 = 0;
        let mut missing_chunk = false;
        let mut overflow = false;
        tx.visit(
            concat!(
                "SELECT ",
                sql_i64!("chunk_idx"),
                ",data FROM home_import_chunk WHERE stage_key=?1 ORDER BY chunk_idx ASC"
            ),
            &[Text(stage_key)],
            |row| {
                let idx = row.i64(0)?;
                let chunk = row.blob(1)?;
                if idx != next_idx || chunk.is_empty() {
                    missing_chunk = true;
                    return Ok(());
                }
                next_idx = next_idx.saturating_add(1);
                if assembled.len().saturating_add(chunk.len()) > HISTORY_RPC_BYTES {
                    overflow = true;
                    return Ok(());
                }
                assembled.extend_from_slice(chunk);
                Ok(())
            },
        )?;
        if missing_chunk || next_idx != chunks {
            return Err(Error::Protocol("missing import chunk"));
        }
        if overflow {
            return Err(Error::Protocol("history exceeds the object RPC limit"));
        }
        if assembled.len() != expected_size {
            return Err(Error::Protocol("incomplete import"));
        }
        String::from_utf8(assembled)
            .map(Some)
            .map_err(|_| Error::Protocol("staged import is not valid UTF-8"))
    }

    /// Drops `tree_id`'s hold on its staged import history, deleting the
    /// staged metadata and all chunks when the last hold is released.
    /// Returns `true` when `tree_id` held a staged import.
    pub fn release_import(&self, tree_id: &str) -> Result<bool> {
        if tree_id.is_empty() || tree_id.len() > 128 {
            return Ok(false);
        }
        let tx = self.object.sql();
        let Some(stage_key) = tx.optional(
            "SELECT stage_key FROM home_import_hold WHERE tree_id=?1",
            &[Text(tree_id)],
            |row| Ok(row.text(0)?.to_owned()),
        )?
        else {
            return Ok(false);
        };
        tx.run(
            "DELETE FROM home_import_hold WHERE tree_id=?1",
            &[Text(tree_id)],
        )?;
        let still_held = tx
            .optional(
                "SELECT tree_id FROM home_import_hold WHERE stage_key=?1 LIMIT 1",
                &[Text(&stage_key)],
                |_| Ok(()),
            )?
            .is_some();
        if !still_held {
            tx.run(
                "DELETE FROM home_import_chunk WHERE stage_key=?1",
                &[Text(&stage_key)],
            )?;
            tx.run(
                "DELETE FROM home_import_stage WHERE stage_key=?1",
                &[Text(&stage_key)],
            )?;
        }
        Ok(true)
    }

    /// Reserve a new session restored from `document` under the owner's
    /// `request_id`, on the document's runner, workspace and frozen binding,
    /// atomically staging its root history in SQLite in the same transaction.
    /// `workspace` is the runner's verdict on the document's workspace, read
    /// before this transaction.
    pub fn import_session(
        &self,
        identity: &IngressIdentity,
        request_id: &str,
        document: &SessionExport,
        workspace: &WorkspaceVerdict,
        candidate_tree_id: &str,
        candidate_session_id: &str,
        now: i64,
    ) -> Result<SessionCreation> {
        self.import_session_mode(
            identity,
            request_id,
            document,
            false,
            None,
            workspace,
            candidate_tree_id,
            candidate_session_id,
            now,
        )
    }

    /// Reserve a new session adopted from another home's export `document`
    /// under the owner's `request_id`. Looks up this home's currently paired
    /// runner by `runner.name` (requiring it to match `checked_machine` when
    /// supplied), rebinds `runner.runner_id` to that paired machine and
    /// `settings_revision` to this home's latest settings revision, and
    /// atomically stages the root history in SQLite while preserving the
    /// frozen binding, seed commitment and workspace consent checks.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors import_session with the pre-checked target machine"
    )]
    pub fn adopt_session(
        &self,
        identity: &IngressIdentity,
        request_id: &str,
        document: &SessionExport,
        checked_machine: Option<&str>,
        workspace: &WorkspaceVerdict,
        candidate_tree_id: &str,
        candidate_session_id: &str,
        now: i64,
    ) -> Result<SessionCreation> {
        self.import_session_mode(
            identity,
            request_id,
            document,
            true,
            checked_machine,
            workspace,
            candidate_tree_id,
            candidate_session_id,
            now,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared transaction path for strict and adopted session imports"
    )]
    fn import_session_mode(
        &self,
        identity: &IngressIdentity,
        request_id: &str,
        document: &SessionExport,
        adopt: bool,
        checked_machine: Option<&str>,
        workspace: &WorkspaceVerdict,
        candidate_tree_id: &str,
        candidate_session_id: &str,
        now: i64,
    ) -> Result<SessionCreation> {
        let refused = |message: String| {
            Ok(SessionCreation::Refused {
                code: None,
                message: Some(message),
            })
        };
        if !request_uuid(request_id) {
            return Err(Error::Protocol("invalid import request id"));
        }
        let mode = if adopt { "import_adopt" } else { "import" };
        let input = serde_json::to_string(&(
            &identity.principal,
            mode,
            request_id,
            &document.export.line,
            &document.export.head,
            &document.export.history_digest,
        ))?;
        if let Some(recorded) = self.recorded_creation(request_id, &input)? {
            return Ok(recorded);
        }
        let source = &document.source;
        let runner = &source.runner;
        let resolved_source = if adopt {
            let Some(pin) = self.runner_pin(&runner.name)? else {
                return refused(format!(
                    "runner `{}` is not paired with this home",
                    runner.name
                ));
            };
            if checked_machine.is_some_and(|machine| machine != pin.machine) {
                return refused(format!(
                    "runner `{}` pairing changed during import; try again",
                    runner.name
                ));
            }
            let latest = self.settings()?;
            let Some(target_settings) = latest.document.as_ref().filter(|_| latest.revision > 0)
            else {
                return refused(
                    "this home has no settings revision; push settings first".to_owned(),
                );
            };
            if let Some(reason) =
                adopted_settings_refusal(target_settings, latest.revision, &source.profile.epoch)
            {
                return refused(reason);
            }
            let mut adopted = source.clone();
            adopted.runner.runner_id = pin.machine;
            adopted.settings_revision = latest.revision;
            Cow::Owned(adopted)
        } else {
            if document.home_id != self.home_id {
                return refused(format!(
                    "the document was exported by home `{}`; only that home restores it",
                    document.home_id
                ));
            }
            if self
                .runner_pin(&runner.name)?
                .is_none_or(|pin| pin.machine != runner.runner_id)
            {
                return refused(format!(
                    "runner `{}` is no longer paired with machine `{}`",
                    runner.name, runner.runner_id
                ));
            }
            if self.settings_at(source.settings_revision)?.is_none() {
                return refused(format!(
                    "settings revision {} is not in this home",
                    source.settings_revision
                ));
            }
            Cow::Borrowed(source)
        };
        if let Some(refused) = workspace_refusal(&runner.name, workspace)? {
            return Ok(refused);
        }
        let staged = document.staged_reply()?;
        if staged.len() > HISTORY_RPC_BYTES {
            return refused("history exceeds the object RPC limit".to_owned());
        }
        self.stage_import(candidate_tree_id, &document.stage_key(), staged.as_bytes())?;
        self.reserve_seeded(
            request_id,
            &input,
            resolved_source.as_ref(),
            &document.export.history_digest,
            candidate_tree_id,
            candidate_session_id,
            now,
        )
    }
}

fn adopted_settings_refusal(
    settings: &HostedSettings,
    revision: u64,
    epoch: &OrchestrationSnapshot,
) -> Option<String> {
    let Some(root_name) = epoch.root_template.as_deref() else {
        return Some("adopted session has no root template".to_owned());
    };
    if let Some(reason) = template_compatibility_refusal(
        settings,
        revision,
        "root template",
        root_name,
        &epoch.root_tuple,
        &epoch.root_account,
    ) {
        return Some(reason);
    }
    for (name, binding) in &epoch.roster {
        if let Some(reason) = template_compatibility_refusal(
            settings,
            revision,
            "template",
            name.as_str(),
            &binding.tuple_id,
            &binding.account,
        ) {
            return Some(reason);
        }
    }
    None
}

fn template_compatibility_refusal(
    settings: &HostedSettings,
    revision: u64,
    role: &str,
    name: &str,
    expected_model: &str,
    expected_account: &str,
) -> Option<String> {
    let Some(template) = settings.templates.get(name) else {
        return Some(format!(
            "settings revision {revision} does not define {role} `{name}`; push matching settings first"
        ));
    };
    if template.model != expected_model {
        return Some(format!(
            "settings revision {revision} binds {role} `{name}` to model `{}` instead of `{expected_model}`; push matching settings first",
            template.model
        ));
    }
    let account_matches = match (
        template.account.parse::<AccountRef>(),
        expected_account.parse::<AccountRef>(),
    ) {
        (Ok(template_account), Ok(bound_account)) => {
            if template_account.vertical() != bound_account.vertical() {
                false
            } else if template_account.vertical() == Vertical::OpenAiCompat
                && settings.openai_compat.is_none()
            {
                return Some(format!(
                    "settings revision {revision} has no `openai_compat` endpoint for {role} `{name}`; push matching settings first"
                ));
            } else {
                true
            }
        }
        (Err(_), Err(_)) => template.account == expected_account,
        _ => false,
    };
    if !account_matches {
        let expected_kind = expected_account
            .parse::<AccountRef>()
            .map_or(expected_account, |account| account.vertical().as_str());
        return Some(format!(
            "settings revision {revision} binds {role} `{name}` to account `{}` instead of `{expected_kind}`; push matching settings first",
            template.account
        ));
    }
    None
}
