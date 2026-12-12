use crate::hosted::cloud::sql::Bind;
use crate::hosted::sessions::projector::{
    AnchoredIntent, OperatorNotice, ProductIntents, RootContinuation, RootInterrupt, Submission,
    SubmissionKind, WorkflowRequest, submission_identity_prefix,
};
use crate::hosted::sessions::{
    ProductCompactReason, SessionWorkflowKind, SwitchSelection, encode_workflow_kind,
};
use crate::orchestration::store::sql::{
    self, OptionalExtension as _, Result, Row, Sql, from_i64, integer_projection, params,
    projection,
};

use super::{decode, encode, to_i64};

pub(super) fn insert_submission(db: &impl Sql, id: &str, submission: &Submission) -> Result<()> {
    db.write_owned_row(
        "submissions", Bind::Text(&submission.command_id), 6,
        "INSERT INTO submissions(session_id,command_id,kind,queue_item_id,queue_revision,target_turn_id,canonical_command,submitted_at_ms,anchor) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,COALESCE((SELECT applied_seq FROM projector_cursors WHERE session_id=?1),0)) ON CONFLICT(command_id) DO NOTHING",
        params![id, submission.command_id, submission.kind.as_str(), submission.queue_item_id, to_i64(submission.queue_item_revision)?, submission.target_turn_id, submission.canonical_command, to_i64(submission.submitted_at_ms)?],
    )?;
    Ok(())
}

pub(super) fn insert_workflow(db: &impl Sql, id: &str, request: &WorkflowRequest) -> Result<usize> {
    let (reason, selection) = encode_workflow_kind(&request.kind);
    db.write_owned_row(
        "workflow_requests", Bind::Text(&request.operation_id), 5,
        "INSERT INTO workflow_requests(session_id,operation_id,source_locator,kind,compact_reason,selection,anchor) VALUES(?1,?2,?3,?4,?5,?6,COALESCE((SELECT applied_seq FROM projector_cursors WHERE session_id=?1),0)) ON CONFLICT(operation_id) DO NOTHING",
        params![id, request.operation_id, request.source_locator.to_string(), request.kind.as_str(), reason, selection],
    )
}

pub(super) fn insert_notice(db: &impl Sql, id: &str, notice: &OperatorNotice) -> Result<()> {
    let owner = encode(&(id, &notice.notice_id))?;
    db.write_owned_row(
        "operator_notices", Bind::Text(&owner), 4,
        "INSERT INTO operator_notices(session_id,notice_id,anchor,ordinal,row) VALUES(?1,?2,?3,?4,?5)",
        params![id, notice.notice_id, to_i64(notice.anchor)?, notice.ordinal, encode(&notice.row)?],
    )?;
    Ok(())
}

pub(super) fn notice_ids(db: &impl Sql, id: &str, prefix: &str) -> Result<Vec<String>> {
    db.scan(
        "SELECT notice_id FROM operator_notices WHERE session_id=?1 AND substr(notice_id,1,length(?2))=?2",
        params![id, prefix],
        |row| row.get(0),
    )?
    .into_iter()
    .collect()
}

pub(super) fn remove_notice(db: &impl Sql, id: &str, notice_id: &str) -> Result<()> {
    if db.run(
        "DELETE FROM operator_notices WHERE session_id=?1 AND notice_id=?2",
        params![id, notice_id],
    )? == 1
    {
        db.clear_cell_row("operator_notices", Bind::Text(&encode(&(id, notice_id))?))?;
    }
    Ok(())
}

pub(super) fn cursor_slot(db: &impl Sql, id: &str) -> Result<Option<(i64, u32)>> {
    let Some((anchor, last)) = db.one(
        projection!(
            "SELECT ", ("COALESCE(p.applied_seq,0)"), ",",
            ("(SELECT MAX(ordinal) FROM host_intents WHERE session_id=s.id AND anchor=COALESCE(p.applied_seq,0))"),
            " FROM sessions s LEFT JOIN projector_cursors p ON p.session_id=s.id WHERE s.id=?1"
        ),
        params![id], |row| Ok((row.get(0)?, row.get::<Option<u32>>(1)?)),
    ).optional()? else {
        return Ok(None);
    };
    let ordinal = last
        .map_or(Some(0), |last| last.checked_add(1))
        .ok_or(sql::Error::Shape)?;
    Ok(Some((anchor, ordinal)))
}

pub(super) fn insert_host_intent(
    db: &impl Sql,
    id: &str,
    kind: &str,
    anchor: i64,
    ordinal: u32,
    value: &str,
) -> Result<()> {
    let owner = encode(&(id, kind, anchor, ordinal))?;
    db.write_owned_row(
        "host_intents",
        Bind::Text(&owner),
        4,
        "INSERT INTO host_intents(session_id,kind,anchor,ordinal,value) VALUES(?1,?2,?3,?4,?5)",
        params![id, kind, anchor, ordinal, value],
    )?;
    Ok(())
}

pub(super) fn read_workflows(db: &impl Sql, id: &str) -> Result<Vec<(WorkflowRequest, u64)>> {
    db.scan(
        projection!(
            "SELECT operation_id,source_locator,kind,compact_reason,selection,",
            ("anchor"),
            " FROM workflow_requests WHERE session_id=?1 ORDER BY rowid"
        ),
        params![id],
        |row| {
            let kind: String = row.get(2)?;
            let reason: Option<String> = row.get(3)?;
            let selection: Option<String> = row.get(4)?;
            let kind = match kind.as_str() {
                "compact" => SessionWorkflowKind::Compact(
                    ProductCompactReason::parse(reason.as_deref().unwrap_or(""))
                        .ok_or(sql::Error::Shape)?,
                ),
                "new" => SessionWorkflowKind::New,
                "fork" => SessionWorkflowKind::Fork,
                "rebind" => SessionWorkflowKind::Rebind(decode(
                    selection.as_deref().ok_or(sql::Error::Shape)?,
                )?),
                "switch" => SessionWorkflowKind::Switch(Box::new(
                    SwitchSelection::decode(selection.as_deref().ok_or(sql::Error::Shape)?)
                        .map_err(|_| sql::Error::Shape)?,
                )),
                _ => return Err(sql::Error::Shape),
            };
            Ok((
                WorkflowRequest {
                    operation_id: row.get(0)?,
                    source_locator: row
                        .get::<String>(1)?
                        .parse()
                        .map_err(|_| sql::Error::Shape)?,
                    kind,
                },
                from_i64(row.get(5)?)?,
            ))
        },
    )?
    .into_iter()
    .collect()
}

pub(super) fn read_notices(db: &impl Sql, id: &str) -> Result<Vec<OperatorNotice>> {
    db.scan(
        projection!(
            "SELECT notice_id,",
            ("anchor"),
            ",",
            ("ordinal"),
            ",row FROM operator_notices WHERE session_id=?1 ORDER BY anchor,ordinal"
        ),
        params![id],
        |row| {
            Ok(OperatorNotice {
                notice_id: row.get(0)?,
                anchor: from_i64(row.get(1)?)?,
                ordinal: row.get(2)?,
                row: decode(&row.get::<String>(3)?)?,
            })
        },
    )?
    .into_iter()
    .collect()
}

pub(super) fn read_host_intents(
    db: &impl Sql,
    query: &str,
    id: &str,
    intents: &mut ProductIntents,
) -> Result<()> {
    let rows = db.scan(query, params![id], |row| {
        Ok((
            row.get::<String>(0)?,
            from_i64(row.get(1)?)?,
            row.get(2)?,
            row.get::<String>(3)?,
        ))
    })?;
    for row in rows {
        let (kind, anchor, ordinal, value) = row?;
        match kind.as_str() {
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
                value: RootInterrupt::decode(&value).map_err(|_| sql::Error::Shape)?,
            }),
            "continuation_decision" => intents.root_continuations.push(AnchoredIntent {
                anchor,
                ordinal,
                value: RootContinuation::decode(&value).map_err(|_| sql::Error::Shape)?,
            }),
            _ => return Err(sql::Error::Shape),
        }
    }
    Ok(())
}

pub(super) fn decode_submission(row: &Row<'_>, start: usize) -> Result<Submission> {
    Ok(Submission {
        command_id: row.get(start)?,
        kind: SubmissionKind::parse(&row.get::<String>(start + 1)?).ok_or(sql::Error::Shape)?,
        queue_item_id: row.get(start + 2)?,
        queue_item_revision: from_i64(row.get(start + 3)?)?,
        target_turn_id: row.get(start + 4)?,
        canonical_command: row.get(start + 5)?,
        submitted_at_ms: from_i64(row.get(start + 6)?)?,
    })
}

const SUBMISSION_FIELDS: &str = concat!(
    projection!(
        "SELECT s.command_id,s.kind,s.queue_item_id,", ("s.queue_revision"),
        ",s.target_turn_id,s.canonical_command,", ("s.submitted_at_ms"), ",", ("s.anchor")
    ),
    ",b.binding_digest FROM submissions s LEFT JOIN identity_bindings b
       ON b.identity='", submission_identity_prefix!(), "' || s.command_id AND b.kind='command'
         AND b.owner_session_id=s.session_id AND b.terminal_disposition IS NULL AND b.terminal_outcome IS NULL
     WHERE s.session_id=?1"
);

fn verified_submission(row: &Row<'_>, id: &str) -> Result<(Submission, u64)> {
    let submission = decode_submission(row, 0)?;
    if row.get::<Option<String>>(8)?.as_deref() != Some(&submission.binding_digest(id)) {
        return Err(sql::Error::Shape);
    }
    Ok((submission, from_i64(row.get(7)?)?))
}

pub(super) fn submission(db: &impl Sql, id: &str, command: &str) -> Result<Option<Submission>> {
    db.one(
        &format!("{SUBMISSION_FIELDS} AND s.command_id=?2"),
        params![id, command],
        |row| verified_submission(row, id).map(|(submission, _)| submission),
    )
    .optional()
}

pub(super) fn read(db: &impl Sql, id: &str) -> Result<ProductIntents> {
    let mut intents = ProductIntents {
        notices: read_notices(db, id)?,
        ..ProductIntents::default()
    };
    for row in db.scan(
        &format!("{SUBMISSION_FIELDS} ORDER BY s.rowid"),
        params![id],
        |row| verified_submission(row, id),
    )? {
        let (submission, anchor) = row?;
        intents
            .submission_anchors
            .insert(submission.command_id.clone(), anchor);
        intents.submissions.push(submission);
    }
    for (request, anchor) in read_workflows(db, id)? {
        intents
            .workflow_anchors
            .insert(request.operation_id.clone(), anchor);
        intents.workflow_requests.push(request);
    }
    read_host_intents(
        db,
        projection!(
            "SELECT kind,",
            ("anchor"),
            ",",
            ("ordinal"),
            ",value FROM host_intents WHERE session_id=?1 ORDER BY anchor,ordinal"
        ),
        id,
        &mut intents,
    )?;
    Ok(intents)
}

pub(super) fn require_active_root(db: &impl Sql, id: &str) -> Result<()> {
    if db
        .one(
            projection!("SELECT ", ("archived"), " FROM sessions WHERE id=?1"),
            params![id],
            |row| row.get::<bool>(0),
        )
        .optional()?
        != Some(false)
    {
        return Err(sql::Error::Shape);
    }
    Ok(())
}
