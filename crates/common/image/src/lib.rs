//! Image sniffing without a runtime: recognize png, jpeg, gif and webp from
//! their leading bytes and read the dimensions their headers state.

mod sniff;

pub use sniff::{ImageHeader, ImageSniffError, MAX_IMAGE_PIXELS, sniff_image};
