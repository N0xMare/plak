use serde::{Deserialize, Serialize};

/// Most UTF-8 bytes one `exec` source may carry.
pub const MAX_SOURCE_BYTES: usize = 1_048_576;
/// Largest integer exactly representable by JavaScript, matching the exec pragma parser.
pub const MAX_YIELD_TIME_MS: u64 = (1_u64 << 53) - 1;
/// Largest output-token value encodable by the pinned V1 host wire protocol.
pub const MAX_OUTPUT_TOKENS: usize = i32::MAX as usize;

/// The detail hint of an image item.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageDetail {
    /// Let the model choose.
    Auto,
    /// Low detail.
    Low,
    /// High detail.
    High,
    /// The original resolution.
    Original,
}

/// One item of an `exec` or `wait` observation, in upstream wire form.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::enum_variant_names, reason = "preserve the upstream wire tags")]
pub enum ContentItem {
    /// Text.
    InputText {
        /// Exact text.
        text: String,
    },
    /// An image as a data URL.
    InputImage {
        /// The data URL.
        image_url: String,
        /// The detail hint.
        detail: Option<ImageDetail>,
    },
    /// Audio as a data URL.
    InputAudio {
        /// The data URL.
        audio_url: String,
    },
}
