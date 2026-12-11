use super::*;

/// The collector keeps the `limit` best items — not the first
/// `limit` items it saw.
#[test]
fn topn_keeps_the_best_items() {
    let mut top = TopN::new(3);
    for value in [5, 1, 9, 7, 3] {
        top.offer(value);
    }
    assert_eq!(top.into_best_first(), vec![9, 7, 5]);
}

/// A limit of zero keeps nothing — not even the first item.
#[test]
fn topn_with_a_zero_limit_keeps_nothing() {
    let mut top = TopN::new(0);
    top.offer(42);
    assert!(top.into_best_first().is_empty());
}

/// The result comes back best first, so the caller does not have
/// to sort it again.
#[test]
fn topn_returns_the_items_best_first() {
    let mut top = TopN::new(4);
    for value in [2, 10, 6] {
        top.offer(value);
    }
    assert_eq!(top.into_best_first(), vec![10, 6, 2]);
}

/// Fewer items than the limit: everything is kept, in order.
#[test]
fn topn_keeps_everything_when_the_stream_is_short() {
    let mut top = TopN::new(10);
    top.offer(1);
    top.offer(2);
    assert_eq!(top.into_best_first(), vec![2, 1]);
}
