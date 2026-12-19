//! The session export document the hosted Home writes and restores
//! (chapter 02 section 2.5.1): one session's root conversation, its frozen
//! binding and placement, and its projected root transcript rows.
//!
//! Only the root line is carried. A restored session is a new tree whose
//! root line is seeded from the document through the same seeded creation a
//! fork uses; subagents, their histories and the tree's waits are not kept.

use plakd_wire_types::session_export::{FORMAT, PORTABLE_SESSION, PREVIOUS_VERSION, VERSION};
use serde::{Deserialize, Serialize};

use super::super::line::{ExportReply, LineExport};
use super::super::runner::workspace::WorkspaceVerdict;
use super::super::sql::Sql;
use super::super::tree::ForkSource;
use super::super::{Error, Result};
use super::sessions::{SessionCreation, request_uuid, workspace_refusal};
use super::{HomeTransaction, IngressIdentity};
use crate::hosted::sessions::digest_parts;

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
    /// The home that wrote it; only that home restores it, since the
    /// binding names that home's settings revision.
    pub home_id: String,
    /// The exported session.
    pub session: String,
    /// The session's title override, for the operator; not restored.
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
        Ok(serde_json::to_string(&ExportReply::Export(Box::new(
            self.export.clone(),
        )))?)
    }
}

/// The key of a staged history for the seed `(line, head, digest)`.
#[must_use]
pub fn stage_key(line: &str, head: &str, digest: &str) -> String {
    digest_parts(&["home-import", line, head, digest])
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// Reserve a new session restored from `document` under the owner's
    /// `request_id`, on the document's runner, workspace and frozen binding,
    /// seeded with its root history. `workspace` is the runner's verdict on
    /// the document's workspace, read before this transaction. The caller
    /// checked the owner and staged the history.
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
        let refused = |message: String| {
            Ok(SessionCreation::Refused {
                code: None,
                message: Some(message),
            })
        };
        if !request_uuid(request_id) {
            return Err(Error::Protocol("invalid import request id"));
        }
        let input = serde_json::to_string(&(
            &identity.principal,
            "import",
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
        let path = runner.workspace_root.to_string_lossy();
        if let Some(refused) = workspace_refusal(&runner.name, &path, workspace)? {
            return Ok(refused);
        }
        self.reserve_seeded(
            request_id,
            &input,
            source,
            &document.export.history_digest,
            candidate_tree_id,
            candidate_session_id,
            now,
        )
    }
}
