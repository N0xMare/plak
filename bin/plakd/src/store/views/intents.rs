use std::collections::HashSet;

use crate::hosted::runtime::ResumeAfterLoss;
use crate::hosted::runtime::operator_attention::{AttentionReason, root_reason};
use crate::hosted::session_store::WakeControls;
use crate::hosted::sessions::projector::{
    Lane, OperatorNotice, ProductIntents, RowKey, SessionViews,
};
use rusqlite::{Connection, OptionalExtension as _};

use super::super::product_rows;
use super::{
    ProductStore, VerifiedSubmissions, from_i64, intent_anchors, invalid, load_submissions_where,
    unavailable, view_cursor_and_state,
};
impl ProductStore {
    /// Every intent of one session the projector reads.
    pub fn load_intents(&mut self, session_id: &str) -> Result<ProductIntents, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        intents_of(&connection, &mut self.verified_submissions, session_id)
    }

    pub(crate) fn load_intents_without_notices(
        &mut self,
        session_id: &str,
    ) -> Result<ProductIntents, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        read_intents(
            &connection,
            &mut self.verified_submissions,
            session_id,
            false,
        )
    }

    pub(crate) fn load_notice_ids(&self, session_id: &str) -> Result<HashSet<String>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        connection
            .prepare("SELECT notice_id FROM operator_notices WHERE session_id=?1")
            .map_err(unavailable)?
            .query_map([session_id], |row| row.get(0))
            .map_err(unavailable)?
            .collect::<Result<_, _>>()
            .map_err(invalid)
    }

    pub(crate) fn load_notice_keys(
        &self,
        session_id: &str,
        notice_ids: &[String],
    ) -> Result<Vec<(String, RowKey)>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        operator_notice_keys(&connection, session_id, notice_ids).map_err(unavailable)
    }

    pub(crate) fn load_wake_controls(&self, session_id: &str) -> Result<WakeControls, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        let tx = connection.unchecked_transaction().map_err(unavailable)?;
        let mut views = SessionViews::empty();
        if let Some((_, state)) = view_cursor_and_state(&tx, session_id)? {
            views.state = state;
        }
        let mut intents = ProductIntents::default();
        read_host_intents(
            &tx,
            "SELECT kind,anchor,ordinal,value FROM host_intents WHERE session_id=?1 AND kind IN ('wake_suppression','pause_cause') ORDER BY anchor,ordinal",
            session_id,
            &mut intents,
        )?;
        if intents
            .pause_causes
            .iter()
            .any(|pause| pause.value.root_preparation_refusal_command().is_some())
            || (views.pause_cause(&intents).is_none()
                && views.state.last_root_turn.as_ref().is_some_and(|turn| {
                    crate::hosted::runtime::is_root_loss_command(&turn.command_id)
                }))
        {
            read_host_intents(
                &tx,
                "SELECT kind,anchor,ordinal,value FROM host_intents WHERE session_id=?1 AND kind IN ('interrupt_cause','continuation_decision') ORDER BY anchor,ordinal",
                session_id,
                &mut intents,
            )?;
        }
        tx.commit().map_err(unavailable)?;
        Ok(WakeControls::from_join(&views, &intents))
    }

    pub(crate) fn load_attention_reason(
        &mut self,
        session_id: &str,
        policy: ResumeAfterLoss,
    ) -> Result<Option<AttentionReason>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        let tx = connection.unchecked_transaction().map_err(unavailable)?;
        attention_facts_on(
            &tx,
            &mut self.verified_submissions,
            session_id,
            policy,
            false,
        )
        .map(|(reason, _)| reason)
    }
}

pub(in crate::store) fn operator_notice_keys(
    connection: &Connection,
    session_id: &str,
    notice_ids: &[String],
) -> rusqlite::Result<Vec<(String, RowKey)>> {
    if notice_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut query = connection.prepare(
        "SELECT anchor,ordinal FROM operator_notices WHERE session_id=?1 AND notice_id=?2",
    )?;
    let mut keys = Vec::new();
    for id in notice_ids {
        let key = query
            .query_row((session_id, id), |row| {
                Ok(RowKey::new(
                    from_i64(row.get(0)?)?,
                    Lane::Product,
                    row.get(1)?,
                ))
            })
            .optional()?;
        if let Some(key) = key {
            keys.push((id.clone(), key));
        }
    }
    Ok(keys)
}

pub(in crate::store) fn attention_facts_on(
    connection: &Connection,
    verified: &mut VerifiedSubmissions,
    session_id: &str,
    policy: ResumeAfterLoss,
    include_prepared_wakes: bool,
) -> Result<(Option<AttentionReason>, u32), String> {
    let mut views = SessionViews::empty();
    if let Some((_, state)) = view_cursor_and_state(connection, session_id)? {
        views.state = state;
    }
    let mut intents = ProductIntents::default();
    read_host_intents(
        connection,
        "SELECT kind,anchor,ordinal,value FROM host_intents WHERE session_id=?1 AND kind IN ('pause_cause','interrupt_cause','continuation_decision') ORDER BY anchor,ordinal",
        session_id,
        &mut intents,
    )?;
    if intents
        .root_interrupts
        .iter()
        .max_by_key(|intent| (intent.anchor, intent.ordinal))
        .is_some_and(|intent| {
            intent.value.cause == crate::hosted::sessions::projector::RootInterruptCause::OwnerLost
        })
    {
        intents.submission_anchors =
            intent_anchors(connection, session_id, "submissions", "command_id")?;
        intents.submissions =
            load_submissions_where(connection, verified, "session_id=?1", session_id)?
                .into_iter()
                .map(|(_, submission)| submission)
                .collect();
    }
    let reason = root_reason(&views, &intents, policy);
    let prepared_wakes = if include_prepared_wakes && reason.is_some() {
        pending_wakes(connection, session_id, &views)?
    } else {
        0
    };
    Ok((reason, prepared_wakes))
}

fn pending_wakes(connection: &Connection, id: &str, views: &SessionViews) -> Result<u32, String> {
    let mut statement = connection
        .prepare(
            "SELECT command_id,anchor FROM submissions WHERE session_id=?1 AND kind='host_wake'",
        )
        .map_err(unavailable)?;
    let rows = statement
        .query_map([id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(unavailable)?;
    let mut count = 0_u32;
    for row in rows {
        let (id, anchor) = row.map_err(invalid)?;
        let anchor = from_i64(anchor).map_err(invalid)?;
        if !crate::hosted::runtime::is_root_loss_command(&id)
            && views
                .state
                .retained_from
                .is_none_or(|floor| anchor >= floor)
            && !views.state.deliveries.contains_key(&id)
        {
            count = count.saturating_add(1);
        }
    }
    Ok(count)
}

pub(in crate::store) fn intents_of(
    connection: &Connection,
    verified: &mut VerifiedSubmissions,
    session_id: &str,
) -> Result<ProductIntents, String> {
    read_intents(connection, verified, session_id, true)
}

pub(in crate::store) fn read_intents(
    connection: &Connection,
    verified: &mut VerifiedSubmissions,
    session_id: &str,
    with_notices: bool,
) -> Result<ProductIntents, String> {
    let submissions = load_submissions_where(connection, verified, "session_id=?1", session_id)?
        .into_iter()
        .map(|(_, submission)| submission)
        .collect();
    let (workflow_requests, workflow_anchors): (Vec<_>, std::collections::BTreeMap<_, _>) =
        product_rows::read_workflows(connection, session_id)
            .map_err(invalid)?
            .into_iter()
            .map(|(request, anchor)| {
                let id = request.operation_id.clone();
                (request, (id, anchor))
            })
            .unzip();
    let mut intents = ProductIntents {
        submission_anchors: intent_anchors(connection, session_id, "submissions", "command_id")?,
        workflow_anchors,
        submissions,
        workflow_requests,
        notices: if with_notices {
            read_notices(connection, session_id)?
        } else {
            Vec::new()
        },
        ..ProductIntents::default()
    };
    read_host_intents(
        connection,
        "SELECT kind,anchor,ordinal,value FROM host_intents WHERE session_id=?1 ORDER BY anchor,ordinal",
        session_id,
        &mut intents,
    )?;
    Ok(intents)
}

fn read_notices(connection: &Connection, session_id: &str) -> Result<Vec<OperatorNotice>, String> {
    product_rows::read_notices(connection, session_id).map_err(invalid)
}

pub(in crate::store) fn read_host_intents(
    connection: &Connection,
    query: &str,
    session_id: &str,
    intents: &mut ProductIntents,
) -> Result<(), String> {
    product_rows::read_host_intents(connection, query, session_id, intents).map_err(invalid)
}
