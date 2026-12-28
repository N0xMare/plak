//! Static web asset serving with component-by-component `O_NOFOLLOW` traversal.

use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use http::header::CONTENT_TYPE;
use http::{Response, StatusCode};
use http_body_util::Full;
use plakd_core::ingress::{self, AssetResponse, StaticAsset};
use rustix::fs::{Mode, OFlags, openat};

use super::ServerState;
use super::http_util::empty_response;

const MAX_STATIC_ASSET_BYTES: u64 = 32 * 1024 * 1024;

pub(super) async fn serve_static_asset(
    state: &ServerState,
    plan: &StaticAsset,
    is_head: bool,
) -> Response<Full<Bytes>> {
    if plan.kill {
        if let AssetResponse::Kill { headers, body } = ingress::kill_switch() {
            let mut builder = Response::builder().status(StatusCode::OK);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            let bytes = if is_head {
                Bytes::new()
            } else {
                Bytes::from_static(body.as_bytes())
            };
            return builder
                .body(Full::new(bytes))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR));
        }
        return empty_response(StatusCode::NOT_FOUND);
    }

    let Some(root) = state.assets_dir_canonical.clone() else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let plan_path = plan.path.clone();
    let Ok(Some((file, rel_path))) =
        tokio::task::spawn_blocking(move || open_static_asset_nofollow(&root, &plan_path)).await
    else {
        return empty_response(StatusCode::NOT_FOUND);
    };

    let content_type = guess_content_type(&rel_path);
    match ingress::asset_response(
        state.config.web_origin.as_str(),
        plan.worker,
        200,
        None,
        content_type,
    ) {
        AssetResponse::Missing => empty_response(StatusCode::NOT_FOUND),
        AssetResponse::Kill { headers, body } => {
            let mut builder = Response::builder().status(StatusCode::OK);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            let bytes = if is_head {
                Bytes::new()
            } else {
                Bytes::from_static(body.as_bytes())
            };
            builder
                .body(Full::new(bytes))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
        AssetResponse::Serve { .. } => {
            let Ok(Some(bytes)) = tokio::task::spawn_blocking(move || {
                let meta = file.metadata().ok()?;
                if !meta.is_file() || meta.len() > MAX_STATIC_ASSET_BYTES {
                    return None;
                }
                if is_head {
                    return Some(Bytes::new());
                }
                let mut buf = Vec::new();
                file.take(MAX_STATIC_ASSET_BYTES + 1)
                    .read_to_end(&mut buf)
                    .ok()?;
                if u64::try_from(buf.len()).unwrap_or(u64::MAX) > MAX_STATIC_ASSET_BYTES {
                    return None;
                }
                Some(Bytes::from(buf))
            })
            .await
            else {
                return empty_response(StatusCode::NOT_FOUND);
            };
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, content_type);
            for (&name, &value) in &plan.security_headers {
                builder = builder.header(name, value);
            }
            builder
                .body(Full::new(bytes))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
    }
}

/// Opens a regular file inside `root` walking each component with `O_NOFOLLOW`
/// and verifying canonical containment. Refuses symlinks, directories, and `..`.
fn open_static_asset_nofollow(root: &Path, escaped_path: &str) -> Option<(File, PathBuf)> {
    let trimmed = escaped_path.strip_prefix('/')?;
    let rel_raw = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };
    let mut segments = Vec::new();
    for raw_seg in rel_raw.split('/') {
        let decoded = percent_decode_once(raw_seg)?;
        if decoded.is_empty()
            || matches!(decoded.as_str(), "." | "..")
            || decoded.contains(['/', '\\', '\0'])
            || decoded.chars().any(char::is_control)
        {
            return None;
        }
        segments.push(decoded);
    }
    if segments.is_empty() {
        return None;
    }

    let mut rel_path = PathBuf::new();
    for seg in &segments {
        rel_path.push(seg);
    }
    let candidate = root.join(&rel_path);
    let canonical = fs::canonicalize(&candidate).ok()?;
    if !canonical.starts_with(root) {
        return None;
    }

    let mut dir_fd = openat(
        rustix::fs::CWD,
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    for seg in &segments[..segments.len() - 1] {
        dir_fd = openat(
            &dir_fd,
            seg.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
    }
    let last = segments.last()?;
    let file_fd = openat(
        &dir_fd,
        last.as_str(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file = File::from(file_fd);
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    Some((file, rel_path))
}

fn percent_decode_once(segment: &str) -> Option<String> {
    let mut out = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hi = char::from(bytes.next()?).to_digit(16)?;
            let lo = char::from(bytes.next()?).to_digit(16)?;
            out.push(u8::try_from(hi * 16 + lo).ok()?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

fn guess_content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("wasm") => "application/wasm",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}
