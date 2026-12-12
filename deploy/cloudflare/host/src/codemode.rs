//! In-process Code Mode on a line (`plakous::codemode`), with cells in the
//! object's SQLite: a `js-ptc` or `py-ptc` line's `exec`/`wait` tools over
//! a cell session that outlives each call, whose cells call the line's
//! other tools under its prompt's names, and the durable `code_js` and
//! `code_py` of a template that enables `code_mode`, which nest the line's
//! MCP, topology and runner coding tools. A nested runner call carries the
//! claim of the call driving the cell, under its own derived call id.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use js_sys::Function;
use plakd_core::hosted::binding::CompositionSelection;
use plakd_core::hosted::cloud::line::topology::{self, TopologyPort};
use plakd_core::hosted::cloud::sql::{Bind, Database as _, Error, Sql as _};
pub(crate) use plakous::codemode::NestedTool;
use plakous::codemode::{
    CellSession, CellSessionOptions, CellStore, CellStoreError, CellValue, NestedCall,
    NestedCallFuture, NestedCallSite, Ptc, PtcCells, is_session_key, presentation, ptc_custom,
    ptc_pack, ptc_registrations,
};
use plakous::model::{Clock, ToolDefinition};
use plakous::tools::{
    CodingPresentation, CompiledSurface, FrozenToolRegistry, ToolContext, ToolOutcomeKind,
    ToolPack, ToolPolicy, ToolRegistration, ToolRuntimeError, ToolRuntimeErrorKind,
};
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

/// The coding tool `registration`, run on the line's runner by its own
/// executor. It is replay-safe: the line journals each runner effect under
/// the call id, attempt and verb it was sent with, and answers a call sent
/// again under them with the recorded answer; reads have no effect.
pub(crate) fn runner_tool(registration: &ToolRegistration) -> Result<NestedTool, ToolRuntimeError> {
    Ok(NestedTool::from_registration(registration)?.replay_safe())
}

/// The `code_js` and `code_py` registrations over `nested`, under the
/// hosted registry identity sessions already recorded, with each nested
/// call admitted under the line's `policy`.
pub(crate) fn registrations(
    journal: &CellJournal,
    clock: &Arc<dyn Clock>,
    nested: Vec<NestedTool>,
    policy: &Arc<dyn ToolPolicy>,
) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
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

/// A `js-ptc` or `py-ptc` line's cells: the model sees only their `exec`
/// and `wait` tools, and a cell calls the line's other tools under the
/// names the line's prompt lists, its route's coding vocabulary among them.
pub(crate) struct PtcLine {
    ptc: Ptc,
    custom: bool,
    cells: PtcCells,
    journal: CellJournal,
    clock: Arc<dyn Clock>,
    policy: Arc<dyn ToolPolicy>,
    options: CellSessionOptions,
    /// The registered names whose calls the line answers again from its
    /// record: the topology tools and the runner coding tools.
    replay_safe: BTreeSet<String>,
    /// The line's nested tools a cell calls under their own names, as
    /// `code_js` does: the topology and MCP tools.
    direct: Mutex<Vec<NestedTool>>,
}

impl PtcLine {
    /// The cells of a line resolved to `composition`, or `None` for a
    /// Direct line. `presentation` is the route's coding vocabulary;
    /// `heap` the deployment's heap bounds, in bytes, of a JavaScript cell
    /// and a Python session. Each nested call is admitted under `policy`.
    /// A cell calls `direct` by their own names; it calls every other tool
    /// through the surface's projection.
    #[allow(
        clippy::too_many_arguments,
        reason = "each input is one distinct fact of the line's cells"
    )]
    pub(crate) fn new(
        composition: CompositionSelection,
        presentation: CodingPresentation,
        journal: CellJournal,
        clock: &Arc<dyn Clock>,
        policy: &Arc<dyn ToolPolicy>,
        heap: CellHeap,
        replay_safe: BTreeSet<String>,
        direct: Vec<NestedTool>,
    ) -> Option<Self> {
        let ptc = match composition {
            CompositionSelection::JsPtc => Ptc::JavaScript,
            CompositionSelection::PyPtc => Ptc::Python,
            _ => return None,
        };
        let mut options = CellSessionOptions::default();
        options.javascript.memory_bytes = heap.javascript;
        options.python.memory_bytes = heap.python;
        options.python.output_bytes = presentation::PYTHON_MAX_OUTPUT_BYTES;
        Some(Self {
            ptc,
            custom: ptc_custom(ptc, presentation),
            cells: PtcCells::default(),
            journal,
            clock: Arc::clone(clock),
            policy: Arc::clone(policy),
            options,
            replay_safe,
            direct: Mutex::new(direct),
        })
    }

    /// The line's `exec` and `wait` registrations, whose binding identity
    /// names the registry its cells nest.
    pub(crate) fn registrations(
        &self,
        nested: &FrozenToolRegistry,
    ) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
        ptc_registrations(
            self.ptc,
            self.custom,
            &self.cells,
            "plak.hosted.code-mode",
            &nested.registry_identity_digest()?.identity_bytes(),
        )
    }

    /// Binds the cells over the compiled `surface` of the tools they nest,
    /// one nested tool per exposed name in its order, and returns the pack
    /// that presents the line's cell tools with that catalog.
    pub(crate) fn bind(
        &self,
        surface: &CompiledSurface,
    ) -> Result<Arc<dyn ToolPack>, ToolRuntimeError> {
        let projection = surface.projection();
        let mut direct =
            std::mem::take(&mut *self.direct.lock().unwrap_or_else(PoisonError::into_inner));
        let tools = surface
            .exposed_names()
            .iter()
            .map(|name| {
                if let Some(at) = direct.iter().position(|tool| tool.name() == name.as_str()) {
                    return Ok(direct.swap_remove(at));
                }
                let tool = NestedTool::projected(projection, name, surface.registry())?;
                let replayed = projection.by_exposed(name).is_some_and(|entry| {
                    entry
                        .canonical_operations()
                        .values()
                        .all(|identity| self.replay_safe.contains(identity.name().as_str()))
                });
                Ok(if replayed { tool.replay_safe() } else { tool })
            })
            .collect::<Result<Vec<_>, ToolRuntimeError>>()?;
        let catalog = tools.iter().map(NestedTool::catalog).collect::<Vec<_>>();
        let mut session = CellSession::new(
            Arc::new(self.journal.clone()) as Arc<dyn CellStore>,
            Arc::clone(&self.clock),
            tools,
            Arc::clone(&self.policy),
            self.options.clone(),
        )?;
        if let Some(bootstrap) = self.ptc.bootstrap(&catalog).map_err(|error| {
            ToolRuntimeError::new(ToolRuntimeErrorKind::InvalidDefinition, error)
        })? {
            session = session.with_python_bootstrap(bootstrap);
        }
        self.cells.bind(Arc::new(session))?;
        Ok(ptc_pack(self.ptc, self.custom, catalog))
    }
}

/// The deployment's heap bounds of Code Mode cells, in bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CellHeap {
    /// Of each JavaScript cell.
    pub(crate) javascript: u64,
    /// Of each Python session.
    pub(crate) python: u64,
}

impl Default for CellHeap {
    /// Cloudflare's bounds in a 128 MiB isolate: 16 MiB per JavaScript
    /// cell and 32 MiB per Python session.
    fn default() -> Self {
        let defaults = CellSessionOptions::default();
        Self {
            javascript: defaults.javascript.memory_bytes,
            python: defaults.python.memory_bytes,
        }
    }
}

impl CellHeap {
    /// Most MiB a deployment may set either bound to.
    const MAX_MIB: u64 = 4096;

    /// The bounds `document` sets, such as `{"javascript": 64, "python":
    /// 128}` in MiB; each omitted bound keeps its default. An empty
    /// document sets none.
    ///
    /// # Errors
    /// Names a document that is not that object, or a bound outside 1 to
    /// 4096 MiB.
    pub(crate) fn parse(document: &str) -> Result<Self, String> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Mib {
            javascript: Option<u64>,
            python: Option<u64>,
        }
        let mut heap = Self::default();
        if document.trim().is_empty() {
            return Ok(heap);
        }
        let mib: Mib = serde_json::from_str(document).map_err(|error| error.to_string())?;
        for (bound, set) in [
            (&mut heap.javascript, mib.javascript),
            (&mut heap.python, mib.python),
        ] {
            if let Some(set) = set {
                if !(1..=Self::MAX_MIB).contains(&set) {
                    return Err(format!(
                        "a cell heap bound is 1 to {} MiB, not {set}",
                        Self::MAX_MIB
                    ));
                }
                *bound = set * 1024 * 1024;
            }
        }
        Ok(heap)
    }
}
