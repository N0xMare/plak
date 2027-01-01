use super::{
    Bind, ProductIntents, Result, Row, Shape, Sql, Text, TreeStoreError, bind_identity, cells,
    decode, encode, integer, optional, sql_i64, unsigned,
};
use crate::hosted::sessions::TranscriptRow;
use crate::hosted::sessions::projector::{
    AnchoredIntent, IMPORTED_NOTICE_PREFIX, OperatorNotice, RootContinuation, RootInterrupt,
    Submission, SubmissionKind, submission_identity_prefix,
};

use plakd_wire_types::v14::RowOrigin;

const SUBMISSIONS: &str = concat!(
    "SELECT s.command_id,s.kind,s.queue_item_id,", sql_i64!("s.queue_revision"),
    ",s.target_turn_id,s.canonical_command,", sql_i64!("s.submitted_at_ms"), ",", sql_i64!("s.anchor"),
    ",b.binding_digest FROM submissions s LEFT JOIN identity_bindings b
       ON b.identity='", submission_identity_prefix!(), "' || s.command_id AND b.kind='command'
         AND b.owner_session_id=s.session_id AND b.terminal_disposition IS NULL AND b.terminal_outcome IS NULL
     WHERE s.session_id=?1"
);

fn verified(tx: &impl Sql, row: &Row, id: &str) -> Result<(Submission, u64)> {
    let submission = Submission {
        command_id: row.text(0)?.to_owned(),
        kind: SubmissionKind::parse(row.text(1)?).ok_or(Shape)?,
        queue_item_id: row.text(2)?.to_owned(),
        queue_item_revision: unsigned(row, 3)?,
        target_turn_id: cells::optional_text(tx, row, 4)?,
        canonical_command: cells::text(tx, row, 5)?,
        submitted_at_ms: unsigned(row, 6)?,
    };
    if row.text(8)? != submission.binding_digest(id) {
        return Err(Shape.into());
    }
    Ok((submission, unsigned(row, 7)?))
}

pub(in super::super) fn submission(
    tx: &impl Sql,
    id: &str,
    command: &str,
) -> Result<Option<Submission>> {
    tx.optional(
        &format!("{SUBMISSIONS} AND s.command_id=?2"),
        &[Text(id), Text(command)],
        |r| Ok(r.clone()),
    )?
    .map(|row| verified(tx, &row, id).map(|(s, _)| s))
    .transpose()
}

/// The session's first message as the user wrote it: the first one a fork or
/// an import carried, else the first submitted here. Neither ever changes.
pub(in super::super) fn first_message(tx: &impl Sql, id: &str) -> Result<Option<String>> {
    // A row stored in chunks may be any kind until it is read.
    let carried = cells::scan(
        tx,
        "SELECT row FROM operator_notices WHERE session_id=?1 AND anchor=0
           AND substr(notice_id,1,length(?2))=?2
           AND CASE WHEN typeof(row)='blob' THEN 1 ELSE json_extract(row,'$.kind')='user' END
         ORDER BY ordinal",
        &[Text(id), Text(IMPORTED_NOTICE_PREFIX)],
    )?;
    for row in carried {
        if let TranscriptRow::User { text, .. } = decode(&cells::text(tx, &row, 0)?)? {
            // Its images follow the text, one chip a line.
            let mut text = text.as_str();
            while let Some((rest, chip)) = text.rsplit_once('\n').or(Some(("", text)))
                && chip.starts_with("[image: ")
                && chip.ends_with(']')
            {
                text = rest;
            }
            return Ok(Some(text.to_owned()));
        }
    }
    tx.optional(
        "SELECT canonical_command FROM submissions
           WHERE session_id=?1 AND kind<>'host_wake' ORDER BY rowid LIMIT 1",
        &[Text(id)],
        |row| Ok(row.clone()),
    )?
    .map(|row| Ok(cells::text(tx, &row, 0)?))
    .transpose()
}

/// When the root's latest accepted user prompt was submitted, in Unix
/// milliseconds, or 0 before any: the tree's attempt bound counts from it.
/// A host wake continues the prompt it serves.
pub(in super::super) fn prompt_since(tx: &impl Sql, tree: &super::ProductAgentTree) -> Result<u64> {
    let id = super::root_session_id(tx, tree)?;
    let mut accepted: Vec<_> = tree
        .commands()
        .values()
        .filter(|command| {
            command.recipient == tree.root_agent_id
                && command.fact == Some(crate::orchestration::tree::CommandFact::Accepted)
        })
        .collect();
    accepted.sort_by_key(|command| std::cmp::Reverse(command.accepted_seq));
    for command in accepted {
        if let Some(submission) = submission(tx, &id, &command.command_id)?
            && submission.kind != SubmissionKind::HostWake
        {
            return Ok(submission.submitted_at_ms);
        }
    }
    Ok(0)
}

pub(in super::super) fn submit(tx: &impl Sql, id: &str, s: &Submission) -> Result<()> {
    bind_identity(
        tx,
        "command",
        &s.binding_identity(),
        id,
        &s.binding_digest(id),
        None,
    )?;
    cells::write(tx, "submissions", Text(&s.command_id), 6,
        "INSERT INTO submissions(session_id,command_id,kind,queue_item_id,queue_revision,target_turn_id,canonical_command,submitted_at_ms,anchor)
         SELECT id,?2,?3,?4,?5,?6,?7,?8,COALESCE((SELECT applied_seq FROM projector_cursors WHERE session_id=?1),0) FROM sessions WHERE id=?1 AND archived=0
         ON CONFLICT(command_id) DO NOTHING",
        &[Text(id), Text(&s.command_id), Text(s.kind.as_str()), Text(&s.queue_item_id), integer(s.queue_item_revision)?, optional(s.target_turn_id.as_deref()), Text(&s.canonical_command), integer(s.submitted_at_ms)?],
    )?;
    if submission(tx, id, &s.command_id)?.as_ref() != Some(s) {
        return Err(TreeStoreError::corrupt(
            "command id is bound to a different submission",
        ));
    }
    Ok(())
}

/// Both journals append behind their last ordinal at the observed feed cursor.
fn slot(tx: &impl Sql, id: &str, table: &str) -> Result<(u64, u32)> {
    let row = tx.optional(&format!(concat!("SELECT ", sql_i64!("COALESCE(p.applied_seq,0)"), ",",
        sql_i64!("(SELECT MAX(ordinal) FROM {table} WHERE session_id=s.id AND anchor=COALESCE(p.applied_seq,0))"),
        " FROM sessions s LEFT JOIN projector_cursors p ON p.session_id=s.id WHERE s.id=?1"), table=table),
        &[Text(id)], |row| Ok(row.clone()))?.ok_or(Shape)?;
    let ordinal = if row.is_null(1)? {
        0
    } else {
        ordinal(&row, 1)?.checked_add(1).ok_or(Shape)?
    };
    Ok((unsigned(&row, 0)?, ordinal))
}

pub(super) fn origin<T: serde::de::DeserializeOwned>(row: &Row, index: usize) -> Result<Option<T>> {
    if row.is_null(index)? {
        return Ok(None);
    }
    Ok(Some(decode(row.text(index)?)?))
}

pub(super) fn ordinal(row: &Row, index: usize) -> Result<u32> {
    Ok(u32::try_from(row.i64(index)?).map_err(|_| Shape)?)
}

pub(in super::super) fn interrupt(
    tx: &impl Sql,
    id: &str,
    interrupt: &RootInterrupt,
) -> Result<()> {
    host_intent(
        tx,
        id,
        "interrupt_cause",
        &interrupt.encode().map_err(TreeStoreError::corrupt)?,
    )
}

/// Suppresses child wakes until the next accepted user prompt.
pub(in super::super) fn suppress_wakes(tx: &impl Sql, id: &str) -> Result<()> {
    host_intent(tx, id, "wake_suppression", "null")
}

fn host_intent(tx: &impl Sql, id: &str, kind: &str, value: &str) -> Result<()> {
    let (anchor, ordinal) = slot(tx, id, "host_intents")?;
    let owner = encode(&(id, kind, anchor, ordinal))?;
    cells::write(
        tx,
        "host_intents",
        Text(&owner),
        4,
        "INSERT INTO host_intents(session_id,kind,anchor,ordinal,value) VALUES(?1,?2,?3,?4,?5)",
        &[
            Text(id),
            Text(kind),
            integer(anchor)?,
            Bind::I64(ordinal.into()),
            Text(value),
        ],
    )?;
    Ok(())
}

pub(in super::super) fn notice(tx: &impl Sql, id: &str, notice: &OperatorNotice) -> Result<()> {
    let origin = notice.origin.as_ref().map(encode).transpose()?;
    cells::write(
        tx,
        "operator_notices",
        Text(&encode(&(id, &notice.notice_id))?),
        4,
        "INSERT INTO operator_notices(session_id,notice_id,anchor,ordinal,row,origin) VALUES(?1,?2,?3,?4,?5,?6)",
        &[
            Text(id),
            Text(&notice.notice_id),
            integer(notice.anchor)?,
            Bind::I64(notice.ordinal.into()),
            Text(&encode(&notice.row)?),
            optional(origin.as_deref()),
        ],
    )?;
    Ok(())
}

pub(in super::super) fn post_notice(
    tx: &impl Sql,
    id: &str,
    name: Option<String>,
    row: TranscriptRow,
) -> Result<()> {
    post(tx, id, name, row, None)
}

/// Says in `row` why the messages that the root `commands` carry were not
/// taken. It names one alone: a row has one origin.
pub(in super::super) fn refuse_messages<T: AsRef<str>>(
    tx: &impl Sql,
    id: &str,
    commands: &[T],
    row: TranscriptRow,
) -> Result<()> {
    let origin = match commands {
        [command] => RowOrigin::message(command.as_ref()),
        _ => None,
    };
    post(tx, id, None, row, origin)
}

fn post(
    tx: &impl Sql,
    id: &str,
    name: Option<String>,
    row: TranscriptRow,
    origin: Option<RowOrigin>,
) -> Result<()> {
    let (anchor, ordinal) = slot(tx, id, "operator_notices")?;
    notice(
        tx,
        id,
        &OperatorNotice {
            notice_id: name.unwrap_or_else(|| format!("plak:host-notice:{anchor}:{ordinal}")),
            anchor,
            ordinal,
            row,
            origin,
        },
    )
}

pub(in super::super) fn notice_ids(tx: &impl Sql, id: &str, prefix: &str) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    tx.visit("SELECT notice_id FROM operator_notices WHERE session_id=?1 AND substr(notice_id,1,length(?2))=?2", &[Text(id),Text(prefix)], |row| {
        ids.push(row.text(0)?.to_owned());
        Ok(())
    })?;
    Ok(ids)
}

pub(in super::super) fn remove_notice(tx: &impl Sql, id: &str, notice_id: &str) -> Result<()> {
    if tx.run(
        "DELETE FROM operator_notices WHERE session_id=?1 AND notice_id=?2",
        &[Text(id), Text(notice_id)],
    )? == 1
    {
        cells::clear(tx, "operator_notices", Text(&encode(&(id, notice_id))?))?;
    }
    Ok(())
}

/// Changes the row of `notice_id`, which keeps its place and goes by `name`
/// from then on. Clients are sent it again under a new id, or when their
/// transcript's position names its row.
pub(in super::super) fn update_notice(
    tx: &impl Sql,
    id: &str,
    notice_id: &str,
    name: &str,
    update: impl FnOnce(&mut TranscriptRow),
) -> Result<()> {
    let mut held = notices(tx, id, notice_id)?
        .into_iter()
        .find(|notice| notice.notice_id == notice_id)
        .ok_or_else(|| TreeStoreError::corrupt("missing notice"))?;
    update(&mut held.row);
    name.clone_into(&mut held.notice_id);
    remove_notice(tx, id, notice_id)?;
    notice(tx, id, &held)
}

/// Clears obsolete `RecoverSession` remedies from prior host notices in
/// session `id` (keeping each notice's text and transcript position) when a
/// session has recovered or been proven permanently unrecoverable in place.
pub(in super::super) fn clear_recover_remedies(tx: &impl Sql, id: &str) -> Result<()> {
    let stale: Vec<String> = notices(tx, id, "plak:host-notice:")?
        .into_iter()
        .filter(|entry| {
            matches!(
                &entry.row,
                TranscriptRow::Notice(row)
                    if row.remedy
                        == Some(plakd_wire_types::notice_remedy::NoticeRemedy::RecoverSession {})
            )
        })
        .map(|entry| entry.notice_id)
        .collect();
    for notice_id in stale {
        let next_id = format!("{notice_id}:cleared");
        update_notice(tx, id, &notice_id, &next_id, |row| {
            if let TranscriptRow::Notice(notice) = row {
                notice.remedy = None;
            }
        })?;
    }
    Ok(())
}

pub(in super::super) fn intents(tx: &impl Sql, id: &str) -> Result<ProductIntents> {
    let mut intents = host_intents(tx, id)?;
    intents.notices = notices(tx, id, "")?;
    for row in cells::scan(tx, &format!("{SUBMISSIONS} ORDER BY s.rowid"), &[Text(id)])? {
        let (submission, anchor) = verified(tx, &row, id)?;
        intents
            .submission_anchors
            .insert(submission.command_id.clone(), anchor);
        intents.submissions.push(submission);
    }
    Ok(intents)
}

/// The anchored host intents alone: all a pause cause joins.
pub(in super::super) fn host_intents(tx: &impl Sql, id: &str) -> Result<ProductIntents> {
    let mut intents = ProductIntents::default();
    for row in cells::scan(
        tx,
        concat!(
            "SELECT kind,",
            sql_i64!("anchor"),
            ",",
            sql_i64!("ordinal"),
            ",value FROM host_intents WHERE session_id=?1 ORDER BY anchor,ordinal"
        ),
        &[Text(id)],
    )? {
        let anchor = unsigned(&row, 1)?;
        let ordinal = ordinal(&row, 2)?;
        let value = cells::text(tx, &row, 3)?;
        match row.text(0)? {
            "wake_suppression" => intents.wake_suppressions.push(AnchoredIntent {
                anchor,
                ordinal,
                value: (),
            }),
            "pause_cause" => intents.pause_causes.push(AnchoredIntent {
                anchor,
                ordinal,
                value: decode(&value)?,
            }),
            "interrupt_cause" => intents.root_interrupts.push(AnchoredIntent {
                anchor,
                ordinal,
                value: RootInterrupt::decode(&value).map_err(|_| Shape)?,
            }),
            "continuation_decision" => intents.root_continuations.push(AnchoredIntent {
                anchor,
                ordinal,
                value: RootContinuation::decode(&value).map_err(|_| Shape)?,
            }),
            _ => return Err(Shape.into()),
        }
    }
    Ok(intents)
}

/// The notices of `id` whose ids start with `prefix`, in their order.
pub(in super::super) fn notices(
    tx: &impl Sql,
    id: &str,
    prefix: &str,
) -> Result<Vec<OperatorNotice>> {
    cells::scan(
        tx,
        concat!(
            "SELECT notice_id,",
            sql_i64!("anchor"),
            ",",
            sql_i64!("ordinal"),
            ",row,origin FROM operator_notices
             WHERE session_id=?1 AND substr(notice_id,1,length(?2))=?2 ORDER BY anchor,ordinal"
        ),
        &[Text(id), Text(prefix)],
    )?
    .into_iter()
    .map(|row| {
        Ok(OperatorNotice {
            notice_id: row.text(0)?.to_owned(),
            anchor: unsigned(&row, 1)?,
            ordinal: ordinal(&row, 2)?,
            row: decode(&cells::text(tx, &row, 3)?)?,
            origin: origin(&row, 4)?,
        })
    })
    .collect()
}
