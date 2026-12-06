use super::*;
use crate::gateway::protocol::GatewayAccount;

fn allocate(records: &Records, caller: &str) -> Result<Arc<Journal>, GatewayRefusal> {
    let scope = Reserve {
        account: GatewayAccount::new("example/work").unwrap(),
        operation: new_instance().unwrap(),
        attempt: 0,
        relay_scope: crate::gateway::protocol::HexDigest::from_bytes(&[3; 32]),
        deadline_unix_ms: u64::MAX,
    };
    let id = Journal::reserve(
        records,
        &new_instance().unwrap(),
        scope,
        caller.to_owned(),
        Some([1; 32]),
        CancellationToken::new(),
        None,
        RESERVATION_LIFETIME,
        Box::new(|_| {}),
    )?;
    Ok(lock(records).get(&id.id).unwrap().clone())
}

#[tokio::test(start_paused = true)]
async fn unclaimed_cancel_proves_no_send_and_expiry_removes_the_proof() {
    let records = Records::default();
    let journal = allocate(&records, "caller").unwrap();
    assert!(journal.authorized("caller", Some([1; 32])));
    assert!(!journal.authorized("caller", Some([2; 32])));
    assert!(!journal.authorized("other", Some([1; 32])));
    assert!(journal.attach(0).is_err());
    assert!(matches!(journal.cancel(true), Ok(Cancelled::NotStarted)));
    assert!(matches!(journal.cancel(true), Ok(Cancelled::NotStarted)));
    assert!(journal.claim().is_err());
    tokio::time::advance(RESERVATION_LIFETIME).await;
    assert!(journal.cancel(true).is_err());
    tokio::task::yield_now().await;
    assert!(lock(&records).is_empty());
}

#[tokio::test(start_paused = true)]
async fn one_producer_survives_detach_and_readers_are_superseded_at_boundaries() {
    let records = Records::default();
    let journal = allocate(&records, "caller").unwrap();
    let (producer, initial) = journal.claim().unwrap();
    assert!(journal.claim().is_err());
    drop(initial);
    producer.append(Bytes::from_static(b"head"), false).unwrap();
    producer.append(Bytes::from_static(b"data"), false).unwrap();
    assert!(journal.attach(1).is_err());
    assert!(journal.attach(9).is_err());
    let mut slow = journal.attach(0).unwrap();
    let mut current = journal.attach(4).unwrap();
    assert!(slow.next().await.is_none());
    assert_eq!(current.next().await.unwrap(), b"data"[..]);
    producer.append(Bytes::from_static(b"end"), true).unwrap();
    assert!(matches!(journal.cancel(true), Ok(Cancelled::Claimed)));
    assert_eq!(current.next().await.unwrap(), b"end"[..]);
    assert!(current.next().await.is_none());
    assert!(journal.attach(11).unwrap().next().await.is_none());
    tokio::time::advance(RETENTION).await;
    assert!(journal.attach(0).is_err());
    tokio::task::yield_now().await;
    assert!(lock(&records).is_empty());
}

#[tokio::test(start_paused = true)]
async fn cut_purges_frames_and_reservations_charge_bounded_capacity() {
    let records = Records::default();
    let journal = allocate(&records, "caller").unwrap();
    let unclaimed = allocate(&records, "caller").unwrap();
    let (producer, mut reader) = journal.claim().unwrap();
    assert!(
        producer
            .append(Bytes::from(vec![0; TRANSMISSION_BYTES]), false)
            .is_err()
    );
    producer.append(Bytes::from_static(b"head"), false).unwrap();
    producer.append(Bytes::from_static(b"end"), true).unwrap();
    journal.cut.cancel();
    assert!(reader.next().await.is_none());
    assert!(journal.attach(0).is_err());
    tokio::task::yield_now().await;
    assert_eq!(lock(&journal.state).frames.capacity(), 0);
    tokio::time::advance(RESERVATION_LIFETIME).await;
    tokio::task::yield_now().await;
    assert!(allocate(&records, "caller").is_ok());
    assert!(unclaimed.claim().is_err());
}

#[tokio::test(start_paused = true)]
async fn live_byte_charges_survive_delivery_until_retention_expires() {
    let records = Records::default();
    let journals: Vec<_> = (0..128)
        .map(|_| allocate(&records, "caller").unwrap())
        .collect();
    let (first, mut reader) = journals[0].claim().unwrap();
    let (second, _) = journals[1].claim().unwrap();
    let (third, _) = journals[2].claim().unwrap();
    let data = Bytes::from(vec![0; 24 * 1024 * 1024]);
    first.append(data.clone(), false).unwrap();
    second.append(data.clone(), false).unwrap();
    assert!(third.append(data.clone(), false).is_err());
    first.append(Bytes::from_static(b"end"), true).unwrap();
    drop(reader.next().await.unwrap());
    drop(reader.next().await.unwrap());
    assert!(reader.next().await.is_none());
    assert!(third.append(data.clone(), false).is_err());
    assert!(
        journals[0]
            .attach(24 * 1024 * 1024 + 3)
            .unwrap()
            .next()
            .await
            .is_none()
    );
    assert!(third.append(data.clone(), false).is_err());
    tokio::time::advance(RETENTION).await;
    journals[0].expire().await;
    third.append(data, false).unwrap();
}

#[tokio::test(start_paused = true)]
async fn fresh_reader_can_replay_from_zero_after_end_was_delivered() {
    let records = Records::default();
    let journal = allocate(&records, "caller").unwrap();
    let (producer, mut reader) = journal.claim().unwrap();
    producer.append(Bytes::from_static(b"head"), false).unwrap();
    producer.append(Bytes::from_static(b"end"), true).unwrap();
    assert_eq!(reader.next().await.unwrap(), b"head"[..]);
    assert_eq!(reader.next().await.unwrap(), b"end"[..]);
    assert!(reader.next().await.is_none());
    // The HTTP writer polled all bytes, but the caller only received Head.
    drop(reader);
    let mut resumed = journal.attach(4).unwrap();
    assert_eq!(resumed.next().await.unwrap(), b"end"[..]);
    assert!(resumed.next().await.is_none());
    tokio::time::advance(Duration::from_secs(5)).await;
    let mut fresh = journal.attach(0).unwrap();
    assert_eq!(fresh.next().await.unwrap(), b"head"[..]);
    assert_eq!(fresh.next().await.unwrap(), b"end"[..]);
    assert!(fresh.next().await.is_none());
    tokio::time::advance(RETENTION).await;
    tokio::task::yield_now().await;
    assert!(journal.attach(4).is_err());
    assert_eq!(journal.output.bytes.load(Ordering::Acquire), 0);
}

#[tokio::test(start_paused = true)]
async fn waiting_for_claim_is_bounded_by_reservation_expiry() {
    let records = Records::default();
    let journal = allocate(&records, "caller").unwrap();
    assert!(journal.wait_claim(1).await.is_err());
    let waiter = tokio::spawn({
        let journal = journal.clone();
        async move { journal.wait_claim(0).await }
    });
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());
    let (_producer, _reader) = journal.claim().unwrap();
    waiter.await.unwrap().unwrap();

    let stale = allocate(&records, "caller").unwrap();
    assert!(stale.wait_claim(0).await.is_err());
    assert!(stale.attach(0).is_err());
}

#[tokio::test(start_paused = true)]
async fn active_cancel_cannot_deliver_new_data_or_record_complete() {
    let records = Records::default();
    let journal = allocate(&records, "caller").unwrap();
    let (producer, mut reader) = journal.claim().unwrap();
    assert!(matches!(journal.cancel(true), Ok(Cancelled::Claimed)));
    assert!(!journal.cancel.is_cancelled());
    assert!(matches!(journal.cancel(false), Ok(Cancelled::Claimed)));
    assert!(producer.append(Bytes::from_static(b"late"), false).is_err());
    producer
        .append(Bytes::from_static(b"complete"), true)
        .unwrap();
    let cancelled = Frame::End(RelayEnd::Cancelled {}).encode().unwrap();
    assert_eq!(reader.next().await.unwrap(), cancelled);
    assert!(reader.next().await.is_none());
}
