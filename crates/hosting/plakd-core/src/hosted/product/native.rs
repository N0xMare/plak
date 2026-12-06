//! Native entry points; file admission and writer lifetime stay in the binary.

#![allow(
    missing_docs,
    reason = "internal native adapters mirror the product row codecs"
)]

use rusqlite::{Connection, Transaction};

use crate::hosted::sessions::projector::{
    OperatorNotice, ProductIntents, SessionViewState, SessionViews, Submission, ViewWrites,
    WorkflowRequest,
};

use super::{SessionRow, intents, session, sql, views};

fn error(error: sql::Error) -> rusqlite::Error {
    match error {
        sql::Error::Native(error) => error,
        sql::Error::NoRows => rusqlite::Error::QueryReturnedNoRows,
        _ => rusqlite::Error::InvalidQuery,
    }
}

pub fn load_session(connection: &Connection, id: &str) -> rusqlite::Result<Option<SessionRow>> {
    session::load(connection, id).map_err(error)
}

pub fn insert_session(tx: &Transaction<'_>, row: &SessionRow) -> rusqlite::Result<usize> {
    session::insert(tx, row).map_err(error)
}

pub fn bind_identity(
    tx: &Transaction<'_>,
    kind: &str,
    identity: &str,
    owner: &str,
    digest: &str,
    disposition: Option<&str>,
    outcome: Option<&str>,
) -> rusqlite::Result<bool> {
    session::bind_identity(tx, kind, identity, owner, digest, disposition, outcome).map_err(error)
}

pub fn update_session(
    tx: &Transaction<'_>,
    row: &SessionRow,
    next: u64,
) -> rusqlite::Result<usize> {
    session::update(tx, row, next).map_err(error)
}

pub fn commit_views(
    connection: &Connection,
    id: &str,
    writes: &ViewWrites,
    state: &SessionViewState,
) -> rusqlite::Result<Option<bool>> {
    views::commit_views(connection, id, writes, state).map_err(error)
}

pub fn views_of(connection: &Connection, id: &str) -> Result<Option<SessionViews>, String> {
    views::views_of(connection, id).map_err(|error| error.detail().to_owned())
}

pub fn view_cursor_and_state(
    connection: &Connection,
    id: &str,
) -> Result<Option<(plakous::sessions::feed::FeedSeq, SessionViewState)>, String> {
    views::view_cursor_and_state(connection, id).map_err(|error| error.detail().to_owned())
}

pub fn insert_submission(
    tx: &Transaction<'_>,
    id: &str,
    submission: &Submission,
) -> rusqlite::Result<()> {
    intents::insert_submission(tx, id, submission).map_err(error)
}

pub fn decode_submission(row: &rusqlite::Row<'_>, start: usize) -> rusqlite::Result<Submission> {
    intents::decode_submission(&sql::Row::Native(row), start).map_err(error)
}

pub fn insert_workflow(
    tx: &Transaction<'_>,
    id: &str,
    request: &WorkflowRequest,
) -> rusqlite::Result<usize> {
    intents::insert_workflow(tx, id, request).map_err(error)
}

pub fn read_workflows(
    connection: &Connection,
    id: &str,
) -> rusqlite::Result<Vec<(WorkflowRequest, u64)>> {
    intents::read_workflows(connection, id).map_err(error)
}

pub fn insert_notice(
    connection: &Connection,
    id: &str,
    notice: &OperatorNotice,
) -> rusqlite::Result<()> {
    intents::insert_notice(connection, id, notice).map_err(error)
}

pub fn read_notices(connection: &Connection, id: &str) -> rusqlite::Result<Vec<OperatorNotice>> {
    intents::read_notices(connection, id).map_err(error)
}

pub fn read_host_intents(
    connection: &Connection,
    query: &str,
    id: &str,
    target: &mut ProductIntents,
) -> rusqlite::Result<()> {
    intents::read_host_intents(connection, query, id, target).map_err(error)
}

pub fn cursor_slot(connection: &Connection, id: &str) -> rusqlite::Result<Option<(i64, u32)>> {
    intents::cursor_slot(connection, id).map_err(error)
}

pub fn insert_host_intent(
    connection: &Connection,
    id: &str,
    kind: &str,
    anchor: i64,
    ordinal: u32,
    value: &str,
) -> rusqlite::Result<()> {
    intents::insert_host_intent(connection, id, kind, anchor, ordinal, value).map_err(error)
}
