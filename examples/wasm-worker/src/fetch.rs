use futures_util::stream;
use js_sys::{Array, Promise, Uint8Array};
use plakous::runtime::{
    HttpRequest, HttpResponse, HttpResponseFuture, HttpTransport, HttpTransportError,
    HttpTransportErrorKind as Kind,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen(module = "/host.mjs")]
extern "C" {
    #[wasm_bindgen(catch, js_name = prepareFetch)]
    fn prepare_fetch(
        method: &str,
        url: &str,
        headers: &Array,
        body: &[u8],
    ) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(js_name = responseHead)]
    fn response_head(exchange: &JsValue) -> Promise;
    #[wasm_bindgen(js_name = nextChunk)]
    fn next_chunk(exchange: &JsValue) -> Promise;
    #[wasm_bindgen(js_name = abortFetch)]
    fn abort_fetch(exchange: &JsValue);
}

const ROUTE: &str = "https://api.openai.com/v1/responses";
const MAX_REQUEST: usize = 128 * 1024;

pub struct FetchTransport;

pub async fn verify_no_dispatch() -> bool {
    // With an eager port this valid-route request would reach the fixture.
    drop(FetchTransport.send(HttpRequest::new("POST", ROUTE).body("{}")));
    FetchTransport
        .send(HttpRequest::new(
            "POST",
            "https://invalid.example/v1/responses",
        ))
        .await
        .is_err_and(|error| error.kind() == Kind::InvalidRequest)
}

impl HttpTransport for FetchTransport {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        Box::pin(async move {
            let invalid = || error(Kind::InvalidRequest);
            if request.method() != "POST"
                || request.url() != ROUTE
                || request.body_bytes().len() > MAX_REQUEST
            {
                return Err(invalid());
            }
            let headers = Array::new();
            for (name, value) in request.headers() {
                let header = Array::new();
                header.push(&JsValue::from_str(name));
                header.push(&JsValue::from_str(
                    std::str::from_utf8(value).map_err(|_| invalid())?,
                ));
                headers.push(&header);
            }
            let exchange = Exchange(
                prepare_fetch(
                    request.method(),
                    request.url(),
                    &headers,
                    request.body_bytes(),
                )
                .map_err(|_| invalid())?,
            );
            let failed = || error(Kind::Exchange);
            let value = JsFuture::from(response_head(&exchange.0))
                .await
                .map_err(|_| failed())?;
            let head = value.dyn_into::<Array>().map_err(|_| failed())?;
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
                match JsFuture::from(next_chunk(&exchange.0)).await {
                    Ok(bytes) if bytes.is_null() => None,
                    Ok(bytes) => match bytes.dyn_into::<Uint8Array>() {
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
        abort_fetch(&self.0);
    }
}

fn error(kind: Kind) -> HttpTransportError {
    HttpTransportError::new(kind, "offline example Fetch exchange failed")
}
