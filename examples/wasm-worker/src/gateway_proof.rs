use std::sync::Arc;

use plakous::gateway::{
    GatewayCustody, Limits, Origin, RelayBodyFrame, RelayClient, RelayResponse, Request,
    SensitiveBytes, custodied_placeholder,
};
use plakous::model::CancellationToken;
use plakous::runtime::{HttpRequest, HttpResponseFuture, HttpTransport};
use wasm_bindgen::prelude::*;

use crate::gateway::GatewayBindingTransport;
use crate::runtime::{UtcClock, WorkerRuntime};
use crate::{Result, require};

pub(crate) fn custody(caller_key: String) -> Result<GatewayCustody> {
    custody_with_attach_interrupt(caller_key, None)
}

struct AttachInterrupt(CancellationToken);

impl HttpTransport for AttachInterrupt {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let attach = request.url().ends_with("/v3/attach");
        let interrupt = self.0.clone();
        Box::pin(async move {
            let response = GatewayBindingTransport.send(request).await?;
            if attach {
                interrupt.cancel();
            }
            Ok(response)
        })
    }
}

pub(super) fn custody_with_attach_interrupt(
    caller_key: String,
    interrupt: Option<CancellationToken>,
) -> Result<GatewayCustody> {
    let transport: Arc<dyn HttpTransport + Send + Sync> = match interrupt {
        Some(interrupt) => Arc::new(AttachInterrupt(interrupt)),
        None => Arc::new(GatewayBindingTransport),
    };
    Ok(GatewayCustody::with_http_transport(
        transport,
        SensitiveBytes::new(caller_key.into_bytes()),
        |kind| (kind == "openai").then_some(&["authorization"]),
    )?)
}

#[wasm_bindgen]
pub async fn gateway_version(caller_key: String) -> std::result::Result<u16, JsValue> {
    plakous::runtime::scope(Arc::new(WorkerRuntime::new()), Arc::new(UtcClock), async {
        let result = async {
            Ok::<_, Box<dyn std::error::Error>>(
                custody(caller_key)?
                    .custodian()
                    .relay()
                    .version(&RelayClient::call_control())
                    .await?,
            )
        }
        .await;
        result.map_err(|_| JsValue::from_str("gateway version negotiation failed"))
    })
    .await
}

#[wasm_bindgen]
pub async fn run_gateway_proof(caller_key: String) -> std::result::Result<(), JsValue> {
    plakous::runtime::scope(
        Arc::new(WorkerRuntime::new()),
        Arc::new(UtcClock),
        proof(caller_key),
    )
    .await
    .map_err(|error| JsValue::from_str(&error.to_string()))
}

async fn exchange(relay: &RelayClient, case: &str) -> Result<RelayResponse> {
    let limits = Limits {
        max_response_chunk_bytes: 5,
        ..Limits::default()
    };
    let placeholder = custodied_placeholder("fixture", &"11".repeat(32), 1);
    let headers = [("authorization".parse()?, placeholder.as_slice().try_into()?)]
        .into_iter()
        .collect();
    let request = Request::new(
        Origin::parse("https://upstream.invalid")?,
        "POST".parse()?,
        "/stream",
        headers,
        case.as_bytes().to_vec().into(),
        &limits,
    )?;
    Ok(relay
        .execute(&limits, request, RelayClient::call_control())
        .await?)
}

async fn proof(caller_key: String) -> Result<()> {
    let transport = custody(caller_key)?.transport();
    let relay = transport
        .gateway()
        .ok_or("custody did not bind the route")?;
    let mut response = exchange(relay, "complete").await?;
    require(response.status().as_u16() == 201, "upstream status changed")?;
    require(
        response
            .headers()
            .get("content-type")
            .is_some_and(|value| value == "text/plain"),
        "upstream response head was not preserved",
    )?;
    for expected in [b"first".as_slice(), b"last"] {
        let frame = response.next_frame().await.ok_or("missing data frame")??;
        require(
            matches!(frame, RelayBodyFrame::Data(data) if data.as_ref() == expected),
            "upstream data changed",
        )?;
    }
    require(
        response.next_frame().await.is_none(),
        "complete End did not finish the stream",
    )?;

    require(
        exchange(relay, "bad-head").await.is_err(),
        "invalid upstream head accepted",
    )?;
    for case in ["chunk-limit", "missing-end", "trailing-bytes"] {
        let mut response = exchange(relay, case).await?;
        if case != "chunk-limit" {
            require(
                matches!(
                    response.next_frame().await,
                    Some(Ok(RelayBodyFrame::Data(_)))
                ),
                "missing initial data frame",
            )?;
        }
        require(matches!(response.next_frame().await, Some(Err(_))), case)?;
        require(
            response.next_frame().await.is_none(),
            "failed stream did not close",
        )?;
    }
    Ok(())
}
