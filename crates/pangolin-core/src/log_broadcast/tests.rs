use std::time::Duration;

use super::LogBroadcast;

/// Block on a future from a non-async test.
fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(fut)
}

/// The whole point of the wrapper: with nobody listening, a send
/// must not reach the channel — the channel's tail lock is the cost
/// the request path used to pay on every request.
#[test]
fn send_without_subscribers_is_skipped() {
    let tx = LogBroadcast::<u32>::new(16);
    assert_eq!(tx.subscribers(), 0);

    for i in 0..10 {
        assert_eq!(tx.send(i), None, "a send without subscribers goes nowhere");
    }

    assert_eq!(
        tx.send_attempts(),
        0,
        "no send may reach the channel while nobody listens — \
         that is the lock the request path no longer pays"
    );
}

/// A subscriber sees the entries — the wrapper must not change the
/// stream's contents.
#[test]
fn subscriber_receives_the_entry() {
    let tx = LogBroadcast::<u32>::new(16);
    let mut sub = tx.subscribe();

    assert_eq!(tx.subscribers(), 1);
    assert_eq!(tx.send(7), Some(1));

    let received = block_on(async {
        tokio::time::timeout(Duration::from_secs(1), sub.recv())
            .await
            .expect("recv timed out")
            .expect("the channel closed unexpectedly")
    });
    assert_eq!(received, 7);
}

/// The count follows the live subscriptions: it goes up when a
/// subscription is made and back down when it is dropped.
#[test]
fn subscriber_count_tracks_the_live_subscriptions() {
    let tx = LogBroadcast::<u32>::new(16);
    assert_eq!(tx.subscribers(), 0);

    let first = tx.subscribe();
    let second = tx.subscribe();
    assert_eq!(tx.subscribers(), 2);

    drop(first);
    assert_eq!(tx.subscribers(), 1);

    drop(second);
    assert_eq!(tx.subscribers(), 0);
}

/// After the last subscriber is gone the channel is skipped again —
/// the guard has to decrement the count, or the request path would
/// keep paying the lock for nobody.
#[test]
fn send_is_skipped_again_after_the_last_subscriber_is_dropped() {
    let tx = LogBroadcast::<u32>::new(16);
    let sub = tx.subscribe();

    assert_eq!(tx.send(1), Some(1));
    assert_eq!(tx.send_attempts(), 1);

    drop(sub);
    assert_eq!(tx.subscribers(), 0);
    assert_eq!(tx.send(2), None);
    assert_eq!(
        tx.send_attempts(),
        1,
        "the dropped subscription must put the request path back on \
         the lock-free path"
    );
}

/// A subscription keeps working after another one is dropped — the
/// guard of one subscription must not take the count of the other
/// with it.
#[test]
fn dropping_one_subscription_keeps_the_other_alive() {
    let tx = LogBroadcast::<u32>::new(16);
    let first = tx.subscribe();
    let mut second = tx.subscribe();

    drop(first);
    assert_eq!(tx.subscribers(), 1);
    assert_eq!(tx.send(3), Some(1));

    let received = block_on(async {
        tokio::time::timeout(Duration::from_secs(1), second.recv())
            .await
            .expect("recv timed out")
            .expect("the channel closed unexpectedly")
    });
    assert_eq!(received, 3);
}
