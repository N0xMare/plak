//! In-process Code Mode on a line (`plakous::codemode`), with cells in the
//! object's SQLite: a `code-mode-js` or `code-mode-py` line's `exec`/`wait`
//! tools over a cell session that outlives each call, whose cells call the
//! line's MCP, topology, runner coding and external agent tools under its
//! prompt's names. A nested runner call carries the claim of the call driving the
//! cell, under its own derived call id.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

use js_sys::Function;
use plakd_core::hosted::cloud::line::cell_heap::CellHeap;
use plakd_core::hosted::cloud::line::policy::CELL_TOOL_ID_PREFIX;
use plakd_core::hosted::cloud::line::topology::{self, TopologyPort};
use plakd_core::hosted::cloud::sql::{Bind, Database as _, Error, Sql as _};
use plakd_core::hosted::cloud::tree::{NestedCallFact, NestedCallStep};
pub(crate) use plakous::codemode::NestedTool;
use plakous::codemode::{
    CellSession, CellSessionOptions, CellStore, CellStoreError, CellValue, CodeModeCells,
    CodeModeTools, NestedCall, NestedCallEvent, NestedCallFuture, NestedCallObserver,
    NestedCallPhase, NestedCallSite, cell_value, code_mode_pack, code_mode_registrations,
    is_session_key, presentation,
};
use plakous::model::{Clock, Digest, ToolDefinition};
use plakous::tools::{
    CompiledSurface, DeferredCatalog, FrozenToolRegistry, ToolContext, ToolPack, ToolPolicy,
    ToolRegistration, ToolRuntimeError, ToolRuntimeErrorKind,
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

/// Reports each nested call of the line's cells to its actor through the
/// topology port, which publishes it to the tree as the call's own row.
struct CellRows {
    port: TopologyPort,
    clock: Arc<dyn Clock>,
}

impl NestedCallObserver for CellRows {
    fn observe(&self, event: NestedCallEvent) {
        let step = match event.phase {
            NestedCallPhase::Sent(input) => NestedCallStep::Sent {
                input: NestedCallStep::text(input),
            },
            NestedCallPhase::Answered(Ok(value)) => NestedCallStep::Answered {
                succeeded: true,
                text: NestedCallStep::text(answer_json(value)),
            },
            NestedCallPhase::Answered(Err(error)) => NestedCallStep::Answered {
                succeeded: false,
                text: NestedCallStep::text(Value::String(error)),
            },
            NestedCallPhase::Dropped => NestedCallStep::Dropped,
        };
        let now = self.clock.now();
        self.port.nested(NestedCallFact {
            parent: event.origin,
            cell: event.cell,
            call: event.call,
            tool: event.tool,
            canonical: event.canonical,
            at_ms: now
                .seconds()
                .saturating_mul(1000)
                .saturating_add(u64::from(now.nanoseconds() / 1_000_000)),
            step,
        });
    }
}

/// The observer that shows the line's cells' nested calls as rows.
pub(crate) fn cell_rows(
    port: &TopologyPort,
    clock: &Arc<dyn Clock>,
) -> Arc<dyn NestedCallObserver> {
    Arc::new(CellRows {
        port: port.clone(),
        clock: Arc::clone(clock),
    })
}

/// A nested answer as JSON; one JSON cannot hold, as its own text.
fn answer_json(value: CellValue) -> Value {
    match value {
        CellValue::Str(text) => Value::String(text),
        value => Value::try_from(value.clone())
            .unwrap_or_else(|_| Value::String(serde_json::to_string(&value).unwrap_or_default())),
    }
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
            let outcome =
                topology::call_nested(&self.port, &self.name, &input, identity, true, context)
                    .await
                    .map_err(|error| error.to_string())?;
            cell_value(&outcome, true)
        })
    }

    fn stored(&self, site: &NestedCallSite) {
        self.port
            .stored(topology::call_identity(&site.turn, &site.call));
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
    .returning_json()
    .replay_safe()
}

/// The coding tool `registration`, run on the line's runner by its own
/// executor. It is replay-safe: the line journals each runner effect under
/// the call id, attempt and verb it was sent with, and answers a call sent
/// again under them with the recorded answer; reads have no effect.
pub(crate) fn runner_tool(registration: &ToolRegistration) -> Result<NestedTool, ToolRuntimeError> {
    Ok(NestedTool::from_registration(registration)?.replay_safe())
}

/// The external agent tool `registration`, run by its own executor, its
/// JSON result reaching the cell as a value. Amp's Threads API takes no
/// idempotency key, so the line's record alone keeps an effect single: the
/// cell session marks each nested call sent before it goes out and stores
/// its answer as it arrives, and a cell restored after a reset gets the
/// stored answer, or, for a call sent and never answered, that its outcome
/// is unknown. `external_agent_spawn` and `external_agent_send` are
/// therefore never sent twice. The read-only four are replay-safe: sent
/// again after a reset, they read again and change nothing.
pub(crate) fn external_agent_tool(
    registration: &ToolRegistration,
) -> Result<NestedTool, ToolRuntimeError> {
    let tool = NestedTool::from_json_registration(registration)?;
    Ok(
        if registration.definition().effect() == plakous::model::ToolEffect::ReadOnly {
            tool.replay_safe()
        } else {
            tool
        },
    )
}

/// A Code Mode line's cells: the model sees only their `exec` and `wait`
/// tools, and a cell calls the line's other tools under the names the
/// line's prompt lists.
pub(crate) struct CodeModeLine {
    tools: CodeModeTools,
    cells: CodeModeCells,
    journal: CellJournal,
    clock: Arc<dyn Clock>,
    policy: Arc<dyn ToolPolicy>,
    observer: Arc<dyn NestedCallObserver>,
    options: CellSessionOptions,
    /// The registered names whose calls the line answers again from its
    /// record: the topology tools and the runner coding tools.
    replay_safe: BTreeSet<String>,
    /// The line's nested tools a cell calls under their own names: the
    /// topology and MCP tools.
    direct: Mutex<Vec<NestedTool>>,
    /// The deferred catalog's `tools.search` and `tools.call`, which no
    /// surface names.
    deferred: Mutex<Vec<NestedTool>>,
    /// The deferred catalog's identity, when it holds any tool: `exec` and
    /// `wait` reach its tools, so their binding names it, as Direct's
    /// `tool_search` and `tool_call` do.
    deferred_identity: Option<Digest>,
}

impl CodeModeLine {
    /// The cells of a line whose cell tools are `tools`;
    /// `heap` the deployment's heap bounds, in bytes, of a JavaScript cell
    /// and a Python session. Each nested call is admitted under `policy`
    /// and told to `observer`.
    /// A cell calls `direct` by their own names; it calls every other tool
    /// through the surface's projection.
    #[allow(
        clippy::too_many_arguments,
        reason = "each input is one distinct fact of the line's cells"
    )]
    pub(crate) fn new(
        tools: CodeModeTools,
        journal: CellJournal,
        clock: &Arc<dyn Clock>,
        policy: &Arc<dyn ToolPolicy>,
        observer: &Arc<dyn NestedCallObserver>,
        heap: CellHeap,
        replay_safe: BTreeSet<String>,
        direct: Vec<NestedTool>,
    ) -> Self {
        let mut options = CellSessionOptions::default();
        options.javascript.memory_bytes = heap.javascript;
        options.python.memory_bytes = heap.python;
        options.python.output_bytes = presentation::PYTHON_MAX_OUTPUT_BYTES;
        Self {
            tools,
            cells: CodeModeCells::default(),
            journal,
            clock: Arc::clone(clock),
            policy: Arc::clone(policy),
            observer: Arc::clone(observer),
            options,
            replay_safe,
            direct: Mutex::new(direct),
            deferred: Mutex::new(Vec::new()),
            deferred_identity: None,
        }
    }

    /// Lets the cells reach `catalog` through `tools`, the catalog's
    /// [`NestedTool::deferred`].
    ///
    /// # Errors
    /// Returns the catalog's identity error.
    pub(crate) fn with_deferred(
        mut self,
        tools: Vec<NestedTool>,
        catalog: &DeferredCatalog,
    ) -> Result<Self, ToolRuntimeError> {
        *self.deferred.lock().unwrap_or_else(PoisonError::into_inner) = tools;
        self.deferred_identity = (!catalog.is_empty())
            .then(|| catalog.identity_digest())
            .transpose()?;
        Ok(self)
    }

    /// The line's `exec` and `wait` registrations, whose binding identity
    /// names the registry its cells nest.
    pub(crate) fn registrations(
        &self,
        nested: &FrozenToolRegistry,
    ) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
        let mut identity = nested.registry_identity_digest()?.identity_bytes();
        if let Some(deferred) = &self.deferred_identity {
            identity.extend_from_slice(&deferred.identity_bytes());
        }
        code_mode_registrations(
            self.tools,
            &self.cells,
            CELL_TOOL_ID_PREFIX.trim_end_matches('.'),
            &identity,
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
            .chain(
                std::mem::take(&mut *self.deferred.lock().unwrap_or_else(PoisonError::into_inner))
                    .into_iter()
                    .map(Ok),
            )
            .collect::<Result<Vec<_>, ToolRuntimeError>>()?;
        let catalog = tools.iter().map(NestedTool::catalog).collect::<Vec<_>>();
        let mut session = CellSession::new(
            Arc::new(self.journal.clone()) as Arc<dyn CellStore>,
            Arc::clone(&self.clock),
            tools,
            Arc::clone(&self.policy),
            self.options.clone(),
        )?
        .with_observer(Arc::clone(&self.observer));
        if let Some(bootstrap) = self.tools.mode.bootstrap(&catalog).map_err(|error| {
            ToolRuntimeError::new(ToolRuntimeErrorKind::InvalidDefinition, error)
        })? {
            session = session.with_python_bootstrap(bootstrap);
        }
        self.cells.bind(Arc::new(session))?;
        Ok(code_mode_pack(self.tools, catalog))
    }
}
