//! The shared catalog inputs of a resolver and its models.

use super::catalog::CodexCatalogSnapshot;
use super::catalog::{contract_drift, raw_contract_drift};
use super::custodied::CustodiedLogin;
use super::{
    ACCESS_REFRESH_SKEW, Arc, BTreeMap, BTreeSet, CATALOG_TTL_SECONDS,
    CODEX_NATIVE_COMPACTION_NAMESPACE, Capability, CapabilityConstraints, CapabilitySet,
    CatalogDocument, CatalogInputModality, CatalogModelWire, CatalogRenewal, CatalogShellType,
    Client, Clock, CodexCatalogApiSupport, CodexCatalogCapacityFacts, CodexCatalogEntry,
    CodexModelCatalog, CodexReasoningEffortSet, CodexResponsesWireMode,
    CodexSubscriptionCredentialManager, CredentialStatus, Deserialize, Duration, FactProvenance,
    FactSource, FeatureSupport, HeaderName, Instant, MAX_CATALOG_MODELS, MAX_MODEL_ID_BYTES,
    Method, ModelAdapterProfileId, ModelFamilyId, ModelId, NamespaceId, NativeCodexAuthError,
    OPENAI_CODEX_COMPATIBILITY_PROFILE_ID, OPENAI_CODEX_MODELS_PATH, OpenAiRoute,
    RESPONSES_FAMILY_ID, ReasoningEffort, RefreshForce, ResolvedCatalog, ResolvedModelDescriptor,
    RouteId, RuntimeModelAuthority, StatusCode, Support, Timestamp, WitnessedDescriptor,
    bearer_headers, catalog_content_filter_guidance, catalog_service_tiers,
    credential_selection_epoch, execute_catalog_bounded, parse_catalog_json, parse_stored,
    reference_client_envelope_context_contract, require_json_media_type, require_status,
    resolution_route_fingerprint, sensitive_header_value, validate_identifier,
};
use super::{
    CredentialFence, Digest, HeaderMap, ReadyCredentialLease, StoredCredential, base_headers,
};
use crate::auth::custody::CredentialField;

pub(super) fn catalog_path() -> String {
    format!(
        "{OPENAI_CODEX_MODELS_PATH}?client_version={}",
        crate::openai::OPENAI_CODEX_REFERENCE_CLIENT_VERSION
    )
}

/// The exact catalog inputs a resolver and its models share, so a running
/// model renews its receipt through the same resolution that admitted it.
#[derive(Clone)]
pub(in crate::openai) struct CodexCatalogSource {
    pub(super) catalog_retries: bool,
    pub(super) manager: Arc<CodexSubscriptionCredentialManager>,
    pub(super) route: OpenAiRoute,
    pub(super) client: Client,
    pub(super) clock: Arc<dyn Clock>,
}

impl CodexCatalogSource {
    /// The custodied login's Ready fence and selection for one catalog
    /// fetch, checked as the leased read checks the stored record.
    async fn custodied_catalog_fence(
        &self,
        login: &CustodiedLogin,
        renewal: Option<&CatalogRenewal<'_>>,
    ) -> Result<(CredentialFence, Digest), NativeCodexAuthError> {
        // A fetch's own IfDue refresh settled the facts under the same
        // lifecycle lock; a renewal's ran apart, so it reads them again.
        let ready = match renewal {
            Some(_) => login.ready().await?,
            None => login.settled_ready()?,
        };
        if ready.fence.account_binding() != &self.manager.selected_account()?
            || ready.access_expires_at
                <= self
                    .clock
                    .now()
                    .seconds()
                    .saturating_add(ACCESS_REFRESH_SKEW)
        {
            return Err(NativeCodexAuthError::Unavailable);
        }
        if let Some(renewal) = renewal {
            renewal.check(ready.fence.account_binding(), ready.selection_epoch)?;
        }
        Ok((ready.fence, ready.selection_epoch))
    }

    pub(super) async fn fetch_catalog(
        &self,
        renewal: Option<&CatalogRenewal<'_>>,
    ) -> Result<ResolvedCatalog, NativeCodexAuthError> {
        let _lifecycle = self.manager.lifecycle.lock().await;
        // A renewal already ran its own detached refresh (see
        // `refresh_detached`); this fetch only reads the result.
        if renewal.is_none() {
            self.manager
                .refresh_locked_with_force(
                    Instant::now() + Duration::from_secs(30),
                    None,
                    RefreshForce::IfDue,
                    None,
                )
                .await
                .map_err(|error| match error {
                    NativeCodexAuthError::Validation => NativeCodexAuthError::CatalogRefresh,
                    other => other,
                })?;
        }
        if let Some(login) = &self.manager.custodied {
            let (fence, selection_epoch) = self.custodied_catalog_fence(login, renewal).await?;
            let requested_at = self.clock.now();
            let (authorization, account) = login
                .fields(&CustodiedLogin::expected(&fence)?)
                .await
                .map_err(|error| match error {
                NativeCodexAuthError::Validation => {
                    NativeCodexAuthError::CatalogAuthorizationHeader
                }
                other => other,
            })?;
            let mut headers = base_headers();
            headers.insert(HeaderName::from_static("authorization"), authorization);
            headers.insert(HeaderName::from_static("chatgpt-account-id"), account);
            return self
                .fetch_catalog_with(renewal, requested_at, fence, selection_epoch, headers, None)
                .await;
        }
        #[cfg(target_arch = "wasm32")]
        return Err(NativeCodexAuthError::Unavailable);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let fence = self.manager.load_fence().await?;
            if fence.status() != CredentialStatus::Ready
                || fence.account_binding() != &self.manager.selected_account()?
            {
                return Err(NativeCodexAuthError::Unavailable);
            }
            let lease = self.manager.acquire_ready_lease(fence.clone()).await?;
            let credential = parse_stored(lease.payload())?;
            if credential.access_expires_at
                <= self
                    .clock
                    .now()
                    .seconds()
                    .saturating_add(ACCESS_REFRESH_SKEW)
                || credential.account_id != fence.account_binding().as_str()
            {
                return Err(NativeCodexAuthError::Unavailable);
            }
            let selection_epoch = credential_selection_epoch(
                self.manager.route_account_digest(),
                self.manager.authority_binding,
                &credential.selection_epoch,
            )?;
            if let Some(renewal) = renewal {
                renewal.check(fence.account_binding(), selection_epoch)?;
            }
            let requested_at = self.clock.now();
            let mut headers =
                bearer_headers(&credential.access_token, false).map_err(|error| match error {
                    NativeCodexAuthError::Validation => {
                        NativeCodexAuthError::CatalogAuthorizationHeader
                    }
                    other => other,
                })?;
            let account = CredentialField::exact(credential.account_id.as_bytes().to_vec());
            let account = sensitive_header_value(account.into_header_bytes())
                .map_err(|_| NativeCodexAuthError::CatalogAccountHeader)?;
            headers.insert(HeaderName::from_static("chatgpt-account-id"), account);
            self.fetch_catalog_with(
                renewal,
                requested_at,
                fence,
                selection_epoch,
                headers,
                Some((credential, lease)),
            )
            .await
        }
    }

    /// The catalog exchange and its admission, for a fence and login
    /// selection already checked; `hold` (the Ready record and its lease,
    /// under local custody) is kept until the reply.
    async fn fetch_catalog_with(
        &self,
        renewal: Option<&CatalogRenewal<'_>>,
        requested_at: Timestamp,
        fence: CredentialFence,
        selection_epoch: Digest,
        headers: HeaderMap,
        hold: Option<(StoredCredential, ReadyCredentialLease)>,
    ) -> Result<ResolvedCatalog, NativeCodexAuthError> {
        // The backend versions the catalog projection from the exact native
        // client release. A fabricated future version can hide otherwise
        // admitted models, so this must remain bound to the reviewed profile.
        let path = catalog_path();
        let reply = execute_catalog_bounded(
            &self.client,
            &self.manager.endpoints.chatgpt_origin,
            Method::GET,
            &path,
            headers,
            Vec::new(),
            if renewal.is_some() || !self.catalog_retries {
                crate::exchange::lookup::LookupBudget::single_attempt(
                    Instant::now() + Duration::from_secs(30),
                )
            } else {
                crate::exchange::lookup::LookupBudget::from_deadline(
                    Instant::now() + Duration::from_secs(30),
                )
            },
            self.manager.request_gate.clone(),
        )
        .await;
        drop(hold);
        let reply = reply?;
        require_status(&reply, StatusCode::OK)?;
        require_json_media_type(&reply).map_err(|error| match error {
            NativeCodexAuthError::Validation => NativeCodexAuthError::CatalogMediaType,
            other => other,
        })?;
        let observed = renewal.map_or_else(
            || Ok(self.clock.now()),
            |renewal| renewal.observed_at(requested_at),
        )?;
        self.admit_document(&reply.body, observed, fence, selection_epoch)
    }

    /// Admits a catalog adopted from a host's share: under this login's
    /// own IfDue refresh and its current Ready fence, only for the account
    /// and login selection it was read for, with the window it was observed
    /// in. Nothing is sent upstream.
    pub(super) async fn adopt(
        &self,
        snapshot: &CodexCatalogSnapshot,
    ) -> Result<ResolvedCatalog, NativeCodexAuthError> {
        let login = self
            .manager
            .custodied
            .as_ref()
            .ok_or(NativeCodexAuthError::Unavailable)?;
        if snapshot.source_revision != CodexCatalogSnapshot::revision() {
            return Err(NativeCodexAuthError::Catalog);
        }
        let _lifecycle = self.manager.lifecycle.lock().await;
        self.manager
            .refresh_locked_with_force(
                Instant::now() + Duration::from_secs(30),
                None,
                RefreshForce::IfDue,
                None,
            )
            .await
            .map_err(|error| match error {
                NativeCodexAuthError::Validation => NativeCodexAuthError::CatalogRefresh,
                other => other,
            })?;
        let (fence, selection_epoch) = self.custodied_catalog_fence(login, None).await?;
        if fence.account_binding().as_str() != snapshot.account_binding {
            return Err(NativeCodexAuthError::AccountChanged);
        }
        if selection_epoch.to_string() != snapshot.selection_epoch {
            return Err(NativeCodexAuthError::SelectionChanged);
        }
        let observed =
            Timestamp::new(snapshot.observed_at, 0).map_err(|_| NativeCodexAuthError::Catalog)?;
        if observed > self.clock.now()
            || snapshot.expires_at != snapshot.observed_at.saturating_add(CATALOG_TTL_SECONDS)
        {
            return Err(NativeCodexAuthError::Catalog);
        }
        self.admit_document(
            snapshot.document.as_bytes(),
            observed,
            fence,
            selection_epoch,
        )
    }

    /// Admits one catalog document observed at `observed`, for a fence and
    /// login selection already checked. Its evidence lasts a fixed window
    /// from that observation, as SuperGrok's does (spec 01 §7.4),
    /// independent of the access token: runtime authority is separately
    /// bounded by the access expiry, and a running model renews its
    /// credential receipt inside this window.
    fn admit_document(
        &self,
        body: &[u8],
        observed: Timestamp,
        fence: CredentialFence,
        selection_epoch: Digest,
    ) -> Result<ResolvedCatalog, NativeCodexAuthError> {
        let document: CatalogDocument = parse_catalog_json(body).map_err(|error| match error {
            NativeCodexAuthError::Validation => NativeCodexAuthError::CatalogDocument,
            other => other,
        })?;
        if document.models.is_empty() || document.models.len() > MAX_CATALOG_MODELS {
            return Err(NativeCodexAuthError::Catalog);
        }
        let expiry_seconds = observed.seconds().saturating_add(CATALOG_TTL_SECONDS);
        let expires =
            Timestamp::new(expiry_seconds, 0).map_err(|_| NativeCodexAuthError::Catalog)?;
        if expires <= self.clock.now() {
            return Err(NativeCodexAuthError::Catalog);
        }
        let provenance = FactProvenance::new(FactSource::RouteEvidence, observed, Some(expires));
        let release_provenance = FactProvenance::new(FactSource::BuiltIn, observed, None);
        let account_fingerprint = self
            .route
            .account_binding()
            .map_err(|_| NativeCodexAuthError::Catalog)?;
        let credential_authority_binding = self
            .route
            .credential_authority_binding()
            .map_err(|_| NativeCodexAuthError::Catalog)?;
        let context_authority_binding = RuntimeModelAuthority::authority_class_for(
            account_fingerprint,
            credential_authority_binding,
        )
        .map_err(|_| NativeCodexAuthError::Catalog)?;
        #[derive(Deserialize)]
        struct CatalogSlug {
            slug: String,
            #[serde(default)]
            visibility: serde_json::Value,
        }
        let mut slug_counts = BTreeMap::<String, usize>::new();
        for raw in &document.models {
            if let Ok(row) = parse_catalog_json::<CatalogSlug>(raw.get().as_bytes()) {
                *slug_counts.entry(row.slug).or_default() += 1;
            }
        }
        let ambiguous_slugs = slug_counts
            .iter()
            .filter(|(_, count)| **count > 1)
            .map(|(slug, _)| slug.clone())
            .collect::<BTreeSet<_>>();
        let mut entries = Vec::new();
        let mut descriptors = BTreeMap::new();
        let mut drifted_models = BTreeMap::new();
        let mut drifted_visibility = BTreeMap::new();
        // Admission is by row format, not by name: any row Plak can drive is
        // admitted, and a row it cannot drive is refused as drift. A `none`
        // row is never presented or resolved, drifted or not.
        for raw in document.models {
            let Ok(row) = parse_catalog_json::<CatalogSlug>(raw.get().as_bytes()) else {
                continue;
            };
            if row.visibility.as_str() == Some("none")
                || ambiguous_slugs.contains(&row.slug)
                || validate_identifier(&row.slug, MAX_MODEL_ID_BYTES).is_err()
            {
                continue;
            }
            let Ok(model) = parse_catalog_json::<CatalogModelWire>(raw.get().as_bytes()) else {
                if let Some(reason) = raw_contract_drift(raw.get(), &row.slug) {
                    if let Some(visibility) =
                        serde_json::from_value::<super::catalog::CatalogVisibility>(row.visibility)
                            .ok()
                            .and_then(|visibility| visibility.recognized())
                    {
                        drifted_visibility.insert(row.slug.clone(), visibility);
                    }
                    drifted_models.insert(row.slug, reason);
                }
                continue;
            };
            if let Some(reason) = contract_drift(&model) {
                if let Some(visibility) = model.visibility.recognized() {
                    drifted_visibility.insert(model.slug.clone(), visibility);
                }
                drifted_models.insert(model.slug.clone(), reason);
                continue;
            }
            // `contract_drift` refused an unrecognized visibility.
            let Some(visibility) = model.visibility.recognized() else {
                continue;
            };
            let Ok(capacity_facts) = CodexCatalogCapacityFacts::from_wire(&model) else {
                continue;
            };
            if model.input_modalities.iter().collect::<BTreeSet<_>>().len()
                != model.input_modalities.len()
                || model
                    .supported_reasoning_levels
                    .iter()
                    .map(|level| &level.effort)
                    .collect::<BTreeSet<_>>()
                    .len()
                    != model.supported_reasoning_levels.len()
            {
                continue;
            }
            // `contract_drift` already refused a row without text input, local
            // tools, named reasoning or a recognized tool mode.
            let text = model.input_modalities.contains(&CatalogInputModality::Text);
            let tools = matches!(
                model.shell_type,
                CatalogShellType::Default
                    | CatalogShellType::Local
                    | CatalogShellType::UnifiedExec
                    | CatalogShellType::ShellCommand
            );
            // Codex 0.177.3 omits parallel tool calls for Responses Lite rows.
            // The standard request builder can still enable them with tools.
            let parallel_tools = tools && !model.use_responses_lite;
            // The descriptor records the coarse existence of reasoning. The
            // provider compiler separately admits the exact requested effort
            // against this witnessed set, so a partial list grants no tiers.
            let reasoning_efforts =
                CodexReasoningEffortSet::from_catalog(&model.supported_reasoning_levels);
            let reasoning_effort_options: Vec<ReasoningEffort> = model
                .supported_reasoning_levels
                .iter()
                .filter_map(|level| level.effort.portable())
                .filter(|effort| *effort != ReasoningEffort::Ultra)
                .collect();
            let default_reasoning_effort = match model.default_reasoning_level.as_ref() {
                None => None,
                Some(effort) => match effort.portable() {
                    Some(ReasoningEffort::Ultra) => None,
                    Some(effort) if reasoning_effort_options.contains(&effort) => Some(effort),
                    Some(_) | None => continue,
                },
            };
            let Ok((service_tiers, default_service_tier)) = catalog_service_tiers(&model) else {
                continue;
            };
            let tool_mode = model.tool_mode.recognized();
            let reasoning = reasoning_efforts.supports_named_reasoning();
            let mut features = BTreeMap::new();
            features.insert(
                Capability::Streaming,
                FeatureSupport::new(
                    Support::Native,
                    CapabilityConstraints::default(),
                    provenance,
                ),
            );
            if tools {
                features.insert(
                    Capability::Tools,
                    FeatureSupport::new(
                        Support::Native,
                        CapabilityConstraints::default(),
                        provenance,
                    ),
                );
            }
            // The live Codex catalog row's `input_modalities` is the evidence,
            // on Standard and Responses Lite rows alike.
            if model
                .input_modalities
                .contains(&CatalogInputModality::Image)
            {
                features.insert(
                    Capability::ImageInput,
                    FeatureSupport::new(
                        Support::Native,
                        CapabilityConstraints::default(),
                        provenance,
                    ),
                );
            }
            if parallel_tools {
                features.insert(
                    Capability::ParallelTools,
                    FeatureSupport::new(
                        Support::Native,
                        CapabilityConstraints::default(),
                        release_provenance,
                    ),
                );
            }
            if reasoning {
                features.insert(
                    Capability::Reasoning,
                    FeatureSupport::new(
                        Support::Native,
                        CapabilityConstraints::default(),
                        provenance,
                    ),
                );
            }
            let requested = ModelId::new(&model.slug).map_err(|_| NativeCodexAuthError::Catalog)?;
            let compaction_namespace = NamespaceId::new(CODEX_NATIVE_COMPACTION_NAMESPACE)
                .map_err(|_| NativeCodexAuthError::Catalog)?;
            let mut native_namespaces = BTreeMap::new();
            native_namespaces.insert(
                compaction_namespace,
                FeatureSupport::new(
                    Support::Native,
                    CapabilityConstraints::default(),
                    provenance,
                ),
            );
            let descriptor_without_context = ResolvedModelDescriptor::new(
                &plakous_model::StandardIntegrationAuthority::release_owned(),
                self.route.dialect().protocol().clone(),
                RouteId::new(crate::openai::OPENAI_CODEX_SUBSCRIPTION_ROUTE_ID)
                    .map_err(|_| NativeCodexAuthError::Catalog)?,
                requested.clone(),
                Some(requested),
                Some(
                    ModelFamilyId::new(RESPONSES_FAMILY_ID)
                        .map_err(|_| NativeCodexAuthError::Catalog)?,
                ),
                ModelAdapterProfileId::new(OPENAI_CODEX_COMPATIBILITY_PROFILE_ID)
                    .map_err(|_| NativeCodexAuthError::Catalog)?,
                CapabilitySet::new(features, native_namespaces),
            );
            let catalog_receipt = resolution_route_fingerprint(
                &self.route,
                &descriptor_without_context,
                account_fingerprint,
                credential_authority_binding,
                capacity_facts,
                model.use_responses_lite,
            )?;
            let descriptor = descriptor_without_context.with_context_contract(
                reference_client_envelope_context_contract(
                    context_authority_binding,
                    capacity_facts,
                    observed,
                    expires,
                    catalog_receipt,
                )?,
            );
            let witness = self.manager.issue_catalog_witness(
                &descriptor,
                &fence,
                selection_epoch,
                observed,
                expires,
                model.use_responses_lite,
            )?;
            descriptors.insert(
                model.slug.clone(),
                WitnessedDescriptor {
                    descriptor,
                    witness,
                    capacity_facts,
                    reasoning_efforts,
                    tool_mode,
                    responses_lite: model.use_responses_lite,
                    content_filter_guidance: catalog_content_filter_guidance(&model)
                        .map(str::to_owned),
                    catalog_receipt,
                    observed_at: observed,
                    expires_at: expires,
                },
            );
            entries.push(CodexCatalogEntry {
                model_id: model.slug,
                visibility: Some(visibility),
                priority: model.priority,
                api_support: if model.supported_in_api {
                    CodexCatalogApiSupport::PlatformEligible
                } else {
                    CodexCatalogApiSupport::SubscriptionOnly
                },
                text,
                tools,
                parallel_tools,
                wire_mode: if model.use_responses_lite {
                    CodexResponsesWireMode::Lite
                } else {
                    CodexResponsesWireMode::Standard
                },
                tool_mode,
                reasoning_effort_options,
                default_reasoning_effort,
                reasoning_efforts,
                service_tiers,
                default_service_tier,
                capacity_facts,
                observed_at: observed,
                expires_at: expires,
            });
        }
        entries.sort_by_key(CodexCatalogEntry::priority);
        if entries.is_empty() {
            if let Some((_, reason)) = drifted_models.into_iter().next() {
                return Err(NativeCodexAuthError::CompatibilityDrift(reason));
            }
            return Err(NativeCodexAuthError::Catalog);
        }
        Ok(ResolvedCatalog {
            public: CodexModelCatalog {
                entries,
                profile_id: OPENAI_CODEX_COMPATIBILITY_PROFILE_ID,
                source_revision: crate::openai::config::OPENAI_CODEX_CATALOG_SOURCE_REVISION,
                drifted_models,
                drifted_visibility,
            },
            descriptors,
            ambiguous_slugs,
            credential_fence: fence,
            selection_epoch,
            document: Arc::from(body),
            observed_at: observed,
        })
    }
}
