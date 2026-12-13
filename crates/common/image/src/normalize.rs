//! The one normalizer every tool-result image passes. The source is always
//! decoded within caller-given [`DecodeLimits`]; an image within both
//! tool-result bounds is kept byte-identical, any other is downscaled by area
//! averaging so its long edge is at most [`MAX_TOOL_IMAGE_EDGE`] and
//! re-encoded (PNG for a lossless source when it fits, otherwise JPEG),
//! shrinking further only while the encoding is still over the byte bound.

use std::borrow::Cow;
use std::fmt;
use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::{DynamicImage, ImageDecoder as _, ImageFormat, Limits, RgbImage};

use crate::{ImageSniffError, sniff_image};

/// Raw image bytes whose standard base64 fits a 1 MiB tool-result JSON part,
/// leaving room for the part envelope.
pub const MAX_TOOL_IMAGE_BYTES: usize = 786_048;

/// The longest edge a normalized tool-result image keeps.
pub const MAX_TOOL_IMAGE_EDGE: u32 = 2048;

const JPEG_QUALITY: u8 = 90;

/// Below this long edge a JPEG that still does not fit is refused.
const MIN_EDGE: u32 = 64;

const MIB: u64 = 1024 * 1024;

/// What decoding one source image may cost: the decoded pixel allocation and
/// the longest source edge. Each host chooses them for its memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecodeLimits {
    max_alloc: u64,
    max_edge: u32,
}

impl DecodeLimits {
    /// The library default: 256 MiB of decoded pixels and a 16,384-pixel edge.
    pub const DEFAULT: Self = Self {
        max_alloc: 256 * MIB,
        max_edge: 16_384,
    };

    /// Limits of `max_alloc` decoded bytes and a `max_edge`-pixel source edge.
    #[must_use]
    pub const fn new(max_alloc: u64, max_edge: u32) -> Self {
        Self {
            max_alloc,
            max_edge,
        }
    }

    /// The decoded-pixel allocation bound in bytes.
    #[must_use]
    pub const fn max_alloc(&self) -> u64 {
        self.max_alloc
    }

    /// The longest source edge in pixels.
    #[must_use]
    pub const fn max_edge(&self) -> u32 {
        self.max_edge
    }
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A tool-result image within the bounds: the source bytes unchanged, or a
/// re-encoding.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct NormalizedImage {
    /// `image/png`, `image/jpeg` or `image/webp`.
    pub media_type: &'static str,
    /// The encoded image.
    pub bytes: Vec<u8>,
}

/// Why an image could not be brought within the bounds.
#[derive(Debug)]
#[non_exhaustive]
pub enum NormalizeError {
    /// The bytes are not a png, jpeg, gif or webp image.
    NotAnImage(ImageSniffError),
    /// The source is larger than the decode limits allow; nothing was decoded.
    TooLarge {
        /// Source width in pixels.
        width: u32,
        /// Source height in pixels.
        height: u32,
        /// Bytes its decoded pixels need.
        decoded_bytes: u64,
        /// The limits it exceeds.
        limits: DecodeLimits,
    },
    /// The image could not be decoded.
    Undecodable(Box<dyn std::error::Error + Send + Sync>),
    /// Even a small JPEG exceeds the byte bound.
    Unfit,
}

impl fmt::Display for NormalizeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnImage(source) => write!(formatter, "{source}"),
            Self::TooLarge {
                width,
                height,
                decoded_bytes,
                limits,
            } => {
                if (*width).max(*height) > limits.max_edge {
                    write!(
                        formatter,
                        "image is {width}x{height} pixels, over the {}-pixel edge limit",
                        limits.max_edge
                    )
                } else {
                    write!(
                        formatter,
                        "image is {width}x{height} pixels and needs {} MiB to decode, over the {} MiB limit",
                        decoded_bytes.div_ceil(MIB),
                        limits.max_alloc / MIB
                    )
                }
            }
            Self::Undecodable(source) => write!(formatter, "cannot be decoded: {source}"),
            Self::Unfit => write!(
                formatter,
                "does not fit {MAX_TOOL_IMAGE_BYTES} bytes even downscaled"
            ),
        }
    }
}

impl std::error::Error for NormalizeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotAnImage(source) => Some(source),
            Self::Undecodable(source) => Some(source.as_ref()),
            Self::TooLarge { .. } | Self::Unfit => None,
        }
    }
}

/// Normalizes one workspace image for a tool result.
///
/// The byte bound is the tool-result JSON limit: a tool result is measured
/// as JSON, and image bytes are base64 inside that JSON.
///
/// # Errors
///
/// Returns [`NormalizeError`] when the bytes are not a supported image, are
/// over `limits`, cannot be decoded, or cannot be brought within the bounds.
pub fn normalize_tool(
    bytes: &[u8],
    limits: DecodeLimits,
) -> Result<NormalizedImage, NormalizeError> {
    let header = sniff_image(bytes).map_err(NormalizeError::NotAnImage)?;
    let media_type = header.media_type();
    // Always decode. A header that does not decode is a refusal, never a
    // pass-through of the original bytes. GIF keeps only its first frame.
    let image = decode(bytes, media_type, limits)?;
    let fits = bytes.len() <= MAX_TOOL_IMAGE_BYTES
        && image.width().max(image.height()) <= MAX_TOOL_IMAGE_EDGE;
    if fits && matches!(media_type, "image/png" | "image/jpeg" | "image/webp") {
        return Ok(NormalizedImage {
            media_type,
            bytes: bytes.to_vec(),
        });
    }
    fit(
        image,
        matches!(media_type, "image/png" | "image/gif" | "image/webp"),
    )
}

fn decode(
    bytes: &[u8],
    media_type: &str,
    limits: DecodeLimits,
) -> Result<DynamicImage, NormalizeError> {
    let format = match media_type {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/gif" => ImageFormat::Gif,
        _ => ImageFormat::WebP,
    };
    let undecodable = |error: image::ImageError| NormalizeError::Undecodable(Box::new(error));
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    // The allocation bound also caps what a decoder reserves while reading
    // the header; the edge and pixel checks below name the size refused.
    let mut decode_limits = Limits::default();
    decode_limits.max_alloc = Some(limits.max_alloc);
    reader.limits(decode_limits);
    let mut decoder = reader.into_decoder().map_err(undecodable)?;
    let (width, height) = decoder.dimensions();
    let decoded_bytes = decoder.total_bytes();
    if width.max(height) > limits.max_edge || decoded_bytes > limits.max_alloc {
        return Err(NormalizeError::TooLarge {
            width,
            height,
            decoded_bytes,
            limits,
        });
    }
    // Re-encoding drops the metadata, so the stored orientation is applied
    // to the pixels first.
    let orientation = decoder.orientation().map_err(undecodable)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(undecodable)?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// Encodes `image` at the largest long edge, at most [`MAX_TOOL_IMAGE_EDGE`],
/// whose encoding fits the byte bound. The decoded source is dropped once
/// its first downscale exists, and each further shrink downscales the last,
/// so at most two images are held at once.
fn fit(image: DynamicImage, lossless: bool) -> Result<NormalizedImage, NormalizeError> {
    let mut edge = image.width().max(image.height()).min(MAX_TOOL_IMAGE_EDGE);
    // Area averaging: one pass over the source, no filter kernel.
    let mut image = if image.width().max(image.height()) > edge {
        let scaled = image.thumbnail(edge, edge);
        drop(image);
        scaled
    } else {
        image
    };
    loop {
        if lossless {
            let png = encode_png(&image)?;
            if png.len() <= MAX_TOOL_IMAGE_BYTES {
                return Ok(NormalizedImage {
                    media_type: "image/png",
                    bytes: png,
                });
            }
        }
        let jpeg = encode_jpeg(&opaque(&image))?;
        if jpeg.len() <= MAX_TOOL_IMAGE_BYTES {
            return Ok(NormalizedImage {
                media_type: "image/jpeg",
                bytes: jpeg,
            });
        }
        if edge <= MIN_EDGE {
            return Err(NormalizeError::Unfit);
        }
        edge = (edge * 3 / 4).max(MIN_EDGE);
        image = image.thumbnail(edge, edge);
    }
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, NormalizeError> {
    let mut bytes = Vec::new();
    image
        .write_with_encoder(PngEncoder::new_with_quality(
            &mut bytes,
            CompressionType::Fast,
            PngFilter::Adaptive,
        ))
        .map_err(|error| NormalizeError::Undecodable(Box::new(error)))?;
    Ok(bytes)
}

fn encode_jpeg(image: &RgbImage) -> Result<Vec<u8>, NormalizeError> {
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY)
        .encode_image(image)
        .map_err(|error| NormalizeError::Undecodable(Box::new(error)))?;
    Ok(bytes)
}

/// JPEG has no alpha: transparent pixels are composed over white. An RGB
/// image is borrowed, not copied.
fn opaque(image: &DynamicImage) -> Cow<'_, RgbImage> {
    if let DynamicImage::ImageRgb8(rgb) = image {
        return Cow::Borrowed(rgb);
    }
    if !image.color().has_alpha() {
        return Cow::Owned(image.to_rgb8());
    }
    let converted;
    let rgba = if let Some(rgba) = image.as_rgba8() {
        rgba
    } else {
        converted = image.to_rgba8();
        &converted
    };
    Cow::Owned(RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [red, green, blue, alpha] = rgba.get_pixel(x, y).0;
        let over_white = |channel: u8| {
            let alpha = u16::from(alpha);
            let mixed = (u16::from(channel) * alpha + 255 * (255 - alpha)) / 255;
            u8::try_from(mixed).unwrap_or(u8::MAX)
        };
        image::Rgb([over_white(red), over_white(green), over_white(blue)])
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test assertions")]
mod tests;
