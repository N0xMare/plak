//! In-place adoption: a session bound on the host state home's exact path
//! reads the same native subscription authority through the gateway's v2 and
//! v3 facts as through a separate local custody.

use std::sync::Arc;

use plakd_accounts::home::SecretHome as _;

use plakous::gateway::custody::{CredentialCustodian as _, CustodySlot};
use plakous::gateway::protocol::facts::{CredentialStatus, FactsReply, FactsRequest};
use plakous::gateway::protocol::{Endpoint, GatewayAccount, call};
use plakous::gateway::server::{RelayServer, http1_upstream};
use plakous::gateway::{GatewayEndpoint, InMemoryGateway, RelayClient};
use plakous::subscriptions::custody::SubscriptionCustodian;
use plakous::subscriptions::{NativeProvider, NativeSubscriptions, SubscriptionPaths};

use crate::address::GatewayAddress;
use crate::product::ProductGateway;
use crate::tests::gateway_seed::seed;

#[test]
fn v2_and_v3_preserve_native_subscription_authority() {
    let (_temporary, paths) = crate::tests::home();
    let gateway_state = crate::tests::state_for(&paths);
    let state = gateway_state.config.state_root.clone();
    for provider in [NativeProvider::Codex, NativeProvider::Xai] {
        seed(&state, provider, None, 4_000_000_000);
    }

    let body = call::encode(&FactsRequest {
        accounts: ["codex", "grok"]
            .map(|kind| GatewayAccount::new(kind).unwrap())
            .to_vec(),
    })
    .unwrap();
    let server = RelayServer::new(
        Arc::new(ProductGateway::new(
            &paths,
            Arc::clone(&gateway_state),
            None,
        )),
        http1_upstream().unwrap(),
        gateway_state.instance.clone(),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (codex_host, grok_host, v3, v2) = runtime.block_on(async {
        let (v3, v2) = versioned_facts(server, paths.home().join("test.sock"), body).await;
        let subscriptions =
            NativeSubscriptions::new(SubscriptionPaths::from_xdg_state_home(&state).unwrap());
        let codex = SubscriptionCustodian::new(subscriptions.clone(), NativeProvider::Codex);
        let grok = SubscriptionCustodian::new(subscriptions, NativeProvider::Xai);
        let codex_facts = codex
            .facts(&CustodySlot::new("codex").unwrap())
            .await
            .unwrap();
        let grok_facts = grok
            .facts(&CustodySlot::new("grok").unwrap())
            .await
            .unwrap();
        (codex_facts, grok_facts, v3.facts, v2.facts)
    });
    assert_eq!(v3.len(), 2);
    assert_eq!(v2.len(), 2);
    for (current, direct) in v3.iter().zip([&codex_host, &grok_host]) {
        assert_eq!(current.credential.status, CredentialStatus::Ready);
        assert_eq!(
            current
                .identity
                .as_ref()
                .unwrap()
                .credential_authority
                .as_str(),
            direct.credential_authority.unwrap().to_hex(),
        );
    }
    assert_eq!(
        v3[1].wire_identity.get("grok_authority_id"),
        grok_host
            .wire_identity
            .get("grok_authority_id")
            .map(String::as_str),
    );
    // V2 already used profile-and-slot authority. Only v1 used the store
    // path; v3 changes relay delivery, not subscription authority.
    for (current, previous) in v3.iter().zip(v2) {
        assert_eq!(current.account, previous.account);
        assert_eq!(current.identity, previous.identity);
        assert_eq!(current.credential, previous.credential);
        assert_eq!(current.wire_identity, previous.wire_identity);
    }
}

async fn versioned_facts(
    server: RelayServer<ProductGateway>,
    socket: std::path::PathBuf,
    body: Vec<u8>,
) -> (FactsReply, FactsReply) {
    use plakous::gateway::server::Peer;
    let in_process = server.clone();
    let endpoint = GatewayEndpoint::InMemory(InMemoryGateway::new(move |io| {
        let server = in_process.clone();
        tokio::spawn(async move {
            server.serve(io, Peer::InProcess).await.unwrap();
        });
    }));
    let relay = RelayClient::new(endpoint, None).unwrap();
    let control = RelayClient::call_control();
    assert_eq!(relay.version(&control).await.unwrap(), 3);
    let v3: FactsReply = call::decode(
        &relay
            .call(Endpoint::Facts, body.clone(), &control)
            .await
            .unwrap(),
    )
    .unwrap();

    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let accepted = tokio::spawn(async move {
        let (io, _) = listener.accept().await.unwrap();
        server
            .serve(io, Peer::Unix { same_user: true })
            .await
            .unwrap();
    });
    let v2 = tokio::task::spawn_blocking(move || {
        let reply = crate::client::exchange(
            &GatewayAddress::Unix(socket),
            None,
            "POST",
            "/v2/facts",
            &body,
        )
        .unwrap();
        assert_eq!(reply.status, 200);
        call::decode::<FactsReply>(&reply.body).unwrap()
    })
    .await
    .unwrap();
    accepted.await.unwrap();

    (v3, v2)
}
