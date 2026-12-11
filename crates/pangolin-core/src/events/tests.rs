use super::*;

#[test]
fn event_buffer_basic_push_get() {
    let buffer = EventBuffer::new();
    buffer.push(Event::new(EventType::TunConnected {
        name: "office".into(),
    }));
    buffer.push(Event::new(EventType::TunDisconnected {
        name: "home".into(),
    }));

    let events = buffer.get_all();
    assert_eq!(events.len(), 2);
    // Most recent first
    match &events[0].event {
        EventType::TunDisconnected { name } => assert_eq!(name, "home"),
        _ => panic!("expected TunDisconnected"),
    }
    match &events[1].event {
        EventType::TunConnected { name } => assert_eq!(name, "office"),
        _ => panic!("expected TunConnected"),
    }
}

#[test]
fn event_buffer_capacity_exceeded() {
    let buffer = EventBuffer::new();
    // Add more than MAX_EVENTS events
    for i in 0..(MAX_EVENTS + 10) {
        buffer.push(Event::new(EventType::Info {
            message: format!("event-{}", i),
        }));
    }

    let events = buffer.get_all();
    assert_eq!(events.len(), MAX_EVENTS);
    // First event should be the oldest that survived (event-10)
    match &events[MAX_EVENTS - 1].event {
        EventType::Info { message } => assert!(message.contains("event-10")),
        _ => panic!("expected Info event"),
    }
}

#[test]
fn event_buffer_get_recent() {
    let buffer = EventBuffer::new();
    for i in 0..10 {
        buffer.push(Event::new(EventType::Info {
            message: format!("event-{}", i),
        }));
    }

    let recent = buffer.get_recent(3);
    assert_eq!(recent.len(), 3);
}

#[test]
fn event_serialization() {
    let event = Event::new(EventType::TunConnected {
        name: "office".into(),
    });
    let json = serde_json::to_string(&event).unwrap();
    assert!(json.contains("\"type\":\"TunConnected\""));
    assert!(json.contains("\"name\":\"office\""));
}

#[test]
fn access_log_entry_serialization() {
    let entry = AccessLogEntry {
        timestamp: Utc::now(),
        method: "GET".into(),
        path: "/test".into(),
        host: "example.com".into(),
        status: 200,
        duration_ms: 42,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "192.168.1.1".into(),
        user_agent: Some("curl/8.0".into()),
        referer: Some("https://news.example.org/a/b?q=1".into()),
        cache_hit: None,
    };
    let json = serde_json::to_string(&entry).unwrap();
    let parsed: AccessLogEntry = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.method, "GET");
    assert_eq!(parsed.path, "/test");
    assert_eq!(parsed.status, 200);
    assert_eq!(parsed.duration_ms, 42);
}

/// The `referer` key is **optional**: present when the client sent
/// a `Referer` header, absent otherwise. The wire format has to
/// stay that way because `GET /api/v1/logs/access` is a published
/// resource shape (AGENTS.md rule 9).
#[test]
fn access_log_entry_serialises_the_referer_verbatim() {
    let mut entry = make_entry("GET", "/a");
    entry.referer = Some("https://news.example.org/a/b?q=1#frag".into());
    let json = serde_json::to_string(&entry).unwrap();
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["referer"], "https://news.example.org/a/b?q=1#frag");
}

#[test]
fn access_log_entry_omits_the_referer_when_there_is_none() {
    let entry = make_entry("GET", "/a");
    let json = serde_json::to_string(&entry).unwrap();
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(
        v.get("referer").is_none(),
        "a request without a Referer must not carry the key: {json}"
    );
}

/// An entry serialised before the `referer` key existed still
/// deserialises — into `None`. The key is additive, so old JSON
/// (and the rows an older gateway wrote) keep parsing.
#[test]
fn access_log_entry_deserialises_a_payload_without_the_referer_key() {
    let json = r#"{
            "timestamp": "2026-06-16T12:34:56.789Z",
            "method": "GET",
            "path": "/a",
            "host": "example.com",
            "status": 200,
            "duration_ms": 1,
            "backend": "direct:127.0.0.1:8080",
            "client_ip": "192.168.1.1"
        }"#;
    let parsed: AccessLogEntry = serde_json::from_str(json).unwrap();
    assert_eq!(parsed.referer, None);
}

fn make_entry(method: &str, path: &str) -> AccessLogEntry {
    AccessLogEntry {
        timestamp: Utc::now(),
        method: method.into(),
        path: path.into(),
        host: "example.com".into(),
        status: 200,
        duration_ms: 1,
        backend: "direct:127.0.0.1:8080".into(),
        client_ip: "192.168.1.1".into(),
        user_agent: None,
        referer: None,
        cache_hit: None,
    }
}

#[test]
fn access_log_buffer_capacity_zero_is_noop() {
    // capacity=0 means "disable ring buffer entirely" — every
    // push is silently dropped, snapshot is empty.
    let buf = AccessLogBuffer::new(0);
    buf.push(Arc::new(make_entry("GET", "/a")));
    buf.push(Arc::new(make_entry("GET", "/b")));
    assert!(buf.snapshot().is_empty());
    assert_eq!(buf.capacity(), 0);
}

#[test]
fn access_log_buffer_evicts_oldest_on_overflow() {
    let buf = AccessLogBuffer::new(3);
    for i in 0..5 {
        buf.push(Arc::new(make_entry("GET", &format!("/p{i}"))));
    }
    let snap = buf.snapshot();
    assert_eq!(snap.len(), 3);
    // snapshot() returns in chronological (insertion) order.
    // Entries /p0 and /p1 were evicted; the surviving entries
    // are /p2, /p3, /p4 in that order.
    assert_eq!(snap[0].path, "/p2");
    assert_eq!(snap[1].path, "/p3");
    assert_eq!(snap[2].path, "/p4");
}

#[test]
fn access_log_buffer_snapshot_chronological_order() {
    // snapshot() returns oldest-first so an SSE endpoint can
    // replay them as it received them.
    let buf = AccessLogBuffer::new(10);
    buf.push(Arc::new(make_entry("GET", "/a")));
    buf.push(Arc::new(make_entry("GET", "/b")));
    buf.push(Arc::new(make_entry("GET", "/c")));
    let snap = buf.snapshot();
    assert_eq!(
        snap.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
        vec!["/a", "/b", "/c"]
    );
}

/// The ring buffer **shares** the entry it was handed: the
/// snapshot carries the very same allocation, not a copy of it.
///
/// This is the property that makes the access-log fan-out cheap
/// (issue #224) — a copy would show up here as two different
/// allocations.
#[test]
fn access_log_buffer_snapshot_shares_the_pushed_entry() {
    let buf = AccessLogBuffer::new(10);
    let entry = Arc::new(make_entry("GET", "/shared"));
    buf.push(entry.clone());

    let snap = buf.snapshot();
    assert_eq!(snap.len(), 1);
    assert!(
        Arc::ptr_eq(&snap[0], &entry),
        "the ring buffer must hold the same allocation it was given"
    );
}

/// The wire format does not change when the entry travels as an
/// `Arc` (issue #224): the API and the SSE frames serialise the
/// entry itself, not the pointer.
#[test]
fn access_log_entry_arc_serialises_like_the_entry() {
    let mut entry = make_entry("GET", "/a");
    entry.user_agent = Some("curl/8.0".into());

    let json = serde_json::to_string(&entry).unwrap();
    let json_via_arc = serde_json::to_string(&Arc::new(entry)).unwrap();
    assert_eq!(json, json_via_arc);
    assert!(json.contains(r#""user_agent":"curl/8.0""#));
}
