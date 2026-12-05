//! Wasm HTTP port for a deployment-bound Workers VPC service.

use futures_util::stream;
use js_sys::{Array, Promise, Uint8Array};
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
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(js_name = gatewayHead)]
    fn gateway_head(exchange: &JsValue) -> Promise;
    #[wasm_bindgen(js_name = gatewayChunk)]
    fn gateway_chunk(exchange: &JsValue) -> Promise;
    #[wasm_bindgen(js_name = abortGateway)]
    fn abort_gateway(exchange: &JsValue);
}

/// Uses the deployment binding installed in `gateway.mjs`. No binding handle
/// crosses into the Send custody client.
pub struct GatewayBindingTransport;

impl HttpTransport for GatewayBindingTransport {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        Box::pin(async move {
            let invalid = || error(Kind::InvalidRequest);
            let headers = Array::new();
            for (name, value) in request.headers() {
                let field = Array::new();
                field.push(&JsValue::from_str(name));
                field.push(&JsValue::from_str(
                    std::str::from_utf8(value).map_err(|_| invalid())?,
                ));
                headers.push(&field);
            }
            let exchange = Exchange(
                prepare_gateway(
                    request.method(),
                    request.url(),
                    &headers,
                    request.body_bytes(),
                )
                .map_err(|_| invalid())?,
            );
            let failed = || error(Kind::Exchange);
            let head = JsFuture::from(gateway_head(&exchange.0))
                .await
                .map_err(|_| failed())?
                .dyn_into::<Array>()
                .map_err(|_| failed())?;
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
                match JsFuture::from(gateway_chunk(&exchange.0)).await {
                    Ok(value) if value.is_null() => None,
                    Ok(value) => match value.dyn_into::<Uint8Array>() {
                        Ok(chunk) => Some((Ok(chunk.to_vec()), Some(exchange))),
                        Err(_) => Some((Err(error(Kind::Body)), None)),
                    },
                    Err(_) => Some((Err(error(Kind::Body)), None)),
                }
            });
            Ok(HttpResponse::new(status, headers, Box::pin(body)))
        })
    }
}

struct Exchange(JsValue);

impl Drop for Exchange {
    fn drop(&mut self) {
        abort_gateway(&self.0);
    }
}

fn error(kind: Kind) -> HttpTransportError {
    HttpTransportError::new(kind, "private gateway exchange failed")
}
