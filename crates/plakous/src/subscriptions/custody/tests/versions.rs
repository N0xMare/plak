use super::*;
use plakous_providers::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture, CustodySlot,
    CustodyStatus, ExpectedFence, IdentityDigest, RefreshRequest,
};

struct ReadySlot;

impl CredentialCustodian for ReadySlot {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            let mut facts = AccountFacts::signed_out(slot.clone());
            facts.status = CustodyStatus::Ready;
            facts.generation = Some(
                plakous_providers::auth::CredentialGeneration::new(1)
                    .map_err(|_| CustodyError::Internal)?,
            );
            facts.account_binding = Some(IdentityDigest::from_bytes([3; 32]));
            facts.credential_authority = Some(IdentityDigest::from_bytes([4; 32]));
            Ok(facts)
        })
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            let facts = self.facts(slot).await?;
            let RefreshRequest::IfDue { expected } = request else {
                return Err(CustodyError::Internal);
            };
            facts.check_fence(&expected)?;
            Ok(facts)
        })
    }

    fn fields<'a>(
        &'a self,
        _: &'a CustodySlot,
        _: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async { Err(CustodyError::Internal) })
    }
}

#[tokio::test]
async fn native_custody_accepts_v2_and_v3_but_refuses_v1() -> TestResult {
    let slot = ReadySlot;
    let accounts = [
        "claude",
        "openai",
        "anthropic",
        "openrouter",
        "xai-api",
        "codex",
        "codex/work",
        "grok",
    ];
    for version in [1, 2, 3] {
        let mut local = LocalCustody::new(new_instance().ok_or("gateway instance")?);
        for kind in accounts.into_iter().filter(|name| !name.contains('/')) {
            local = local.with_kind(kind, Arc::new(ReadySlot), &[]);
        }
        let server = InProcessGateway::server(local, crate::gateway::server::http1_upstream()?);
        let endpoint = advertised_gateway_endpoint(server, vec![version])?;
        let gateway = GatewayCustody::connect(endpoint, None, |_| None)?;
        let remote = gateway.custodian();
        for name in accounts {
            let slot_id = CustodySlot::new(name)?;
            let wanted = slot.facts(&slot_id).await?;
            let request = RefreshRequest::IfDue {
                expected: wanted.expected_fence().ok_or("fixture fence")?,
            };
            for answer in [
                remote.facts(&slot_id).await,
                remote.refresh(&slot_id, request).await,
            ] {
                if version == 1 {
                    assert!(
                        matches!(answer, Err(CustodyError::VersionMismatch { supported }) if supported == [1])
                    );
                } else {
                    assert_eq!(answer?, wanted);
                }
            }
        }
    }
    Ok(())
}
