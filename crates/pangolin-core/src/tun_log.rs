//! The tun log: what the tunnel did, in memory, live (issue #293).
//!
//! The access log records the requests that **reached** a backend.
//! The tun log answers the other half of the question: what happened
//! on the way there — the requests that went through a tun (answered
//! or not), the tunnel-layer failures, and the tunnel nodes coming and
//! going.
//!
//! It is a **side channel** like the bot log and the referer log: it
//! is in memory only, it never touches the forwarding decision, and a
//! failure to record a row never fails a request (AGENTS.md
//! invariant 5).
//!
//! ## Why a stream of its own
//!
//! The access log's wire format is a published contract
//! (`GET /api/v1/logs/access`), and it does not carry the fields an
//! operator needs to triage a tunnel problem: the machine-readable
//! error classification, the backend the tunnel was asked to reach, the
//! transport the session came in on. Widening the access log would
//! change a shipped resource, so the tun log is a second stream with
//! its own entry type, its own ring buffer and its own channel.
//!
//! ## The wire format
//!
//! One JSON object per line. `timestamp`, `kind` and `tun` are always
//! present; every other key is optional and **omitted** when it does
//! not apply, so a reader can tell "the request had no status" from
//! "the status was 0".
//!
//! ```json
//! {"timestamp":"2026-06-16T12:34:56.789Z","kind":"request","tun":"office",
//!  "target":"10.0.0.7:8080","method":"GET","path":"/api/widgets",
//!  "host":"widgets.example.com","status":200,"duration_ms":12,
//!  "client_ip":"203.0.113.42"}
//! ```
//!
//! See `docs/design/tun-log.md` for the full design.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;

/// The kinds of line a tun log carries.
///
/// The set is closed: the dashboard and the admin page aggregate and
/// colour by it, so a new kind is a wire-format change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunLogKind {
    /// A request that went to a tun backend.
    Request,
    /// A failure: the tunnel layer, or the gateway's own refusal of a
    /// tun request.
    Error,
    /// A tunnel node connected or disconnected.
    Event,
}

/// One line of the tun log.
///
/// The entry is built **once** and shared: the ring buffer, the live
/// broadcast channel and every subscriber hold an `Arc<TunLogEntry>`
/// of the same allocation (the same property the access log has).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TunLogEntry {
    /// When the line was recorded (UTC).
    pub timestamp: DateTime<Utc>,
    /// What kind of line this is.
    pub kind: TunLogKind,
    /// The tunnel node's name.
    pub tun: String,
    /// The backend the tunnel was asked to reach, as `host:port`.
    ///
    /// Absent when the line is not about a backend — a connect event
    /// has no target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The transport the tunnel session came in on: `"quic"` or
    /// `"tcp"`.
    ///
    /// Only filled where the write point knows it: the handshake
    /// mirror, the connect/disconnect events and the bridge. A
    /// request-level line does not know — the session it used may
    /// have been pooled from a previous one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// The request method.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// The request path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The host the request targeted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The status the client was answered with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// How long the request took, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The client's address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<String>,
    /// The machine-readable classification of a failure.
    ///
    /// One of [`error_kind`]'s spellings, or one of
    /// [`TunErrorKind`](crate::types::TunErrorKind)'s five handshake
    /// spellings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    /// The human-readable reason of a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// `"connected"` or `"disconnected"` — the lifecycle event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
}

impl TunLogEntry {
    /// A new line of the given kind, stamped now.
    ///
    /// Every other field starts out absent; the write point fills the
    /// ones it knows.
    pub fn new(kind: TunLogKind, tun: impl Into<String>) -> Self {
        Self {
            timestamp: Utc::now(),
            kind,
            tun: tun.into(),
            target: None,
            transport: None,
            method: None,
            path: None,
            host: None,
            status: None,
            duration_ms: None,
            client_ip: None,
            error_kind: None,
            error: None,
            event: None,
        }
    }
}

/// The machine-readable classifications of a tunnel-layer failure.
///
/// The set is closed — the admin page and the dashboard colour and
/// aggregate by it. The handshake failures are **not** listed here:
/// they keep the spellings of
/// [`TunErrorKind`](crate::types::TunErrorKind), which the `tun`
/// table's `last_error_kind` column already stores.
pub mod error_kind {
    /// The tunnel node is not registered — it is offline, or it never
    /// connected.
    pub const NOT_ONLINE: &str = "not_online";
    /// The `CONNECT` exchange did not finish within the timeout.
    pub const CONNECT_TIMEOUT: &str = "connect_timeout";
    /// The tunnel stream could not be opened.
    pub const STREAM_OPEN_FAILED: &str = "stream_open_failed";
    /// The tunnel node refused to dial the backend.
    pub const BACKEND_REFUSED: &str = "backend_refused";
    /// The tunnel stream broke — the session died under the request, or
    /// the `CONNECT` exchange could not be carried out.
    pub const STREAM_BROKEN: &str = "stream_broken";
    /// The backend cannot be reached through a tunnel at all (a
    /// `file://` backend behind a tun).
    pub const UNSUPPORTED_BACKEND: &str = "unsupported_backend";
    /// The request failed for a reason the gateway could not classify
    /// any further.
    pub const UPSTREAM_ERROR: &str = "upstream_error";
}

/// Bounded ring buffer of recent tun log entries.
///
/// Holds `Arc<TunLogEntry>` — the buffer shares the entry with the
/// live broadcast and with every subscriber instead of copying it.
///
/// Uses `parking_lot::Mutex` for the same reason the access log's
/// buffer does: the critical section is a couple of instructions, the
/// lock is not poisonable, and a panic inside it must not turn the
/// next push into an abort — this is a best-effort log.
///
/// A capacity of 0 turns the buffer into a no-op: the live stream
/// still works, the late-join replay is off.
pub struct TunLogBuffer {
    entries: parking_lot::Mutex<VecDeque<Arc<TunLogEntry>>>,
    capacity: usize,
}

impl TunLogBuffer {
    /// Build a new ring buffer. `capacity == 0` disables the buffer.
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.min(MAX_TUN_LOG_BUFFER);
        Self {
            entries: parking_lot::Mutex::new(VecDeque::with_capacity(cap)),
            capacity: cap,
        }
    }

    /// Push an entry to the back of the buffer, evicting the oldest
    /// entry if capacity is exceeded. Never blocks.
    pub fn push(&self, entry: Arc<TunLogEntry>) {
        if self.capacity == 0 {
            return;
        }
        let mut entries = self.entries.lock();
        if entries.len() >= self.capacity {
            entries.pop_front();
        }
        entries.push_back(entry);
    }

    /// Snapshot the buffer in chronological order (oldest first).
    ///
    /// The clone is an `Arc` clone — a reference-count bump, not a
    /// copy of the entry.
    pub fn snapshot(&self) -> Vec<Arc<TunLogEntry>> {
        let entries = self.entries.lock();
        entries.iter().cloned().collect()
    }

    /// The buffer's capacity.
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

/// Hard upper bound on the in-memory ring buffer capacity.
///
/// Keeps an accidental `recent: usize::MAX` in `ngx.yml` from turning
/// into a huge allocation. Mirrors `MAX_REFERER_LOG_BUFFER`.
pub const MAX_TUN_LOG_BUFFER: usize = 10_000;

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(tun: &str, path: &str) -> Arc<TunLogEntry> {
        Arc::new(TunLogEntry {
            method: Some("GET".into()),
            path: Some(path.into()),
            ..TunLogEntry::new(TunLogKind::Request, tun)
        })
    }

    /// A request line carries the request fields and omits the ones
    /// that do not apply.
    #[test]
    fn a_request_line_carries_the_request_fields() {
        let e = TunLogEntry {
            tun: "office".into(),
            target: Some("10.0.0.7:8080".into()),
            method: Some("GET".into()),
            path: Some("/api/widgets".into()),
            host: Some("widgets.example.com".into()),
            status: Some(200),
            duration_ms: Some(12),
            client_ip: Some("203.0.113.42".into()),
            ..TunLogEntry::new(TunLogKind::Request, "office")
        };
        let json = serde_json::to_string(&e).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        for key in [
            "kind",
            "tun",
            "method",
            "path",
            "host",
            "status",
            "duration_ms",
            "client_ip",
        ] {
            assert!(
                v.get(key).is_some(),
                "the key {key} must be present: {json}"
            );
        }
        assert_eq!(v["kind"], "request");
        assert_eq!(v["tun"], "office");
        assert_eq!(v["status"], 200);
    }

    /// An event line carries none of the request fields and none of
    /// the error fields — the key is **absent**, not null.
    #[test]
    fn an_event_line_omits_the_request_and_error_fields() {
        let e = TunLogEntry {
            event: Some("connected".into()),
            transport: Some("quic".into()),
            ..TunLogEntry::new(TunLogKind::Event, "office")
        };
        let json = serde_json::to_string(&e).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        for key in ["method", "path", "host", "status", "error_kind", "error"] {
            assert!(
                v.get(key).is_none(),
                "an event line must not carry {key}: {json}"
            );
        }
        assert_eq!(v["kind"], "event");
        assert_eq!(v["event"], "connected");
        assert_eq!(v["transport"], "quic");
    }

    /// A line that carries none of the optional keys deserialises back
    /// into `None`s — the additive wire format stays readable.
    #[test]
    fn a_line_without_the_optional_keys_deserialises_into_nones() {
        let json = r#"{"timestamp":"2026-06-16T12:34:56.789Z","kind":"error","tun":"office"}"#;
        let parsed: TunLogEntry = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.kind, TunLogKind::Error);
        assert_eq!(parsed.tun, "office");
        assert_eq!(parsed.target, None);
        assert_eq!(parsed.transport, None);
        assert_eq!(parsed.method, None);
        assert_eq!(parsed.path, None);
        assert_eq!(parsed.host, None);
        assert_eq!(parsed.status, None);
        assert_eq!(parsed.duration_ms, None);
        assert_eq!(parsed.client_ip, None);
        assert_eq!(parsed.error_kind, None);
        assert_eq!(parsed.error, None);
        assert_eq!(parsed.event, None);
    }

    /// `recent: 0` turns the buffer into a no-op: nothing is kept and
    /// nothing is replayed.
    #[test]
    fn a_zero_capacity_buffer_drops_every_push() {
        let buf = TunLogBuffer::new(0);
        buf.push(entry("office", "/a"));
        buf.push(entry("office", "/b"));
        assert!(buf.snapshot().is_empty());
        assert_eq!(buf.capacity(), 0);
    }

    /// The buffer evicts the oldest entry when it overflows.
    #[test]
    fn the_buffer_evicts_the_oldest_entry_on_overflow() {
        let buf = TunLogBuffer::new(3);
        for i in 0..5 {
            buf.push(entry("office", &format!("/p{i}")));
        }
        let snap = buf.snapshot();
        assert_eq!(snap.len(), 3);
        assert_eq!(snap[0].path.as_deref(), Some("/p2"));
        assert_eq!(snap[1].path.as_deref(), Some("/p3"));
        assert_eq!(snap[2].path.as_deref(), Some("/p4"));
    }

    /// The snapshot is oldest-first, so an SSE endpoint can replay it
    /// in the order it happened.
    #[test]
    fn the_snapshot_is_oldest_first() {
        let buf = TunLogBuffer::new(10);
        buf.push(entry("office", "/a"));
        buf.push(entry("office", "/b"));
        buf.push(entry("office", "/c"));
        let snap = buf.snapshot();
        assert_eq!(
            snap.iter()
                .map(|e| e.path.as_deref().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["/a", "/b", "/c"]
        );
    }

    /// The buffer holds the very same allocation it was handed — a
    /// copy would show up as two different allocations.
    #[test]
    fn the_buffer_shares_the_pushed_entry() {
        let buf = TunLogBuffer::new(10);
        let e = entry("office", "/shared");
        buf.push(e.clone());
        let snap = buf.snapshot();
        assert_eq!(snap.len(), 1);
        assert!(
            Arc::ptr_eq(&snap[0], &e),
            "the ring buffer must hold the same allocation it was given"
        );
    }

    /// An absurd `recent` cannot become a huge allocation.
    #[test]
    fn the_capacity_is_capped() {
        let buf = TunLogBuffer::new(usize::MAX);
        assert_eq!(buf.capacity(), MAX_TUN_LOG_BUFFER);
    }
}
