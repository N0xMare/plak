//! Bounds and length fields shared by native and relayed HTTP responses.

use super::request::header_bytes;
use super::{ErrorKind, HeaderMap, LimitKind, Limits};

pub(in crate::transport) fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

pub(in crate::transport) fn validate_response_headers(
    headers: &HeaderMap,
    limits: &Limits,
) -> Result<(), ErrorKind> {
    if headers.len() > limits.max_response_headers {
        return Err(ErrorKind::LimitExceeded(LimitKind::ResponseHeaderCount));
    }
    if header_bytes(headers).is_none_or(|bytes| bytes > limits.max_response_header_bytes) {
        return Err(ErrorKind::LimitExceeded(LimitKind::ResponseHeaderBytes));
    }
    Ok(())
}
