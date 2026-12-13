use image::RgbaImage;

use super::*;

fn noise(width: u32, height: u32) -> RgbaImage {
    let mut state = 0x2545_f491_u32;
    RgbaImage::from_fn(width, height, |_, _| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let [red, green, blue, _] = state.to_le_bytes();
        image::Rgba([red, green, blue, 255])
    })
}

fn gradient(width: u32, height: u32) -> RgbaImage {
    RgbaImage::from_fn(width, height, |x, y| {
        let red = u8::try_from(x * 255 / width).unwrap();
        let green = u8::try_from(y * 255 / height).unwrap();
        image::Rgba([red, green, 128, 255])
    })
}

fn encoded(image: RgbaImage, format: ImageFormat) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    let image = DynamicImage::ImageRgba8(image);
    let image = if format == ImageFormat::Jpeg {
        DynamicImage::ImageRgb8(image.to_rgb8())
    } else {
        image
    };
    image.write_to(&mut bytes, format).unwrap();
    bytes.into_inner()
}

fn dimensions(image: &NormalizedImage) -> (u32, u32) {
    sniff_image(&image.bytes).unwrap().dimensions().unwrap()
}

fn normalize(bytes: &[u8]) -> Result<NormalizedImage, NormalizeError> {
    normalize_tool(bytes, DecodeLimits::DEFAULT)
}

fn animated_gif() -> Vec<u8> {
    use image::codecs::gif::{GifEncoder, Repeat};
    use image::{Delay, Frame};
    let mut bytes = Cursor::new(Vec::new());
    {
        let mut encoder = GifEncoder::new(&mut bytes);
        encoder.set_repeat(Repeat::Infinite).unwrap();
        encoder
            .encode_frame(Frame::from_parts(
                noise(4, 4),
                0,
                0,
                Delay::from_numer_denom_ms(100, 1),
            ))
            .unwrap();
        encoder
            .encode_frame(Frame::from_parts(
                gradient(4, 4),
                0,
                0,
                Delay::from_numer_denom_ms(100, 1),
            ))
            .unwrap();
    }
    bytes.into_inner()
}

#[test]
fn clean_fitting_still_frames_pass_through_and_a_gif_becomes_its_first_frame() {
    for (format, media) in [
        (ImageFormat::Png, "image/png"),
        (ImageFormat::Jpeg, "image/jpeg"),
        (ImageFormat::WebP, "image/webp"),
    ] {
        let bytes = encoded(noise(4, 4), format);
        let image = normalize(&bytes).unwrap();
        assert_eq!(image.media_type, media);
        assert_eq!(image.bytes, bytes);
        assert_eq!(image.source_dimensions, None);
    }

    let gif = animated_gif();
    let image = normalize(&gif).unwrap();
    assert_eq!(image.media_type, "image/png");
    assert!(image.bytes.starts_with(b"\x89PNG"));
    let first = image::load_from_memory(&image.bytes).unwrap().to_rgba8();
    assert_eq!(first, noise(4, 4));
}

#[test]
fn foreign_truncated_and_garbage_bytes_are_refused() {
    assert!(matches!(
        normalize(b"not an image"),
        Err(NormalizeError::NotAnImage(_))
    ));
    let png = encoded(noise(4, 4), ImageFormat::Png);
    let mut truncated = png.clone();
    truncated.truncate(40);
    assert!(matches!(
        normalize(&truncated),
        Err(NormalizeError::Undecodable(_))
    ));
    let mut garbage = png[..24].to_vec();
    garbage.extend_from_slice(&[0; 32]);
    assert!(matches!(
        normalize(&garbage),
        Err(NormalizeError::Undecodable(_))
    ));
}

#[test]
fn a_source_over_the_caller_limits_is_refused_naming_its_size_and_the_limit() {
    // 1000 x 1000 RGBA decodes to 4,000,000 bytes: about 3.8 MiB.
    let square = encoded(gradient(1000, 1000), ImageFormat::Png);
    let error = normalize_tool(&square, DecodeLimits::new(2 * 1024 * 1024, 16_384)).unwrap_err();
    assert!(
        matches!(error, NormalizeError::TooLarge { .. }),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "image is 1000x1000 pixels and needs 4 MiB to decode, over the 2 MiB limit"
    );
    // The same source decodes under a 4 MiB bound.
    assert!(normalize_tool(&square, DecodeLimits::new(4 * 1024 * 1024, 16_384)).is_ok());

    let wide = encoded(gradient(1000, 10), ImageFormat::Jpeg);
    let error = normalize_tool(&wide, DecodeLimits::new(64 * 1024 * 1024, 512)).unwrap_err();
    assert_eq!(
        error.to_string(),
        "image is 1000x10 pixels, over the 512-pixel edge limit"
    );
}

#[test]
fn transparency_is_composed_over_white_for_jpeg() {
    let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 0])));
    assert_eq!(opaque(&image).get_pixel(0, 0).0, [255, 255, 255]);
}

/// Exact encodings of images the normalizer passes through or encodes
/// without resizing: media type, source dimensions and the sha256 of the
/// bytes. Resized outputs are held to their bounds below instead.
const UNRESIZED_OUTPUTS: [&str; 2] = [
    "passthrough-png image/png None 54c21ec5bb0afbc278d72cfedde4b5f4c7383c87d390f7e97caccadb6114b440",
    "tool-gif image/png None 539c7cfbbe985e9879365f7e9eda5fffc706447f40447eaed8d6fbd15fe06cb1",
];

#[test]
fn unresized_images_keep_their_pinned_encodings() {
    use sha2::Digest as _;
    use std::fmt::Write as _;
    let line = |name: &str, image: NormalizedImage| {
        let hex = sha2::Sha256::digest(&image.bytes)
            .iter()
            .fold(String::new(), |mut hex, byte| {
                write!(hex, "{byte:02x}").unwrap();
                hex
            });
        format!(
            "{name} {} {:?} {hex}",
            image.media_type, image.source_dimensions
        )
    };
    let actual = [
        line(
            "passthrough-png",
            normalize(&encoded(gradient(2048, 600), ImageFormat::Png)).unwrap(),
        ),
        line("tool-gif", normalize(&animated_gif()).unwrap()),
    ];
    assert_eq!(actual, UNRESIZED_OUTPUTS);
}

#[test]
fn resized_outputs_keep_their_media_type_aspect_ratio_and_bounds() {
    let within = |image: &NormalizedImage| {
        let (width, height) = dimensions(image);
        assert!(width.max(height) <= MAX_TOOL_IMAGE_EDGE, "{width}x{height}");
        assert!(
            image.bytes.len() <= MAX_TOOL_IMAGE_BYTES,
            "{}",
            image.bytes.len()
        );
        (width, height)
    };
    // A lossless source over the edge stays PNG and keeps its aspect ratio.
    let image = normalize(&encoded(gradient(2600, 300), ImageFormat::Png)).unwrap();
    assert_eq!(image.media_type, "image/png");
    assert_eq!(image.source_dimensions, Some((2600, 300)));
    let (width, height) = within(&image);
    assert_eq!(width, 2048);
    assert!((236..=237).contains(&height), "{height}");

    // A lossy source over the edge becomes a JPEG.
    let image = normalize(&encoded(gradient(1000, 4000), ImageFormat::Jpeg)).unwrap();
    assert_eq!(image.media_type, "image/jpeg");
    assert_eq!(image.source_dimensions, Some((1000, 4000)));
    assert_eq!(within(&image), (512, 2048));

    // Incompressible pixels within the edge but over the byte bound fall
    // back to JPEG, shrinking only if the JPEG still does not fit.
    let bytes = encoded(noise(1200, 1200), ImageFormat::Png);
    assert!(bytes.len() > MAX_TOOL_IMAGE_BYTES);
    let image = normalize(&bytes).unwrap();
    assert_eq!(image.media_type, "image/jpeg");
    let (width, height) = within(&image);
    assert_eq!(width, height);
    assert!(width <= 1200);
}

#[test]
fn every_format_over_the_limits_is_refused_by_its_size_before_decoding() {
    // Small encodings whose headers are patched to claim 9000 x 9000.
    let mut jpeg = encoded(gradient(16, 16), ImageFormat::Jpeg);
    let at = jpeg
        .windows(2)
        .position(|pair| pair == [0xff, 0xc0])
        .unwrap();
    jpeg[at + 5..at + 7].copy_from_slice(&9000_u16.to_be_bytes());
    jpeg[at + 7..at + 9].copy_from_slice(&9000_u16.to_be_bytes());
    let mut gif = encoded(gradient(16, 16), ImageFormat::Gif);
    gif[6..8].copy_from_slice(&9000_u16.to_le_bytes());
    gif[8..10].copy_from_slice(&9000_u16.to_le_bytes());
    // VP8L: 14 bits of width - 1, then 14 bits of height - 1 (0x2327 = 8999).
    let mut webp = encoded(gradient(16, 16), ImageFormat::WebP);
    assert_eq!(&webp[12..16], b"VP8L");
    let bits = u32::from_le_bytes(webp[21..25].try_into().unwrap());
    let bits = (bits & !0x0fff_ffff) | 0x2327 | (0x2327 << 14);
    webp[21..25].copy_from_slice(&bits.to_le_bytes());

    let limits = DecodeLimits::new(64 * 1024 * 1024, 16_384);
    for (name, bytes, needs) in [("jpeg", jpeg, 232), ("gif", gif, 309), ("webp", webp, 309)] {
        let error = normalize_tool(&bytes, limits).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "image is 9000x9000 pixels and needs {needs} MiB to decode, over the 64 MiB limit"
            ),
            "{name}"
        );
    }
}
