//! Tun log — end-to-end tests for issue #293.
//!
//! ## What we exercise
//!
//! A real `pangolin-ngx` and a real `pangolin-tun`. The tun log is
//! the only place an operator can see **why** a tun-backed request
//! failed, so these tests pin the four things that matter:
//!
//! 1. **The stream is admin-only.** An unauthenticated `GET` answers
//!    401 with a JSON body — not a redirect, not an SSE frame.
//! 2. **A tun request produces a row.** The request that went through
//!    the tunnel is in the log, with the tun's name and the target
//!    it was dialled for.
//! 3. **A tun failure produces exactly one row, with the reason.**
//!    A tun that is offline produces one `kind=error` row whose
//!    `error_kind` is `not_online` — and the **access log** has no
//!    row for the same request, because the request never reached a
//!    backend.
//! 4. **The tunnel's lifecycle is on the same timeline.** A tun that
//!    comes online and goes offline produces one `kind=event` row
//!    each.
//!
//! Prerequisite: `make build` (the tests spawn `pangolin-ngx` and
//! `pangolin-tun` from `target/release/` or `bin/`).

use std::time::Duration;

use chrono::Utc;
use pangolin_core::db;
use pangolin_core::types::{Domain, HostMode, Site};
use rusqlite::Connection;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use crate::admin_harness::AdminClient;
use crate::harness::{
    NgxProcess, TunProcess, admin_session_cookie, init_pangolin_db, raw_request,
    read_sse_data_frames, wait_for_log,
};

// ─────────────────────────────────────────────────────────────────
// DB seed helpers
// ─────────────────────────────────────────────────────────────────

fn seed_site(conn: &Connection, name: &str, backend: &str) {
    let now = Utc::now();
    db::upsert_site(
        conn,
        &Site {
            name: name.into(),
            backend: backend.into(),
            enabled: true,
            host_mode: HostMode::Passthrough,
            host_custom: None,
            created_at: now,
            updated_at: now,
            domain_count: 0,
        },
    )
    .expect("insert site");
}

fn seed_domain(conn: &Connection, domain: &str, site_name: &str) {
    db::upsert_domain(
        conn,
        &Domain {
            domain: domain.into(),
            site_name: site_name.into(),
            enabled: true,
            auto_issue: false,
            dns_provider: None,
            challenge_kind: None,
            created_at: Utc::now(),
        },
    )
    .expect("insert domain");
}

/// Insert a tun row with a known token. The token is stored in the
/// clear, which is what the tun presents.
fn seed_tun(conn: &Connection, name: &str) {
    use pangolin_core::types::Tun;
    db::upsert_tun(
        conn,
        &Tun {
            name: name.into(),
            token: Some("test-token".into()),
            token_hash: None,
            enabled: true,
            online: false,
            registered_at: None,
            last_seen_at: None,
            expires_at: None,
            last_error: None,
            last_error_kind: None,
            last_error_at: None,
            last_error_transport: None,
        },
    )
    .expect("insert tun");
}

// ─────────────────────────────────────────────────────────────────
// Mock upstream
// ─────────────────────────────────────────────────────────────────

/// Tiny HTTP backend that replies 200 OK to every request.
struct MockHttpBackend {
    addr: String,
    _handle: tokio::task::JoinHandle<()>,
}

impl MockHttpBackend {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let handle = tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(s) => s,
                    Err(_) => break,
                };
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(2048);
                    let mut tmp = [0u8; 1024];
                    loop {
                        match timeout(Duration::from_secs(2), stream.read(&mut tmp)).await {
                            Ok(Ok(0)) => break,
                            Ok(Ok(n)) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Ok(Err(_)) => break,
                            Err(_) => break,
                        }
                    }
                    let body = b"{\"ok\":true}";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                    let _ = stream.flush().await;
                });
            }
        });
        Self {
            addr,
            _handle: handle,
        }
    }

    fn addr(&self) -> &str {
        &self.addr
    }
}

// ─────────────────────────────────────────────────────────────────
// Frame helpers
// ─────────────────────────────────────────────────────────────────

/// Parse the JSON rows out of the SSE frames.
fn rows(frames: &[String]) -> Vec<serde_json::Value> {
    frames
        .iter()
        .filter_map(|f| serde_json::from_str::<serde_json::Value>(f).ok())
        .collect()
}

/// The rows of one kind.
fn rows_of_kind<'a>(rows: &'a [serde_json::Value], kind: &str) -> Vec<&'a serde_json::Value> {
    rows.iter()
        .filter(|r| r.get("kind").and_then(|k| k.as_str()) == Some(kind))
        .collect()
}

/// Read the SSE frames of one stream.
async fn read_stream(
    ngx: &NgxProcess,
    path: &str,
    cookie: Option<&str>,
    within: Duration,
) -> Vec<String> {
    let addr = format!("127.0.0.1:{}", ngx.admin_port);
    read_sse_data_frames(&addr, path, within, cookie)
        .await
        .unwrap_or_else(|e| panic!("read {path}: {e}"))
}

/// Wait until the gateway has **registered** the tun's session.
///
/// The tun's own "connected to ngx" line fires before the gateway
/// registers the session — the gateway answers the tun's handshake
/// first — so a test that depends on the tun being *usable* has to
/// wait for the gateway's own line.
async fn wait_for_the_gateway_to_register_the_tun(ngx: &NgxProcess) {
    assert!(
        wait_for_log(&ngx.log, "connected over", Duration::from_secs(15)).await,
        "the gateway never registered the tun session\nngx log:\n{}",
        ngx.log_string()
    );
}

// ─────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────

/// tun_log_sse_requires_auth — the tun log's SSE endpoint is
/// admin-only, and it says so in JSON.
///
/// The browser's `EventSource` cannot read a redirect, and an
/// SSE-shaped error would be parsed as a frame: the endpoint
/// short-circuits to a plain-JSON 401 whose body names the stream.
#[tokio::test]
async fn tun_log_sse_requires_auth() {
    let ngx = NgxProcess::start(init_pangolin_db).await;
    let addr = format!("127.0.0.1:{}", ngx.admin_port);

    let mut stream: TcpStream = timeout(Duration::from_secs(5), TcpStream::connect(&addr))
        .await
        .expect("connect")
        .expect("connect");
    let req = "GET /api/logs/tun/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n";
    stream.write_all(req.as_bytes()).await.expect("write");
    stream.flush().await.expect("flush");

    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let _ = timeout(Duration::from_secs(3), stream.read_to_end(&mut buf)).await;
    let text = String::from_utf8_lossy(&buf).into_owned();

    let status: u16 = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    assert_eq!(
        status,
        401,
        "expected 401 Unauthorized, got {status}. body={text:?}\nngx log:\n{}",
        ngx.log_string()
    );
    assert!(
        text.to_ascii_lowercase().contains("application/json"),
        "the 401 must be a JSON body, not an SSE frame: {text}"
    );
    assert!(
        text.contains("tun logs"),
        "the body must name the stream the operator tried to open: {text}"
    );
}

/// tun_log_sse_replays_then_streams_live — the tun log replays what
/// it has and then tails the live stream.
///
/// A request that went through the tunnel is **not** in the access
/// log's shape: it carries the tun's name and the target the tunnel
/// was dialled for. This is the whole point of the tun log.
#[tokio::test]
async fn tun_log_sse_replays_then_streams_live() {
    let backend = MockHttpBackend::start().await;
    let backend_addr = backend.addr().to_string();
    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office");
            seed_site(&conn, "tun-site", &format!("office:http://{backend_addr}"));
            seed_domain(&conn, "tun.test", "tun-site");
        }
    })
    .await;

    // The tun has to be online, or the request never reaches the
    // tunnel at all.
    let _tun = TunProcess::start(&ngx, "office", "test-token").await;
    wait_for_the_gateway_to_register_the_tun(&ngx).await;

    let session_cookie = admin_session_cookie(&ngx).await;
    let http_addr = format!("127.0.0.1:{}", ngx.http_port);

    // 1) A request **before** the stream opens — it must be replayed.
    let (status_before, _) = raw_request(&http_addr, "tun.test", "GET", "/before", b"").await;
    assert_eq!(status_before, 200, "the tun request must succeed");

    // 2) Open the stream and let the replay drain.
    let sse_addr = format!("127.0.0.1:{}", ngx.admin_port);
    let sse_cookie = session_cookie.clone();
    let sse_task = tokio::spawn(async move {
        read_sse_data_frames(
            &sse_addr,
            "/api/logs/tun/stream",
            Duration::from_secs(5),
            Some(&sse_cookie),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    // 3) A request **after** the stream opened — it must arrive live.
    let (status_after, _) = raw_request(&http_addr, "tun.test", "GET", "/after", b"").await;
    assert_eq!(status_after, 200, "the tun request must succeed");

    let frames = sse_task.await.expect("sse task join").expect("sse frames");
    let rows = rows(&frames);
    assert!(
        !rows.is_empty(),
        "expected at least one tun log row, got 0. frames={frames:?}\nngx log:\n{}",
        ngx.log_string()
    );

    for path in ["/before", "/after"] {
        let row = rows
            .iter()
            .find(|r| r.get("path").and_then(|p| p.as_str()) == Some(path))
            .unwrap_or_else(|| {
                panic!(
                    "no tun log row for path={path}. rows={rows:?}\nngx log:\n{}",
                    ngx.log_string()
                )
            });
        assert_eq!(row["kind"], "request");
        assert_eq!(row["tun"], "office");
        assert_eq!(row["method"], "GET");
        assert_eq!(row["host"], "tun.test");
        assert_eq!(row["status"], 200);
        assert!(
            row["duration_ms"].as_u64().is_some(),
            "duration_ms must be a number: {row}"
        );
        assert_eq!(
            row["target"], backend_addr,
            "the row must name the backend the tunnel was dialled for: {row}"
        );
    }
}

/// tun_offline_request_appears_in_the_tun_log_with_the_reason — the
/// gap this log exists for.
///
/// A tun that is not online answers the client with a 502 and leaves
/// **no** trace in the access log (the request never reached a
/// backend, so `response_filter` never ran). The tun log carries the
/// failure and the reason.
#[tokio::test]
async fn tun_offline_request_appears_in_the_tun_log_with_the_reason() {
    let ngx = NgxProcess::start({
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office");
            // A backend nobody listens on — the tun is not running
            // anyway, so the gateway never gets that far.
            seed_site(&conn, "tun-site", "office:http://127.0.0.1:1");
            seed_domain(&conn, "tun.test", "tun-site");
        }
    })
    .await;

    let session_cookie = admin_session_cookie(&ngx).await;
    let http_addr = format!("127.0.0.1:{}", ngx.http_port);

    // The request fails — the client sees a 502.
    let (status, _) = raw_request(&http_addr, "tun.test", "GET", "/offline", b"").await;
    assert_eq!(
        status,
        502,
        "an offline tun must answer 502\nngx log:\n{}",
        ngx.log_string()
    );

    // The tun log carries the failure.
    let tun_frames = read_stream(
        &ngx,
        "/api/logs/tun/stream",
        Some(&session_cookie),
        Duration::from_secs(2),
    )
    .await;
    let tun_rows = rows(&tun_frames);
    let errors = rows_of_kind(&tun_rows, "error");
    assert_eq!(
        errors.len(),
        1,
        "exactly one failure row, got {errors:?}\nngx log:\n{}",
        ngx.log_string()
    );
    let row = errors[0];
    assert_eq!(row["error_kind"], "not_online");
    assert_eq!(row["tun"], "office");
    assert_eq!(row["method"], "GET");
    assert_eq!(row["path"], "/offline");
    assert_eq!(row["host"], "tun.test");
    assert_eq!(row["status"], 502);
    assert!(
        row["error"]
            .as_str()
            .is_some_and(|e| e.contains("not online")),
        "the row must carry the reason: {row}"
    );

    // The access log has **no** row for the same request — the
    // request never reached a backend. This is the semantic the
    // issue keeps on purpose: the access log records what reached a
    // backend, the tun log records what the tunnel did.
    let access_frames = read_stream(
        &ngx,
        "/api/logs/stream",
        Some(&session_cookie),
        Duration::from_secs(2),
    )
    .await;
    let access_rows = rows(&access_frames);
    assert!(
        !access_rows
            .iter()
            .any(|r| r.get("path").and_then(|p| p.as_str()) == Some("/offline")),
        "the failed tun request must not appear in the access log: {access_rows:?}"
    );
}

/// tun_refused_backend_appears_with_the_tun_reason — the tun is
/// online but the backend behind it is not.
///
/// The tun answers `ERR <reason>` on the CONNECT exchange; the
/// gateway turns that into a 502 and records the reason the **tun**
/// gave.
#[tokio::test]
async fn tun_refused_backend_appears_with_the_tun_reason() {
    // A port nobody listens on: the tun's dial fails and it answers
    // `ERR <reason>`.
    let dead_port = {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    };

    let ngx = NgxProcess::start({
        let dead_port = dead_port;
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office");
            seed_site(
                &conn,
                "tun-site",
                &format!("office:http://127.0.0.1:{dead_port}"),
            );
            seed_domain(&conn, "tun.test", "tun-site");
        }
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;
    wait_for_the_gateway_to_register_the_tun(&ngx).await;

    let session_cookie = admin_session_cookie(&ngx).await;
    let http_addr = format!("127.0.0.1:{}", ngx.http_port);

    let (status, _) = raw_request(&http_addr, "tun.test", "GET", "/refused", b"").await;
    assert_eq!(
        status,
        502,
        "a refused backend must answer 502\nngx log:\n{}",
        ngx.log_string()
    );

    let tun_frames = read_stream(
        &ngx,
        "/api/logs/tun/stream",
        Some(&session_cookie),
        Duration::from_secs(2),
    )
    .await;
    let tun_rows = rows(&tun_frames);
    let errors = rows_of_kind(&tun_rows, "error");
    let refused = errors
        .iter()
        .find(|r| r.get("error_kind").and_then(|k| k.as_str()) == Some("backend_refused"))
        .unwrap_or_else(|| {
            panic!(
                "no backend_refused row: {errors:?}\nngx log:\n{}",
                ngx.log_string()
            )
        });
    assert_eq!(refused["tun"], "office");
    assert_eq!(refused["path"], "/refused");
    assert!(
        refused["error"].as_str().is_some_and(|e| !e.is_empty()),
        "the row must carry the reason the tun gave: {refused}"
    );
}

/// tun_connect_and_disconnect_appear_as_events — the tunnel's
/// lifecycle is on the same timeline as its traffic.
///
/// "The site is 502-ing" and "the tun went offline" are the same
/// question; the answer has to be on one timeline.
#[tokio::test]
async fn tun_connect_and_disconnect_appear_as_events() {
    let backend = MockHttpBackend::start().await;
    let backend_addr = backend.addr().to_string();
    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office");
            seed_site(&conn, "tun-site", &format!("office:http://{backend_addr}"));
            seed_domain(&conn, "tun.test", "tun-site");
        }
    })
    .await;

    let session_cookie = admin_session_cookie(&ngx).await;

    // The stream is open **before** the tun arrives, so both events
    // arrive on the live tail.
    let sse_addr = format!("127.0.0.1:{}", ngx.admin_port);
    let sse_cookie = session_cookie.clone();
    let sse_task = tokio::spawn(async move {
        read_sse_data_frames(
            &sse_addr,
            "/api/logs/tun/stream",
            Duration::from_secs(10),
            Some(&sse_cookie),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    // The tun comes online, then goes away again.
    //
    // The transport is pinned to **tcp** on purpose: the tun is
    // killed, not asked to leave, so the gateway learns about the
    // departure from the closed socket. A QUIC session only ends when
    // the connection's idle timeout expires, which is far beyond this
    // test's budget — and the tun has no signal handler that would
    // close the connection on the way out.
    {
        let _tun = TunProcess::start_with_transport(&ngx, "office", "test-token", "tcp").await;
        wait_for_the_gateway_to_register_the_tun(&ngx).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // The tun is killed by the drop above; the gateway sees the
    // session end a moment later.
    tokio::time::sleep(Duration::from_millis(2000)).await;

    let tun_frames = sse_task.await.expect("sse task join").expect("sse frames");
    let tun_rows = rows(&tun_frames);
    let events = rows_of_kind(&tun_rows, "event");
    let names: Vec<&str> = events
        .iter()
        .filter_map(|e| e.get("event").and_then(|v| v.as_str()))
        .collect();
    assert!(
        names.contains(&"connected"),
        "the tun's arrival must be an event: {events:?}\nngx log:\n{}",
        ngx.log_string()
    );
    assert!(
        names.contains(&"disconnected"),
        "the tun's departure must be an event: {events:?}\nngx log:\n{}",
        ngx.log_string()
    );
    for event in &events {
        assert_eq!(event["kind"], "event");
        assert_eq!(event["tun"], "office");
        assert!(
            event.get("transport").and_then(|t| t.as_str()).is_some(),
            "an event must name the transport it came in on: {event}"
        );
    }
}

/// tun_log_admin_page_renders — the page exists, is behind the admin
/// session, and points at the stream.
#[tokio::test]
async fn tun_log_admin_page_renders() {
    let ngx = NgxProcess::start(init_pangolin_db).await;

    // Without a session the page is not reachable (the same as every
    // other admin page).
    let anonymous = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    let resp = anonymous
        .get(&format!("http://127.0.0.1:{}/logs/tun", ngx.admin_port))
        .send()
        .await
        .expect("GET /logs/tun");
    assert_ne!(
        resp.status().as_u16(),
        200,
        "an unauthenticated /logs/tun must not be readable"
    );

    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.expect("login");
    let resp = client.get("/logs/tun").await.expect("GET /logs/tun");
    assert_eq!(resp.status().as_u16(), 200, "/logs/tun must be 200 OK");

    let body = resp.text().await.expect("body");
    assert!(
        body.contains("/api/logs/tun/stream"),
        "the page must reference the tun log's stream: {body}"
    );
}
