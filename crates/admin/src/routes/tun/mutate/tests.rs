use super::*;

use http_body_util::BodyExt;
use pangolin_core::CertManager;
use pangolin_core::config::Config;
use tempfile::TempDir;

/// A gateway behind a throwaway database.
fn make_test_app() -> (TempDir, Arc<App>) {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let app = Arc::new(
        App::new(
            db_path.to_str().expect("utf8"),
            Config::default(),
            CertManager::default(),
        )
        .expect("App::new"),
    );
    (dir, app)
}

/// A transport that carries no bytes — the tests only need a
/// session the gateway can route traffic to.
struct FakeTransport(pangolin_core::tunnel_session::TransportKind);

#[async_trait::async_trait]
impl pangolin_tun::TunnelTransport for FakeTransport {
    async fn open_stream(&self) -> pangolin_tun::Result<pangolin_tun::TunnelStream> {
        Err(pangolin_tun::Error::Invalid(
            "the fake transport opens no stream".into(),
        ))
    }
    async fn accept_stream(&self) -> Option<pangolin_tun::Result<pangolin_tun::TunnelStream>> {
        None
    }
    fn kind(&self) -> pangolin_core::tunnel_session::TransportKind {
        self.0
    }
}

/// A session record for `name`.
fn session(name: &str) -> pangolin_core::TunSession {
    let kind = pangolin_core::tunnel_session::TransportKind::Quic;
    pangolin_core::TunSession::new(
        name,
        kind,
        "203.0.113.7:41234".parse().expect("socket addr"),
        Some(4242),
        Some("office.example.com".to_string()),
    )
    .with_transport(Arc::new(FakeTransport(kind)))
}

/// The body of a response.
async fn body(resp: Resp) -> String {
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("the body")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The operator can make a Standby the Active session (issue #291,
/// R15).
#[tokio::test]
async fn the_operator_can_select_the_active_session() {
    let (_dir, app) = make_test_app();
    let first = app
        .register_tun_session(session("office"), Some(Box::new(|| {})))
        .id;
    let second = app
        .register_tun_session(session("office"), Some(Box::new(|| {})))
        .id;

    let resp = api_activate_session(&app, "office".into(), second, "csrf", Lang::En)
        .await
        .expect("the action answers");
    assert_eq!(resp.status(), 200);
    assert_eq!(
        app.tun_sessions.active_session("office").map(|s| s.id),
        Some(second),
        "the selected session carries the traffic"
    );
    assert_ne!(first, second);
}

/// A session that has ended in the meantime is an error — not a
/// panic, and not a change to the Active session (issue #291,
/// R15).
#[tokio::test]
async fn selecting_a_session_that_is_gone_is_an_error() {
    let (_dir, app) = make_test_app();
    let first = app
        .register_tun_session(session("office"), Some(Box::new(|| {})))
        .id;

    let resp = api_activate_session(&app, "office".into(), first + 100, "csrf", Lang::En)
        .await
        .expect("the action answers");
    assert_eq!(resp.status(), 200);
    assert!(
        body(resp)
            .await
            .contains("The tunnel session no longer exists.")
    );
    assert_eq!(
        app.tun_sessions.active_session("office").map(|s| s.id),
        Some(first),
        "the active session is untouched"
    );
}

/// A node that has no session at all is an error too.
#[tokio::test]
async fn selecting_a_session_of_a_node_that_is_gone_is_an_error() {
    let (_dir, app) = make_test_app();
    let resp = api_activate_session(&app, "ghost".into(), 1, "csrf", Lang::En)
        .await
        .expect("the action answers");
    assert_eq!(resp.status(), 200);
    assert!(
        body(resp)
            .await
            .contains("The tunnel session no longer exists.")
    );
}

/// Disconnecting a session closes its transport — and the closer
/// runs **outside** the registry's lock, so the registry stays
/// usable while it does (issue #291, R7, R15).
#[tokio::test]
async fn the_operator_can_disconnect_a_session() {
    let (_dir, app) = make_test_app();
    let closed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = closed.clone();
    let id = app
        .register_tun_session(
            session("office"),
            Some(Box::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })),
        )
        .id;

    let resp = api_disconnect_session(&app, "office".into(), id, "csrf", Lang::En)
        .await
        .expect("the action answers");
    assert_eq!(resp.status(), 200);
    assert_eq!(
        closed.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the transport was closed"
    );
    // The session is closing: it must not be picked as the Active
    // one any more.
    assert!(
        app.tun_sessions.active_session("office").is_none(),
        "the closing session is not the active one any more"
    );
}

/// A session that is **closing** is not a session that is gone:
/// the two get two different answers (issue #291, R15).
#[tokio::test]
async fn disconnecting_a_session_that_is_closing_says_so() {
    let (_dir, app) = make_test_app();
    let id = app
        .register_tun_session(session("office"), Some(Box::new(|| {})))
        .id;
    // The operator disconnected it already.
    app.tun_sessions
        .take_closer(id)
        .expect("the closer is there")();

    let resp = api_disconnect_session(&app, "office".into(), id, "csrf", Lang::En)
        .await
        .expect("the action answers");
    assert_eq!(resp.status(), 200);
    assert!(
        body(resp).await.contains("The tunnel session is closing."),
        "a closing session is not a gone session"
    );
}

/// Disconnecting a session that has ended in the meantime is an
/// error — not a panic (issue #291, R15).
#[tokio::test]
async fn disconnecting_a_session_that_is_gone_is_an_error() {
    let (_dir, app) = make_test_app();
    let resp = api_disconnect_session(&app, "office".into(), 7, "csrf", Lang::En)
        .await
        .expect("the action answers");
    assert_eq!(resp.status(), 200);
    assert!(
        body(resp)
            .await
            .contains("The tunnel session no longer exists.")
    );
}
