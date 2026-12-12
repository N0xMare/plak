//! Command effects carried by the object protocol's outbox. These are not
//! a second dispatch queue: the immutable tree intent is the source of the
//! body, and the transport owns sequencing, redelivery and receipt order.

use serde::{Deserialize, Serialize};

use crate::hosted::sessions::digest_parts;
use crate::hosted::sessions::projector::SubmissionKind;
use crate::orchestration::store::sql::{Error, OptionalExtension as _, Result, Sql, params};
use crate::orchestration::tree::{AgentCommand, NodeLineId};

use super::{encode, session::bind_identity};

/// The exact command body for a coordinator-to-line effect.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandEffect {
    /// The bound line; never re-resolve it to the node's current head on replay.
    pub line_id: NodeLineId,
    /// The exact line checkpoint known when the command was staged.
    pub expected_locator: Option<String>,
    /// The recipient attempt, as a receiver expectation. Roots have none.
    pub expected_attempt: Option<crate::orchestration::protocol::AttemptId>,
    /// The immutable tree command, before its feed records any disposition.
    pub command: AgentCommand,
    /// The root submission, if this is a product root batch.
    pub root: Option<RootCommandSubmission>,
}

/// The product-side identity of a root command effect.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootCommandSubmission {
    /// The product session that admitted the submission.
    pub session_id: String,
    /// The runtime command the submission carries.
    pub kind: SubmissionKind,
    /// The exact turn targeted by a steer, if any.
    pub target_turn_id: Option<String>,
}

/// Results of dispatch distinct from the eventual terminal turn result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectOutcome {
    /// The line admitted the command, including an exact duplicate.
    Accepted,
    /// The line definitively did not admit the command.
    Rejected,
    /// The outcome is unresolved; another identity must not retry it. The
    /// receipt is terminal: a later outcome for the same effect is refused.
    OutcomeUnknown,
}

/// The protocol identity of the line object an effect is addressed to.
#[must_use]
pub fn line_object(line: &NodeLineId) -> String {
    format!("line:{}", line.as_str())
}

/// Whether the command's delivery receipt is bound.
pub(super) fn receipted(db: &impl Sql, tree: &str, command_id: &str) -> Result<bool> {
    Ok(db
        .one(
            "SELECT kind FROM identity_bindings WHERE identity=?1 AND kind='delivery' AND owner_session_id=?2",
            params![format!("plak:effect-receipt:{command_id}"), tree],
            |row| row.get::<String>(0),
        )
        .optional()?
        .is_some())
}

pub(super) fn receipt(
    db: &impl Sql,
    tree: &str,
    effect: &CommandEffect,
    receipt_id: &str,
    outcome: EffectOutcome,
) -> Result<bool> {
    if receipt_id.is_empty() || receipt_id.len() > 128 || !effect.command.unresolved() {
        return Err(Error::Shape);
    }
    let effect_bytes = encode(effect)?;
    let outcome_bytes = encode(&outcome)?;
    let digest = digest_parts(&[&effect_bytes, receipt_id, &outcome_bytes]);
    let key = format!("plak:effect-receipt:{}", effect.command.command_id);
    let prior = db.one(
        "SELECT binding_digest FROM identity_bindings WHERE identity=?1 AND kind='delivery' AND owner_session_id=?2",
        params![key, tree], |row| row.get::<String>(0),
    ).optional()?;
    if let Some(prior) = prior {
        return if prior == digest {
            Ok(false)
        } else {
            Err(Error::Shape)
        };
    }
    let disposition = match outcome {
        EffectOutcome::Rejected => "rejected",
        EffectOutcome::Accepted | EffectOutcome::OutcomeUnknown => "product_committed",
    };
    if !bind_identity(db, "delivery", &key, tree, &digest, Some(disposition), None)? {
        return Err(Error::Shape);
    }
    Ok(true)
}
