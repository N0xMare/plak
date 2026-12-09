//! One resolved tool namespace across packs and orchestration: a clash between different slots takes the declared alternate
//! spelling, anything else fails construction naming both providers, and
//! nothing is shadowed.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration test crate"
)]

use std::sync::Arc;

use crate::coding::standard_coding_packs_in_memory;
use plakous_model::{
    Digest, DigestDomain, EffectiveProviderConfigurationId, IntegrationClass, ToolConcurrency,
    ToolDefinition, ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
};
use plakous_tools::{
    CodingPresentation, CompiledSurface, MenuBinding, MenuEntry, MenuShape,
    PROCESS_TOOL_PROJECTION_REVISION, PromptPin, ProviderModelProjectionIdentityV2,
    RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId,
    ToolFuture, ToolInvocation, ToolOutcome, ToolPack, ToolProjectionLoweringV2, ToolRegistration,
    ToolRegistryBuilder, ToolRuntimeError, compile, menu_names,
};
use serde_json::json;

type TestError = Box<dyn std::error::Error>;

#[derive(Debug)]
struct Idle;

impl ToolExecutor for Idle {
    fn execute(self: Arc<Self>, _invocation: ToolInvocation, _context: ToolContext) -> ToolFuture {
        Box::pin(async { ToolOutcome::success_text("idle") })
    }
}

/// A pack that registers one canonical capability and presents it under one
/// exposed name, optionally declaring an alternate spelling.
struct OneToolPack {
    id: &'static str,
    canonical: &'static str,
    exposed: &'static str,
    alternate: Option<&'static str>,
}

impl ToolPack for OneToolPack {
    fn id(&self) -> &'static str {
        self.id
    }

    fn registrations(&self) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
        let definition = ToolDefinition::new(
            ToolName::new(self.canonical).expect("canonical name"),
            "test.namespace.v1",
            format!("Test capability {}.", self.canonical),
            ToolInputContract::structured(json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": false
            }))
            .expect("schema"),
            ToolOutputContract::portable_model_content(),
            ToolConcurrency::Serial,
            ToolEffect::ReadOnly,
        )
        .expect("definition");
        let executor_id = ToolExecutorId::new(format!("test.{}.executor.v1", self.canonical))?;
        Ok(vec![
            ToolRegistration::new(
                RegisteredToolId::new(format!("test.{}.v1", self.canonical))?,
                executor_id.clone(),
                ToolExecutorBindingIdentity::new(1, &[executor_id.as_str().as_bytes()])?,
                definition,
                Arc::new(Idle),
            )
            .nested_eligible(),
        ])
    }

    fn menu(&self, _presentation: CodingPresentation) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
        let entry = MenuEntry::new(
            self.exposed,
            vec![MenuBinding::by_effect(
                ToolName::new(self.canonical).expect("canonical name"),
            )],
            MenuShape::Canonical,
            ToolProjectionLoweringV2::CanonicalPassthrough,
        );
        Ok(vec![match self.alternate {
            Some(alternate) => entry.with_alternate(alternate),
            None => entry,
        }])
    }

    fn pins(&self) -> &'static [PromptPin] {
        &[]
    }
}

/// An orchestration-style tool presented under its canonical name `wait`.
fn orchestration_wait() -> Arc<dyn ToolPack> {
    Arc::new(OneToolPack {
        id: "test.orchestration.v1",
        canonical: "wait",
        exposed: "wait",
        alternate: None,
    })
}

/// A pi-style jobs await: `wait`, or `wait_jobs` when another slot holds `wait`.
fn pi_wait(alternate: Option<&'static str>) -> Arc<dyn ToolPack> {
    Arc::new(OneToolPack {
        id: "test.pi.v1",
        canonical: "test_wait_jobs",
        exposed: "wait",
        alternate,
    })
}

fn target() -> Result<ProviderModelProjectionIdentityV2, TestError> {
    let effective: EffectiveProviderConfigurationId =
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::EffectiveProviderConfiguration,
            5,
            &[b"one-resolved-namespace"],
        )?)?)?;
    Ok(ProviderModelProjectionIdentityV2::new(
        IntegrationClass::Standard,
        "test.responses",
        "test.oauth",
        "test.namespace.v1",
        "test-family",
        "test-model",
        "test-model",
        effective,
        PROCESS_TOOL_PROJECTION_REVISION,
    )?)
}

fn surface(extra: Vec<Arc<dyn ToolPack>>) -> Result<CompiledSurface, ToolRuntimeError> {
    let mut packs = standard_coding_packs_in_memory()?;
    packs.extend(extra);
    // Codex presents no `wait`, so the synthetic packs below meet only each
    // other.
    compile(
        &packs,
        CodingPresentation::Codex,
        ToolRegistryBuilder::default(),
        target().expect("target"),
    )
}

fn names(names: &[ToolName]) -> Vec<&str> {
    names.iter().map(ToolName::as_str).collect()
}

#[test]
fn a_different_slot_clash_takes_the_declared_alternate_and_shadows_nothing() -> Result<(), TestError>
{
    let surface = surface(vec![orchestration_wait(), pi_wait(Some("wait_jobs"))])?;
    let exposed = names(surface.exposed_names());
    assert!(exposed.contains(&"wait") && exposed.contains(&"wait_jobs"));

    // Each name still dispatches to its own capability.
    for (exposed, canonical) in [("wait", "wait"), ("wait_jobs", "test_wait_jobs")] {
        let entry = surface
            .projection()
            .by_exposed(&ToolName::new(exposed)?)
            .expect("presented");
        assert_eq!(
            entry
                .canonical_operations()
                .values()
                .map(|identity| identity.name().as_str())
                .collect::<Vec<_>>(),
            [canonical],
            "{exposed}"
        );
    }

    // The registry-free menu listing resolves the same way.
    let mut packs = standard_coding_packs_in_memory()?;
    packs.extend([orchestration_wait(), pi_wait(Some("wait_jobs"))]);
    assert_eq!(
        names(&menu_names(&packs, CodingPresentation::Codex)?),
        exposed
    );
    Ok(())
}

#[test]
fn an_undeclared_clash_fails_construction_naming_both_providers() {
    let error = surface(vec![orchestration_wait(), pi_wait(None)])
        .expect_err("a clash without an alternate is never shadowed");
    assert_eq!(
        error.to_string(),
        "tool name `wait` is presented by pack `test.orchestration.v1` and pack `test.pi.v1` in \
         one namespace; neither declares an alternate spelling"
    );
}
