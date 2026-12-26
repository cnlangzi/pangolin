use super::*;
use pangolin_core::CertManager;
use pangolin_core::config::Config;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// An app behind a throwaway database, plus a session store.
async fn test_app() -> (tempfile::TempDir, Arc<App>) {
    let dir = tempfile::TempDir::new().expect("tempdir");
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

/// Start the admin listener on a free port and hand back its
/// address.
async fn start_listener(
    app: Arc<App>,
) -> (
    std::net::SocketAddr,
    Arc<::admin::state::SessionStore>,
    CancellationToken,
) {
    let listener =
        crate::reuseport::bind_tcp_without_reuseport("127.0.0.1:0".parse().expect("an address"))
            .expect("the admin listener binds");
    let local = listener.local_addr().expect("the address");
    let sessions = Arc::new(::admin::state::SessionStore::default());
    let shutdown = CancellationToken::new();
    let app_for_listener = app.clone();
    let sessions_for_listener = sessions.clone();
    let shutdown_for_listener = shutdown.clone();
    tokio::spawn(async move {
        serve_listener(
            listener,
            app_for_listener,
            sessions_for_listener,
            shutdown_for_listener,
        )
        .await;
    });
    (local, sessions, shutdown)
}

/// The answer to a raw HTTP/1.1 request against the admin
/// listener.
async fn request(addr: SocketAddr, raw: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    stream.write_all(raw.as_bytes()).await.expect("write");
    stream.flush().await.expect("flush");
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.expect("read");
    String::from_utf8_lossy(&answer).into_owned()
}

/// The admin listener answers the status endpoints without a session.
///
/// The regression this pins: the admin UI is served by the
/// gateway's own hyper listener now (issue #261), and the health
/// endpoint has to keep answering on it.
///
/// The status endpoints are the operator's liveness probe, so they
/// answer without credentials. The listener answers them before the
/// admin handler sees the request — they never reach the session
/// gate. The gate itself is pinned by
/// `the_admin_anonymous_surface_is_the_status_endpoints` in
/// `crates/admin/src/routes/tests.rs`.
#[tokio::test]
async fn the_admin_listener_answers_the_status_endpoints() {
    let (_dir, app) = test_app().await;
    let (addr, _sessions, shutdown) = start_listener(app).await;

    for path in ["/health", "/ping"] {
        let answer = request(
            addr,
            &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            answer.starts_with("HTTP/1.1 200 OK"),
            "{path} must answer without a session: {answer:?}"
        );
        assert!(
            answer
                .to_ascii_lowercase()
                .contains("content-type: text/plain"),
            "{path} must answer as text: {answer:?}"
        );
        // The body is empty: the probe reads the status line, and a
        // body would only make the answer bigger.
        let body = answer.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        assert!(
            body.is_empty(),
            "{path} must answer with an empty body: {answer:?}"
        );
    }

    // `/healthz` reports the generation's state: 200 while it serves,
    // 503 while it drains. Either is an answer — the point is that it
    // answers at all without a session.
    let answer = request(
        addr,
        "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    shutdown.cancel();

    assert!(
        answer.starts_with("HTTP/1.1 200 OK") || answer.starts_with("HTTP/1.1 503"),
        "/healthz must answer without a session: {answer:?}"
    );
}

/// The admin request sees the peer address of its connection.
///
/// The regression this pins: hyper 1.x does not put the peer
/// address into the request's extensions — it is known when the
/// connection is accepted and nowhere else. The listener has to
/// take it there itself, or the request handling path loses the
/// address the pingora era had in its `ServerSession` (issue
/// #261).
///
/// The address is observed through the log line the request
/// handling path writes: it is the one place where the address
/// the listener accepted shows up outside the request itself.
#[tokio::test]
async fn the_admin_request_sees_the_peer_address() {
    let (_dir, app) = test_app().await;
    let (addr, _sessions, shutdown) = start_listener(app).await;
    assert!(
        install_log_capture(),
        "another test installed a logger first — this one cannot capture the log"
    );

    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let client = stream.local_addr().expect("the client's address");
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .expect("write");
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.expect("read");

    // The log line is written by the connection task, so the test
    // waits for it.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if captured_log().contains(&client.to_string()) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the request handling path never saw the peer address {client}: {}",
            captured_log()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    shutdown.cancel();
}

/// A body over the limit is refused with a 413.
///
/// The regression this pins: the admin listener reads the body
/// before the handler runs, so a client must not be able to make
/// the node buffer an arbitrary amount of memory (issue #261).
#[tokio::test]
async fn the_admin_rejects_a_body_larger_than_one_mebibyte() {
    let (_dir, app) = test_app().await;
    let (addr, _sessions, shutdown) = start_listener(app).await;

    let head = format!(
        "POST /login HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        MAX_BODY_BYTES + 1
    );
    let answer = request(addr, &head).await;
    shutdown.cancel();

    assert!(
        answer.starts_with("HTTP/1.1 413"),
        "an oversized body must be refused with a 413: {answer:?}"
    );
}

/// An idle keep-alive connection is closed after the idle
/// timeout.
///
/// The regression this pins: pingora's `set_keepalive(Some(60))`
/// closed an idle connection after a minute, and the listener has
/// to keep that behaviour (issue #261).
///
/// The clock is paused, so the minute passes in virtual time. The
/// measurement is taken **on the server**: the client learns about
/// the close whenever the runtime gets around to it, and with a
/// paused clock that is whenever the next timer happens to be —
/// the server knows when its own timeout fired.
#[tokio::test(start_paused = true)]
async fn an_idle_admin_connection_is_closed_after_sixty_seconds() {
    let (_dir, app) = test_app().await;
    let sessions = Arc::new(::admin::state::SessionStore::default());
    let shutdown = CancellationToken::new();

    // The connection is served by the production code over an
    // in-memory pipe; the test only watches when it ends. A pipe
    // and not a socket, because the clock is paused: the runtime
    // skips over the idle periods of a socket, and the moment the
    // client notices the close would say nothing about when it
    // happened. A pipe hands the bytes over as soon as they are
    // written.
    let (mut client, server) = tokio::io::duplex(4096);
    let (ended, waited) = tokio::sync::oneshot::channel();
    let app_for_connection = app.clone();
    let sessions_for_connection = sessions.clone();
    let shutdown_for_connection = shutdown.clone();
    tokio::spawn(async move {
        let accepted_at = tokio::time::Instant::now();
        let _ = serve_connection(
            TokioIo::new(server),
            "127.0.0.1:9000".parse().expect("an address"),
            app_for_connection,
            sessions_for_connection,
            shutdown_for_connection,
        )
        .await;
        let _ = ended.send(accepted_at.elapsed());
    });

    // The client: one request, then the connection goes idle.
    client
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .expect("write");
    client.flush().await.expect("flush");

    // The answer has to arrive before the connection goes idle,
    // otherwise the timeout would measure the request and not the
    // idle period.
    let mut answer = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = client.read(&mut buf).await.expect("read");
        if n == 0 {
            break;
        }
        answer.extend_from_slice(&buf[..n]);
        if answer.windows(4).any(|w| w == b"\r\n\r\n".as_slice()) {
            break;
        }
    }
    assert!(
        answer.starts_with(b"HTTP/1.1 200 OK".as_slice()),
        "the health endpoint must answer: {answer:?}"
    );

    // The server closes the connection when the idle timeout runs
    // out.
    let held = tokio::time::timeout(Duration::from_secs(300), waited)
        .await
        .expect("the idle connection must be closed")
        .expect("the connection reports its end");
    shutdown.cancel();

    assert!(
        held >= Duration::from_secs(50) && held <= Duration::from_secs(70),
        "the idle connection must be closed after about sixty seconds, got {held:?}"
    );
}

/// A body over the limit is told apart from a broken one.
///
/// The regression this pins: the two failures are different — the
/// first is the client's mistake and gets a 413, the second is a
/// connection that broke and cannot be answered at all.
#[tokio::test]
async fn an_oversized_body_is_told_apart_from_a_broken_one() {
    let oversized = hyper::Request::builder()
        .method("POST")
        .uri("/login")
        .body(Full::new(Bytes::from(vec![b'x'; MAX_BODY_BYTES + 1])))
        .expect("the request builds");
    let error = read_body(oversized)
        .await
        .expect_err("the body is over the limit");
    assert!(
        matches!(error, ReadError::TooLarge),
        "a body over the limit is the client's mistake"
    );

    let within = hyper::Request::builder()
        .method("POST")
        .uri("/login")
        .body(Full::new(Bytes::from_static(b"a=1")))
        .expect("the request builds");
    let body = read_body(within).await.expect("the body is read");
    assert_eq!(body, b"a=1");
}

/// The finished connections leave the set.
///
/// The regression this pins: a `JoinSet` keeps the entry of every
/// finished task until it is joined, so a listener that never
/// joins them grows with every connection it ever accepted.
#[tokio::test]
async fn the_finished_connections_leave_the_set() {
    let mut connections = tokio::task::JoinSet::new();
    for _ in 0..10 {
        connections.spawn(async { 1u8 });
    }
    // Let the tasks finish.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        connections.len(),
        10,
        "the finished tasks are still in the set"
    );

    reap_connections(&mut connections);
    assert_eq!(
        connections.len(),
        0,
        "the finished tasks have to leave the set"
    );
}

/// `admin.addr` accepts a hostname.
///
/// The regression this pins: the gateway resolves the admin
/// address itself now (issue #261), and a deployment that exposes
/// the admin UI by name must keep working.
#[tokio::test]
async fn a_hostname_is_a_valid_admin_address() {
    let resolved = resolve_admin_addr("localhost:9081")
        .await
        .expect("localhost resolves");
    assert_eq!(resolved.port(), 9081);
}

/// An admin address that does not resolve is refused.
///
/// The regression this pins: the check and the runtime have to
/// agree on what "usable" means (issue #261).
#[tokio::test]
async fn an_admin_address_that_does_not_resolve_is_refused() {
    let error = resolve_admin_addr("no-such-host.invalid:9081")
        .await
        .expect_err("a name that does not resolve must be refused");
    assert!(
        error.to_string().contains("admin.addr"),
        "the error has to name the key: {error}"
    );
}

// ---- the log capture the peer test reads ------------------------

/// The log lines the tests collect.
static LOG: std::sync::OnceLock<std::sync::Mutex<Vec<u8>>> = std::sync::OnceLock::new();

/// A logger that collects what is written into [`LOG`].
struct CapturingLogger;

impl log::Log for CapturingLogger {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let Some(buffer) = LOG.get() else {
            return;
        };
        let mut buffer = buffer.lock().expect("the log buffer");
        buffer.extend_from_slice(format!("{}\n", record.args()).as_bytes());
    }

    fn flush(&self) {}
}

/// Install the collecting logger — once for the whole test
/// binary, because the `log` crate allows a single one.
///
/// Returns whether the capture is live: a test that installed a
/// logger first takes the slot, and the caller has to know that
/// its capture will never fill.
fn install_log_capture() -> bool {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    let mut installed = false;
    INSTALL.call_once(|| {
        LOG.set(std::sync::Mutex::new(Vec::new()))
            .expect("the log buffer");
        // Another test may have installed a logger already — it
        // takes the slot, and the caller has to know that its
        // capture will never fill.
        installed = log::set_boxed_logger(Box::new(CapturingLogger)).is_ok();
        if installed {
            // The `log` crate keeps the level at `Off` until
            // somebody raises it — without this the debug lines
            // never reach the logger.
            log::set_max_level(log::LevelFilter::Trace);
        }
    });
    installed
}

/// The log lines collected so far.
fn captured_log() -> String {
    let Some(buffer) = LOG.get() else {
        return String::new();
    };
    let buffer = buffer.lock().expect("the log buffer");
    String::from_utf8_lossy(&buffer).into_owned()
}
