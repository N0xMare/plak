//! The decoding tool-result image normalizer a host installs with
//! `AgentBuilder::image_normalizer`: `plakous-image` within the host's
//! decode limits, with secret-free refusal sentences.

use plakous_image::{DecodeLimits, NormalizeError, normalize_tool};
use plakous_tools::{ImageNormalizationError, ImageNormalizer, PreparedImage};

const UNSUPPORTED_IMAGE: &str = "unable to process image: invalid or unsupported image data";
const IMAGE_BUDGET: &str = "image does not fit the 1 MiB tool-result budget even downscaled";

/// Decodes, downscales and re-encodes tool-result images (png, jpeg, the
/// first gif frame, webp) within the host's [`DecodeLimits`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ToolImageDecoder {
    limits: DecodeLimits,
}

impl ToolImageDecoder {
    /// A decoder that refuses any source over `limits` before decoding it.
    #[must_use]
    pub const fn new(limits: DecodeLimits) -> Self {
        Self { limits }
    }
}

impl ImageNormalizer for ToolImageDecoder {
    fn normalize(&self, bytes: &[u8]) -> Result<PreparedImage, ImageNormalizationError> {
        match normalize_tool(bytes, self.limits) {
            Ok(image) => Ok(PreparedImage::new(image.media_type, image.bytes)),
            Err(error) => {
                let message = match &error {
                    // Names the image's size and the limit it exceeds.
                    NormalizeError::TooLarge { .. } => error.to_string(),
                    NormalizeError::Unfit => IMAGE_BUDGET.to_owned(),
                    _ => UNSUPPORTED_IMAGE.to_owned(),
                };
                Err(ImageNormalizationError::with_source(message, error))
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use std::error::Error as _;

    use super::*;

    const GREY_PNG: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x40\x00\x00\x00\x40\x08\x02\x00\x00\x00\x25\x0b\xe6\x89\x00\x00\x00\x4b\x49\x44\x41\x54\x78\xda\xed\xcf\x31\x0d\x00\x00\x0c\x03\xa0\x4a\xaf\xf4\x4a\xd8\xbd\x04\x1c\x90\x3e\x17\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x81\xcb\x00\x1f\x3e\x01\x69\xe6\x7d\x4c\x9c\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";

    #[test]
    fn refusals_keep_a_safe_sentence_and_the_decoder_failure() {
        let decoder = ToolImageDecoder::default();
        let error = decoder.normalize(b"not an image").unwrap_err();
        assert_eq!(error.to_string(), UNSUPPORTED_IMAGE);
        assert!(
            error
                .source()
                .is_some_and(<dyn std::error::Error>::is::<NormalizeError>)
        );

        // A 64 x 64 grey PNG passes through within the limits and is refused,
        // named by its size, over a 32-pixel edge.
        let png = GREY_PNG;
        let image = decoder.normalize(png).unwrap();
        assert_eq!((image.media_type(), image.bytes()), ("image/png", png));
        let error = ToolImageDecoder::new(DecodeLimits::new(1 << 20, 32))
            .normalize(png)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "image is 64x64 pixels, over the 32-pixel edge limit"
        );
    }
}
