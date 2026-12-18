//! A credential-free call binding shared by the Responses protocol tests.
use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::num::NonZeroU32;
use std::str::FromStr as _;

use plakous_model::{
    Actor, AttemptId, Capability, CapabilityConstraints, CapabilitySet, ContentBlock,
    ConversationItem, ConversationView, Digest, DigestDomain, EffectiveProviderConfigurationId,
    EntryId, FactProvenance, FactSource, FeatureSupport, GenerationLimits, ModelAdapterProfileId,
    ModelFamilyId, ModelId, ModelPreparationContext, ModelRequest, ModelResponse, ProtocolId,
    Provenance, RequestMetadata, ResolvedModelDescriptor, RouteId, RunId, RuntimeModelAuthority,
    SelectedProviderConfigurationId, Support, TextBlock, Timestamp, TurnId, ValidationMode,
};
use plakous_providers::codec::{
    DecodeCx, LowerCx, StreamDecoder, WireCodec, responses::ResponsesCodec,
};
use plakous_providers::registry::RouteSpec;
use plakous_providers::transport::{SseDecoder, SseLimits};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn configuration_ids() -> TestResult<(
    SelectedProviderConfigurationId,
    EffectiveProviderConfigurationId,
)> {
    Ok((
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::SelectedProviderConfiguration,
            5,
            &[b"openrouter-shared-host-selected"],
        )?)?)?,
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::EffectiveProviderConfiguration,
            5,
            &[b"openrouter-shared-host-effective"],
        )?)?)?,
    ))
}

fn request() -> Result<ModelRequest, Box<dyn Error>> {
    let (selected, effective) = configuration_ids()?;
    let input = ConversationItem::new(
        EntryId::from_str("00000000-0000-4000-8000-000000000010")?,
        Actor::User,
        vec![ContentBlock::Text(TextBlock::new(
            "Route exactly once.",
            None,
        )?)],
        Provenance::UserInput,
    )?;
    Ok(ModelRequest::builder(
        selected,
        effective,
        ConversationView::from_items(vec![input])?,
        RequestMetadata::for_turn(
            RunId::from_str("00000000-0000-4000-8000-000000000001")?,
            TurnId::from_str("00000000-0000-4000-8000-000000000002")?,
            AttemptId::from_str("00000000-0000-4000-8000-000000000003")?,
            Timestamp::new(1_785_326_400, 0)?,
        ),
    )
    .limits(GenerationLimits::new(
        Some(NonZeroU32::new(128).ok_or_else(|| io::Error::other("literal must be nonzero"))?),
        Vec::new(),
    )?)
    .build()?)
}

pub fn bind(
    spec: &RouteSpec,
    model: &str,
) -> TestResult<(serde_json::Value, Box<dyn StreamDecoder>)> {
    let now = Timestamp::new(1_785_326_400, 0)?;
    let streaming = FeatureSupport::new(
        Support::Native,
        CapabilityConstraints::default(),
        FactProvenance::new(FactSource::TestFixture, now, None),
    );
    let descriptor = ResolvedModelDescriptor::new_custom(
        ProtocolId::new(spec.protocol)?,
        RouteId::new(spec.route)?,
        ModelId::new(model)?,
        None,
        Some(ModelFamilyId::new("openai")?),
        ModelAdapterProfileId::new("fixture.responses")?,
        CapabilitySet::new(
            BTreeMap::from([(Capability::Streaming, streaming)]),
            BTreeMap::new(),
        ),
    );
    let plan = descriptor.validate_request(request()?, ValidationMode::Strict)?;
    let account = Digest::sha256(DigestDomain::ModelBinding, 1, &[b"responses-fixture"])?;
    let authority = RuntimeModelAuthority::new(&descriptor, account, account, 1, now, None)?;
    let prepared = ResponsesCodec.prepare(
        &plan,
        &LowerCx {
            compat: &spec.compat,
            descriptor: &descriptor,
            context: &ModelPreparationContext::new(authority, now),
            model,
            max_output: 128.try_into()?,
            wire_identity: &BTreeMap::new(),
            extensions: &serde_json::Map::new(),
        },
    )?;
    let (lowered, factory) = (prepared.lowered, prepared.decoder);
    let decoder = factory(
        &DecodeCx {
            compat: &spec.compat,
            protocol: spec.protocol,
            model,
            account: Some(account),
            output_limit: lowered.output_limit,
        },
        None,
    );
    Ok((serde_json::from_slice(&lowered.body)?, decoder))
}

pub fn decode(spec: &RouteSpec, model: &str, stream: &str) -> TestResult<ModelResponse> {
    let (_, mut decoder) = bind(spec, model)?;
    let mut sse = SseDecoder::new(SseLimits::default());
    let mut events = Vec::new();
    for frame in sse
        .push(stream.as_bytes())?
        .into_iter()
        .chain(sse.finish()?)
    {
        decoder.push(frame, &mut events)?;
    }
    Ok(decoder.finish()?)
}
