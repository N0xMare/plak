use serde::{Deserialize, Serialize};

use crate::required;

use super::shared::SharedSurfaceObservation;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ServiceTier {
    Fast,
    Ultrafast,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum SurfaceObservation {
    Draft(SurfaceObservationV14),
    Shared(Box<SharedSurfaceObservation>),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SurfaceObservationV14 {
    Profiles(ProfilesView),
    SessionProfile(Box<ProfileRow>),
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ProfilesView {
    pub rows: Vec<ProfileRow>,
    pub current: Option<String>,
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ProfileRow {
    pub id: String,
    pub differences: Vec<ProfileDifference>,
    pub aliases: Vec<String>,
    pub root: ProfileRole,
    pub cards: Vec<ProfileRole>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub account_kinds: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ProfileRole {
    pub label: String,
    #[serde(deserialize_with = "required")]
    #[cfg_attr(
        feature = "schema",
        schemars(required, schema_with = "crate::nullable::<String>")
    )]
    pub template: Option<String>,
    pub account: String,
    pub model: String,
    pub effort: String,
    #[serde(deserialize_with = "required")]
    #[cfg_attr(
        feature = "schema",
        schemars(required, schema_with = "crate::nullable::<ServiceTier>")
    )]
    pub service_tier: Option<ServiceTier>,
    pub depth: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProfileDifference {
    RootAccount {
        session: String,
        profile: String,
    },
    RootModel {
        session: String,
        profile: String,
    },
    RootEffort {
        session: String,
        profile: String,
    },
    RootServiceTier {
        #[serde(deserialize_with = "required")]
        #[cfg_attr(
            feature = "schema",
            schemars(required, schema_with = "crate::nullable::<ServiceTier>")
        )]
        session: Option<ServiceTier>,
    },
    WorkingSet,
    Card(String),
    Roster,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct TemplateRow {
    pub name: String,
    /// When present, only this configured runner name is eligible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
    pub account: String,
    pub model: String,
    pub effort: Option<String>,
    pub composition: String,
    #[serde(deserialize_with = "required")]
    #[cfg_attr(
        feature = "schema",
        schemars(required, schema_with = "crate::nullable::<ServiceTier>")
    )]
    pub service_tier: Option<ServiceTier>,
    pub readiness: TemplateReadiness,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum TemplateReadiness {
    NotEvaluated,
    Ready,
    NotReady { reason: String },
}
