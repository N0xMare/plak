//! Image sniffing without a runtime: recognize png, jpeg, gif and webp from
//! their leading bytes and read the dimensions their headers state. With the
//! `normalize` feature, bring a tool-result image within its bounds.

#[cfg(feature = "normalize")]
mod normalize;
mod sniff;

#[cfg(feature = "normalize")]
pub use normalize::{
    DecodeLimits, MAX_TOOL_IMAGE_BYTES, MAX_TOOL_IMAGE_EDGE, NormalizeError, NormalizedImage,
    normalize_tool,
};
pub use sniff::{ImageHeader, ImageSniffError, MAX_IMAGE_PIXELS, sniff_image};
