//! Host intents written at the session's applied projector cursor: the
//! turn-free controls and the root's loss intents.

use crate::hosted::session_store::RecordStoreError;
use crate::hosted::sessions::projector::{HostPauseCause, RootLossIntent};
use rusqlite::{Transaction, TransactionBehavior};

use super::super::{ProductStore, product_rows, write_error};
use super::{PAUSE_CAUSE, ROOT_CONTINUATION, ROOT_INTERRUPT, WAKE_SUPPRESSION};

impl ProductStore {
    #[cfg(test)]
    pub fn write_root_loss_at_cursor(
        &mut self,
        session_id: &str,
        intent: &RootLossIntent,
    ) -> Result<(), RecordStoreError> {
        self.write_root_loss(session_id, intent, None).map(|_| ())
    }

    pub fn write_host_controls(
        &mut self,
        session_id: &str,
        suppress_wake: bool,
        pause: Option<HostPauseCause>,
    ) -> Result<(), RecordStoreError> {
        let writer = self.connection.clone();
        let mut connection = writer.lock()?;
        connection.durability(true)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| write_error(error, "could not start host intent write".to_owned()))?;
        let (anchor, ordinal) = cursor_slot(&tx, session_id)?;
        if suppress_wake {
            product_rows::insert_host_intent(
                &tx,
                session_id,
                WAKE_SUPPRESSION,
                anchor,
                ordinal,
                "null",
            )
            .map_err(|error| write_error(error, "could not record wake suppression"))?;
        }
        if let Some(pause) = &pause {
            let value = serde_json::to_string(pause)
                .map_err(|error| write_error(error, "pause cause is not encodable".to_owned()))?;
            product_rows::insert_host_intent(&tx, session_id, PAUSE_CAUSE, anchor, ordinal, &value)
                .map_err(|error| write_error(error, "could not record pause cause"))?;
        }
        tx.commit()
            .map_err(|error| write_error(error, "could not commit host intents".to_owned()))?;
        if suppress_wake || pause.is_some() {
            drop(connection);
            self.session_changed(session_id);
        }
        Ok(())
    }

    /// Writes a root loss intent at the current applied cursor, after every
    /// host intent already at that cursor.
    pub fn write_root_loss(
        &mut self,
        session_id: &str,
        intent: &RootLossIntent,
        expected: Option<u64>,
    ) -> Result<bool, RecordStoreError> {
        let value = intent.encode()?;
        let kind = match intent {
            RootLossIntent::Interrupt(_) => ROOT_INTERRUPT,
            RootLossIntent::Continuation(_) => ROOT_CONTINUATION,
        };
        let writer = self.connection.clone();
        let mut connection = writer.lock()?;
        connection.durability(true)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| write_error(error, "could not start host intent write".to_owned()))?;
        let (anchor, ordinal) = cursor_slot(&tx, session_id)?;
        if let Some(expected) = expected
            && i64::try_from(expected) != Ok(anchor)
        {
            return Ok(false);
        }
        product_rows::insert_host_intent(&tx, session_id, kind, anchor, ordinal, &value)
            .map_err(|error| write_error(error, format!("could not record the {kind} intent")))?;
        tx.commit()
            .map_err(|error| write_error(error, "could not commit host intents".to_owned()))?;
        drop(connection);
        self.session_changed(session_id);
        Ok(true)
    }
}

/// The applied cursor of an existing session and the next host intent
/// ordinal at it.
pub(super) fn cursor_slot(
    tx: &Transaction<'_>,
    session_id: &str,
) -> Result<(i64, u32), RecordStoreError> {
    product_rows::cursor_slot(tx, session_id)
        .map_err(|error| write_error(error, "could not inspect host intent cursor"))?
        .ok_or_else(|| "session not found".into())
}
