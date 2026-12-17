use super::{
    Envelope, Object, ProductAgentTree, Result, Sql, Text, TreeStoreError, bind_identity, encode,
};
use crate::hosted::cloud::{Error, Expectations, Receipt, Settlement};
use crate::hosted::product::{CommandEffect, EffectOutcome, RootCommandSubmission, line_object};
use crate::hosted::sessions::{digest_parts, projector::SubmissionKind};
use crate::orchestration::tree::AgentCommandKind;

impl From<Error> for TreeStoreError {
    fn from(error: Error) -> Self {
        match error {
            Error::Sql(error) => error.into(),
            Error::StaleGeneration => {
                TreeStoreError::not_in_custody("stale tree coordinator generation")
            }
            Error::MessageIdInUse => TreeStoreError {
                kind: crate::orchestration::tree::TreeStoreErrorKind::MessageIdInUse,
                detail: "command effect identity is already pending or settled".to_owned(),
            },
            Error::Operation(error) => match error.downcast::<TreeStoreError>() {
                Ok(error) => *error,
                Err(error) => {
                    TreeStoreError::unavailable(format!("coordinator object operation: {error}"))
                }
            },
            error => TreeStoreError::unavailable(format!("coordinator object protocol: {error}")),
        }
    }
}

/// Whether a root command is `submitted` as the operator wrote it, followed
/// by exactly one child-mail block per message of its batch when it has one.
pub(in super::super) fn carries_submission(
    command: &crate::orchestration::tree::AgentCommand,
    submitted: &str,
) -> bool {
    if command.message_ids.is_empty() {
        return command.text == submitted;
    }
    crate::hosted::projection_text::split_child_mail(&command.text)
        .is_some_and(|(own, rows)| own == submitted && rows.len() == command.message_ids.len())
}
/// Queues a staged effect on the coordinator's object protocol outbox
/// in this publication, addressed to the effect's line object. The
/// command id is the message id, and the staged line head is the
/// receiver's expectation. Delivery happens only after commit.
pub(in super::super) fn enqueue_effect(
    tx: &impl Sql,
    outbox: &Object,
    effect: &CommandEffect,
    first_retry_at: i64,
) -> Result<Envelope> {
    let expect = Expectations {
        line_head: effect.expected_locator.clone(),
        attempt: effect.expected_attempt.clone(),
        ..Expectations::default()
    };
    outbox
        .bind(tx)
        .and_then(|protocol| {
            protocol.enqueue(
                &line_object(&effect.line_id),
                &effect.command.command_id,
                expect,
                first_retry_at,
                |_| Ok(serde_json::to_value(effect)?),
            )
        })
        .map_err(Into::into)
}

/// Builds an effect for the transport outbox from the proposed tree and
/// optional root product session. Call before committing either journal.
pub(in super::super) fn command_effect(
    tx: &impl Sql,
    tree: &ProductAgentTree,
    id: &str,
) -> Result<CommandEffect> {
    let command = tree
        .command(id)
        .filter(|command| command.unresolved())
        .ok_or_else(|| TreeStoreError::corrupt("command effect has no pending tree intent"))?;
    let node = tree
        .node(&command.recipient)
        .map_err(|_| TreeStoreError::corrupt("command recipient is missing"))?;
    let line = node
        .line_id
        .as_ref()
        .ok_or_else(|| TreeStoreError::corrupt("command recipient has no bound line"))?;
    let (expected_locator, root) = match (command.kind, command.recipient == tree.root_agent_id) {
        (AgentCommandKind::RootBatch, true) => {
            let session = super::root_session(tx, tree)?;
            let root = &session.id;
            if session.node.agent_id != command.recipient {
                return Err(TreeStoreError::corrupt(
                    "root submission names a different node",
                ));
            }
            let submission = super::submission(tx, root, id)?
                .filter(|submission| carries_submission(command, &submission.canonical_command))
                .ok_or_else(|| {
                    TreeStoreError::corrupt("root command does not match its product submission")
                })?;
            let head = if matches!(
                submission.kind,
                SubmissionKind::SendNowSteer | SubmissionKind::HostWake
            ) || submission.target_turn_id.is_some()
            {
                // Mid-turn steers, queued follow-ups and host wakes are
                // fenced by turn/queue admission in Line, not by a stale
                // checkpoint locator that moves while a turn streams or
                // settles.
                None
            } else {
                super::view_state(tx, root)?.map_or(session.locator, |(_, views)| {
                    views.projected_locator(session.locator)
                })
            };
            (
                head.map(|locator| locator.to_string()),
                Some(RootCommandSubmission {
                    session_id: root.to_owned(),
                    kind: submission.kind,
                    target_turn_id: submission.target_turn_id,
                }),
            )
        }
        (AgentCommandKind::RootBatch, false) | (_, true) => {
            return Err(TreeStoreError::corrupt(
                "command effect names a different role",
            ));
        }
        (_, false) => (node.session_locator.clone(), None),
    };
    // A follow-up opens the child's next attempt, which its line adopts
    // only on accepting it: the line still serves the attempt before.
    let expected_attempt = match command.kind {
        AgentCommandKind::Followup => command
            .attempt_id
            .as_ref()
            .and_then(|attempt| tree.attempts().get(attempt))
            .and_then(|attempt| attempt.retry_of.clone())
            .map(Some)
            .ok_or_else(|| TreeStoreError::corrupt("followup names no previous attempt"))?,
        _ => command.attempt_id.clone(),
    };
    Ok(CommandEffect {
        line_id: line.clone(),
        expected_locator,
        expected_attempt,
        command: command.clone(),
        root,
    })
}

fn prior(tx: &impl Sql, tree: &ProductAgentTree, command: &str) -> Result<Option<String>> {
    Ok(tx.optional(
        "SELECT binding_digest FROM identity_bindings WHERE identity=?1 AND kind='delivery' AND owner_session_id=?2",
        &[Text(&format!("plak:effect-receipt:{command}")), Text(&tree.tree_id)],
        |row| Ok(row.text(0)?.to_owned()),
    )?)
}

pub(in super::super) fn reject_unready_root(
    tx: &impl Sql,
    tree: &ProductAgentTree,
    command: &str,
    receipt: &str,
) -> Result<()> {
    if prior(tx, tree, command)?.is_none() {
        let effect = command_effect(tx, tree, command)?;
        acknowledge_effect(tx, tree, &effect, receipt, EffectOutcome::Rejected)?;
    }
    Ok(())
}

/// The first outcome, including OutcomeUnknown, is terminal for this exact effect.
pub(super) fn acknowledge_effect(
    tx: &impl Sql,
    tree: &ProductAgentTree,
    effect: &CommandEffect,
    receipt: &str,
    outcome: EffectOutcome,
) -> Result<bool> {
    if receipt.is_empty() || receipt.len() > 128 || !effect.command.unresolved() {
        return Err(TreeStoreError::corrupt("invalid command receipt"));
    }
    let digest = digest_parts(&[&encode(effect)?, receipt, &encode(&outcome)?]);
    let command = &effect.command.command_id;
    if let Some(stored) = prior(tx, tree, command)? {
        if stored != digest {
            return Err(TreeStoreError::corrupt("contradictory command receipt"));
        }
        return Ok(false);
    }
    let disposition = match outcome {
        EffectOutcome::Rejected => "rejected",
        EffectOutcome::Accepted | EffectOutcome::OutcomeUnknown => "product_committed",
    };
    bind_identity(
        tx,
        "delivery",
        &format!("plak:effect-receipt:{command}"),
        &tree.tree_id,
        &digest,
        Some(disposition),
    )?;
    Ok(true)
}

pub(in super::super) fn settle_effect(
    tx: &impl Sql,
    tree: &ProductAgentTree,
    frame: &Envelope,
    receipt: &Receipt,
) -> Result<(CommandEffect, EffectOutcome)> {
    let effect = super::super::decode(&frame.body)?;
    let outcome = match &receipt.settlement {
        Settlement::Applied(body) => super::super::decode(body)?,
        Settlement::Fenced => EffectOutcome::Rejected,
        Settlement::AlreadyApplied => {
            return Err(TreeStoreError::corrupt("missing original line receipt"));
        }
    };
    acknowledge_effect(tx, tree, &effect, &receipt.msg_id, outcome)?;
    Ok((effect, outcome))
}
