use std::sync::Mutex;

use plakous_model::subscription_limit::{
    InMemorySubscriptionRequestGate, SubscriptionRequestLimits, SystemSubscriptionGateClock,
};

use super::*;
use crate::auth::CredentialGeneration;
use crate::auth::custody::{CustodyFuture, CustodyStatus};

/// Holds one Ready credential; a refresh after rejection moves to
/// `next_generation` when set.
struct FakeCustodian {
    facts: Mutex<AccountFacts>,
    next_generation: Option<u64>,
    rejections: Mutex<u32>,
}

fn facts(generation: u64) -> AccountFacts {
    let mut facts = AccountFacts::signed_out(CustodySlot::new("codex").unwrap());
    facts.status = CustodyStatus::Ready;
    facts.generation = Some(CredentialGeneration::new(generation).unwrap());
    facts.account_binding = Some(IdentityDigest::from_bytes([7; 32]));
    facts
}

impl FakeCustodian {
    fn new(next_generation: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            facts: Mutex::new(facts(1)),
            next_generation,
            rejections: Mutex::new(0),
        })
    }
}

impl CredentialCustodian for FakeCustodian {
    fn facts<'a>(&'a self, _: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        let facts = self.facts.lock().unwrap().clone();
        Box::pin(async move { Ok(facts) })
    }

    fn refresh<'a>(
        &'a self,
        _: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        let mut facts = self.facts.lock().unwrap();
        if let (RefreshRequest::AfterRejection { .. }, Some(next)) = (request, self.next_generation)
        {
            *self.rejections.lock().unwrap() += 1;
            *facts = self::facts(next);
        }
        let facts = facts.clone();
        Box::pin(async move { Ok(facts) })
    }

    fn fields<'a>(
        &'a self,
        _: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        let checked = self.facts.lock().unwrap().check_fence(expected);
        Box::pin(async move { checked.map(|()| CredentialFields::new()) })
    }
}

fn gate() -> Arc<InMemorySubscriptionRequestGate> {
    Arc::new(InMemorySubscriptionRequestGate::new(
        SubscriptionRequestLimits::new(0, 0, 4, 1_000, None, 0).unwrap(),
        Arc::new(SystemSubscriptionGateClock::default()),
    ))
}

fn dispatched(gate: &InMemorySubscriptionRequestGate) -> u32 {
    gate.snapshot()
        .unwrap()
        .class(SubscriptionRequestClass::Inference)
        .dispatched()
}

fn guard(
    custodian: Arc<FakeCustodian>,
    gate: &Arc<InMemorySubscriptionRequestGate>,
) -> DispatchGuard {
    DispatchGuard::new(
        custodian,
        CustodySlot::new("codex").unwrap(),
        Some(Arc::clone(gate) as Arc<dyn SubscriptionRequestGate>),
    )
}

#[tokio::test]
async fn only_proof_of_no_send_refunds_an_authorized_permit() {
    let gate = gate();
    let guard = guard(FakeCustodian::new(None), &gate);

    let mut unsent = guard
        .admit(SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    unsent.fields().await.unwrap();
    assert_eq!(dispatched(&gate), 1);
    let _ = unsent.settle(TransmissionFact::NotStarted);
    assert_eq!(dispatched(&gate), 0);

    for fact in [
        TransmissionFact::RequestIncomplete,
        TransmissionFact::MayHaveTransmitted,
    ] {
        let mut sent = guard
            .admit(SubscriptionRequestClass::Inference, 10)
            .await
            .unwrap();
        sent.fields().await.unwrap();
        let _ = sent.settle(fact);
    }
    assert_eq!(dispatched(&gate), 2);

    // A permit never authorized is not dispatched, so there is nothing to refund.
    let idle = guard
        .admit(SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    let _ = idle.settle(TransmissionFact::NotStarted);
    assert_eq!(dispatched(&gate), 2);
}

#[tokio::test]
async fn a_rejected_fence_gets_exactly_one_refresh_per_call() {
    let gate = gate();
    let custodian = FakeCustodian::new(Some(2));
    let template = guard(Arc::clone(&custodian), &gate);
    let mut guard = template.for_call();

    let mut first = guard
        .admit(SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    first.fields().await.unwrap();
    let rejected = first.settle(TransmissionFact::MayHaveTransmitted);

    let mut second = guard
        .on_unauthorized(&rejected, SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    assert_eq!(second.fence().generation.get(), 2);
    second.fields().await.unwrap();
    let rejected = second.settle(TransmissionFact::MayHaveTransmitted);

    assert!(matches!(
        guard
            .on_unauthorized(&rejected, SubscriptionRequestClass::Inference, 10)
            .await,
        Err(GuardError::AlreadyRefreshed)
    ));
    assert_eq!(*custodian.rejections.lock().unwrap(), 1);

    // The next logical call may claim its own refresh.
    assert!(!template.for_call().refreshed_after_rejection);
}

#[tokio::test]
async fn a_refresh_that_keeps_the_rejected_generation_refuses_unsent() {
    let gate = gate();
    let mut guard = guard(FakeCustodian::new(None), &gate);
    let mut first = guard
        .admit(SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    first.fields().await.unwrap();
    let rejected = first.settle(TransmissionFact::MayHaveTransmitted);
    assert!(matches!(
        guard
            .on_unauthorized(&rejected, SubscriptionRequestClass::Inference, 10)
            .await,
        Err(GuardError::StillRejected)
    ));
    assert_eq!(dispatched(&gate), 1);
}

#[tokio::test]
async fn fields_refuse_once_the_fence_moved_and_send_nothing() {
    let gate = gate();
    let custodian = FakeCustodian::new(None);
    let guard = guard(Arc::clone(&custodian), &gate);
    let mut admitted = guard
        .admit(SubscriptionRequestClass::Inference, 10)
        .await
        .unwrap();
    *custodian.facts.lock().unwrap() = facts(5);
    assert!(matches!(
        admitted.fields().await,
        Err(GuardError::Custody(CustodyError::FenceMoved { .. }))
    ));
    let _ = admitted.settle(TransmissionFact::NotStarted);
    assert_eq!(dispatched(&gate), 0);
}
