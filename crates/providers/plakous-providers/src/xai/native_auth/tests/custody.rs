//! Local custody of the stored SuperGrok login: facts equal to the route
//! binding, fields under the Ready lease, and the single writer's refresh.

use crate::auth::custody::local;
use crate::auth::custody::{CustodySlot, CustodyStatus};
use crate::native_auth_fixture::custody as suite;

use super::*;

#[tokio::test]
async fn custody_fields_match_the_exact_resolution_while_evidence_remains_redacted() -> TestResult {
    let (temp, manager, peer) = seeded(3600).await?;
    let (result, requests) = exchange(
        &peer,
        [catalog()],
        manager.resolve_model_with_evidence(
            XAI_GROK_PRIMARY_CODING_MODEL,
            peer.client.clone(),
            StandardXaiHttpConfig::default(),
        ),
    )
    .await?;
    let (_, evidence) = result?;
    assert!(requests[0].starts_with(&format!("GET {CATALOG_PATH} HTTP/1.1\r\n")));
    let rendered = format!("{evidence:?} {}", serde_json::to_string(&evidence)?);
    for secret in [
        "fixture-subject",
        "fixture-access",
        "fixture-refresh",
        temp.path().to_string_lossy().as_ref(),
        CATALOG_PATH,
    ] {
        assert!(!rendered.contains(secret));
    }
    let slot = CustodySlot::new("grok")?;
    let facts = local::facts(&manager, &slot).await?;
    assert_eq!(facts.status, CustodyStatus::Ready);
    assert_eq!(
        facts.account_binding.map(|digest| *digest.as_bytes()),
        Some(*evidence.account_fingerprint().bytes())
    );
    assert_eq!(
        facts.credential_authority.map(|digest| *digest.as_bytes()),
        Some(*evidence.credential_authority_binding().bytes())
    );
    assert_eq!(
        facts.generation.map(CredentialGeneration::get),
        Some(evidence.selected_credential_generation())
    );
    assert_eq!(
        facts
            .wire_identity
            .get(SUPERGROK_SELECTION_EPOCH_IDENTITY)
            .map(String::as_str),
        Some(evidence.credential_selection_epoch())
    );
    assert_eq!(
        facts
            .wire_identity
            .get(SUPERGROK_SUBJECT_IDENTITY)
            .map(String::as_str),
        Some("fixture-subject")
    );
    suite::fields_hold_exact_fence(
        &manager,
        &slot,
        &[
            ("authorization", b"Bearer fixture-access"),
            ("x-userid", b"fixture-subject"),
        ],
    )
    .await?;
    suite::rejection_names_current_selection(&manager, &slot).await
}
