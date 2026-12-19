//! In-memory event buffer for admin dashboard activity feed.
//!
//! Maintains a bounded ring buffer of recent events (max 100) in memory.
//! Events are not persisted — they disappear on restart.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;

/// Access log entry for real-time monitoring via SSE.
///
/// Constructed by `ngx`'s `response_filter` on every proxied request
/// (issue #73). The struct is deliberately small, and the entry is
/// built **once** per request and then **shared**: the ring buffer,
/// the live broadcast and every subscriber hold an
/// `Arc<AccessLogEntry>` of the same allocation instead of a copy of
/// the bytes (issue #224). The `backend` field is a pre-formatted
/// string ("tun:office", "direct:1.2.3.4:8080", "file://…") derived
/// from the existing `site.backend` so the dashboard renders a
/// human-readable value without re-running the backend parser on
/// every read.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccessLogEntry {
    pub timestamp: DateTime<Utc>,
    pub method: String,
    pub path: String,
    pub host: String,
    pub status: u16,
    pub duration_ms: u64,
    pub backend: String,
    pub client_ip: String,
    /// `User-Agent` header value, copied out of the request headers
    /// once — when the entry is built. `None` if the client didn't
    /// send one.
    ///
    /// Added in stage-1 of the searchenginebots feature so the
    /// bot side-channel in [`App::push_access_log`](crate::app::App::push_access_log)
    /// can identify crawlers without re-reading the request
    /// headers. `skip_serializing_if = "Option::is_none"` keeps
    /// the wire format unchanged for the common (no-UA-rewrite
    /// needed) case, and `#[serde(default)]` lets old JSONL
    /// rows deserialise cleanly into `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// `Referer` header value, captured by the proxy on the request
    /// hot path.
    ///
    /// `None` when the client sent no `Referer`, when the value was
    /// empty, when it was not **visible ASCII** (the header parser
    /// only yields `0x20..=0x7e` plus tab), or when it was longer
    /// than 4 KiB.
    ///
    /// Verbatim: the operator analyses the raw value, and the
    /// analysis happens off the proxy path, so nothing is stripped or
    /// parsed here — no userinfo removal, no query-string split, no
    /// host normalisation. The referer log side-channel keeps its
    /// own, sanitised copy — see `docs/design/referer-log.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referer: Option<String>,
    /// Whether the edge cache answered this request (issue #259).
    ///
    /// `None` when the cache was not involved at all — the request
    /// was not one the cache serves, or the gateway runs without the
    /// cache. `Some(true)` when the body came from the cache,
    /// `Some(false)` when the cache was asked and the origin answered.
    ///
    /// The field is skipped when it is `None`, so the rows of a
    /// gateway that does not cache anything keep the wire format
    /// they had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit: Option<bool>,
}

/// Bounded ring buffer of recent access log entries.
///
/// Holds `Arc<AccessLogEntry>` — the buffer shares the entry with the
/// live broadcast and with every subscriber instead of copying it
/// (issue #224).
///
/// Uses `parking_lot::Mutex` (not `std::sync::Mutex`) because:
///   - The lock is held for microseconds (one `push_back` + one
///     bound check); parking_lot's fast-path acquire is the right
///     tool.
///   - `parking_lot::Mutex` is not poisonable, so a panic inside
///     the locked region never surfaces as a `.lock().unwrap()`
///     abort on the next push — exactly the right semantics for a
///     best-effort log buffer that must never crash a request.
///
/// Sized at construction time via `new(capacity)`. Capacity of 0
/// is allowed and turns the buffer into a no-op (push is a
/// single integer compare; no allocation). This matches the
/// `ngx.yml` default for `log.access_log_recent: 100` but lets a
/// user disable buffering entirely if they want to keep only the
/// live broadcast.
pub struct AccessLogBuffer {
    entries: parking_lot::Mutex<VecDeque<Arc<AccessLogEntry>>>,
    capacity: usize,
}

impl AccessLogBuffer {
    /// Create a new ring buffer with the given capacity. A capacity
    /// of 0 means "drop every entry on push" — useful as a
    /// disable-buffer knob without changing call sites.
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.min(MAX_EVENTS.saturating_mul(1024)); // sanity cap
        Self {
            entries: parking_lot::Mutex::new(VecDeque::with_capacity(cap)),
            capacity: cap,
        }
    }

    /// Push an entry to the back of the buffer, evicting the oldest
    /// entry if capacity is exceeded. Never blocks (the buffer is
    /// sync) and never panics on capacity=0 (the loop is a single
    /// integer compare).
    ///
    /// The evicted entry is released **outside** the lock
    /// (issue #335): dropping the last reference to an entry frees
    /// its seven strings, and doing that while the lock is held
    /// would stall every other push behind the deallocation.
    pub fn push(&self, entry: Arc<AccessLogEntry>) {
        if self.capacity == 0 {
            return;
        }
        let evicted = {
            let mut entries = self.entries.lock();
            let evicted = if entries.len() >= self.capacity {
                entries.pop_front()
            } else {
                None
            };
            entries.push_back(entry);
            evicted
        };
        // The guard is gone by now — the drop below runs unlocked.
        drop(evicted);
    }

    /// Snapshot the buffer in chronological order (oldest first).
    ///
    /// Used by the SSE endpoint to replay the ring on connect. The
    /// caller (an `async fn` serving a streaming response) takes
    /// the lock once, clones the entries into a local `Vec`, and
    /// drops the lock before the first `await` — so the lock is
    /// never held across a network read.
    ///
    /// The clone is an `Arc` clone: a reference-count bump, not a
    /// copy of the entry.
    pub fn snapshot(&self) -> Vec<Arc<AccessLogEntry>> {
        let entries = self.entries.lock();
        entries.iter().cloned().collect()
    }

    /// Read the current capacity. Exposed so the SSE endpoint can
    /// decide whether to send a `replay` hint without consulting
    /// `App.config` separately.
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// Maximum number of events to retain in the buffer.
pub const MAX_EVENTS: usize = 100;

/// Event types for the dashboard activity feed.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum EventType {
    /// Tunnel node connected.
    TunConnected { name: String },
    /// Tunnel node disconnected.
    TunDisconnected { name: String },
    /// Certificate renewed successfully.
    CertRenewed { domain: String },
    /// Certificate renewal failed.
    CertRenewFailed { domain: String, error: String },
    /// Site configuration updated.
    SiteUpdated { name: String },
    /// Domain created or updated.
    DomainUpdated { domain: String, site: String },
    /// Generic info message.
    Info { message: String },
    /// Certificate was issued for the first time (or after manual delete).
    CertIssued { domain: String },
    /// Auto-issuance was skipped for a domain (e.g. wildcard without DNS).
    CertIssuanceSkipped { domain: String, reason: String },
}

/// A single event with timestamp.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub timestamp: DateTime<Utc>,
    #[serde(flatten)]
    pub event: EventType,
}

impl Event {
    /// Create a new event with the current timestamp.
    pub fn new(event: EventType) -> Self {
        Self {
            timestamp: Utc::now(),
            event,
        }
    }
}

/// Thread-safe in-memory event buffer.
#[derive(Default)]
pub struct EventBuffer {
    /// Bounded ring buffer of recent events.
    events: std::sync::Mutex<VecDeque<Event>>,
}

impl EventBuffer {
    /// Create a new empty event buffer.
    pub fn new() -> Self {
        Self {
            events: std::sync::Mutex::new(VecDeque::with_capacity(MAX_EVENTS)),
        }
    }

    /// Add an event to the buffer.
    /// Removes oldest events when capacity is exceeded.
    pub fn push(&self, event: Event) {
        let mut events = self.events.lock().unwrap();
        if events.len() >= MAX_EVENTS {
            events.pop_front();
        }
        events.push_back(event);
    }

    /// Get all events in reverse chronological order (newest first).
    pub fn get_all(&self) -> Vec<Event> {
        let events = self.events.lock().unwrap();
        events.iter().rev().cloned().collect()
    }

    /// Get the most recent N events.
    pub fn get_recent(&self, n: usize) -> Vec<Event> {
        let events = self.events.lock().unwrap();
        events.iter().rev().take(n).cloned().collect()
    }
}

#[cfg(test)]
mod tests;
