use futures::FutureExt;
use oinq::frame::{FrameBudget, FrameError, FrameLimit, FramedReader};
use tokio::io::AsyncWriteExt;

fn limit(bytes: usize) -> FrameLimit {
    FrameLimit::new(bytes).expect("valid frame limit")
}

fn wire(payload: &[u8]) -> Vec<u8> {
    let mut bytes = u32::try_from(payload.len())
        .expect("test payload fits u32")
        .to_be_bytes()
        .to_vec();
    bytes.extend_from_slice(payload);
    bytes
}

fn assert_exhausted(result: Result<Option<oinq::frame::Frame>, FrameError>) {
    match result {
        Err(FrameError::BudgetExhausted { .. }) => {}
        other => panic!("expected budget exhaustion, got {other:?}"),
    }
}

#[tokio::test]
async fn concurrent_readers_share_one_budget() {
    let budget = FrameBudget::new(8);
    let first_wire = wire(b"aaaaa");
    let mut first = FramedReader::with_budget(&first_wire[..], limit(8), &budget);
    let first_frame = first.read().await.expect("first frame").expect("frame");
    assert_eq!(first_frame.as_bytes(), b"aaaaa");

    let accounted = budget.used();
    assert!((5..=8).contains(&accounted), "accounted {accounted}");
    let available = budget.available();
    assert_eq!(available, 8 - accounted);

    let failing_wire = wire(&vec![b'b'; available + 1]);
    let mut failing = FramedReader::with_budget(&failing_wire[..], limit(8), budget.clone());
    assert_exhausted(failing.read().await);

    let fitting_wire = wire(&vec![b'c'; available]);
    let mut fitting = FramedReader::with_budget(&fitting_wire[..], limit(8), &budget);
    let fitting_frame = fitting.read().await.expect("fitting frame").expect("frame");
    assert_eq!(fitting_frame.as_bytes(), vec![b'c'; available]);
    assert_eq!(budget.used(), 8);

    drop(fitting_frame);
    drop(first_frame);
    assert_eq!(budget.used(), 0);
}

#[tokio::test]
async fn exact_budget_is_accepted_and_zero_budget_allows_empty_frames() {
    let budget = FrameBudget::new(5);
    let bytes = wire(b"abcde");
    let mut reader = FramedReader::with_budget(&bytes[..], limit(5), &budget);
    reader
        .recycle(Vec::with_capacity(5))
        .expect("account recycled capacity");
    assert_eq!(budget.used(), 5);
    let frame = reader.read().await.expect("exact frame").expect("frame");
    assert_eq!(frame.as_bytes(), b"abcde");
    assert_eq!(budget.used(), 5);
    drop(frame);
    assert_eq!(budget.used(), 0);

    let budget = FrameBudget::new(0);
    let bytes = wire(b"");
    let mut reader = FramedReader::with_budget(&bytes[..], limit(0), &budget);
    assert_eq!(
        reader
            .read()
            .await
            .expect("empty frame")
            .expect("frame")
            .as_bytes(),
        b""
    );
    let bytes = wire(b"x");
    let mut reader = FramedReader::with_budget(&bytes[..], limit(1), &budget);
    assert_exhausted(reader.read().await);
}

#[tokio::test]
async fn partial_reads_and_cancellation_hold_accounting_until_release() {
    let budget = FrameBudget::new(8);
    let (mut peer, io) = tokio::io::duplex(32);
    let mut reader = FramedReader::with_budget(io, limit(8), &budget);
    peer.write_all(&5u32.to_be_bytes()).await.expect("header");
    peer.write_all(b"ab").await.expect("partial payload");
    assert!(reader.read().now_or_never().is_none());

    let accounted = budget.used();
    assert!((5..=8).contains(&accounted), "accounted {accounted}");
    let need = budget.available() + 1;
    let other_wire = wire(&vec![b'x'; need]);
    let mut other = FramedReader::with_budget(&other_wire[..], limit(8), budget.clone());
    assert_exhausted(other.read().await);

    peer.write_all(b"cde").await.expect("remaining payload");
    let frame = reader.read().await.expect("resumed frame").expect("frame");
    assert_eq!(frame.as_bytes(), b"abcde");
    assert_eq!(budget.used(), accounted);
    drop(frame);
    assert_eq!(budget.used(), 0);

    let (mut peer, io) = tokio::io::duplex(32);
    let mut reader = FramedReader::with_budget(io, limit(8), &budget);
    peer.write_all(&5u32.to_be_bytes()).await.expect("header");
    peer.write_all(b"a").await.expect("partial payload");
    assert!(reader.read().now_or_never().is_none());
    assert!(budget.used() > 0);
    drop(reader);
    assert_eq!(budget.used(), 0);
}

#[tokio::test]
async fn frame_and_budgeted_buffer_release_accounting_on_drop() {
    let budget = FrameBudget::new(8);

    let bytes = wire(b"frame");
    let frame = FramedReader::with_budget(&bytes[..], limit(8), &budget)
        .read()
        .await
        .expect("frame")
        .expect("payload");
    assert!(budget.used() > 0);
    drop(frame);
    assert_eq!(budget.used(), 0);

    let bytes = wire(b"buffer");
    let frame = FramedReader::with_budget(&bytes[..], limit(8), &budget)
        .read()
        .await
        .expect("frame")
        .expect("payload");
    let accounted = budget.used();
    let buffer = frame.into_budgeted_bytes();
    assert!(buffer.is_budgeted());
    assert_eq!(budget.used(), accounted);
    drop(buffer);
    assert_eq!(budget.used(), 0);

    let bytes = wire(b"vector");
    let frame = FramedReader::with_budget(&bytes[..], limit(8), &budget)
        .read()
        .await
        .expect("frame")
        .expect("payload");
    assert!(budget.used() > 0);
    let vector = frame.into_budgeted_bytes().into_vec();
    assert_eq!(vector, b"vector");
    assert_eq!(budget.used(), 0);
}

#[tokio::test]
async fn recycling_preserves_accounting_until_reader_release() {
    let budget = FrameBudget::new(8);
    let bytes = wire(b"abcde");
    let mut reader = FramedReader::with_budget(&bytes[..], limit(8), &budget);
    let frame = reader.read().await.expect("frame").expect("payload");
    let accounted = budget.used();
    let buffer = frame.into_budgeted_bytes();
    reader
        .recycle(buffer)
        .expect("transfer reservation to reader");
    assert_eq!(budget.used(), accounted);

    let need = budget.available() + 1;
    let other_wire = wire(&vec![b'x'; need]);
    let mut other = FramedReader::with_budget(&other_wire[..], limit(8), &budget);
    assert_exhausted(other.read().await);

    drop(reader);
    assert_eq!(budget.used(), 0);

    let mut recovered = FramedReader::with_budget(&other_wire[..], limit(8), &budget);
    let frame = recovered
        .read()
        .await
        .expect("recovered frame")
        .expect("frame");
    assert_eq!(frame.as_bytes(), vec![b'x'; need]);
    drop(frame);
    assert_eq!(budget.used(), 0);
}

#[tokio::test]
async fn recycled_vec_is_accounted_by_capacity_not_length() {
    let budget = FrameBudget::new(8);
    let (mut peer, io) = tokio::io::duplex(16);
    let mut reader = FramedReader::with_budget(io, limit(8), &budget);
    reader
        .recycle(Vec::with_capacity(6))
        .expect("reserve recycled capacity");
    assert_eq!(budget.used(), 6);

    peer.write_all(&1u32.to_be_bytes()).await.expect("header");
    peer.write_all(b"x").await.expect("payload");
    let frame = reader.read().await.expect("frame").expect("payload");
    assert_eq!(frame.as_bytes(), b"x");
    assert_eq!(budget.used(), 6);
    drop(frame);
    assert_eq!(budget.used(), 0);
}

#[tokio::test]
async fn frame_limit_is_checked_before_shared_reservation() {
    let budget = FrameBudget::new(16);
    let bytes = wire(b"123456");
    let mut reader = FramedReader::with_budget(&bytes[..], limit(5), &budget);
    assert!(matches!(
        reader.read().await,
        Err(FrameError::TooLarge { .. })
    ));
    assert_eq!(budget.used(), 0);

    let budget = FrameBudget::new(0);
    let bytes = wire(b"uncapped");
    let mut reader = FramedReader::new(&bytes[..], limit(16));
    let frame = reader
        .read()
        .await
        .expect("default frame")
        .expect("payload");
    assert_eq!(frame.as_bytes(), b"uncapped");
    assert_eq!(budget.used(), 0);
}

#[tokio::test]
async fn recycling_replaces_reserved_spares_without_leaking_charge() {
    let budget = FrameBudget::new(8);
    let bytes = wire(b"");
    let mut reader = FramedReader::with_budget(&bytes[..], limit(8), &budget);

    reader
        .recycle(Vec::with_capacity(8))
        .expect("initial spare");
    assert_eq!(budget.used(), 8);
    reader.recycle(Vec::with_capacity(3)).expect("shrink spare");
    assert_eq!(budget.used(), 3);
    reader.recycle(Vec::with_capacity(8)).expect("grow spare");
    assert_eq!(budget.used(), 8);
    drop(reader);
    assert_eq!(budget.used(), 0);
}

#[tokio::test]
async fn recycling_a_frame_transfers_its_reservation_in_one_call() {
    let budget = FrameBudget::new(8);
    let bytes = wire(b"abcde");
    let mut reader = FramedReader::with_budget(&bytes[..], limit(8), &budget);
    let frame = reader.read().await.expect("frame").expect("payload");
    let accounted = budget.used();
    reader.recycle(frame).expect("recycle frame");
    assert_eq!(budget.used(), accounted);
    drop(reader);
    assert_eq!(budget.used(), 0);
}

#[tokio::test]
async fn recycling_onto_another_budget_recharges_before_release() {
    let first_budget = FrameBudget::new(8);
    let second_budget = FrameBudget::new(8);
    let first_wire = wire(b"abcd");
    let second_wire = wire(b"wxyz");

    let mut source = FramedReader::with_budget(&second_wire[..], limit(8), &second_budget);
    let frame = source.read().await.expect("frame").expect("payload");
    let buffer = frame.into_budgeted_bytes();
    let buffer_capacity = buffer.capacity();
    assert!(second_budget.used() > 0);

    let mut target = FramedReader::with_budget(&first_wire[..], limit(8), &first_budget);
    target.recycle(Vec::with_capacity(6)).expect("held spare");
    target.recycle(buffer).expect("transfer budget");
    assert_eq!(second_budget.used(), 0);
    assert_eq!(first_budget.used(), buffer_capacity);
    drop(target);
    assert_eq!(first_budget.used(), 0);
}
