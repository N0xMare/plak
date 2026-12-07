use super::*;
use plakous_agent::internal::facade_support::StoredCompositionArtifact;

fn recorded(
    artifact: &LocalCompositionEngineArtifact,
    profile: Digest,
    contract: Digest,
) -> Result<StoredCompositionArtifact, AgentError> {
    Ok(StoredCompositionArtifact {
        profile_identity: profile.identity_bytes(),
        artifact_identity: artifact.identity().identity_bytes(),
        binding_identity: attachment_binding_identity(
            profile,
            artifact.identity(),
            contract,
            None,
        )?
        .identity_bytes(),
        engine_contract_identity: contract.identity_bytes(),
        host: environment_identity(artifact.language),
    })
}

#[test]
fn recorded_artifacts_restore_exactly_and_refuse_forged_identities()
-> Result<(), Box<dyn std::error::Error>> {
    let javascript = LocalCompositionEngineArtifact::javascript_v1()?;
    let python = LocalCompositionEngineArtifact::python_v1()?;
    assert_ne!(javascript.identity(), python.identity());
    assert_ne!(
        javascript.engine_contract_identity(),
        python.engine_contract_identity()
    );
    for artifact in [&javascript, &python] {
        let contract = artifact.engine_contract_identity();
        let mut exact = recorded(artifact, contract, contract)?;
        assert_eq!(
            restore_stored_artifact(&exact)?.identity(),
            artifact.identity()
        );
        // Product PTC's evidence suffix is outside the artifact preimage.
        exact.host.extend_from_slice(&contract.identity_bytes());
        exact.binding_identity =
            attachment_binding_identity(contract, artifact.identity(), contract, Some(contract))?
                .identity_bytes();
        assert_eq!(
            restore_stored_artifact(&exact)?.identity(),
            artifact.identity()
        );
        let mut truncated = recorded(artifact, contract, contract)?;
        truncated.host.extend_from_slice(&contract.identity_bytes());
        truncated.host.pop();
        assert!(restore_stored_artifact(&truncated).is_err());
        let mut wrong_binding = recorded(artifact, contract, contract)?;
        wrong_binding.binding_identity[0] ^= 1;
        assert!(restore_stored_artifact(&wrong_binding).is_err());
        let mut forged = recorded(artifact, contract, contract)?;
        forged.artifact_identity[0] ^= 1;
        assert!(restore_stored_artifact(&forged).is_err());
    }
    // A Python record bound under the JavaScript contract names a contract
    // this engine does not implement.
    let crossed = recorded(
        &python,
        python.engine_contract_identity(),
        javascript.engine_contract_identity(),
    )?;
    let Err(refusal) = restore_stored_artifact(&crossed) else {
        return Err("a crossed contract must not restore".into());
    };
    assert_eq!(refusal.kind(), AgentErrorKind::IncompatibleSession);
    assert!(
        refusal
            .message()
            .contains("Python evaluator engine contract changed")
    );
    Ok(())
}

/// A session saved by the retired sidecar workers recorded a worker path and
/// hash; it reopens to a typed refusal, never a probe of that path.
#[test]
fn retired_sidecar_records_are_typed_refusals() -> Result<(), Box<dyn std::error::Error>> {
    for (prefix, evaluator) in [
        (b"rquickjs-host".as_slice(), "JavaScript"),
        (b"monty-host".as_slice(), "Python"),
    ] {
        let host = [prefix, b"/opt/plak/libexec/worker", &[7; 32]].concat();
        let artifact = digest_environment(b"plakous.monty-engine-artifact.v1", &host)?;
        let contract = Digest::sha256(DigestDomain::ExecutionEnvironment, 1, &[b"old"])?;
        let stored = StoredCompositionArtifact {
            profile_identity: contract.identity_bytes(),
            artifact_identity: artifact.identity_bytes(),
            binding_identity: attachment_binding_identity(contract, artifact, contract, None)?
                .identity_bytes(),
            engine_contract_identity: contract.identity_bytes(),
            host,
        };
        let Err(StoredArtifactError::Binding(refusal)) = inspect_stored_artifact(&stored) else {
            return Err("a sidecar record must not reopen".into());
        };
        assert_eq!(refusal.kind(), AgentErrorKind::IncompatibleSession);
        assert!(
            refusal
                .message()
                .contains(&format!("{evaluator} evaluator engine contract changed")),
            "{}",
            refusal.message()
        );
        assert!(refusal.message().contains("no inference was dispatched"));
    }
    Ok(())
}
