use super::*;

use async_trait::async_trait;

/// A transport that carries no bytes — the tests only need its
/// `kind`.
struct FakeTransport(TransportKind);

#[async_trait]
impl TunnelTransport for FakeTransport {
    async fn open_stream(&self) -> pangolin_tun::Result<pangolin_tun::TunnelStream> {
        Err(pangolin_tun::Error::Invalid(
            "the fake transport opens no stream".into(),
        ))
    }
    async fn accept_stream(&self) -> Option<pangolin_tun::Result<pangolin_tun::TunnelStream>> {
        None
    }
    fn kind(&self) -> TransportKind {
        self.0
    }
}

/// A closer that counts how often it ran.
fn counting_closer(counter: Arc<std::sync::atomic::AtomicUsize>) -> SessionCloser {
    Box::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    })
}

/// A session record for `name`, with a transport that carries no
/// bytes.
fn session(name: &str, transport: TransportKind) -> TunSession {
    TunSession::new(
        name,
        transport,
        "127.0.0.1:4000".parse().expect("socket addr"),
        Some(4242),
        Some("office.example.com".to_string()),
    )
    .with_transport(Arc::new(FakeTransport(transport)))
}

/// The first session of a node is its Active one (issue #291, R4).
#[test]
fn the_first_session_becomes_the_active_one() {
    let registry = SessionRegistry::new();
    let registration = registry.register(session("office", TransportKind::Quic), None);
    assert!(registration.is_active);
    assert_eq!(registry.active_kind("office"), Some(TransportKind::Quic));
}

/// A session that arrives later does **not** take the traffic
/// away from the one that already carries it (issue #291, R4).
#[test]
fn a_later_session_is_a_standby() {
    let registry = SessionRegistry::new();
    registry.register(session("office", TransportKind::Quic), None);
    let second = registry.register(session("office", TransportKind::Tcp), None);
    assert!(!second.is_active);
    assert_eq!(
        registry.active_kind("office"),
        Some(TransportKind::Quic),
        "the first session keeps the traffic"
    );
    assert_eq!(registry.sessions("office").len(), 2);
}

/// The Active session's transport is what the forwarding path
/// uses (issue #291, R11).
#[test]
fn the_forwarding_path_follows_the_active_session() {
    let registry = SessionRegistry::new();
    let first = registry.register(session("office", TransportKind::Quic), None);
    let second = registry.register(session("office", TransportKind::Tcp), None);

    assert!(registry.active_transport("office").is_some());
    registry
        .set_active("office", second.id)
        .expect("the standby can be selected");
    assert_eq!(registry.active_kind("office"), Some(TransportKind::Tcp));

    // And back again.
    registry
        .set_active("office", first.id)
        .expect("the first session can be selected again");
    assert_eq!(registry.active_kind("office"), Some(TransportKind::Quic));
}

/// The Active session dies: the most recently established Standby
/// takes over (issue #291, R5).
#[test]
fn the_active_session_fails_over_to_the_newest_standby() {
    let registry = SessionRegistry::new();
    let first = registry.register(session("office", TransportKind::Quic), None);
    let second = registry.register(session("office", TransportKind::Tcp), None);
    let third = registry.register(session("office", TransportKind::Quic), None);

    let removal = registry.remove(first.id).expect("the session is removed");
    assert_eq!(
        removal.promoted.as_ref().map(|s| s.id),
        Some(third.id),
        "the newest standby takes over"
    );
    assert!(!removal.node_offline);
    assert_eq!(registry.active_kind("office"), Some(TransportKind::Quic));
    let _ = second;
}

/// Two Standbys that registered within the same clock tick are
/// ordered by their session id — the later registration wins
/// (issue #291, R5).
#[test]
fn equal_timestamps_are_broken_by_the_session_id() {
    let registry = SessionRegistry::new();
    let at = Utc::now();
    let first = registry.register(
        session("office", TransportKind::Quic).with_connected_at(at),
        None,
    );
    let second = registry.register(
        session("office", TransportKind::Tcp).with_connected_at(at),
        None,
    );
    let third = registry.register(
        session("office", TransportKind::Quic).with_connected_at(at),
        None,
    );

    let removal = registry.remove(first.id).expect("the session is removed");
    assert_eq!(
        removal.promoted.as_ref().map(|s| s.id),
        Some(third.id),
        "the highest session id wins the tie"
    );
    let _ = second;
}

/// A Standby that ends does not touch the Active one, and the node
/// stays online (issue #291, R5, R13).
#[test]
fn a_standby_ending_leaves_the_active_one_alone() {
    let registry = SessionRegistry::new();
    let first = registry.register(session("office", TransportKind::Quic), None);
    let second = registry.register(session("office", TransportKind::Tcp), None);

    let removal = registry.remove(second.id).expect("the session is removed");
    assert!(removal.promoted.is_none());
    assert!(!removal.node_offline);
    assert_eq!(registry.active_kind("office"), Some(TransportKind::Quic));
    let _ = first;
}

/// The last session of a node ends: the node is offline
/// (issue #291, R13).
#[test]
fn the_last_session_ending_takes_the_node_offline() {
    let registry = SessionRegistry::new();
    let only = registry.register(session("office", TransportKind::Quic), None);
    let removal = registry.remove(only.id).expect("the session is removed");
    assert!(removal.node_offline);
    assert!(removal.promoted.is_none());
    assert_eq!(registry.active_kind("office"), None);
    assert!(registry.sessions("office").is_empty());
}

/// A late cleanup must not take the session that took over with
/// it, and must not undo the takeover (issue #291, R6).
#[test]
fn a_late_cleanup_removes_only_its_own_session() {
    let registry = SessionRegistry::new();
    let first = registry.register(session("office", TransportKind::Quic), None);
    let second = registry.register(session("office", TransportKind::Tcp), None);

    // The first session dies and the second takes over.
    registry
        .remove(first.id)
        .expect("the first session is removed");
    assert_eq!(registry.active_kind("office"), Some(TransportKind::Tcp));

    // The first session's cleanup arrives a second time — it must
    // not remove the session that took over.
    assert!(
        registry.remove(first.id).is_none(),
        "the second removal finds nothing"
    );
    assert_eq!(registry.active_kind("office"), Some(TransportKind::Tcp));
    assert_eq!(registry.sessions("office").len(), 1);
    let _ = second;
}

/// A session that is closing is never picked as the Active one
/// (issue #291, R5).
#[test]
fn a_closing_session_is_never_picked() {
    let registry = SessionRegistry::new();
    let first = registry.register(
        session("office", TransportKind::Quic),
        Some(Box::new(|| {})),
    );
    let second = registry.register(session("office", TransportKind::Tcp), Some(Box::new(|| {})));

    // The operator disconnects the Active session: the closer is
    // taken out, so the session is closing and must not be picked
    // as the Active one any more.
    assert!(registry.take_closer(first.id).is_some());
    assert_eq!(registry.active_kind("office"), None);

    let removal = registry.remove(first.id).expect("the session is removed");
    assert_eq!(
        removal.promoted.as_ref().map(|s| s.id),
        Some(second.id),
        "the standby takes over"
    );
}

/// A closing session cannot be selected as the Active one, and a
/// session that has ended cannot be selected at all
/// (issue #291, R15).
#[test]
fn selecting_a_session_that_is_gone_or_closing_fails() {
    let registry = SessionRegistry::new();
    let only = registry.register(
        session("office", TransportKind::Quic),
        Some(Box::new(|| {})),
    );

    assert_eq!(
        registry.set_active("office", only.id + 100),
        Err(SessionError::UnknownSession {
            name: "office".to_string(),
            id: only.id + 100,
        })
    );
    assert_eq!(
        registry.set_active("nowhere", only.id),
        Err(SessionError::UnknownNode("nowhere".to_string()))
    );

    registry
        .take_closer(only.id)
        .expect("the closer is taken out")();
    assert_eq!(
        registry.set_active("office", only.id),
        Err(SessionError::SessionClosing {
            name: "office".to_string(),
            id: only.id,
        })
    );
}

/// The closer is handed out and called **outside** the registry's
/// lock — closing a transport must not park the registry
/// (issue #291, R7).
#[test]
fn the_closer_is_taken_out_before_it_is_called() {
    let registry = SessionRegistry::new();
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let id = registry
        .register(
            session("office", TransportKind::Quic),
            Some(counting_closer(counter.clone())),
        )
        .id;

    let closer = registry.take_closer(id).expect("the closer is there");
    // The registry is free while the closer runs: another session
    // registers without waiting for the transport to close.
    let other = registry.register(session("office", TransportKind::Tcp), None);
    assert!(other.is_active, "the closing session's slot is taken over");
    assert_eq!(
        counter.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the closer has not run yet — the caller runs it"
    );
    closer();
    assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// The drain takes **every** closer out, not one per node
/// (issue #291, R12).
#[test]
fn the_drain_takes_every_closer_out() {
    let registry = SessionRegistry::new();
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    registry.register(
        session("office", TransportKind::Quic),
        Some(counting_closer(counter.clone())),
    );
    registry.register(
        session("office", TransportKind::Tcp),
        Some(counting_closer(counter.clone())),
    );
    registry.register(
        session("home", TransportKind::Quic),
        Some(counting_closer(counter.clone())),
    );

    let closers = registry.take_all_closers();
    assert_eq!(closers.len(), 3, "every session of every node");
    for closer in closers {
        closer();
    }
    assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 3);
}

/// A session whose transport the handshake publishes **after** the
/// registration carries it from that moment on (issue #291, R8).
#[test]
fn a_transport_published_after_the_registration_is_picked_up() {
    let registry = SessionRegistry::new();
    let id = registry
        .register(
            TunSession::new(
                "office",
                TransportKind::Tcp,
                "127.0.0.1:4000".parse().unwrap(),
                None,
                None,
            ),
            None,
        )
        .id;

    // The session is registered, but the transport does not exist
    // yet — the WebSocket/TCP transport can only be built after
    // the upgrade response was written.
    assert!(registry.active_transport("office").is_none());
    assert_eq!(registry.active_kind("office"), Some(TransportKind::Tcp));

    let attached = registry.attach(
        id,
        Some(Arc::new(FakeTransport(TransportKind::Tcp))),
        Some(Box::new(|| {})),
    );
    assert!(attached, "the session is still registered");
    assert!(registry.active_transport("office").is_some());
}

/// Publishing into a session that has ended in the meantime does
/// nothing (issue #291, R6).
#[test]
fn publishing_into_a_session_that_ended_does_nothing() {
    let registry = SessionRegistry::new();
    let id = registry
        .register(
            TunSession::new(
                "office",
                TransportKind::Tcp,
                "127.0.0.1:4000".parse().unwrap(),
                None,
                None,
            ),
            None,
        )
        .id;
    registry.remove(id).expect("the session is removed");
    assert!(!registry.attach(id, Some(Arc::new(FakeTransport(TransportKind::Tcp))), None));
}

/// The session's record holds what the handshake produced
/// (issue #291, R3).
#[test]
fn the_session_record_holds_the_handshakes_facts() {
    let registry = SessionRegistry::new();
    let registration = registry.register(session("office", TransportKind::Quic), None);
    let sessions = registry.sessions("office");
    assert_eq!(sessions.len(), 1);
    let recorded = &sessions[0];
    assert_eq!(recorded.id, registration.id);
    assert_eq!(recorded.name, "office");
    assert_eq!(recorded.transport, TransportKind::Quic);
    assert_eq!(recorded.remote.to_string(), "127.0.0.1:4000");
    assert_eq!(recorded.client_pid, Some(4242));
    assert_eq!(
        recorded.client_hostname.as_deref(),
        Some("office.example.com")
    );
}

/// The log line names the session, its address and the
/// diagnostics — and never the token (issue #291, R17).
#[test]
fn the_log_line_names_the_session_and_no_credential() {
    let recorded = session("office", TransportKind::Quic);
    let line = recorded.describe();
    assert!(line.contains("tun=office"), "{line}");
    assert!(line.contains("remote=127.0.0.1:4000"), "{line}");
    assert!(line.contains("transport=quic"), "{line}");
    assert!(line.contains("pid=4242"), "{line}");
    assert!(line.contains("hostname=office.example.com"), "{line}");
    assert!(!line.contains("token"), "{line}");
}

/// The four events of a session's life are told in four
/// different lines, and every one of them names the session, its
/// address and the diagnostics — and none of them carries a token
/// (issue #291, R17).
#[test]
fn the_four_lifecycle_events_are_told_in_four_lines() {
    let registry = SessionRegistry::new();
    let first = registry
        .register(
            session("office", TransportKind::Quic),
            Some(Box::new(|| {})),
        )
        .id;
    let second = registry
        .register(session("office", TransportKind::Tcp), Some(Box::new(|| {})))
        .id;

    let registered = registry
        .sessions("office")
        .into_iter()
        .find(|s| s.id == first)
        .expect("the first session");
    let standby = registry
        .sessions("office")
        .into_iter()
        .find(|s| s.id == second)
        .expect("the second session");

    let lines = [
        session_registered_message(&registered, true),
        session_selected_message(&registered),
        session_disconnected_message(&registered),
        session_failover_message(&registered, &standby),
    ];

    // Four different lines.
    let unique: std::collections::BTreeSet<&String> = lines.iter().collect();
    assert_eq!(unique.len(), 4, "{lines:?}");

    // Every line names the session it is about.
    for line in &lines {
        assert!(line.contains("tun=office"), "{line}");
        assert!(line.contains("remote=127.0.0.1:4000"), "{line}");
        assert!(line.contains("pid=4242"), "{line}");
        assert!(line.contains("hostname=office.example.com"), "{line}");
        assert!(!line.contains("token"), "{line}");
    }
    // The transport is named too.
    assert!(lines[0].contains("transport=quic"), "{:?}", lines[0]);
    assert!(lines[3].contains("transport=tcp"), "{:?}", lines[3]);
    // The failover names both sessions.
    assert!(
        lines[3].contains(&format!("session={first}")),
        "{:?}",
        lines[3]
    );
    assert!(
        lines[3].contains(&format!("session={second}")),
        "{:?}",
        lines[3]
    );
}
