use super::python::{PythonStructuredRunInput, truncate_python_items};
use super::{
    Digest, DigestDomain, LocalCompositionContentItem, LocalCompositionEngineArtifact,
    ProductExtensionLimits, attachment_binding_identity, engine_contract_identity,
    javascript_extension_limits, python_extension_limits, validate_engine_contract_binding,
};
use crate::codemode::Language;

#[test]
fn engine_contract_binding_accepts_exact_identity_and_rejects_neighbors() {
    let Ok(exact) = engine_contract_identity(Language::JavaScript) else {
        panic!("exact engine identity must construct");
    };
    assert!(validate_engine_contract_binding(exact, exact).is_ok());

    let Ok(neighbor) = Digest::sha256(
        DigestDomain::ExecutionEnvironment,
        1,
        &[b"plakous.local-composition.unqualified-python-neighbor.v1"],
    ) else {
        panic!("neighbor identity must construct");
    };
    let Err(rejected) = validate_engine_contract_binding(exact, neighbor) else {
        panic!("a neighboring engine must not inherit qualification");
    };
    assert!(
        rejected
            .message()
            .contains("engine artifact identities do not match")
    );
}

#[test]
fn python_and_javascript_engine_contracts_are_closed_cross_pairs()
-> Result<(), Box<dyn std::error::Error>> {
    let codex = engine_contract_identity(Language::JavaScript)?;
    let monty = engine_contract_identity(Language::Python)?;
    assert_ne!(codex, monty);
    assert!(validate_engine_contract_binding(monty, monty).is_ok());
    assert!(validate_engine_contract_binding(monty, codex).is_err());
    assert!(validate_engine_contract_binding(codex, monty).is_err());
    Ok(())
}

#[test]
fn engine_artifacts_name_the_engine_revision_and_adapter() -> Result<(), Box<dyn std::error::Error>>
{
    let python = LocalCompositionEngineArtifact::python_v1()?;
    let expected = Digest::sha256(
        DigestDomain::ExecutionEnvironment,
        1,
        &[
            b"plakous.in-process-engine-contract.v1",
            b"micro-monty",
            b"87327a6eab7e99d0912b1bdfa0441bb9af6953ff",
            b"plakous.micro-monty-codemode-adapter.v1",
        ],
    )?;
    assert_eq!(python.engine_contract_identity(), expected);
    assert_ne!(python.identity(), python.host_identity());
    let javascript = LocalCompositionEngineArtifact::javascript_v1()?;
    let expected = Digest::sha256(
        DigestDomain::ExecutionEnvironment,
        1,
        &[
            b"plakous.in-process-engine-contract.v1",
            b"djs",
            b"21eda41a0258f8a9501971e0ecf0936f5e5fecdc",
            b"plakous.djs-codemode-adapter.v1",
        ],
    )?;
    assert_eq!(javascript.engine_contract_identity(), expected);
    assert_ne!(javascript.identity(), python.identity());
    assert_ne!(javascript.containment(), python.containment());
    // The identities are a pure function of the linked engine.
    assert_eq!(
        LocalCompositionEngineArtifact::python_v1()?.identity(),
        python.identity()
    );
    Ok(())
}

#[test]
fn compiled_python_descriptor_declares_wait_py() -> Result<(), Box<dyn std::error::Error>> {
    let mut registry = plakous_tools::ToolRegistryBuilder::default();
    plakous_tools::register_packs(
        &crate::composition::standard_coding_packs_in_memory()?,
        &mut registry,
    )?;
    super::PythonPtcV1::register_markers_into(&mut registry)?;
    let configuration = serde_json::from_value(serde_json::to_value(Digest::sha256(
        DigestDomain::EffectiveProviderConfiguration,
        5,
        &[b"python-descriptor-test"],
    )?)?)?;
    let target = plakous_tools::ProviderModelProjectionIdentityV2::new(
        plakous_model::IntegrationClass::Custom,
        "custom.responses",
        "test.route",
        "test.python",
        "responses-family",
        "test.model",
        "test.model",
        configuration,
        1,
    )?;
    let exact = super::PythonPtcV1::compile(
        registry.freeze(),
        target,
        crate::composition::PythonPtcPresentationV1::StructuredFunctions,
        [plakous_model::ToolName::new("read_file")?],
    )?;
    let compiled = super::python::neutral_python_descriptor(&exact)?;
    assert_eq!(compiled.execute_name.as_ref(), "exec_py");
    assert_eq!(compiled.wait_name.as_ref(), "wait_py");
    Ok(())
}

#[test]
fn python_limits_and_utf8_byte_truncation_are_exact() {
    assert_eq!(
        python_extension_limits(),
        ProductExtensionLimits {
            max_source_bytes: 262_144,
            max_yield_time_ms: 10_000,
            max_output_tokens: 1_048_576,
        }
    );
    let output = truncate_python_items(
        vec![
            LocalCompositionContentItem::Text("aéz".into()),
            LocalCompositionContentItem::Audio("discarded".into()),
        ],
        2,
    );
    assert_eq!(output, vec![LocalCompositionContentItem::Text("a".into())]);
}

#[test]
fn python_structured_inputs_accept_code_and_byte_bound() {
    let Ok(run): Result<PythonStructuredRunInput, _> = serde_json::from_value(serde_json::json!({
        "code": "1 + 1",
        "max_output_bytes": 20_000
    })) else {
        panic!("the published run schema must deserialize");
    };
    assert_eq!(run.code, "1 + 1");
    assert_eq!(run.max_output_bytes, Some(20_000.0));
    assert!(
        serde_json::from_value::<PythonStructuredRunInput>(serde_json::json!({
            "code": "1 + 1",
            "yield_time_ms": 9
        }))
        .is_ok(),
        "yield_time_ms is a Python run field"
    );
}

#[test]
fn python_wait_defaults_clamps_and_rejects_invalid_bounds()
-> Result<(), super::LocalCompositionError> {
    let wait = super::python::parse_python_wait(serde_json::json!({"cell_id": "2"}))?;
    assert_eq!(wait.yield_time_ms, 10_000);
    assert_eq!(wait.max_output_tokens, 1_048_576);
    assert!(!wait.terminate);
    let wait = super::python::parse_python_wait(
        serde_json::json!({"cell_id": "2", "yield_time_ms": 900_000, "max_output_bytes": 20, "terminate": true}),
    )?;
    assert_eq!(wait.yield_time_ms, 600_000);
    assert_eq!(wait.max_output_tokens, 20);
    assert!(wait.terminate);
    for input in [
        serde_json::json!({"cell_id": ""}),
        serde_json::json!({"cell_id": "2", "yield_time_ms": -1}),
        serde_json::json!({"cell_id": "2", "yield_time_ms": 1.5}),
        serde_json::json!({"cell_id": "2", "max_output_bytes": 0}),
        serde_json::json!({"cell_id": "2", "max_output_bytes": 1_048_577}),
    ] {
        assert!(super::python::parse_python_wait(input).is_err());
    }
    Ok(())
}

#[test]
fn product_javascript_limits_admit_only_the_exact_v1_tuple() {
    let exact = ProductExtensionLimits {
        max_source_bytes: 1_048_576,
        max_yield_time_ms: 10_000,
        max_output_tokens: 10_000,
    };
    assert_eq!(javascript_extension_limits(), exact);
    for neighbor in [
        ProductExtensionLimits {
            max_source_bytes: 0,
            ..exact
        },
        ProductExtensionLimits {
            max_source_bytes: 1_048_577,
            ..exact
        },
        ProductExtensionLimits {
            max_yield_time_ms: 9_999,
            ..exact
        },
        ProductExtensionLimits {
            max_output_tokens: 10_001,
            ..exact
        },
    ] {
        assert_ne!(javascript_extension_limits(), neighbor);
    }
}

#[test]
fn monty_coroutine_contract_rejects_the_eager_adapter_identity()
-> Result<(), Box<dyn std::error::Error>> {
    let eager = Digest::sha256(
        DigestDomain::ExecutionEnvironment,
        1,
        &[
            b"plakous.monty-python-engine-contract.v1",
            b"monty-pool",
            b"0.0.21",
        ],
    )?;
    let current = engine_contract_identity(Language::Python)?;
    assert_ne!(current, eager);
    assert!(validate_engine_contract_binding(current, eager).is_err());
    assert!(validate_engine_contract_binding(current, current).is_ok());
    Ok(())
}

#[test]
fn native_attachment_identity_bytes_stay_exact_and_product_receipt_rotates_them()
-> Result<(), Box<dyn std::error::Error>> {
    let profile = Digest::sha256(DigestDomain::ExecutionEnvironment, 1, &[b"profile"])?;
    let artifact = Digest::sha256(DigestDomain::ExecutionEnvironment, 1, &[b"artifact"])?;
    let engine = Digest::sha256(DigestDomain::ExecutionEnvironment, 1, &[b"engine"])?;
    let receipt = Digest::sha256(DigestDomain::ExecutionEnvironment, 1, &[b"receipt"])?;
    let expected_native = Digest::sha256(
        DigestDomain::ExecutionEnvironment,
        1,
        &[
            b"plakous.local-composition.attachment.v1",
            &profile.identity_bytes(),
            &artifact.identity_bytes(),
            &engine.identity_bytes(),
        ],
    )?;
    assert_eq!(
        attachment_binding_identity(profile, artifact, engine, None)?,
        expected_native
    );
    assert_ne!(
        attachment_binding_identity(profile, artifact, engine, Some(receipt))?,
        expected_native
    );
    Ok(())
}
