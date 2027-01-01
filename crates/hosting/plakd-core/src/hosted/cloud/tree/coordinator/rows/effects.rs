use super::{
    Envelope, Object, ProductAgentTree, Result, Sql, Text, TreeStoreError, bind_identity, encode,
};
use crate::hosted::cloud::{Error, Expectations, Receipt, Settlement};
use crate::hosted::product::{CommandEffect, EffectOutcome, RootCommandSubmission, line_object};
use crate::hosted::sessions::digest_parts;
use crate::orchestration::tree::{AgentCommandKind, hosted::starts_attempt_turn};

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
/// by exactly the mail of its batch when it has one.
pub(in super::super) fn carries_submission(
    command: &crate::orchestration::tree::AgentCommand,
    submitted: &str,
) -> bool {
    if command.message_ids.is_empty() {
        return command.text == submitted;
    }
    crate::hosted::projection_text::split_child_mail(&command.text, command.framed_mail())
        .is_some_and(|(own, _)| own == submitted)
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
            // A root command is fenced by the Line's turn and queue
            // admission, not by the head the tree last projected: that head
            // trails the Line's own commits, such as a turn that streams or
            // settles or a compaction that just published its successor.
            (
                None,
                Some(RootCommandSubmission {
                    session_id: root.to_owned(),
                    kind: submission.kind,
                    queue: super::super::account::queue_step(tree, &submission)?,
                    target_turn_id: submission.target_turn_id,
                }),
            )
        }
        // Mail joins the turn its line is running, however far that turn's
        // own commits moved the head the tree last projected.
        (AgentCommandKind::Wake, _) => (None, None),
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

/// The withdrawn starts of children that no fact settled although their line
/// refused them. One that is still on its way has no such receipt.
pub(in super::super) fn refused_starts(
    tx: &impl Sql,
    tree: &ProductAgentTree,
) -> Result<Vec<String>> {
    let mut refused = Vec::new();
    for command in tree.commands().values() {
        if command.withdrawn
            && command.fact.is_none()
            && starts_attempt_turn(command.kind)
            && tx
                .optional(
                    "SELECT identity FROM identity_bindings WHERE identity=?1 AND kind='delivery' AND owner_session_id=?2 AND terminal_disposition='rejected'",
                    &[
                        Text(&format!("plak:effect-receipt:{}", command.command_id)),
                        Text(&tree.tree_id),
                    ],
                    |_| Ok(()),
                )?
                .is_some()
        {
            refused.push(command.command_id.clone());
        }
    }
    Ok(refused)
}

pub(in super::super) fn reject_unready_root(
    tx: &impl Sql,
    outbox: &Object,
    tree: &ProductAgentTree,
    command: &str,
    receipt: &str,
) -> Result<()> {
    if prior(tx, tree, command)?.is_some() {
        return Ok(());
    }
    let effect = command_effect(tx, tree, command)?;
    // Leave commands already dispatched in the ordered outbox for their
    // authoritative line receipt so a synthetic refusal never collides with
    // the line's eventual receipt and jams the outbox.
    if outbox
        .bind(tx)?
        .is_pending(&line_object(&effect.line_id), command)?
    {
        return Ok(());
    }
    acknowledge_effect(tx, tree, &effect, receipt, EffectOutcome::Rejected)?;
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

pub(in super::super) fn prior_rejected(
    tx: &impl Sql,
    tree: &ProductAgentTree,
    command: &str,
) -> Result<bool> {
    Ok(tx
        .optional(
            "SELECT identity FROM identity_bindings WHERE identity=?1 AND kind='delivery' AND owner_session_id=?2 AND terminal_disposition='rejected'",
            &[
                Text(&format!("plak:effect-receipt:{command}")),
                Text(&tree.tree_id),
            ],
            |_| Ok(()),
        )?
        .is_some())
}

pub(in super::super) fn settle_effect(
    tx: &impl Sql,
    tree: &ProductAgentTree,
    frame: &Envelope,
    receipt: &Receipt,
) -> Result<(CommandEffect, EffectOutcome)> {
    let effect: CommandEffect = super::super::decode(&frame.body)?;
    let outcome = match &receipt.settlement {
        Settlement::Applied(body) => super::super::decode(body)?,
        Settlement::Fenced => EffectOutcome::Rejected,
        Settlement::AlreadyApplied => {
            return Err(TreeStoreError::corrupt("missing original line receipt"));
        }
    };
    let command = &effect.command.command_id;
    // An older tree build (prior to the `outbox.is_pending` guard in
    // `reject_unready_root`) could synthetically withdraw and persist a
    // `rejected` receipt for a root command whose outbox frame was still in
    // flight (and `hosted_prune_commands` may later evict that withdrawn entry
    // above 3,072 commands, leaving `tree.command(command) == None`). If that
    // stale frame's authoritative line receipt arrives after upgrade, honor
    // the durable synthetic refusal instead of wedging `tree -> line` forever.
    if effect.root.is_some()
        && tree
            .command(command)
            .is_none_or(|known| known.withdrawn && known.fact.is_none())
        && prior_rejected(tx, tree, command)?
    {
        return Ok((effect, EffectOutcome::Rejected));
    }
    acknowledge_effect(tx, tree, &effect, &receipt.msg_id, outcome)?;
    Ok((effect, outcome))
}
