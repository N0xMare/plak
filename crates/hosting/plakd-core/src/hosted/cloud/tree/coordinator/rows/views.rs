use std::collections::BTreeMap;

use super::{
    Bind, Result, SessionViews, Shape, Sql, Text, TreeStoreError, cells, decode, encode, integer,
    intents::{ordinal, origin},
    optional, sql_i64, unsigned,
};
use crate::hosted::sessions::TranscriptRow;
use crate::hosted::sessions::projector::{Lane, Origin, RowKey, SessionViewState, ViewWrites};
use crate::orchestration::tree::NodeRecord;
use plakd_wire_types::views::presentation::row_bytes;
use plakous::sessions::{SessionLocator, feed::FeedSeq};

/// The cursor and state of a conversation's views. Discarded views of a child
/// can have left the host's own rows, which then wait before its first record.
pub(in super::super) fn view_state(
    tx: &impl Sql,
    id: &str,
) -> Result<Option<(FeedSeq, SessionViewState)>> {
    let row = tx.optional(concat!("SELECT ",sql_i64!("applied_seq"),",state FROM projector_cursors LEFT JOIN session_views USING (session_id) WHERE session_id=?1"), &[Text(id)], |row| Ok(row.clone()))?;
    if let Some(row) = row {
        let cursor = FeedSeq::new(unsigned(&row, 0)?);
        let state = decode(&cells::text(tx, &row, 1)?)?;
        return Ok(Some((cursor, state)));
    }
    let (left, _) = transcript(tx, id)?;
    Ok((!left.is_empty()).then(|| {
        let state = SessionViewState {
            row_bytes: left.values().map(|row| row_bytes(row) as u64).sum(),
            nested_revision: left.len() as u64,
            ..SessionViewState::default()
        };
        (FeedSeq::ZERO, state)
    }))
}

/// Goes on with the feed of `genesis`, a line that took over the session.
pub(in super::super) fn follow_line(
    tx: &impl Sql,
    id: &str,
    genesis: SessionLocator,
    end_limit: bool,
) -> Result<()> {
    let session = Text(id);
    let locator = genesis.to_string();
    tx.run(
        "UPDATE sessions SET locator=?2 WHERE id=?1",
        &[session, Text(&locator)],
    )?;
    let (cursor, mut state) = view_state(tx, id)?.ok_or(Shape)?;
    state.follow(genesis, cursor.checked_next().ok_or(Shape)?, end_limit);
    if cells::write(
        tx,
        "session_views",
        session,
        1,
        "UPDATE session_views SET state=?2 WHERE session_id=?1",
        &[session, Text(&encode(&state)?)],
    )? != 1
    {
        return Err(Shape.into());
    }
    Ok(())
}

pub(in super::super) fn call_preview(
    tx: &impl Sql,
    id: &str,
    call: &str,
) -> Result<Option<TranscriptRow>> {
    let row = tx.optional(
        "SELECT row FROM transcript_rows WHERE session_id=?1 AND call_id=?2",
        &[Text(id), Text(call)],
        |row| Ok(row.clone()),
    )?;
    if let Some(row) = row {
        return Ok(Some(decode(&cells::text(tx, &row, 0)?)?));
    }
    // A fork's bounded imports predate its own feed. They have no call index
    // and disappear once the retained floor advances past anchor zero.
    let imports = cells::scan(
        tx,
        "SELECT row FROM operator_notices WHERE session_id=?1 AND anchor=0 ORDER BY ordinal",
        &[Text(id)],
    )?;
    if !imports.is_empty() && !view_state(tx, id)?.is_some_and(|(_, state)| state.truncated) {
        for row in imports {
            let preview: TranscriptRow = decode(&cells::text(tx, &row, 0)?)?;
            if preview.call_id() == Some(call) {
                return Ok(Some(preview));
            }
        }
    }
    Ok(None)
}

pub(in super::super) fn transcript_row(
    tx: &impl Sql,
    id: &str,
    key: RowKey,
    root: bool,
    truncated: bool,
) -> Result<Option<TranscriptRow>> {
    let Ok(anchor) = i64::try_from(key.anchor) else {
        return Ok(None);
    };
    let params = &[
        Text(id),
        Bind::I64(anchor),
        Bind::I64(key.lane.number().into()),
        Bind::I64(key.ordinal.into()),
    ];
    // Product notices overlay imported rows, except below the retained floor.
    if root && key.lane == Lane::Product {
        let notice = tx.optional(
            "SELECT row FROM operator_notices WHERE session_id=?1 AND anchor=?2 AND ordinal=?3",
            &[params[0], params[1], params[3]],
            |row| Ok(row.clone()),
        )?;
        if let Some(notice) = notice {
            let below_floor = truncated && tx.optional(
                "SELECT 'below' WHERE (?2,?3,?4) < (SELECT anchor,lane,ordinal FROM transcript_rows WHERE session_id=?1 AND (anchor,lane,ordinal) > (0,0,0) ORDER BY anchor,lane,ordinal LIMIT 1)",
                params, |_| Ok(()))?.is_some();
            if !below_floor {
                return Ok(Some(decode(&cells::text(tx, &notice, 0)?)?));
            }
        }
    }
    let row = tx.optional("SELECT row FROM transcript_rows WHERE session_id=?1 AND anchor=?2 AND lane=?3 AND ordinal=?4", params, |row| Ok(row.clone()))?;
    row.map(|row| decode(&cells::text(tx, &row, 0)?))
        .transpose()
}

pub(in super::super) fn transcript(
    tx: &impl Sql,
    id: &str,
) -> Result<(BTreeMap<RowKey, TranscriptRow>, BTreeMap<RowKey, Origin>)> {
    let (mut rows, mut origins) = (BTreeMap::new(), BTreeMap::new());
    for row in cells::scan(
        tx,
        concat!(
            "SELECT ",
            sql_i64!("anchor"),
            ",",
            sql_i64!("lane"),
            ",",
            sql_i64!("ordinal"),
            ",row,origin FROM transcript_rows WHERE session_id=?1"
        ),
        &[Text(id)],
    )? {
        let lane = u8::try_from(row.i64(1)?)
            .ok()
            .and_then(Lane::from_number)
            .ok_or(Shape)?;
        let key = RowKey::new(unsigned(&row, 0)?, lane, ordinal(&row, 2)?);
        rows.insert(key, decode(&cells::text(tx, &row, 3)?)?);
        if let Some(origin) = origin(&row, 4)? {
            origins.insert(key, origin);
        }
    }
    Ok((rows, origins))
}

pub(in super::super) fn views(tx: &impl Sql, id: &str) -> Result<Option<SessionViews>> {
    let Some((cursor, mut state)) = view_state(tx, id)? else {
        return Ok(None);
    };
    let session = &[Text(id)];
    for row in cells::scan(
        tx,
        "SELECT call_id,value FROM session_call_views WHERE session_id=?1",
        session,
    )? {
        state
            .calls
            .insert(row.text(0)?.to_owned(), decode(&cells::text(tx, &row, 1)?)?);
    }
    for row in cells::scan(
        tx,
        "SELECT turn_id,value FROM session_open_turn_views WHERE session_id=?1",
        session,
    )? {
        state
            .open_turns
            .insert(row.text(0)?.to_owned(), decode(&cells::text(tx, &row, 1)?)?);
    }
    for row in cells::scan(
        tx,
        concat!(
            "SELECT ",
            sql_i64!("process_id"),
            ",value FROM session_process_views WHERE session_id=?1"
        ),
        session,
    )? {
        state
            .processes
            .insert(unsigned(&row, 0)?, decode(&cells::text(tx, &row, 1)?)?);
    }
    let (rows, origins) = transcript(tx, id)?;
    Ok(Some(SessionViews {
        cursor,
        state,
        rows,
        origins,
    }))
}

/// A page advances the feed cursor. Code Mode updates outside a page advance
/// the nested revision instead, so an open agent viewport sees the change.
pub(in super::super) fn save_views(
    tx: &impl Sql,
    id: &str,
    node: &NodeRecord,
    writes: &ViewWrites,
    views: &SessionViews,
    nested: bool,
) -> Result<()> {
    let expected = writes.expected_cursor;
    let state = &views.state;
    if (nested && views.cursor != expected) || (!nested && views.cursor <= expected) {
        return Err(TreeStoreError::corrupt("invalid line projection frontier"));
    }
    let session = Text(id);
    let locator = tx.optional(
        "SELECT locator FROM sessions WHERE id=?1 AND node_agent_id=?2
         UNION ALL SELECT c.locator FROM child_conversations c JOIN node_session_heads h ON h.child_id=c.id
         WHERE c.id=?1 AND c.agent_id=?2 AND ?3",
        &[session, Text(&node.agent_id), Bind::I64(i64::from(node.active_turn || state.open_turns.is_empty()))],
        |row| if row.is_null(0)? { Ok(None) } else { Ok(Some(row.text(0)?.parse::<SessionLocator>().map_err(|_| Shape)?)) },
    )?.ok_or(Shape)?;
    if let (Some(runtime), Some(locator)) = (state.runtime_session_id, locator)
        && runtime != locator.session_id()
    {
        return Err(Shape.into());
    }
    let runtime = state
        .runtime_session_id
        .map_or_default(|session| session.to_string());
    let next = integer(views.cursor.get())?;
    let moved = if expected == FeedSeq::ZERO {
        tx.run("INSERT INTO projector_cursors(session_id,runtime_session_id,applied_seq) VALUES(?1,?2,?3) ON CONFLICT(session_id) DO UPDATE SET applied_seq=excluded.applied_seq,runtime_session_id=excluded.runtime_session_id WHERE applied_seq=0", &[session, Text(&runtime), next])?
    } else {
        tx.run("UPDATE projector_cursors SET applied_seq=?3,runtime_session_id=?2 WHERE session_id=?1 AND applied_seq=?4", &[session, Text(&runtime), next, integer(expected.get())?])?
    };
    if moved != 1 {
        return Err(TreeStoreError::unavailable(
            "product projection cursor moved",
        ));
    }
    let counters = state.counters;
    let head = state
        .projected_locator(locator)
        .map(|head| head.to_string());
    cells::write(tx, "session_views", session, 1,
        "INSERT INTO session_views(session_id,head_locator,root_turn_count,tool_call_count,compaction_count,state) VALUES(?1,?2,?3,?4,?5,?6)
         ON CONFLICT(session_id) DO UPDATE SET head_locator=excluded.head_locator,root_turn_count=excluded.root_turn_count,tool_call_count=excluded.tool_call_count,compaction_count=excluded.compaction_count,state=excluded.state",
        &[session, optional(head.as_deref()), integer(counters.root_turns)?, integer(counters.tool_calls)?, integer(counters.compactions)?, Text(&encode(state)?)],
    )?;
    for key in &writes.calls {
        keyed(
            tx,
            id,
            "session_call_views",
            "call_id",
            Text(key),
            state.calls.get(key),
        )?;
    }
    for key in &writes.open_turns {
        keyed(
            tx,
            id,
            "session_open_turn_views",
            "turn_id",
            Text(key),
            state.open_turns.get(key),
        )?;
    }
    for key in &writes.processes {
        keyed(
            tx,
            id,
            "session_process_views",
            "process_id",
            integer(*key)?,
            state.processes.get(key),
        )?;
    }
    // Release trimmed call IDs before inserting their replacements.
    for (key, existed) in &writes.touched {
        if *existed && !views.rows.contains_key(key) {
            tx.run("DELETE FROM transcript_rows WHERE session_id=?1 AND anchor=?2 AND lane=?3 AND ordinal=?4",
                &[session, integer(key.anchor)?, Bind::I64(key.lane.number().into()), Bind::I64(key.ordinal.into())])?;
            cells::clear(tx, "transcript_rows", Text(&owner(id, key)))?;
        }
    }
    for key in writes.touched.keys() {
        let Some(row) = views.rows.get(key) else {
            continue;
        };
        let origin = views.origins.get(key).map(encode).transpose()?;
        let anchor = integer(key.anchor)?;
        let lane = Bind::I64(key.lane.number().into());
        let ordinal = Bind::I64(key.ordinal.into());
        #[cfg(debug_assertions)]
        if let Some(call) = row.call_id() {
            let duplicate = tx.optional("SELECT call_id FROM transcript_rows WHERE session_id=?1 AND call_id=?2 AND NOT (anchor=?3 AND lane=?4 AND ordinal=?5) LIMIT 1", &[session, Text(call), anchor, lane, ordinal], |_| Ok(()))?;
            debug_assert!(duplicate.is_none(), "duplicated transcript call id: {call}");
        }
        cells::write(
            tx,
            "transcript_rows",
            Text(&owner(id, key)),
            4,
            "INSERT INTO transcript_rows(session_id,anchor,lane,ordinal,row,call_id,origin) VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(session_id,anchor,lane,ordinal) DO UPDATE SET row=excluded.row,call_id=excluded.call_id,origin=excluded.origin",
            &[
                session,
                anchor,
                lane,
                ordinal,
                Text(&encode(row)?),
                optional(row.call_id()),
                optional(origin.as_deref()),
            ],
        )?;
    }
    Ok(())
}

fn owner(id: &str, key: &RowKey) -> String {
    format!("{id}:{}:{}:{}", key.anchor, key.lane.number(), key.ordinal)
}

fn keyed(
    tx: &impl Sql,
    id: &str,
    table: &str,
    column: &str,
    key: Bind<'_>,
    value: Option<&impl serde::Serialize>,
) -> Result<()> {
    let owner = match key {
        Text(key) => format!("{id}:{key}"),
        Bind::I64(key) => format!("{id}:{key}"),
        _ => return Err(Shape.into()),
    };
    if let Some(value) = value {
        cells::write(
            tx,
            table,
            Text(&owner),
            2,
            &format!(
                "INSERT INTO {table}(session_id,{column},value) VALUES(?1,?2,?3) ON CONFLICT(session_id,{column}) DO UPDATE SET value=excluded.value"
            ),
            &[Text(id), key, Text(&encode(value)?)],
        )?;
    } else {
        tx.run(
            &format!("DELETE FROM {table} WHERE session_id=?1 AND {column}=?2"),
            &[Text(id), key],
        )?;
        cells::clear(tx, table, Text(&owner))?;
    }
    Ok(())
}
