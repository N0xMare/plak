use std::collections::BTreeMap;

use plakous::sessions::{SessionLocator, feed::FeedSeq};

use crate::hosted::cloud::sql::Bind as Parameter;
use crate::hosted::sessions::projector::{
    Lane, RowKey, SessionViewState, SessionViews, ViewWrites,
};
use crate::orchestration::store::sql::{
    self, Bind, Decode, OptionalExtension as _, Result, Sql, from_i64, integer_projection, params,
    projection,
};

use super::{decode, encode, to_i64};

pub(super) fn require_projectable(
    db: &impl Sql,
    id: &str,
    state: &SessionViewState,
    proposed_open: Option<bool>,
) -> Result<()> {
    let (role, locator) = db.one(
        "SELECT r.role,COALESCE(s.locator,c.locator) FROM conversation_ids r LEFT JOIN sessions s ON s.id=r.id LEFT JOIN child_conversations c ON c.id=r.id WHERE r.id=?1",
        params![id],
        |row| Ok((row.get::<String>(0)?, row.get::<Option<String>>(1)?)),
    )?;
    let locator: Option<SessionLocator> = locator
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|_| sql::Error::Shape)?;
    if let (Some(runtime), Some(locator)) = (state.runtime_session_id, locator)
        && runtime != locator.session_id()
    {
        return Err(sql::Error::Shape);
    }
    if role == "child" {
        let selected_and_open = db.one(
            projection!("SELECT ", ("EXISTS(SELECT 1 FROM node_session_heads h WHERE h.child_id=?1)"), ",",
                ("EXISTS(SELECT 1 FROM child_conversations c JOIN agent_nodes n ON n.tree_id=c.tree_id AND n.agent_id=c.agent_id WHERE c.id=?1 AND (n.active_turn!=0 OR n.status='sealing'))")),
            params![id],
            |row| Ok((row.get::<bool>(0)?, row.get::<bool>(1)?)),
        )?;
        if !selected_and_open.0
            || (!proposed_open.unwrap_or(selected_and_open.1) && !state.open_turns.is_empty())
        {
            return Err(sql::Error::Shape);
        }
    }
    Ok(())
}

pub(super) fn commit_views(
    tx: &impl Sql,
    session_id: &str,
    writes: &ViewWrites,
    views: &SessionViewState,
) -> Result<Option<bool>> {
    let runtime_session = views
        .runtime_session_id
        .map_or_default(|session| session.to_string());
    let expected = to_i64(writes.expected_cursor.get())?;
    let next = to_i64(writes.cursor.get())?;
    let moved = if writes.expected_cursor == FeedSeq::ZERO {
        tx.run(
                "INSERT INTO projector_cursors(session_id,runtime_session_id,applied_seq) VALUES(?1,?2,?3) ON CONFLICT(session_id) DO UPDATE SET applied_seq=excluded.applied_seq,runtime_session_id=excluded.runtime_session_id WHERE applied_seq=0",
                params![session_id, runtime_session, next],
            )
    } else {
        tx.run(
                "UPDATE projector_cursors SET applied_seq=?3,runtime_session_id=?2 WHERE session_id=?1 AND applied_seq=?4",
                params![session_id, runtime_session, next, expected],
            )
    }?;
    if moved != 1 {
        return Ok(None);
    }
    let state = encode(views)?;
    let counters = views.counters;
    let recorded: Option<String> = tx
        .one(
            "SELECT locator FROM sessions WHERE id=?1 UNION ALL SELECT locator FROM child_conversations WHERE id=?1",
            params![session_id],
            |row| row.get(0),
        )
        ?;
    let recorded = recorded
        .map(|locator| locator.parse::<SessionLocator>())
        .transpose()
        .map_err(|_| sql::Error::Shape)?;
    let head = views.projected_locator(recorded);
    let state_changed = tx.write_cell_row(
            "session_views", 1,
            "INSERT INTO session_views(session_id,head_locator,root_turn_count,tool_call_count,compaction_count,state) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(session_id) DO UPDATE SET head_locator=excluded.head_locator,root_turn_count=excluded.root_turn_count,tool_call_count=excluded.tool_call_count,compaction_count=excluded.compaction_count,state=excluded.state
            WHERE ?7 OR session_views.head_locator IS NOT excluded.head_locator
               OR session_views.root_turn_count != excluded.root_turn_count
               OR session_views.tool_call_count != excluded.tool_call_count
               OR session_views.compaction_count != excluded.compaction_count
               OR session_views.state != excluded.state",
            params![
                session_id,
                head.map(|head| head.to_string()),
                to_i64(counters.root_turns)?,
                to_i64(counters.tool_calls)?,
                to_i64(counters.compactions)?,
                state,
                next != expected,
            ],
        )
        ?;
    write_keyed(
        tx,
        session_id,
        "session_call_views",
        "call_id",
        &writes.calls,
    )?;
    write_keyed(
        tx,
        session_id,
        "session_open_turn_views",
        "turn_id",
        &writes.open_turns,
    )?;
    let processes = writes
        .processes
        .iter()
        .map(|(key, value)| Ok((to_i64(*key)?, value.clone())))
        .collect::<Result<Vec<_>>>()?;
    write_keyed(
        tx,
        session_id,
        "session_process_views",
        "process_id",
        &processes,
    )?;
    for key in &writes.deletes {
        tx.run(
                "DELETE FROM transcript_rows WHERE session_id=?1 AND anchor=?2 AND lane=?3 AND ordinal=?4",
                params![session_id, to_i64(key.anchor)?, i64::from(key.lane.number()), key.ordinal],
            )
            ?;
        if tx.hosted() {
            tx.clear_cell_row(
                "transcript_rows",
                Parameter::Text(&transcript_owner(session_id, key)),
            )?;
        }
    }
    for (key, row) in &writes.upserts {
        #[cfg(debug_assertions)]
        if let Some(call_id) = row.call_id() {
            let duplicated: bool = tx.one(
                projection!("SELECT ", ("EXISTS(SELECT 1 FROM transcript_rows WHERE session_id=?1 AND call_id=?2 AND NOT (anchor=?3 AND lane=?4 AND ordinal=?5))")),
                params![session_id, call_id, to_i64(key.anchor)?, i64::from(key.lane.number()), key.ordinal],
                |row| row.get(0),
            )?;
            debug_assert!(!duplicated, "duplicated transcript call id: {call_id}");
        }
        let text = encode(row)?;
        tx.write_owned_row(
                "transcript_rows",
                Parameter::Text(&transcript_owner(session_id, key)),
                4,
                "INSERT INTO transcript_rows(session_id,anchor,lane,ordinal,row,call_id) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(session_id,anchor,lane,ordinal) DO UPDATE SET row=excluded.row,call_id=excluded.call_id",
                params![
                    session_id,
                    to_i64(key.anchor)?,
                    i64::from(key.lane.number()),
                    key.ordinal,
                    text,
                    row.call_id(),
                ],
            )
            ?;
    }
    let transcript_changed = !writes.upserts.is_empty() || !writes.deletes.is_empty();
    Ok(Some(
        state_changed != 0 || next != expected || transcript_changed,
    ))
}

fn transcript_owner(session: &str, key: &RowKey) -> String {
    format!(
        "{session}:{}:{}:{}",
        key.anchor,
        key.lane.number(),
        key.ordinal
    )
}

fn write_keyed<K: Bind, V: serde::Serialize>(
    db: &impl Sql,
    session: &str,
    table: &str,
    column: &str,
    changes: &[(K, Option<V>)],
) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let upsert = format!(
        "INSERT INTO {table}(session_id,{column},value) VALUES(?1,?2,?3) ON CONFLICT(session_id,{column}) DO UPDATE SET value=excluded.value"
    );
    let delete = format!("DELETE FROM {table} WHERE session_id=?1 AND {column}=?2");
    for (key, value) in changes {
        let owner = match key.bind() {
            Parameter::Text(key) => format!("{session}:{key}"),
            Parameter::I64(key) => format!("{session}:{key}"),
            _ => return Err(sql::Error::Shape),
        };
        if let Some(value) = value {
            db.write_owned_row(
                table,
                Parameter::Text(&owner),
                2,
                &upsert,
                params![session, key, encode(value)?],
            )?;
        } else {
            db.run(&delete, params![session, key])?;
            db.clear_cell_row(table, Parameter::Text(&owner))?;
        }
    }
    Ok(())
}

pub(super) enum ReadError {
    Unavailable(sql::Error),
    MissingState,
    InvalidState,
    InvalidRow,
}

impl ReadError {
    pub(super) const fn detail(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "product store is unavailable",
            Self::MissingState => "product session views are missing their state",
            Self::InvalidState => "product session views are invalid",
            Self::InvalidRow => "product view row is invalid",
        }
    }

    pub(super) fn into_tree_error(self) -> crate::orchestration::tree::TreeStoreError {
        match self {
            Self::Unavailable(error) => super::tree_error(error),
            invalid => crate::orchestration::tree::TreeStoreError::corrupt(invalid.detail()),
        }
    }
}

fn keyed_of<K: Decode + Ord, V: serde::de::DeserializeOwned>(
    db: &impl Sql,
    session: &str,
    table: &str,
    column: &str,
) -> std::result::Result<BTreeMap<K, V>, ReadError> {
    let column = if column == "process_id" {
        integer_projection!("process_id")
    } else {
        column
    };
    db.scan(
        &format!("SELECT {column},value FROM {table} WHERE session_id=?1"),
        params![session],
        |row| Ok((row.get(0)?, decode(&row.get::<String>(1)?)?)),
    )
    .map_err(ReadError::Unavailable)?
    .into_iter()
    .collect::<Result<_>>()
    .map_err(|_| ReadError::InvalidRow)
}

/// The projector cursor alone: what a reader compares before it loads rows.
pub(super) fn view_cursor(
    db: &impl Sql,
    session: &str,
) -> std::result::Result<Option<u64>, ReadError> {
    let cursor: Option<i64> = db
        .one(
            projection!(
                "SELECT ",
                ("applied_seq"),
                " FROM projector_cursors WHERE session_id=?1"
            ),
            params![session],
            |row| row.get(0),
        )
        .optional()
        .map_err(ReadError::Unavailable)?;
    cursor
        .map(from_i64)
        .transpose()
        .map_err(|_| ReadError::InvalidRow)
}

pub(super) fn view_cursor_and_state(
    db: &impl Sql,
    session: &str,
) -> std::result::Result<Option<(FeedSeq, SessionViewState)>, ReadError> {
    let row: Option<(i64, Option<String>)> = db.one(
        projection!("SELECT ", ("applied_seq"), ",state FROM projector_cursors LEFT JOIN session_views USING (session_id) WHERE session_id=?1"),
        params![session],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional().map_err(ReadError::Unavailable)?;
    let Some((cursor, state)) = row else {
        return Ok(None);
    };
    let state = state.ok_or(ReadError::MissingState)?;
    let state = decode(&state).map_err(|_| ReadError::InvalidState)?;
    let cursor = FeedSeq::new(from_i64(cursor).map_err(|_| ReadError::InvalidRow)?);
    Ok(Some((cursor, state)))
}

pub(super) fn views_of(
    db: &impl Sql,
    session: &str,
) -> std::result::Result<Option<SessionViews>, ReadError> {
    let Some((cursor, mut state)) = view_cursor_and_state(db, session)? else {
        return Ok(None);
    };
    state.calls = keyed_of(db, session, "session_call_views", "call_id")?;
    state.open_turns = keyed_of(db, session, "session_open_turn_views", "turn_id")?;
    let processes: BTreeMap<i64, _> = keyed_of(db, session, "session_process_views", "process_id")?;
    state.processes = processes
        .into_iter()
        .map(|(key, value)| Ok((from_i64(key)?, value)))
        .collect::<Result<_>>()
        .map_err(|_| ReadError::InvalidRow)?;
    let rows = db
        .scan(
            projection!(
                "SELECT ",
                ("anchor"),
                ",",
                ("lane"),
                ",",
                ("ordinal"),
                ",row FROM transcript_rows WHERE session_id=?1"
            ),
            params![session],
            |row| {
                Ok((
                    RowKey::new(
                        from_i64(row.get(0)?)?,
                        u8::try_from(row.get::<i64>(1)?)
                            .ok()
                            .and_then(Lane::from_number)
                            .ok_or(sql::Error::Shape)?,
                        row.get(2)?,
                    ),
                    decode(&row.get::<String>(3)?)?,
                ))
            },
        )
        .map_err(ReadError::Unavailable)?
        .into_iter()
        .collect::<Result<_>>()
        .map_err(|_| ReadError::InvalidRow)?;
    Ok(Some(SessionViews {
        cursor,
        state,
        rows,
    }))
}
