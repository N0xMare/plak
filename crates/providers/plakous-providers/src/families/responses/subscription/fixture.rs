use crate::families::responses::{
    RESPONSES_ARTIFACT_CODEC_REVISION, RESPONSES_ARTIFACT_SCHEMA_REVISION, ResponsesArtifact,
    ResponsesArtifactCodec,
};
use plakous_model::{
    ActiveFamilyArtifact, CapacityCertificate, CapacityRule, ContextContract,
    ContextEvidenceSource, CountCertificateKind, Digest, DigestDomain,
    EffectiveProviderConfigurationId, EvidenceFreshness, FamilyArtifactProducerFacts,
    MeasurementCertificate, ProtocolId, SealedFamilyArtifactCandidate,
    SelectedProviderConfigurationId, StandardIntegrationAuthority, Timestamp,
};

type TestResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) fn context(
    provider: &str,
    observed_at: Timestamp,
    rule: CapacityRule,
    accounting: &str,
    projection: &str,
) -> TestResult<ContextContract> {
    let expires_at = Timestamp::new(observed_at.seconds().saturating_add(3_600), 0)?;
    let freshness = EvidenceFreshness::new(observed_at, Some(expires_at))?;
    let measurement_id = format!("{provider}-test-complete-wire-byte-bound");
    let corpus = Digest::sha256(
        DigestDomain::Blob,
        1,
        &[format!("{measurement_id}-corpus-v1").as_bytes()],
    )?;
    let authority = StandardIntegrationAuthority::release_owned();
    let capacity = CapacityCertificate::new(
        &authority,
        format!("{provider}-test-capacity"),
        "fixture-v1",
        ContextEvidenceSource::ReleaseCertificate,
        rule,
        None,
        freshness,
    )?;
    let measurement = MeasurementCertificate::standard(
        &authority,
        measurement_id,
        "fixture-v1",
        "complete-wire-byte-upper-bound",
        "fixture-v1",
        ContextEvidenceSource::ReleaseCertificate,
        CountCertificateKind::ReleaseVerifiedUpperBound { corpus },
        None,
        freshness,
    )?;
    Ok(ContextContract::new(
        ProtocolId::new("responses-family")?,
        accounting,
        projection,
        format!("{provider}-test-output-reservation-v1"),
        capacity,
        vec![measurement],
    )?)
}

pub(crate) fn configuration_ids(
    provider: &str,
) -> TestResult<(
    SelectedProviderConfigurationId,
    EffectiveProviderConfigurationId,
)> {
    let id = |domain, kind: &str| -> TestResult<_> {
        let tag = format!("{provider}-model-test-{kind}-configuration");
        Ok(serde_json::to_value(Digest::sha256(
            domain,
            5,
            &[tag.as_bytes()],
        )?)?)
    };
    Ok((
        serde_json::from_value(id(DigestDomain::SelectedProviderConfiguration, "selected")?)?,
        serde_json::from_value(id(
            DigestDomain::EffectiveProviderConfiguration,
            "effective",
        )?)?,
    ))
}

pub(crate) fn candidate(artifact: &ResponsesArtifact) -> TestResult<SealedFamilyArtifactCandidate> {
    let binding = artifact.binding();
    let production = artifact.production();
    let producer = FamilyArtifactProducerFacts::new(
        production.producer_request(),
        binding.model_input(),
        production.validated_plan(),
        binding.cache_affinity(),
        binding.run(),
        binding.root(),
        binding.attempt(),
        production.producing_projection(),
        production.producing_projection_items(),
        production.output_items(),
        production.covered_projection(),
        production.covered_projection_items(),
        production.physical_request(),
        production.terminal_response(),
    )?;
    Ok(SealedFamilyArtifactCandidate::new(
        "responses",
        RESPONSES_ARTIFACT_SCHEMA_REVISION,
        RESPONSES_ARTIFACT_CODEC_REVISION,
        binding.identity(),
        producer,
        ResponsesArtifactCodec::encode(artifact)?,
    )?)
}

pub(crate) fn active(
    candidate: &SealedFamilyArtifactCandidate,
) -> TestResult<ActiveFamilyArtifact> {
    Ok(ActiveFamilyArtifact::new(
        candidate.family(),
        candidate.schema_revision(),
        candidate.codec_revision(),
        candidate.binding(),
        candidate.bytes().to_vec(),
    )?)
}

pub(crate) fn invalid_artifacts(
    candidate: &SealedFamilyArtifactCandidate,
) -> TestResult<[ActiveFamilyArtifact; 5]> {
    let schema = candidate.schema_revision();
    let codec = candidate.codec_revision();
    let binding = candidate.binding();
    let foreign = Digest::sha256(
        DigestDomain::ModelBinding,
        1,
        &[b"foreign-neutral-wrapper-binding"],
    )?;
    let bytes = || candidate.bytes().to_vec();
    let mut tampered = bytes();
    *tampered.last_mut().ok_or("empty artifact bytes")? ^= 1;
    Ok([
        ActiveFamilyArtifact::new("messages", schema, codec, binding, bytes())?,
        ActiveFamilyArtifact::new("responses", schema + 1, codec, binding, bytes())?,
        ActiveFamilyArtifact::new("responses", schema, codec + 1, binding, bytes())?,
        ActiveFamilyArtifact::new("responses", schema, codec, foreign, bytes())?,
        ActiveFamilyArtifact::new("responses", schema, codec, binding, tampered)?,
    ])
}
