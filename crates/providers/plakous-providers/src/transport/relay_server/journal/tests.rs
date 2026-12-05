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
    assert!(matches!(journal.cancel(), Ok(Cancelled::NotStarted)));
    assert!(matches!(journal.cancel(), Ok(Cancelled::NotStarted)));
    assert!(journal.claim().is_err());
    tokio::time::advance(RESERVATION_LIFETIME).await;
    assert!(journal.cancel().is_err());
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
    assert!(matches!(journal.cancel(), Ok(Cancelled::Claimed)));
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
    assert!(matches!(
        allocate(&records, "caller"),
        Err(GatewayRefusal::Busy { .. })
    ));
    for index in 0..6 {
        allocate(&records, &index.to_string()).unwrap();
    }
    assert!(matches!(
        allocate(&records, "another"),
        Err(GatewayRefusal::Busy { .. })
    ));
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
async fn active_cancel_cannot_deliver_new_data_or_record_complete() {
    let records = Records::default();
    let journal = allocate(&records, "caller").unwrap();
    let (producer, mut reader) = journal.claim().unwrap();
    assert!(matches!(journal.cancel(), Ok(Cancelled::Claimed)));
    assert!(producer.append(Bytes::from_static(b"late"), false).is_err());
    producer
        .append(Bytes::from_static(b"complete"), true)
        .unwrap();
    let cancelled = Frame::End(RelayEnd::Cancelled {}).encode().unwrap();
    assert_eq!(reader.next().await.unwrap(), cancelled);
    assert!(reader.next().await.is_none());
}
