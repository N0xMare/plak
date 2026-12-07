//! Engine artifacts: the in-process engine a binding runs on, its identities,
//! and restore from a saved record.

#![allow(
    clippy::wildcard_imports,
    reason = "a split of the local composition module that shares its vocabulary"
)]

use super::*;
use crate::codemode::Language;

/// Truthful containment facts for one evaluator artifact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocalCompositionContainment {
    identity: Digest,
}

impl LocalCompositionContainment {
    /// Returns the semantic identity of these exact containment claims.
    #[must_use]
    pub const fn identity(self) -> Digest {
        self.identity
    }
}

/// One in-process evaluator: djs for JavaScript, micro-monty for Python.
///
/// It carries no provider credential, executor, store, or dispatch authority.
/// The engine is linked into this build; its identity names the engine, its
/// pinned source revision and the adapter that binds it to cells.
pub struct LocalCompositionEngineArtifact {
    pub(super) language: Language,
    pub(super) artifact_identity: Digest,
    pub(super) engine_contract_identity: Digest,
    host_identity: Digest,
    containment: LocalCompositionContainment,
}

/// The adapter revision that binds an engine to the cell contract.
const fn adapter(language: Language) -> &'static str {
    match language {
        Language::JavaScript => "plakous.djs-codemode-adapter.v1",
        Language::Python => "plakous.micro-monty-codemode-adapter.v1",
    }
}

/// The environment bytes of an in-process engine: what attachment records
/// and what the environment identity carries.
pub(super) fn environment_identity(language: Language) -> Vec<u8> {
    [
        b"plakous.in-process-engine.v1\0".as_slice(),
        language.engine().as_bytes(),
        b"\0",
        language.revision().as_bytes(),
    ]
    .concat()
}

const fn language_name(language: Language) -> &'static str {
    match language {
        Language::JavaScript => "JavaScript",
        Language::Python => "Python",
    }
}

impl LocalCompositionEngineArtifact {
    /// The in-process djs engine for JavaScript and TypeScript cells.
    ///
    /// # Errors
    /// Returns an identity error if the engine identities cannot be computed.
    pub fn javascript_v1() -> Result<Self, AgentError> {
        Self::in_process(Language::JavaScript)
    }

    /// The in-process micro-monty engine for Python cells.
    ///
    /// # Errors
    /// Returns an identity error if the engine identities cannot be computed.
    pub fn python_v1() -> Result<Self, AgentError> {
        Self::in_process(Language::Python)
    }

    pub(super) fn in_process(language: Language) -> Result<Self, AgentError> {
        let environment = environment_identity(language);
        let artifact_identity = digest_environment(
            b"plakous.local-composition.in-process-artifact.v1",
            &environment,
        )?;
        let host_identity = digest_environment(
            b"plakous.local-composition.in-process-host.v1",
            &environment,
        )?;
        let containment = LocalCompositionContainment {
            identity: Digest::sha256(
                DigestDomain::ExecutionEnvironment,
                1,
                &[
                    b"plakous.local-composition.containment.v2",
                    b"in-process-interpreter",
                    b"no-os-sandbox-claim",
                    &host_identity.identity_bytes(),
                ],
            )
            .map_err(identity_error)?,
        };
        Ok(Self {
            language,
            artifact_identity,
            engine_contract_identity: engine_contract_identity(language)?,
            host_identity,
            containment,
        })
    }

    /// Returns the exact artifact identity: engine and pinned revision.
    #[must_use]
    pub const fn identity(&self) -> Digest {
        self.artifact_identity
    }

    /// Returns the exact evaluator contract implemented by this artifact.
    #[must_use]
    pub const fn engine_contract_identity(&self) -> Digest {
        self.engine_contract_identity
    }

    /// Returns the host identity bound separately by extension evidence.
    #[must_use]
    pub const fn host_identity(&self) -> Digest {
        self.host_identity
    }

    /// Returns truthful isolation facts without claiming an OS sandbox.
    #[must_use]
    pub const fn containment(&self) -> LocalCompositionContainment {
        self.containment
    }

    /// Returns the source language this engine runs.
    #[must_use]
    pub const fn language(&self) -> LocalCompositionLanguage {
        match self.language {
            Language::JavaScript => LocalCompositionLanguage::JavaScript,
            Language::Python => LocalCompositionLanguage::Python,
        }
    }
}

impl fmt::Debug for LocalCompositionEngineArtifact {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalCompositionEngineArtifact")
            .field("identity", &self.artifact_identity)
            .field("engine_contract_identity", &self.engine_contract_identity)
            .field("engine", &self.language.engine())
            .finish_non_exhaustive()
    }
}

pub(super) fn validate_engine_contract_binding(
    profile: Digest,
    artifact: Digest,
) -> Result<(), AgentError> {
    if profile != artifact {
        return Err(AgentError::new(
            AgentErrorKind::InvalidInput,
            "local composition profile and engine artifact identities do not match",
        ));
    }
    Ok(())
}

/// The engine contract an in-process engine carries: its engine, pinned
/// source revision and adapter revision.
pub(super) fn engine_contract_identity(language: Language) -> Result<Digest, AgentError> {
    Digest::sha256(
        DigestDomain::ExecutionEnvironment,
        1,
        &[
            b"plakous.in-process-engine-contract.v1",
            language.engine().as_bytes(),
            language.revision().as_bytes(),
            adapter(language).as_bytes(),
        ],
    )
    .map_err(identity_error)
}

#[cfg_attr(
    not(feature = "store"),
    allow(dead_code, reason = "a session reopen restores it")
)]
pub(crate) fn restore_stored_artifact(
    stored: &plakous_agent::internal::facade_support::StoredCompositionArtifact,
) -> Result<LocalCompositionEngineArtifact, AgentError> {
    inspect_stored_artifact(stored).map_err(|error| match error {
        StoredArtifactError::Binding(error) | StoredArtifactError::Record(error) => error,
    })
}

pub(crate) enum StoredArtifactError {
    /// This build does not implement the recorded engine contract.
    Binding(AgentError),
    /// The record is not self-consistent.
    Record(AgentError),
}

impl From<AgentError> for StoredArtifactError {
    fn from(error: AgentError) -> Self {
        Self::Binding(error)
    }
}

fn inconsistent_evaluator() -> AgentError {
    AgentError::new(
        AgentErrorKind::IncompatibleSession,
        "recorded evaluator identity or contract is inconsistent; no inference was dispatched",
    )
}

fn contract_changed(evaluator: &str) -> AgentError {
    AgentError::new(
        AgentErrorKind::IncompatibleSession,
        format!(
            "recorded {evaluator} evaluator engine contract changed; no inference was dispatched"
        ),
    )
}

/// The engine a saved record names. Records of the retired sidecar workers
/// name their language by host prefix and are refused as a contract change.
fn recorded_engine(host: &[u8]) -> Result<Language, StoredArtifactError> {
    for language in [Language::JavaScript, Language::Python] {
        if host.starts_with(&environment_identity(language)) {
            return Ok(language);
        }
    }
    let retired = if host.starts_with(b"rquickjs-host") {
        "JavaScript"
    } else if host.starts_with(b"monty-host") {
        "Python"
    } else {
        return Err(StoredArtifactError::Binding(inconsistent_evaluator()));
    };
    Err(StoredArtifactError::Binding(contract_changed(retired)))
}

pub(crate) fn inspect_stored_artifact(
    stored: &plakous_agent::internal::facade_support::StoredCompositionArtifact,
) -> Result<LocalCompositionEngineArtifact, StoredArtifactError> {
    let refused = || StoredArtifactError::Record(inconsistent_evaluator());
    let language = recorded_engine(&stored.host)?;
    let artifact = LocalCompositionEngineArtifact::in_process(language)?;
    // Product PTC appends one evidence digest; Code Mode does not.
    let receipt = &stored.host[environment_identity(language).len()..];
    if artifact.identity().identity_bytes() != stored.artifact_identity {
        return Err(refused());
    }
    let mut binding_parts = vec![
        b"plakous.local-composition.attachment.v1".as_slice(),
        stored.profile_identity.as_slice(),
        stored.artifact_identity.as_slice(),
        stored.engine_contract_identity.as_slice(),
    ];
    if !receipt.is_empty() {
        let sha256 = receipt
            .len()
            .checked_sub(32)
            .map(|start| &receipt[start..])
            .ok_or_else(refused)?;
        let digest = Digest::from_sha256_bytes(
            DigestDomain::ExecutionEnvironment,
            1,
            sha256.try_into().map_err(|_| refused())?,
        )
        .map_err(|_| refused())?;
        if digest.identity_bytes() != receipt {
            return Err(refused());
        }
        binding_parts.push(receipt);
    }
    if Digest::sha256(DigestDomain::ExecutionEnvironment, 1, &binding_parts)
        .map_err(|_| refused())?
        .identity_bytes()
        != stored.binding_identity
    {
        return Err(refused());
    }
    if artifact.engine_contract_identity().identity_bytes() != stored.engine_contract_identity {
        return Err(StoredArtifactError::Binding(contract_changed(
            language_name(language),
        )));
    }
    Ok(artifact)
}

#[cfg(test)]
mod artifact_recovery_tests;
