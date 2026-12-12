//! In-process Code Mode on a line: the facade's durable `code_js` and
//! `code_py` tools (`plakous::codemode`), with suspended cells in the
//! object's SQLite and the line's MCP, topology and runner coding tools
//! nested. A nested runner call carries the claim of the call driving the
//! cell, under its own derived call id.

use std::sync::Arc;

use js_sys::Function;
use plakd_core::hosted::cloud::line::topology::{self, TopologyPort};
use plakd_core::hosted::cloud::sql::{Bind, Database as _, Error, Sql as _};
pub(crate) use plakous::codemode::NestedTool;
use plakous::codemode::{
    CellStore, CellStoreError, CellValue, NestedCall, NestedCallFuture, NestedCallSite,
    is_session_key,
};
use plakous::model::ToolDefinition;
use plakous::tools::{ToolContext, ToolOutcomeKind};
use serde_json::Value;

use crate::database::DoDatabase;

/// Snapshot bytes per SQLite row, below the object's row bound.
const PART_BYTES: usize = 1024 * 1024;

const TABLE: &str = "CREATE TABLE IF NOT EXISTS line_code_cells(call TEXT NOT NULL, \
    part INTEGER NOT NULL, bytes BLOB NOT NULL, PRIMARY KEY(call, part)) STRICT";

/// The cell session's records in the object's SQLite, by session key.
#[derive(Clone)]
pub(crate) struct CellJournal(Arc<DoDatabase>);

impl CellJournal {
    pub(crate) fn new(sql: Function) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self(Arc::new(DoDatabase::new(sql)?)))
    }
}

impl CellStore for CellJournal {
    fn save(&self, call: &str, bytes: &[u8]) -> Result<(), CellStoreError> {
        Ok(self.0.transaction(|tx| {
            tx.run(TABLE, &[])?;
            tx.run(
                "DELETE FROM line_code_cells WHERE call=?1",
                &[Bind::Text(call)],
            )?;
            for (part, chunk) in (0_i64..).zip(bytes.chunks(PART_BYTES)) {
                tx.run(
                    "INSERT INTO line_code_cells VALUES(?1,?2,?3)",
                    &[Bind::Text(call), Bind::I64(part), Bind::Blob(chunk)],
                )?;
            }
            Ok::<_, Error>(())
        })?)
    }

    fn load(&self, call: &str) -> Result<Option<Vec<u8>>, CellStoreError> {
        let mut bytes = Vec::new();
        self.0.transaction(|tx| {
            tx.run(TABLE, &[])?;
            tx.visit(
                "SELECT bytes FROM line_code_cells WHERE call=?1 ORDER BY part",
                &[Bind::Text(call)],
                |row| {
                    bytes.extend_from_slice(row.blob(0)?);
                    Ok(())
                },
            )
        })?;
        Ok((!bytes.is_empty()).then_some(bytes))
    }

    fn remove(&self, call: &str) {
        let _ = self.0.transaction(|tx| {
            tx.run(TABLE, &[])?;
            tx.run(
                "DELETE FROM line_code_cells WHERE call=?1",
                &[Bind::Text(call)],
            )
            .map(drop)
        });
    }
}

/// Removes every stored row that is not the cell session's own, such as a
/// row an earlier per-call journal left. The session's rows outlive the
/// activation: a later `wait` restores a cell from them, and the session
/// forgets a cell it no longer has a use for.
pub(crate) fn sweep(database: &DoDatabase) -> Result<(), Error> {
    database.transaction(|tx| {
        let stored = tx.optional(
            "SELECT name FROM sqlite_schema WHERE type='table' AND name='line_code_cells'",
            &[],
            |_| Ok(()),
        )?;
        if stored.is_none() {
            return Ok(());
        }
        let mut foreign = Vec::new();
        tx.visit("SELECT DISTINCT call FROM line_code_cells", &[], |row| {
            let call = row.text(0)?;
            if !is_session_key(call) {
                foreign.push(call.to_owned());
            }
            Ok(())
        })?;
        for call in &foreign {
            tx.run(
                "DELETE FROM line_code_cells WHERE call=?1",
                &[Bind::Text(call)],
            )?;
        }
        Ok(())
    })
}

/// A topology tool the tree granted, called by name through its port.
struct TopologyNested {
    port: TopologyPort,
    name: String,
}

impl NestedCall for TopologyNested {
    fn call<'a>(
        &'a self,
        input: Value,
        site: NestedCallSite,
        context: &'a ToolContext,
    ) -> NestedCallFuture<'a> {
        Box::pin(async move {
            let identity = topology::call_identity(&site.turn, &site.call);
            let outcome = topology::call_nested(&self.port, &self.name, &input, identity, context)
                .await
                .map_err(|error| error.to_string())?;
            let text = outcome.joined_text();
            if outcome.kind() != ToolOutcomeKind::Success {
                return Err(text);
            }
            Ok(serde_json::from_str::<Value>(&text).map_or(CellValue::Str(text), CellValue::from))
        })
    }
}

/// The topology tool `definition`, called through `port`. It is replay-safe:
/// the line records each topology reply under its call identity, so a call
/// sent again after a reset is answered with the recorded reply.
pub(crate) fn topology_tool(definition: &ToolDefinition, port: &TopologyPort) -> NestedTool {
    NestedTool::from_definition(
        definition,
        Arc::new(TopologyNested {
            port: port.clone(),
            name: definition.name().as_str().to_owned(),
        }),
    )
    .replay_safe()
}

#[cfg(feature = "runner-fixture")]
mod fixture;

#[cfg(feature = "runner-fixture")]
pub(crate) use fixture::registrations;

/// The coding tool `registration`, run on the line's runner by its own
/// executor. It is replay-safe: the line journals each runner effect under
/// the call id, attempt and verb it was sent with, and answers a call sent
/// again under them with the recorded answer; reads have no effect.
pub(crate) fn runner_tool(
    registration: &plakous::tools::ToolRegistration,
) -> Result<NestedTool, plakous::tools::ToolRuntimeError> {
    Ok(NestedTool::from_registration(registration)?.replay_safe())
}

/// The `code_js` and `code_py` registrations over `nested`, under the
/// hosted registry identity sessions already recorded, with each nested
/// call admitted under the line's `policy`.
#[cfg(not(feature = "runner-fixture"))]
pub(crate) fn registrations(
    journal: &CellJournal,
    clock: &Arc<dyn plakous::model::Clock>,
    nested: Vec<NestedTool>,
    policy: &Arc<dyn plakous::tools::ToolPolicy>,
) -> Result<Vec<plakous::tools::ToolRegistration>, plakous::tools::ToolRuntimeError> {
    use plakous::codemode::{CodeModeToolOptions, code_mode_registrations};
    let options = CodeModeToolOptions {
        id_prefix: "plak.hosted.code-mode".to_owned(),
        policy: Arc::clone(policy),
        ..CodeModeToolOptions::default()
    };
    code_mode_registrations(
        &(Arc::new(journal.clone()) as Arc<dyn CellStore>),
        clock,
        nested,
        &options,
    )
}
