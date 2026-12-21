//! Upstream pins: every URL a route's credential may reach.
//!
//! A route's `RouteSpec::pins` is the gateway's table for that credential,
//! so both read the one [`UpstreamPin`] type; this module re-exports it with
//! its matcher and adds the URL-level checks a caller holding a full URL
//! needs. Matching is exact on origin, method, path and query rule; anything
//! else is off-pin and refused before a byte is sent.

pub use crate::auth::custody::{PathSegment, PinPath, PinQuery, UpstreamPin, pinned};

pub(crate) fn matches_fields(
    pin: &UpstreamPin,
    fields: &crate::auth::custody::CredentialFields,
) -> bool {
    fields.len() == pin.credential_headers.len()
        && fields
            .names()
            .zip(pin.credential_headers)
            .all(|(name, expected)| name.eq_ignore_ascii_case(expected))
}

/// A pin row for one exact `origin`, `method` and `path`, not pooled.
#[must_use]
pub const fn pin(
    origin: &'static str,
    method: &'static str,
    path: &'static str,
    query: PinQuery,
    credential_headers: &'static [&'static str],
) -> UpstreamPin {
    UpstreamPin {
        origin,
        method,
        path: PinPath::Exact(path),
        query,
        credential_headers,
        pool_inference: false,
    }
}

/// Splits an absolute `https` URL into its origin and path-and-query. The
/// matcher compares the origin exactly with a pin's canonical origin, so a
/// spelling with another case, port, user info or trailing dot never matches.
#[must_use]
pub fn split_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("https://")?;
    let slash = rest.find('/')?;
    let visible = url
        .bytes()
        .all(|byte| byte.is_ascii_graphic() && byte != b'#');
    visible.then(|| url.split_at("https://".len() + slash))
}

/// The row of `pins` that admits `method` on `url`.
///
/// # Errors
/// Refuses a URL that is not canonical or that no row admits.
pub fn pinned_url<'a>(
    pins: &'a [UpstreamPin],
    method: &str,
    url: &str,
) -> Result<&'a UpstreamPin, OffPin> {
    let (origin, path_and_query) = split_url(url).ok_or(OffPin)?;
    pinned(pins, method, origin, path_and_query).ok_or(OffPin)
}

/// A request named a URL its credential may not reach. Carries no part of
/// the URL, which may hold a model id or cursor.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("the request URL is not pinned for this credential")]
pub struct OffPin;

#[cfg(test)]
#[path = "pins_tests.rs"]
mod tests;
