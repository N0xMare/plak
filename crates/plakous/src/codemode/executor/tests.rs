//! `code_js` and `code_py` run to completion through a store, as a turn
//! drives them.

use std::str::FromStr;
use std::sync::{Arc, Mutex};

use plakous_model::{
    AttemptId, CallId, CancellationToken, Clock, Digest, DigestDomain, FixedClock, RunId,
    Timestamp, ToolConcurrency, ToolCorrelation, ToolDefinition, ToolEffect, ToolInputContract,
    ToolName, ToolOutputContract, TurnId,
};
use plakous_tools::{
    EffectAuthorizationGrantSource, ExecutionEnvironment, ExecutionEnvironmentConfig,
    ExecutionEnvironmentScope, FrozenToolRegistry, ProgressSink, ToolContext,
    ToolInvocationRequest, ToolOutcome, ToolOutcomeKind, ToolPolicyRevision, ToolRegistryBuilder,
};
use serde_json::{Value, json};

use crate::codemode::nested_call_id;

use super::{
    CellStore, CellStoreError, CellValue, CodeModeToolOptions, MemoryCellStore, NestedCall,
    NestedCallFuture, NestedCallSite, NestedTool, code_mode_registrations,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// A memory store that records every save and remove.
#[derive(Default)]
struct Recording {
    cells: MemoryCellStore,
    saves: Mutex<Vec<String>>,
    removes: Mutex<Vec<String>>,
}

impl CellStore for Recording {
    fn save(&self, key: &str, bytes: &[u8]) -> Result<(), CellStoreError> {
        self.saves
            .lock()
            .map_err(|_| "poisoned")?
            .push(key.to_owned());
        self.cells.save(key, bytes)
    }

    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, CellStoreError> {
        self.cells.load(key)
    }

    fn remove(&self, key: &str) {
        if let Ok(mut removes) = self.removes.lock() {
            removes.push(key.to_owned());
        }
        self.cells.remove(key);
    }
}

/// Doubles `n` and records where it was called from.
#[derive(Default)]
struct Double(Mutex<Vec<NestedCallSite>>);

impl NestedCall for Double {
    fn call<'a>(
        &'a self,
        input: Value,
        site: NestedCallSite,
        _context: &'a ToolContext,
    ) -> NestedCallFuture<'a> {
        Box::pin(async move {
            if let Ok(mut sites) = self.0.lock() {
                sites.push(site);
            }
            let n = input["n"].as_i64().ok_or("n is not an integer")?;
            if n < 0 {
                return Err("n must not be negative".to_owned());
            }
            Ok(CellValue::from(json!({ "doubled": n * 2 })))
        })
    }
}

fn nested(double: &Arc<Double>) -> TestResult<NestedTool> {
    let definition = ToolDefinition::new(
        ToolName::new("double")?,
        "test.v1",
        "Doubles n.",
        ToolInputContract::structured(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {"n": {"type": "integer"}},
            "required": ["n"],
            "additionalProperties": false
        }))?,
        ToolOutputContract::portable_model_content(),
        ToolConcurrency::Serial,
        ToolEffect::Mutating,
    )?;
    Ok(NestedTool::from_definition(
        &definition,
        Arc::clone(double) as Arc<dyn NestedCall>,
    ))
}

async fn execute(registry: &FrozenToolRegistry, tool: &str, code: &str) -> TestResult<ToolOutcome> {
    let workspace = tempfile::tempdir()?;
    let run = RunId::from_str("00000000-0000-0000-0000-000000000301")?;
    let turn = TurnId::from_str("00000000-0000-0000-0000-000000000302")?;
    let attempt = AttemptId::from_str("00000000-0000-0000-0000-000000000303")?;
    let call = CallId::from_str("00000000-0000-0000-0000-000000000304")?;
    let environment = Arc::new(ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(run),
        workspace.path(),
        workspace.path(),
        ExecutionEnvironmentConfig::default(),
    )?);
    let arguments = serde_json::to_string(&json!({ "code": code }))?;
    let invocation = registry.prepare(ToolInvocationRequest::new(
        run,
        turn,
        attempt,
        call,
        ToolName::new(tool)?,
        ToolCorrelation::default(),
        Arc::<str>::from(arguments),
    ))?;
    let intent = Digest::sha256(DigestDomain::Snapshot, 1, &[b"code-mode-intent"])?;
    let claim = Digest::sha256(DigestDomain::Snapshot, 1, &[b"code-mode-claim"])?;
    let invocation = plakous_tools::internal::bind_effect_dispatch(invocation, intent, claim);
    let binding = plakous_tools::internal::authorization_binding(
        &invocation,
        environment.descriptor().clone(),
        ToolPolicyRevision::new("code-mode-test", 1)?,
    )?;
    let grant = plakous_tools::internal::authorization_grant(
        binding,
        EffectAuthorizationGrantSource::Policy,
    );
    let clock: Arc<dyn Clock> = Arc::new(FixedClock::new(Timestamp::new(71, 0)?));
    let (progress, _receiver) = ProgressSink::channel(8, call, Arc::clone(&clock))?;
    let context = plakous_tools::internal::tool_context(
        run,
        turn,
        attempt,
        CancellationToken::new(),
        None,
        clock,
        environment,
        grant,
        progress,
    );
    let executor = plakous_tools::internal::executor(registry, &invocation)?;
    Ok(executor.execute(invocation, context).await?)
}

fn registry(store: &Arc<Recording>, double: &Arc<Double>) -> TestResult<FrozenToolRegistry> {
    let clock: Arc<dyn Clock> = Arc::new(FixedClock::new(Timestamp::new(71, 0)?));
    let mut builder = ToolRegistryBuilder::default();
    for registration in code_mode_registrations(
        &(Arc::clone(store) as Arc<dyn CellStore>),
        &clock,
        vec![nested(double)?],
        &CodeModeToolOptions::default(),
    )? {
        builder.register(registration)?;
    }
    Ok(builder.freeze())
}

#[tokio::test]
async fn a_cell_resumes_from_the_store_after_each_nested_call() -> TestResult {
    let store = Arc::new(Recording::default());
    let double = Arc::new(Double::default());
    let registry = registry(&store, &double)?;
    let outcome = execute(
        &registry,
        "code_js",
        "const a = await tools.double({n: 3}); const b = await tools.double({n: a.doubled}); \
         text(`result ${b.doubled}`);",
    )
    .await?;
    assert_eq!(outcome.kind(), ToolOutcomeKind::Success);
    assert!(outcome.joined_text().contains("result 12"));

    // The cell went to the store before it ran and at each of its two
    // waits, before the call it waits on was marked sent and sent, with
    // each answer after it; nothing of it is left once done.
    let saves = store.saves.lock().map_err(|_| "poisoned")?.clone();
    let cell_saves = saves
        .iter()
        .filter(|key| !key.as_str().eq("index"))
        .map(String::as_str)
        .collect::<Vec<_>>();
    assert_eq!(
        cell_saves,
        [
            "cell:1",
            "cell:1",
            "sent:1:1",
            "answer:1:1",
            "cell:1",
            "sent:1:2",
            "answer:1:2"
        ]
    );
    for key in ["cell:1", "answer:1:1", "answer:1:2", "sent:1:1", "sent:1:2"] {
        assert_eq!(store.load(key)?, None, "{key}");
    }
    // Each nested call runs under its own id, derived from the outer call.
    let outer = CallId::from_str("00000000-0000-0000-0000-000000000304")?;
    let sites = double.0.lock().map_err(|_| "poisoned")?;
    let calls = sites
        .iter()
        .map(|site| site.call.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [
            nested_call_id(outer, "1", 1)?.to_string(),
            nested_call_id(outer, "1", 2)?.to_string(),
        ]
    );
    assert!(
        sites
            .iter()
            .all(|site| site.turn == "00000000-0000-0000-0000-000000000302")
    );
    Ok(())
}

#[tokio::test]
async fn a_python_cell_reports_a_nested_error_and_forgets_its_store() -> TestResult {
    let store = Arc::new(Recording::default());
    let double = Arc::new(Double::default());
    let registry = registry(&store, &double)?;
    let outcome = execute(&registry, "code_py", "await double(n=-1)").await?;
    assert_eq!(outcome.kind(), ToolOutcomeKind::Failure);
    assert!(outcome.joined_text().contains("n must not be negative"));
    let saves = store.saves.lock().map_err(|_| "poisoned")?.clone();
    assert_eq!(saves.iter().filter(|key| *key == "cell:1").count(), 2);
    assert_eq!(store.load("cell:1")?, None);
    assert_eq!(store.load("answer:1:1")?, None);
    assert_eq!(store.load("sent:1:1")?, None);
    Ok(())
}

#[test]
fn registrations_carry_the_configured_identity() -> TestResult {
    let store = Arc::new(Recording::default());
    let double = Arc::new(Double::default());
    let clock: Arc<dyn Clock> = Arc::new(FixedClock::new(Timestamp::new(71, 0)?));
    let options = CodeModeToolOptions {
        id_prefix: "example.code".to_owned(),
        ..CodeModeToolOptions::default()
    };
    let registrations = code_mode_registrations(
        &(store as Arc<dyn CellStore>),
        &clock,
        vec![nested(&double)?],
        &options,
    )?;
    let names = registrations
        .iter()
        .map(|registration| {
            (
                registration.name().as_str().to_owned(),
                registration.definition().semantic_version().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            ("code_js".to_owned(), "example.code.v1".to_owned()),
            ("code_py".to_owned(), "example.code.v1".to_owned())
        ]
    );
    let debug = format!("{:?}", registrations[0]);
    assert!(debug.contains("example.code.code_js.v1"), "{debug}");
    assert!(
        debug.contains("example.code.code_js.executor.v1"),
        "{debug}"
    );
    Ok(())
}
