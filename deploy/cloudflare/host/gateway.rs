//! Wasm HTTP ports over JavaScript Fetch exchanges: the deployment-bound
//! Workers VPC gateway service, and the MCP servers a deployment names.

use futures_util::stream;
use js_sys::{Array, Promise, Uint8Array};
use plakd_core::gateway;
use plakous::runtime::{
    HttpRequest, HttpResponse, HttpResponseFuture, HttpTransport, HttpTransportError,
    HttpTransportErrorKind as Kind,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen(raw_module = "./gateway.mjs")]
extern "C" {
    #[wasm_bindgen(catch, js_name = prepareGateway)]
    fn prepare_gateway(
        method: &str,
        url: &str,
        headers: &Array,
        body: &[u8],
        binding: &JsValue,
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(js_name = gatewayHead)]
    fn gateway_head(exchange: &JsValue) -> Promise;
    #[wasm_bindgen(js_name = gatewayChunk)]
    fn gateway_chunk(exchange: &JsValue) -> Promise;
    #[wasm_bindgen(js_name = abortGateway)]
    fn abort_gateway(exchange: &JsValue);
}

#[wasm_bindgen(raw_module = "./adapters.mjs")]
extern "C" {
    #[wasm_bindgen(catch, js_name = prepareMcp)]
    fn prepare_mcp(
        binding: &str,
        method: &str,
        url: &str,
        headers: &Array,
        body: &[u8],
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(js_name = mcpHead)]
    fn mcp_head(exchange: &JsValue) -> Promise;
    #[wasm_bindgen(js_name = mcpChunk)]
    fn mcp_chunk(exchange: &JsValue) -> Promise;
    #[wasm_bindgen(js_name = abortMcp)]
    fn abort_mcp(exchange: &JsValue);
}

/// The JavaScript half of one kind of exchange.
struct Port {
    head: fn(&JsValue) -> Promise,
    chunk: fn(&JsValue) -> Promise,
    abort: fn(&JsValue),
    /// The redacted failure every error of this port reports.
    failure: &'static str,
}

const GATEWAY: Port = Port {
    head: gateway_head,
    chunk: gateway_chunk,
    abort: abort_gateway,
    failure: "private gateway exchange failed",
};

const MCP: Port = Port {
    head: mcp_head,
    chunk: mcp_chunk,
    abort: abort_mcp,
    failure: "mcp server exchange failed",
};

const FETCH: Port = Port {
    head: mcp_head,
    chunk: mcp_chunk,
    abort: abort_mcp,
    failure: "the host's fetch failed",
};

/// Uses the deployment binding installed in `gateway.mjs`. No binding handle
/// crosses into the Send custody client. Each relay names the line it serves
/// as its `label`, which the gateway only records in its audit.
pub struct GatewayBindingTransport {
    pub label: String,
}

impl HttpTransport for GatewayBindingTransport {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        send_gateway(request, JsValue::UNDEFINED, Some(self.label.clone()))
    }
}

// Home reads through the binding supplied for this call, independently of
// the isolate's installed relay binding.
pub(crate) struct ReadTransport(pub(crate) JsValue);

impl HttpTransport for ReadTransport {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        send_gateway(request, self.0.clone(), None)
    }
}

fn send_gateway(
    request: HttpRequest,
    binding: JsValue,
    label: Option<String>,
) -> HttpResponseFuture {
    Box::pin(async move {
        let headers = fields(&request, &GATEWAY)?;
        if let Some(label) = label
            && request.url().ends_with("/relay")
        {
            headers.push(&Array::of2(
                &JsValue::from_str(plakous::gateway::protocol::LABEL_HEADER),
                &JsValue::from_str(&label),
            ));
        }
        let exchange = prepare_gateway(
            request.method(),
            request.url(),
            &headers,
            request.body_bytes(),
            &binding,
        )
        .map_err(|_| error(&GATEWAY, Kind::InvalidRequest))?;
        drop(headers);
        drop(request);
        respond(exchange, &GATEWAY).await
    })
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the JS clock reports integer milliseconds"
)]
fn clock(now: &js_sys::Function) -> i64 {
    now.call0(&JsValue::UNDEFINED)
        .ok()
        .and_then(|v| v.as_f64())
        .unwrap_or_default() as i64
}

#[wasm_bindgen]
pub async fn read_gateway_accounts(
    binding: JsValue,
    key: String,
    now: js_sys::Function,
) -> Result<String, JsError> {
    Ok(serde_json::to_string(
        &gateway::read_gateway_accounts(&ReadTransport(binding), &key, || clock(&now)).await,
    )?)
}

#[wasm_bindgen]
pub async fn read_gateway_status(
    binding: JsValue,
    key: String,
    now: js_sys::Function,
    refresh_due: bool,
) -> Result<String, JsError> {
    Ok(serde_json::to_string(
        &gateway::read_gateway_status(&ReadTransport(binding), &key, || clock(&now), refresh_due)
            .await,
    )?)
}

#[wasm_bindgen]
pub async fn read_gateway_account(
    binding: JsValue,
    key: String,
    account: String,
    refresh_due: bool,
) -> Result<String, JsError> {
    Ok(serde_json::to_string(
        &gateway::read_gateway_account(&ReadTransport(binding), &key, &account, refresh_due).await,
    )?)
}

/// One MCP server over Fetch: the deployment's service binding `binding`
/// installed in `adapters.mjs`, or the object's own `fetch` when empty.
pub struct McpFetchTransport {
    pub binding: String,
}

impl HttpTransport for McpFetchTransport {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let binding = self.binding.clone();
        Box::pin(async move {
            let headers = fields(&request, &MCP)?;
            let exchange = prepare_mcp(
                &binding,
                request.method(),
                request.url(),
                &headers,
                request.body_bytes(),
            )
            .map_err(|_| error(&MCP, Kind::InvalidRequest))?;
            drop(headers);
            drop(request);
            respond(exchange, &MCP).await
        })
    }
}

/// `fetch_url`'s hops over the isolate's own Fetch with manual redirects,
/// whose outbound reaches public addresses only: Cloudflare's, and the
/// self-hosted host's `internet` service. No service binding is reachable.
pub struct PublicFetchTransport;

impl HttpTransport for PublicFetchTransport {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        Box::pin(async move {
            let headers = fields(&request, &FETCH)?;
            let exchange = prepare_mcp(
                "",
                request.method(),
                request.url(),
                &headers,
                request.body_bytes(),
            )
            .map_err(|_| error(&FETCH, Kind::InvalidRequest))?;
            drop(headers);
            drop(request);
            respond(exchange, &FETCH).await
        })
    }
}

/// The request's header fields as `[name, value]` pairs.
fn fields(request: &HttpRequest, port: &Port) -> Result<Array, HttpTransportError> {
    let headers = Array::new();
    for (name, value) in request.headers() {
        let field = Array::new();
        field.push(&JsValue::from_str(name));
        field.push(&JsValue::from_str(
            std::str::from_utf8(value).map_err(|_| error(port, Kind::InvalidRequest))?,
        ));
        headers.push(&field);
    }
    Ok(headers)
}

/// Reads a prepared exchange's head and streams its body; dropping the body
/// aborts the exchange.
async fn respond(
    exchange: JsValue,
    port: &'static Port,
) -> Result<HttpResponse, HttpTransportError> {
    let exchange = Exchange(exchange, port);
    let failed = || error(port, Kind::Exchange);
    let head = JsFuture::from((port.head)(&exchange.0))
        .await
        .map_err(|_| failed())?
        .dyn_into::<Array>()
        .map_err(|_| failed())?;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "an HTTP status saturates into u16; the transport admits only valid ones"
    )]
    let status = head.get(0).as_f64().ok_or_else(failed)? as u16;
    let fields = head.get(1).dyn_into::<Array>().map_err(|_| failed())?;
    let mut headers = Vec::new();
    for field in fields.iter() {
        let pair = field.dyn_into::<Array>().map_err(|_| failed())?;
        let name = pair.get(0).as_string().ok_or_else(failed)?;
        let value = pair.get(1).as_string().ok_or_else(failed)?;
        headers.push((name, value.into_bytes()));
    }
    let body = stream::unfold(Some(exchange), |exchange| async {
        let exchange = exchange?;
        let port = exchange.1;
        match JsFuture::from((port.chunk)(&exchange.0)).await {
            Ok(value) if value.is_null() => None,
            Ok(value) => match value.dyn_into::<Uint8Array>() {
                Ok(chunk) => Some((Ok(chunk.to_vec()), Some(exchange))),
                Err(_) => Some((Err(error(port, Kind::Body)), None)),
            },
            Err(_) => Some((Err(error(port, Kind::Body)), None)),
        }
    });
    Ok(HttpResponse::new(status, headers, Box::pin(body)))
}

struct Exchange(JsValue, &'static Port);

impl Drop for Exchange {
    fn drop(&mut self) {
        (self.1.abort)(&self.0);
    }
}

fn error(port: &Port, kind: Kind) -> HttpTransportError {
    HttpTransportError::new(kind, port.failure)
}
