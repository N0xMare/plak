use super::*;
use crate::profile::canonical_plan_bytes;
use crate::{
    CompilerModelFacts, CompilerRuntimeFacts, CompilerToolFacts, FeatureSupportFact,
    HarnessProfileId, HarnessProfileSpecBuilder,
};
use plakous_model::{
    EffectiveProviderConfigurationId, ModelAdapterProfileId, ModelId, ProtocolId, RouteId,
    SelectedProviderConfigurationId,
};

fn provider_configuration_ids(
    tag: &[u8],
) -> Result<
    (
        SelectedProviderConfigurationId,
        EffectiveProviderConfigurationId,
    ),
    Box<dyn std::error::Error>,
> {
    let selected = Digest::sha256(DigestDomain::SelectedProviderConfiguration, 5, &[tag])?;
    let effective = Digest::sha256(DigestDomain::EffectiveProviderConfiguration, 5, &[tag])?;
    Ok((
        serde_json::from_value(serde_json::to_value(selected)?)?,
        serde_json::from_value(serde_json::to_value(effective)?)?,
    ))
}

fn fixture() -> Result<
    (
        HarnessProfileSpec,
        HarnessCompilerInputs,
        ResolvedHarnessPlan,
    ),
    Box<dyn std::error::Error>,
> {
    fixture_with_tools(vec!["read_file".to_owned()])
}

fn fixture_with_tools(
    tool_names: Vec<String>,
) -> Result<
    (
        HarnessProfileSpec,
        HarnessCompilerInputs,
        ResolvedHarnessPlan,
    ),
    Box<dyn std::error::Error>,
> {
    let digest = |domain, tag: &'static [u8]| Digest::sha256(domain, 1, &[tag]);
    let spec = HarnessProfileSpecBuilder::new()
        .id(HarnessProfileId::new("codec.fixture")?)
        .base_instructions("persist exact neutral facts")
        .build()?;
    let (selected, effective) = provider_configuration_ids(b"codec-configuration")?;
    let model = CompilerModelFacts::new(
        selected,
        effective,
        ProtocolId::new("test.protocol")?,
        RouteId::new("test.route")?,
        ModelId::new("test-model")?,
        ModelAdapterProfileId::new("test.adapter")?,
        digest(DigestDomain::ModelBinding, b"model")?,
        FeatureSupportFact::Unsupported,
        FeatureSupportFact::Unsupported,
        FeatureSupportFact::Unsupported,
    );
    let tools =
        CompilerToolFacts::new(digest(DigestDomain::ToolDefinition, b"tools")?, tool_names)?;
    let runtime = CompilerRuntimeFacts::new(
        digest(DigestDomain::ExecutionEnvironment, b"environment")?,
        crate::MAX_INSTRUCTION_BYTES,
        false,
        false,
        false,
    );
    let inputs = HarnessCompilerInputs::new(model, tools, runtime, Vec::new())?;
    let plan = HarnessProfileCompiler::new().compile(&spec, &inputs)?;
    Ok((spec, inputs, plan))
}

#[test]
fn canonical_round_trip_recompiles_exact_plan() -> Result<(), Box<dyn std::error::Error>> {
    let (spec, inputs, plan) = fixture()?;
    let bytes = HarnessPlanComponentEnvelope::capture(&spec, &inputs, &plan, 1)?.encode()?;
    let HarnessPlanReadiness::Exact(rehydrated) = rehydrate_harness_plan(&bytes, 1)? else {
        return Err("exact plan was not ready".into());
    };
    assert_eq!(rehydrated.plan_digest(), plan.plan_digest());
    assert_eq!(
        canonical_plan_bytes(&rehydrated)?,
        canonical_plan_bytes(&plan)?
    );
    assert_eq!(
        rehydrated.selected_provider_configuration_id(),
        plan.selected_provider_configuration_id()
    );
    assert_eq!(
        rehydrated.effective_provider_configuration_id(),
        plan.effective_provider_configuration_id()
    );
    Ok(())
}

#[test]
fn configuration_ids_cannot_be_missing_swapped_or_tampered()
-> Result<(), Box<dyn std::error::Error>> {
    let (spec, inputs, plan) = fixture()?;
    let baseline = HarnessPlanComponentEnvelope::capture(&spec, &inputs, &plan, 1)?;
    let original: serde_json::Value =
        serde_json::from_slice(&baseline.manifest.compiler_input_bytes)?;

    let mut missing = baseline.clone();
    let mut missing_wire = original.clone();
    missing_wire
        .as_object_mut()
        .ok_or("compiler inputs must be an object")?
        .remove("selected_provider_configuration_id");
    missing.manifest.compiler_input_bytes = serde_json::to_vec(&missing_wire)?;
    assert_eq!(
        rehydrate_harness_plan(&missing.encode()?, 1)?,
        mismatch(HarnessPlanMismatch::CompilerInputs)
    );

    let mut swapped = baseline.clone();
    let mut swapped_wire = original.clone();
    let object = swapped_wire
        .as_object_mut()
        .ok_or("compiler inputs must be an object")?;
    let selected = object
        .get("selected_provider_configuration_id")
        .cloned()
        .ok_or("selected identity")?;
    let effective = object
        .get("effective_provider_configuration_id")
        .cloned()
        .ok_or("effective identity")?;
    object.insert("selected_provider_configuration_id".to_owned(), effective);
    object.insert("effective_provider_configuration_id".to_owned(), selected);
    swapped.manifest.compiler_input_bytes = serde_json::to_vec(&swapped_wire)?;
    assert_eq!(
        rehydrate_harness_plan(&swapped.encode()?, 1)?,
        mismatch(HarnessPlanMismatch::CompilerInputs)
    );

    let mut tampered = baseline;
    let mut tampered_wire = original;
    let (other_selected, _) = provider_configuration_ids(b"other-configuration")?;
    tampered_wire["model"]["selected_provider_configuration_id"] =
        serde_json::to_value(other_selected)?;
    tampered.manifest.compiler_input_bytes = serde_json::to_vec(&tampered_wire)?;
    assert_eq!(
        rehydrate_harness_plan(&tampered.encode()?, 1)?,
        mismatch(HarnessPlanMismatch::CompilerInputs)
    );
    Ok(())
}

#[test]
fn inputs_that_compile_to_another_plan_are_a_plan_mismatch()
-> Result<(), Box<dyn std::error::Error>> {
    let (spec, inputs, plan) = fixture()?;
    let (_, other_inputs, other_plan) =
        fixture_with_tools(vec!["read_file".to_owned(), "write_file".to_owned()])?;
    assert_ne!(other_plan.plan_digest(), plan.plan_digest());
    let mut envelope = HarnessPlanComponentEnvelope::capture(&spec, &inputs, &plan, 1)?;
    // Valid inputs for a different plan: they decode and compile, but not
    // to the recorded digest.
    envelope.manifest.compiler_input_bytes = canonical_compiler_input_bytes(&other_inputs)?;
    assert_eq!(
        rehydrate_harness_plan(&envelope.encode()?, 1)?,
        mismatch(HarnessPlanMismatch::Plan)
    );
    Ok(())
}

#[test]
fn a_tampered_stored_plan_digest_is_a_plan_mismatch() -> Result<(), Box<dyn std::error::Error>> {
    let (spec, inputs, plan) = fixture()?;
    let (_, _, other_plan) =
        fixture_with_tools(vec!["read_file".to_owned(), "write_file".to_owned()])?;
    let mut envelope = HarnessPlanComponentEnvelope::capture(&spec, &inputs, &plan, 1)?;
    // The integrity digest is recomputed by encode, so only the comparison
    // against the recompiled plan can catch this.
    envelope.manifest.resolved_plan_digest = *other_plan.plan_digest();
    assert_eq!(
        rehydrate_harness_plan(&envelope.encode()?, 1)?,
        mismatch(HarnessPlanMismatch::Plan)
    );
    Ok(())
}

#[test]
fn pre_configuration_component_encodings_are_not_decoded() -> Result<(), Box<dyn std::error::Error>>
{
    let (spec, inputs, plan) = fixture()?;
    let mut envelope = HarnessPlanComponentEnvelope::capture(&spec, &inputs, &plan, 1)?;
    envelope.manifest.compiler_input_encoding_version = 3;
    assert_eq!(
        rehydrate_harness_plan(&envelope.encode()?, 1)?,
        mismatch(HarnessPlanMismatch::ComponentEncoding {
            component: "compiler-input",
            found: 3,
        })
    );
    envelope.manifest.compiler_input_encoding_version = HARNESS_COMPILER_INPUT_ENCODING_VERSION;
    envelope.manifest.resolved_plan_encoding_version = 3;
    assert_eq!(
        rehydrate_harness_plan(&envelope.encode()?, 1)?,
        mismatch(HarnessPlanMismatch::ComponentEncoding {
            component: "resolved-plan",
            found: 3,
        })
    );
    Ok(())
}

#[test]
fn debug_redacts_canonical_plan_payloads() -> Result<(), Box<dyn std::error::Error>> {
    let (spec, inputs, plan) = fixture()?;
    let envelope = HarnessPlanComponentEnvelope::capture(&spec, &inputs, &plan, 1)?;
    let debug = format!("{envelope:?}");
    assert!(!debug.contains("persist exact neutral facts"));
    assert!(!debug.contains("read_file"));
    assert!(debug.contains("profile_bytes"));
    Ok(())
}

#[test]
fn decoder_refuses_unknown_versions_tags_corruption_and_trailing_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    let (spec, inputs, plan) = fixture()?;
    let bytes = HarnessPlanComponentEnvelope::capture(&spec, &inputs, &plan, 1)?.encode()?;
    let mut wire: serde_json::Value = serde_json::from_slice(&bytes)?;
    wire[1] = 2.into();
    let unknown_version = serde_json::to_vec(&wire)?;
    assert_eq!(
        rehydrate_harness_plan(&unknown_version, 1),
        Err(HarnessManifestCodecError::UnsupportedEnvelopeVersion { found: 2 })
    );
    wire[1] = HARNESS_PLAN_COMPONENT_FORMAT_VERSION.into();
    wire[2] = 7.into();
    let unknown_tag = serde_json::to_vec(&wire)?;
    assert_eq!(
        rehydrate_harness_plan(&unknown_tag, 1),
        Err(HarnessManifestCodecError::UnknownTag { tag: 7 })
    );
    wire[2] = ENVELOPE_KIND.into();
    wire[3]["runtime_policy_version"] = 2.into();
    let corrupt = serde_json::to_vec(&wire)?;
    assert_eq!(
        rehydrate_harness_plan(&corrupt, 1),
        Err(HarnessManifestCodecError::IntegrityMismatch)
    );
    let mut trailing = bytes;
    trailing.push(0);
    assert_eq!(
        rehydrate_harness_plan(&trailing, 1),
        Err(HarnessManifestCodecError::TrailingBytes)
    );
    Ok(())
}

#[test]
fn decoder_rejects_zero_runtime_policy_even_with_valid_integrity()
-> Result<(), Box<dyn std::error::Error>> {
    let (spec, inputs, plan) = fixture()?;
    let mut envelope = HarnessPlanComponentEnvelope::capture(&spec, &inputs, &plan, 1)?;
    envelope.manifest.runtime_policy_version = 0;
    assert_eq!(
        envelope.encode(),
        Err(HarnessManifestCodecError::ZeroRuntimePolicyVersion)
    );
    assert_eq!(
        rehydrate_harness_plan(&[0; 0], 0),
        Err(HarnessManifestCodecError::ZeroRuntimePolicyVersion)
    );
    Ok(())
}

#[test]
fn unavailable_revision_is_a_typed_mismatch() -> Result<(), Box<dyn std::error::Error>> {
    let (spec, inputs, plan) = fixture()?;
    let mut envelope = HarnessPlanComponentEnvelope::capture(&spec, &inputs, &plan, 1)?;
    envelope.manifest.compiler_revision += 1;
    let ready = rehydrate_harness_plan(&envelope.encode()?, 1)?;
    assert_eq!(
        ready,
        mismatch(HarnessPlanMismatch::CompilerRevision {
            found: HARNESS_PROFILE_COMPILER_REVISION + 1
        })
    );
    Ok(())
}

#[test]
fn oversized_input_is_rejected_before_parsing() {
    let bytes = vec![0; MAX_HARNESS_PLAN_COMPONENT_BYTES + 1];
    assert_eq!(
        rehydrate_harness_plan(&bytes, 1),
        Err(HarnessManifestCodecError::EnvelopeTooLarge)
    );
}

#[test]
fn golden_bytes_and_manifest_digest() -> Result<(), Box<dyn std::error::Error>> {
    let (spec, inputs, plan) = fixture()?;
    let bytes = HarnessPlanComponentEnvelope::capture(&spec, &inputs, &plan, 7)?.encode()?;
    assert!(bytes.starts_with(br#"["PLAKHPC",3,1,{"#));
    let digest = Digest::sha256(DigestDomain::Blob, 1, &[&bytes])?;
    assert_eq!(
        hex(digest.bytes()),
        "7b02dd581a91629b6b680de4829b4fa28f7e957395e8a690788161e2028b3eeb"
    );
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    bytes.iter().fold(String::new(), |mut output, byte| {
        let _ = write!(output, "{byte:02x}");
        output
    })
}
