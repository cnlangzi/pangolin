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
