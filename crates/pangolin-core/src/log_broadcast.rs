//! A broadcast channel the request path can use without touching its
//! lock when nobody is listening (issue #335).
//!
//! ## Why this exists
//!
//! `tokio::sync::broadcast::Sender::send` takes the channel's tail
//! lock **before** it looks at the receiver count
//! (`tokio-1.52.3/src/sync/broadcast.rs:632`), and
//! `Sender::receiver_count` takes the same lock
//! (`broadcast.rs:837`). A gateway with no admin page open therefore
//! paid for a cross-core lock acquisition on **every** request: the
//! side channel did not take part in the forwarding decision, but it
//! still cost the forwarding path (AGENTS.md invariant 5).
//!
//! [`LogBroadcast`] keeps a count of its own — an `AtomicUsize`
//! behind an `Arc`, so the subscription guards can share it — and
//! skips the send entirely while the count is zero.
//!
//! ## The count is a hint, not a lock
//!
//! It is read and written with `Relaxed` ordering, because it only
//! decides whether a send is worth attempting. Two consequences, both
//! of them the behaviour the bare channel already had:
//!
//!   - An entry pushed in the narrow window between "the subscriber
//!     counted itself in" and "the receiver was registered with the
//!     channel" is dropped for that subscriber — before this change
//!     the channel had no receiver for it either.
//!   - A subscriber that drops its subscription concurrently with a
//!     send may still be counted for that one send. The send then
//!     finds no live receiver and drops the entry, exactly as the
//!     bare channel did.
//!
//! The ring buffer still holds every entry, so the late-join replay
//! is unaffected by either window.
//!
//! ## The guard
//!
//! A subscription owns a guard that decrements the count when it is
//! dropped. Guard and receiver live in the same struct
//! ([`LogSubscription`]) and are dropped together, so the count can
//! never reach zero while a live stream is still receiving — and the
//! subscription deliberately offers **no** way to take the receiver
//! out of it, because that would let the guard die first.

use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::broadcast;

/// A broadcast channel with a subscriber count of its own.
///
/// Wraps a `tokio::sync::broadcast::Sender` and adds the count that
/// lets the request path skip the channel's lock while nobody is
/// listening. See the module docs for what the skip costs.
pub struct LogBroadcast<T> {
    /// The channel itself. Its `tail` lock is the one the request
    /// path used to take on every push.
    tx: broadcast::Sender<T>,
    /// How many subscriptions are live right now.
    ///
    /// Behind an `Arc` because the subscription guards outlive the
    /// borrow of the channel they belong to.
    subscribers: Arc<AtomicUsize>,
    /// How many times a send actually reached the channel.
    ///
    /// Test-only: it is the proof that the request path skips the
    /// channel's lock while nobody listens.
    #[cfg(test)]
    send_attempts: AtomicUsize,
}

impl<T: Clone> LogBroadcast<T> {
    /// Build a channel with room for `capacity` entries.
    ///
    /// A capacity of 0 is raised to 1: `broadcast::channel(0)` panics,
    /// and a misconfigured `log.access_log_capacity: 0` must not take
    /// the gateway down.
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity.max(1));
        Self {
            tx,
            subscribers: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            send_attempts: AtomicUsize::new(0),
        }
    }

    /// Publish `value` to the subscribers.
    ///
    /// Returns the number of receivers the entry was handed to, or
    /// `None` when there was nobody to hand it to — which includes
    /// the case where the send was **skipped** because the subscriber
    /// count was zero. The two are indistinguishable from the
    /// caller's side on purpose: the request path does not care, and
    /// a caller that does can ask [`Self::subscribers`].
    ///
    /// Skipping is the whole point: with no subscriber there is
    /// nothing to deliver, and the bare channel's `send` would have
    /// taken its tail lock to find that out.
    pub fn send(&self, value: T) -> Option<usize> {
        if self.subscribers.load(Ordering::Relaxed) == 0 {
            return None;
        }
        #[cfg(test)]
        self.send_attempts.fetch_add(1, Ordering::Relaxed);
        // `Err` means every receiver was gone by the time the send
        // reached the channel — the entry is dropped, as it was
        // before this wrapper existed.
        self.tx.send(value).ok()
    }

    /// Subscribe to the live stream.
    ///
    /// The count is incremented **before** the receiver is registered
    /// with the channel, so a concurrent send sees a subscriber that
    /// is not ready yet and drops the entry for it — the same thing
    /// that happened before, when the channel had no receiver at all.
    /// The other order would let an entry slip past a subscriber that
    /// was already counting itself in.
    pub fn subscribe(&self) -> LogSubscription<T> {
        self.subscribers.fetch_add(1, Ordering::Relaxed);
        let rx = self.tx.subscribe();
        LogSubscription {
            rx,
            _guard: SubscriberGuard {
                subscribers: Arc::clone(&self.subscribers),
            },
        }
    }

    /// How many subscriptions are live right now.
    ///
    /// This is the count the request path reads to decide whether a
    /// send is worth attempting — the bare channel's
    /// `receiver_count()` cannot be used for that, because it takes
    /// the very lock this wrapper exists to avoid.
    pub fn subscribers(&self) -> usize {
        self.subscribers.load(Ordering::Relaxed)
    }

    /// How many times a send actually reached the channel.
    ///
    /// Test-only: it is the proof that the request path skips the
    /// channel's lock while nobody listens.
    #[cfg(test)]
    pub fn send_attempts(&self) -> usize {
        self.send_attempts.load(Ordering::Relaxed)
    }
}

/// Keeps the subscriber count honest: the count drops when the
/// subscription is dropped.
struct SubscriberGuard {
    subscribers: Arc<AtomicUsize>,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        // The count is incremented before the guard is built, so it
        // is at least 1 here.
        let previous = self.subscribers.fetch_sub(1, Ordering::Relaxed);
        debug_assert!(previous > 0, "the subscriber count went negative");
    }
}

/// A live subscription: the receiver plus the guard that keeps the
/// subscriber count honest.
///
/// The receiver is reachable through [`Deref`] / [`DerefMut`] — it is
/// a `broadcast::Receiver`, so `recv()`, `try_recv()` and the rest
/// work as they always did. There is deliberately **no** way to take
/// the receiver out of the subscription: the guard would die first,
/// the count would reach zero while the live stream is still
/// receiving, and the request path would start skipping sends that
/// somebody is listening for.
pub struct LogSubscription<T> {
    rx: broadcast::Receiver<T>,
    /// Kept for its `Drop` — it is what decrements the subscriber
    /// count. The field is never read; that is the point of it.
    _guard: SubscriberGuard,
}

impl<T> Deref for LogSubscription<T> {
    type Target = broadcast::Receiver<T>;

    fn deref(&self) -> &Self::Target {
        &self.rx
    }
}

impl<T> DerefMut for LogSubscription<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rx
    }
}

#[cfg(test)]
mod tests;
