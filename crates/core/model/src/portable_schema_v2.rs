//! Bounded optional-field tool schemas for exact-model projections.

use serde::Serialize;
use serde_json::Value;

use crate::semantic_json::{PortableSchemaRevision, validate_instance, validate_portable_schema};
use crate::{Digest, DigestDomain, SemanticJsonError, SemanticJsonV1};

/// Portable projection schema revision implemented by this crate.
pub const PORTABLE_TOOL_SCHEMA_V2_REVISION: u32 = 2;

validated_struct! {
    /// Bounded portable schema for exact-model tool projections.
    ///
    /// V2 retains V1's closed-object, no-reference, no-combinator contract while
    /// permitting a duplicate-free `required` subset and validating `integer`
    /// separately from general `number`.
    #[derive(Clone, Debug, Eq, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct PortableToolSchemaV2 {
        document: SemanticJsonV1,
        digest: Digest,
    }
    |wire| {
        let schema =
            Self::from_document(wire.document).map_err(serde::de::Error::custom)?;
        if schema.digest != wire.digest {
            return Err(serde::de::Error::custom(SemanticJsonError::Integrity));
        }
        Ok(schema)
    }
}

impl PortableToolSchemaV2 {
    /// Validates and freezes one exact V2 schema document.
    ///
    /// # Errors
    ///
    /// Returns a content-free error for semantic JSON outside the fixed bounds
    /// or a schema outside the closed V2 keyword and shape contract.
    pub fn new(document: Value) -> Result<Self, SemanticJsonError> {
        Self::from_document(SemanticJsonV1::from_value(document)?)
    }

    fn from_document(document: SemanticJsonV1) -> Result<Self, SemanticJsonError> {
        validate_portable_schema(&document, PortableSchemaRevision::V2)?;
        let digest = Digest::sha256(
            DigestDomain::ToolDefinition,
            PORTABLE_TOOL_SCHEMA_V2_REVISION,
            &[
                b"plakous-tools/PortableToolSchemaV2",
                document.digest().bytes(),
            ],
        )
        .map_err(|_| SemanticJsonError::Integrity)?;
        Ok(Self { document, digest })
    }

    /// Strictly parses and validates one structured instance.
    ///
    /// # Errors
    ///
    /// Returns a semantic JSON error or schema mismatch without repair.
    pub fn parse_instance(&self, raw: &str) -> Result<SemanticJsonV1, SemanticJsonError> {
        let value = SemanticJsonV1::parse(raw)?;
        self.validate(&value)?;
        Ok(value)
    }

    /// Validates an already admitted semantic value.
    ///
    /// # Errors
    ///
    /// Returns [`SemanticJsonError::SchemaMismatch`] for any mismatch.
    pub fn validate(&self, value: &SemanticJsonV1) -> Result<(), SemanticJsonError> {
        validate_instance(self.document.value(), value.value())
    }

    /// Returns the exact bounded semantic schema document.
    #[must_use]
    pub const fn document(&self) -> &SemanticJsonV1 {
        &self.document
    }

    /// Returns the revision-bound V2 schema identity.
    #[must_use]
    pub const fn digest(&self) -> Digest {
        self.digest
    }

    /// Returns the model-visible projection of this schema.
    ///
    /// The durable document always carries the exact `$schema` dialect URI so
    /// the V2 contract and the schema digest stay stable. Providers infer that
    /// dialect, so the wire projection drops the key and nothing else; every
    /// other keyword, including `additionalProperties`, is preserved.
    #[must_use]
    pub fn wire_document(&self) -> Value {
        let mut document = self.document.value().as_ref().clone();
        if let Some(object) = document.as_object_mut() {
            object.remove("$schema");
        }
        document
    }
}

#[cfg(test)]
mod tests;
