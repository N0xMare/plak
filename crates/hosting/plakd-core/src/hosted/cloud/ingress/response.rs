use super::{IngressRequest, Verdict, reject};
use serde::Serialize;
use std::collections::BTreeMap;
use url::Url;

/// Static response header names and values.
pub type Headers = BTreeMap<&'static str, &'static str>;

/// Headers enforced on every non-upgrade response.
pub fn security_headers() -> Headers {
    Headers::from([
        (
            "content-security-policy",
            "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'; require-trusted-types-for 'script'; trusted-types svelte-trusted-html plak-service-worker; frame-ancestors 'none'; form-action 'none'; object-src 'none'; base-uri 'none'",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
        (
            "permissions-policy",
            "accelerometer=(), camera=(), geolocation=(), gyroscope=(), magnetometer=(), microphone=(), payment=(), usb=()",
        ),
        ("x-frame-options", "DENY"),
        ("cache-control", "private, no-store"),
    ])
}

/// Owner replies may expose Home's response headers, but never cookies or CORS.
pub fn retain_home_header(name: &str) -> bool {
    !name.eq_ignore_ascii_case("set-cookie")
        && !name.to_ascii_lowercase().starts_with("access-control-")
}

const KILL_SWITCH: &str = r"self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (event) => {
  event.waitUntil(self.registration.unregister()
    .then(() => self.clients.matchAll())
    .then((clients) => clients.forEach((client) => client.navigate(client.url))));
});
";

/// Authenticated asset fetch policy.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StaticAsset {
    /// Escaped absolute path without a query.
    pub path: String,
    /// Apply after filtering the asset response.
    pub security_headers: Headers,
    /// Only these headers may be sent to the asset backend.
    pub forward: &'static [&'static str],
    /// This is a service worker script fetch.
    pub worker: bool,
    /// Send the removal script without fetching an asset.
    pub kill: bool,
}

impl StaticAsset {
    pub(super) fn new(req: &IngressRequest, enabled: bool) -> Verdict<Self> {
        if !enabled {
            return Err(reject(404, "route"));
        }
        if !req.path.starts_with('/')
            || req.path.contains("//")
            || !req.path.split('/').all(safe_segment)
        {
            return Err(reject(400, "origin"));
        }
        let worker = req.service_worker.as_deref() == Some("script");
        Ok(Self {
            path: req.path.clone(),
            security_headers: security_headers(),
            forward: if worker {
                &["accept-encoding"]
            } else {
                &[
                    "accept-encoding",
                    "if-modified-since",
                    "if-none-match",
                    "if-range",
                    "range",
                ]
            },
            worker,
            kill: worker && req.path != "/service-worker.js",
        })
    }
}

// Check exactly one UTF-8 decoding. A remaining percent sign could
// introduce a second escape at the backend.
fn safe_segment(segment: &str) -> bool {
    let mut decoded = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let (Some(high), Some(low)) = (bytes.next(), bytes.next()) else {
                return false;
            };
            let (Some(a), Some(b)) = (char::from(high).to_digit(16), char::from(low).to_digit(16))
            else {
                return false;
            };
            decoded.push((a * 16 + b) as u8);
        } else {
            decoded.push(byte);
        }
    }
    std::str::from_utf8(&decoded).is_ok_and(|s| {
        !matches!(s, "." | "..") && !s.contains(['/', '\\', '%']) && !s.contains(char::is_control)
    })
}

/// Handling of an asset backend response.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AssetResponse {
    /// Answer a bare 404.
    Missing,
    /// Replace the script with a self-removing worker.
    Kill {
        /// Headers to send verbatim.
        headers: Headers,
        /// Response body; omit on HEAD.
        body: &'static str,
    },
    /// Stream the response with filtered headers.
    Serve {
        /// Only these asset response headers may be copied.
        retain: &'static [&'static str],
        /// Validated absolute redirect destination, if any.
        location: Option<String>,
    },
}

/// Self-removing script for a stale service worker installation.
pub fn kill_switch() -> AssetResponse {
    let mut headers = security_headers();
    headers.insert("content-type", "text/javascript; charset=utf-8");
    headers.insert("clear-site-data", "\"cache\", \"storage\"");
    AssetResponse::Kill {
        headers,
        body: KILL_SWITCH,
    }
}

fn javascript(value: &str) -> bool {
    let mime = value
        .split_once(';')
        .map_or(value, |(mime, _)| mime.trim_end());
    matches!(
        mime.to_ascii_lowercase().as_str(),
        "text/javascript" | "text/ecmascript" | "application/javascript" | "application/ecmascript"
    )
}

/// A redirect may only point back into this deployment, without userinfo.
/// The adapter resolves relative Location values against the asset URL.
pub fn asset_response(
    origin: &str,
    worker: bool,
    status: u16,
    location: Option<&str>,
    content_type: &str,
) -> AssetResponse {
    let location = if (300..400).contains(&status) && status != 304 {
        let Some(url) = location.and_then(|s| Url::parse(s).ok()) else {
            return AssetResponse::Missing;
        };
        if !matches!(url.scheme(), "http" | "https")
            || url.origin().ascii_serialization() != origin
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return AssetResponse::Missing;
        }
        Some(url.into())
    } else {
        None
    };
    if worker && (status != 200 || !javascript(content_type)) {
        return kill_switch();
    }
    AssetResponse::Serve {
        retain: &[
            "content-type",
            "content-length",
            "content-encoding",
            "content-range",
            "accept-ranges",
            "etag",
            "last-modified",
            "vary",
        ],
        location,
    }
}
