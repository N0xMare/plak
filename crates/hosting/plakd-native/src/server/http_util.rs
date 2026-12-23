//! Shared HTTP request parsing and response formatting helpers for the native
//! TCP and Unix admin servers.

use std::time::Duration;

use bytes::Bytes;
use http::header::{CONTENT_TYPE, ETAG, HOST, HeaderName, HeaderValue, ORIGIN, UPGRADE};
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use plakd_core::home::HomeResponse;
use plakd_core::ingress::{self, IngressRequest};
use serde::Serialize;
use url::Url;

use crate::config::HostConfig;

pub(super) fn home_response_to_http(reply: HomeResponse, is_head: bool) -> Response<Full<Bytes>> {
    match reply {
        HomeResponse::Refused => empty_response(StatusCode::FORBIDDEN),
        HomeResponse::Unsupported => empty_response(StatusCode::NOT_IMPLEMENTED),
        HomeResponse::Http {
            status,
            body,
            revision,
            plain,
        } => {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
            let mut builder = Response::builder().status(code);
            if let Some(rev) = revision {
                let tag = format!("\"{rev}\"");
                if ingress::revision(&tag).is_some() {
                    builder = builder.header(ETAG, tag);
                }
            }
            if body.is_some() {
                builder = builder.header(
                    CONTENT_TYPE,
                    if plain {
                        "text/plain; charset=utf-8"
                    } else {
                        "application/json"
                    },
                );
            }
            builder = with_security_headers(builder);
            let bytes = if is_head {
                Bytes::new()
            } else {
                body.map_or_else(Bytes::new, Bytes::from)
            };
            builder
                .body(Full::new(bytes))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
    }
}

pub(super) fn build_tcp_ingress_request(
    config: &HostConfig,
    req: &Request<Incoming>,
) -> Result<IngressRequest, ()> {
    let headers = req.headers();
    let host = single_header_optional(headers, HOST.as_str())?.map(str::to_owned);
    let origin = single_header_optional(headers, ORIGIN.as_str())?.map(str::to_owned);
    let upgrade = single_header_optional(headers, UPGRADE.as_str())?.map(str::to_owned);
    let content_type = single_header_optional(headers, CONTENT_TYPE.as_str())?.map(str::to_owned);
    let if_match =
        single_header_optional(headers, http::header::IF_MATCH.as_str())?.map(str::to_owned);
    let sec_fetch_site = single_header_optional(headers, "sec-fetch-site")?.map(str::to_owned);
    let service_worker = single_header_optional(headers, "service-worker")?.map(str::to_owned);

    let scheme = if config.web_origin.is_https() {
        "https"
    } else {
        "http"
    };
    let target_origin = host
        .as_deref()
        .filter(|h| {
            !h.is_empty()
                && !h
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '/' | '@' | '?' | '#'))
        })
        .and_then(|h| Url::parse(&format!("{scheme}://{h}/")).ok())
        .filter(|url| {
            url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .map_or_default(|url| url.origin().ascii_serialization());

    Ok(IngressRequest {
        method: req.method().as_str().to_owned(),
        target_origin,
        path: req.uri().path().to_owned(),
        query: uri_has_query(req.uri()),
        host,
        origin,
        upgrade,
        content_type,
        if_match,
        sec_fetch_site,
        service_worker,
    })
}

pub(super) fn uri_has_query(uri: &http::Uri) -> bool {
    uri.query().is_some()
        || uri
            .path_and_query()
            .is_some_and(|pq| pq.as_str().contains('?'))
}

pub(super) fn single_header_optional<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> Result<Option<&'a str>, ()> {
    let mut iter = headers.get_all(name).iter();
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    if iter.next().is_some() {
        return Err(());
    }
    first.to_str().map(Some).map_err(|_| ())
}

pub(super) async fn read_body_utf8(
    req: Request<Incoming>,
    limit: usize,
    timeout: Duration,
) -> Option<String> {
    tokio::time::timeout(timeout, async {
        let mut body = req.into_body();
        let mut bytes = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.ok()?;
            if let Ok(data) = frame.into_data() {
                if bytes.len().saturating_add(data.len()) > limit {
                    return None;
                }
                bytes.extend_from_slice(&data);
            }
        }
        String::from_utf8(bytes).ok()
    })
    .await
    .ok()
    .flatten()
}

pub(super) fn with_security_headers(
    mut builder: http::response::Builder,
) -> http::response::Builder {
    for (name, value) in ingress::security_headers() {
        if let (Ok(hname), Ok(hval)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            builder = builder.header(hname, hval);
        }
    }
    builder
}

pub(super) fn empty_response(status: StatusCode) -> Response<Full<Bytes>> {
    with_security_headers(Response::builder().status(status))
        .body(Full::new(Bytes::new()))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

pub(super) fn method_not_allowed(allow: &'static str) -> Response<Full<Bytes>> {
    with_security_headers(
        Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(http::header::ALLOW, allow),
    )
    .body(Full::new(Bytes::new()))
    .unwrap_or_else(|_| empty_response(StatusCode::METHOD_NOT_ALLOWED))
}

pub(super) fn json_response(status: StatusCode, value: &impl Serialize) -> Response<Full<Bytes>> {
    let Ok(body) = serde_json::to_string(value) else {
        return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    };
    with_security_headers(
        Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "application/json"),
    )
    .body(Full::new(Bytes::from(body)))
    .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}
