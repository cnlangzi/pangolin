//! Real-binary e2e tests.
//!
//! Unlike the rest of `tests/src/*.rs` (which test the `pangolin-core`
//! library with in-process mock backends), these tests drive the
//! **actual `pangolin-ngx` and `pangolin-tun` binaries** the way
//! production would: real subprocesses, real ports, real TLS, real
//! WebSocket upgrade, real CLI parsing.
//!
//! Run with: `cargo test --features integration -p pangolin-integration-tests real_e2e`
//!
//! Prerequisite: `make build` (or `cargo build --release -p ngx -p tun`)
//! so the binaries exist at `target/release/{ngx,tun}`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Utc};
use pangolin_core::db;
use rusqlite::Connection;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::harness::{
    InspectingBackend, KeepAliveBackend, NgxProcess, RecordedRequest, TunProcess, find_double_crlf,
    init_pangolin_db, raw_request_raw, seed_googlebot_registry,
};

/// Issue a raw HTTP/1.1 GET to `addr` with the given `Host` header,
/// returning the response body. Wrapper around the shared
/// `harness::raw_request` — see that helper for why we bypass
/// reqwest (it ignores user-supplied `Host` headers in 0.12+).
async fn raw_get(addr: &str, host: &str, path: &str) -> (u16, String) {
    crate::harness::raw_request(addr, host, "GET", path, &[]).await
}

/// Issue a raw HTTP/1.1 request with a caller-chosen method.
async fn raw_request(
    addr: &str,
    host: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> (u16, String) {
    crate::harness::raw_request(addr, host, method, path, body).await
}

// ---------------------------------------------------------------------------
// Minimal in-process mock HTTP backend for tunnel tests.
// ---------------------------------------------------------------------------

struct MockBackend {
    addr: String,
    requests: Arc<Mutex<Vec<String>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockBackend {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_for_task = requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(s) => s,
                    Err(_) => return,
                };
                let reqs = reqs_for_task.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = match stream.read(&mut buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req.lines().next().unwrap_or("").to_string();
                    reqs.lock().await.push(first_line.clone());
                    // Reply 200 OK with body `{"method":..., "path":..., "host":...}`
                    let response = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 42\r\nConnection: close\r\n\r\n{\"method\":\"GET\",\"path\":\"/api\",\"host\":\"x\"}";
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            addr,
            requests,
            handle,
        }
    }

    fn addr(&self) -> &str {
        &self.addr
    }
}

impl Drop for MockBackend {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

// ---------------------------------------------------------------------------
// DB seed helpers.
// ---------------------------------------------------------------------------

fn seed_site(conn: &Connection, name: &str, backend: &str) {
    seed_site_with_host_mode(conn, name, backend, "passthrough", None);
}

fn seed_site_with_host_mode(
    conn: &Connection,
    name: &str,
    backend: &str,
    host_mode: &str,
    host_custom: Option<&str>,
) {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO sites (name, backend, enabled, host_mode, host_custom, created_at, updated_at) \
         VALUES (?1, ?2, 1, ?3, ?4, ?5, ?5)",
        rusqlite::params![name, backend, host_mode, host_custom, now],
    )
    .expect("insert site with host_mode");
}

fn seed_domain(conn: &Connection, domain: &str, site_name: &str) {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO domains (domain, site_name, enabled, created_at) VALUES (?1, ?2, 1, ?3)",
        rusqlite::params![domain, site_name, now],
    )
    .expect("insert domain");
}

/// Insert a `certs` row for a domain. Required by tests that
/// bypass the ACME issuance flow and write a cert blob directly to
/// `cert_dir/{domain}` (autocert DirCache format) — they must also
/// seed the matching `certs` row so the in-memory `CertLinkCache`
/// (fix/cert_www) builds the link at startup. The `cert_file` /
/// `key_file` columns are placeholders; the cache only consults
/// `certs.domain` and `certs.sans`. The actual blob on disk is
/// written separately by the test, post-startup, so the SNI callback
/// can find it via `cert_dir/{domain}`.
///
/// Shared with `tunnel_transport.rs`, so the two suites cannot drift
/// apart on the `certs` row.
pub(crate) fn seed_cert(conn: &Connection, domain: &str) {
    let now = Utc::now().to_rfc3339();
    let sans_json = serde_json::to_string(&vec![domain.to_string()]).expect("serialize sans");
    conn.execute(
        "INSERT INTO certs (domain, cert_file, key_file, created_at, sans, source, status)
         VALUES (?1, '/dev/null', '/dev/null', ?2, ?3, 'manual', 'issued')",
        rusqlite::params![domain, now, sans_json],
    )
    .expect("insert cert");
}

fn seed_tun(conn: &Connection, name: &str, enabled: bool) {
    // Convenience wrapper: insert a tun with token "test-token"
    // (matches the harness's `TunProcess::start(..., "test-token")`
    // call). v2: `tun` carries its own auth credential.
    seed_tun_with_token(conn, name, "test-token", enabled, None);
}

fn seed_tun_with_token(
    conn: &Connection,
    name: &str,
    token: &str,
    enabled: bool,
    expires_at: Option<&str>,
) {
    let now = Utc::now().to_rfc3339();
    // V3 (issue #39): `tun.token` is no longer the comparison
    // value — `tun.token_hash = sha256(token)` is. The WS server
    // hashes the inbound bearer and matches against the hash.
    // Compute it here so the test exercises the same path as
    // production — `db::sha256_hex` is that path.
    let hash = db::sha256_hex(token);
    conn.execute(
        "INSERT INTO tun (name, token, token_hash, enabled, online, registered_at, last_seen_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, ?5, ?6)",
        rusqlite::params![name, token, hash, enabled as i32, now, expires_at],
    )
    .expect("insert tun");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Full HTTP request flow through the tunnel.
///
/// **This is the regression test for three bugs that the original
/// `real_e2e_tunnel_full` test missed**:
///
/// 1. The tunnel WS read loop in `tunnel.rs` was a `while let` that
///    consumed every message from the stream, leaving the inner
///    `select!` to read the *next* (non-existent) message — every
///    request was silently dropped. Fixed by switching to a flat
///    `loop { select! { msg = ws_read.next() => ... } }`.
///
/// 2. `proxy.rs` was sending a bare `TunnelRequestFrame` (msgpack),
///    but `tun::client::handle_stream` deserializes into `TunnelFrame`
///    and matches on the `Req` variant. The two types are NOT
///    wire-compatible: a serialized `TunnelRequestFrame` is not
///    decodable as a `TunnelFrame::Req`. Fixed by wrapping the frame
///    in `TunnelFrame::Req` before serializing.
///
/// 3. `proxy.rs` was sending `req.path` as the request line (e.g.
///    `/foo?bar`). The tun client then built the backend URL by
///    prepending the `Host` header — so a request to host
///    `yaitoo.cn` with a `tun local → http://127.0.0.1:9020`
///    backend ended up at `http://yaitoo.cn/foo?bar` (DNS failure
///    or wrong-server connection). Fixed by having ngx send the
///    full backend URL (e.g. `http://127.0.0.1:9020/foo?bar`) in
///    the `path` field.
///
/// This test catches all three by performing a real HTTP request
/// end-to-end: client → ngx → tun → backend. A regression on any
/// of the three bugs causes the request to hang/timeout.
#[tokio::test]
async fn real_e2e_tunnel_http_request_through_tun() {
    // Start a real mock HTTP backend that echoes the request method,
    // path, and Host header. We verify ALL THREE of (method, path,
    // Host) reach the backend unchanged, so a regression in URL
    // construction (Bug 3) is immediately visible.
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
        // Backend format: `tun_name:url`. The `office` prefix tells
        // ngx to route through the "office" tun session. The URL is
        // the real destination — the tun client must use it as the
        // origin, NOT the Host header (Bug 3 regression check).
        seed_site(
            &conn,
            "office-site",
            &format!("office:http://{backend_addr}"),
        );
        seed_domain(&conn, "office.test", "office-site");
    })
    .await;

    // Spin up a real `pangolin-tun` binary. It connects to ngx's
    // tunnel port, performs the WS handshake + auth, and registers
    // itself in `app.tun_sessions["office"]`. After this returns,
    // every request to host `office.test` is supposed to flow
    // through this tun.
    let _tun = TunProcess::start(&ngx, "office", "test-token").await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, body) =
        raw_request(&addr, "office.test", "POST", "/api/echo?x=1&y=2", b"hello").await;

    // 1) Status must be 200 (not 502, not 504 timeout) — proves
    //    the request reached the backend and the response came
    //    back. A timeout here would mean the request was dropped
    //    (Bug 1) or malformed (Bug 2) on the wire.
    assert_eq!(
        status,
        200,
        "expected 200 from backend via tunnel, got {status} (body={body:?}). \
         ngx log:\n{}\ntun log:\n(proxied)",
        ngx.log_string()
    );

    // 2) Backend must have actually received the request — proves
    //    ngx forwarded it through the tun to the configured
    //    backend, not to some default / wrong host (Bug 3).
    let seen = backend.seen().await;
    assert_eq!(
        seen.len(),
        1,
        "backend should have seen exactly 1 request, saw {}. \
         If 0, the request never reached the backend (Bug 3 — \
         wrong URL, or Bug 1/2 — request dropped before sending). \
         ngx log:\n{}",
        seen.len(),
        ngx.log_string()
    );
    let req = &seen[0];
    assert_eq!(req.method, "POST", "method must survive tunnel");
    assert_eq!(req.path, "/api/echo", "path part must survive tunnel");
    assert_eq!(
        req.query, "x=1&y=2",
        "query string must survive tunnel byte-exact"
    );
    assert_eq!(
        req.body, b"hello",
        "POST body must reach backend byte-exact through tunnel"
    );
    // Host header should be the public host (`office.test`) as
    // sent by the client — the proxy does NOT rewrite Host to
    // the backend's authority (it's a transparent forward proxy
    // for the Host header).
    let host_header = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Host"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    assert_eq!(
        host_header, "office.test",
        "Host header must pass through tunnel to backend as sent by client"
    );
}

/// **Issue #61 regression test — host_mode=Backend on the tunnel path.**
///
/// Before the v8 refactor, `host_mode` was applied on the
/// *direct* path (ngx `upstream_request_filter`) but **not**
/// on the tunnel path: the request was forwarded through
/// the yamux stream with whatever Host header the client
/// sent. For SPAs (like kinnit) that route by Host, this
/// caused `/chat`, `/`, `/anything` to all collapse into
/// the default page — they all saw an unknown Host.
///
/// This test seeds a site with `host_mode=Backend` and
/// asserts the tun's reqwest-style executor (now
/// `PingoraClientExecutor` in v8) **overwrites the Host
/// header with the backend authority** before sending the
/// request upstream. The InspectingBackend records the
/// Host header it actually saw, and we compare.
#[tokio::test]
async fn real_e2e_tunnel_host_mode_backend_overrides_host() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();
    let backend_addr_for_closure = backend_addr.clone();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
        seed_site_with_host_mode(
            &conn,
            "office-site",
            &format!("office:http://{backend_addr_for_closure}"),
            "backend",
            None,
        );
        seed_domain(&conn, "office.test", "office-site");
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, _body) = raw_request(&addr, "office.test", "GET", "/chat", b"").await;
    assert_eq!(
        status,
        200,
        "expected 200, got {status}. ngx log:\n{}\n-- tun log --\n{}",
        ngx.log_string(),
        _tun.log_string()
    );

    let seen = backend.seen().await;
    assert_eq!(seen.len(), 1, "backend should have seen 1 request");
    let req = &seen[0];
    let host_header = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Host"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    assert_eq!(
        host_header, backend_addr,
        "host_mode=Backend must rewrite Host to backend authority. \
         Got {host_header:?}, expected {backend_addr:?}"
    );
    // Path is preserved regardless of host_mode (the central
    // invariant of v8).
    assert_eq!(req.path, "/chat", "path must survive tunnel byte-exact");
}

/// **Issue #61 regression test — host_mode=Passthrough preserves Host.**
///
/// Companion to the above: when `host_mode=Passthrough`,
/// the Host header must be the public host the client
/// used, not the backend's authority. This is the default
/// behaviour; we lock it in so future refactors can't
/// silently flip it.
#[tokio::test]
async fn real_e2e_tunnel_host_mode_passthrough_preserves_host() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
        seed_site_with_host_mode(
            &conn,
            "office-site",
            &format!("office:http://{backend_addr}"),
            "passthrough",
            None,
        );
        seed_domain(&conn, "office.test", "office-site");
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, _body) = raw_request(&addr, "office.test", "GET", "/api/v1/users?x=1", b"").await;
    assert_eq!(status, 200, "expected 200, got {status}");

    let seen = backend.seen().await;
    assert_eq!(seen.len(), 1);
    let req = &seen[0];
    let host_header = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Host"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    assert_eq!(
        host_header, "office.test",
        "host_mode=Passthrough must leave Host as the public host"
    );
    assert_eq!(req.path, "/api/v1/users", "path must survive tunnel");
    assert_eq!(req.query, "x=1", "query must survive tunnel");
}

/// **Path invariant across host_mode values — Issue #61 companion.**
///
/// For every host_mode, the URI path and query string must
/// round-trip byte-exact. This is the v8 design's central
/// invariant (`host_mode` only rewrites Host, never the
/// path).
#[tokio::test]
async fn real_e2e_tunnel_path_invariant_across_host_modes() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let cases: &[(&str, &str, &str, &str)] = &[
        ("passthrough", "/", "/", ""),
        ("passthrough", "/chat", "/chat", ""),
        (
            "passthrough",
            "/api/v1/users?foo=bar&baz=qux",
            "/api/v1/users",
            "foo=bar&baz=qux",
        ),
        ("backend", "/", "/", ""),
        ("backend", "/chat", "/chat", ""),
        ("backend", "/api/v1/users?x=1", "/api/v1/users", "x=1"),
        ("custom", "/chat", "/chat", ""),
    ];
    for (i, (mode, path, want_path, want_query)) in cases.iter().enumerate() {
        let backend_addr_for_closure = backend_addr.clone();
        let ngx = NgxProcess::start(move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office", true);
            seed_site_with_host_mode(
                &conn,
                "office-site",
                &format!("office:http://{backend_addr_for_closure}"),
                mode,
                Some("custom.example.com"),
            );
            seed_domain(&conn, "office.test", "office-site");
        })
        .await;

        let _tun = TunProcess::start(&ngx, "office", "test-token").await;
        let addr = format!("127.0.0.1:{}", ngx.http_port);
        let (status, _body) = raw_request(&addr, "office.test", "GET", path, b"").await;
        assert_eq!(
            status, 200,
            "case {i} ({mode} {path}): expected 200, got {status}"
        );
        let seen = backend.seen().await;
        assert_eq!(seen.len(), 1, "case {i}: backend saw wrong request count");
        let req = &seen[0];
        assert_eq!(
            &req.path, want_path,
            "case {i} ({mode} {path}): path mismatch"
        );
        assert_eq!(
            &req.query, want_query,
            "case {i} ({mode} {path}): query mismatch"
        );
        backend.reset().await; // (mock has no reset; this is a no-op but kept for symmetry)
    }
}

/// **Regression test for the GET-without-Content-Length hang.**
///
/// Symptom (from production): `curl -v http://yaitoo.cn` against a
/// site whose backend is `tun:http://127.0.0.1:9020` hangs forever —
/// `pangolin-ngx` logs `PROXY: Tunnel routing: yaitoo.cn → tun local`
/// and then nothing further, while the yamux session emits its 30 s
/// keep-alive pings.
///
/// Cause: `AppProxy::request_filter` was calling
/// `session.read_body_or_idle(false).await` to grab the request body
/// before opening the yamux stream. `read_body_or_idle` is pingora's
/// internal body-pump primitive; on a body-less request (no
/// `Content-Length`, no `Transfer-Encoding`) it deliberately stays
/// pending forever waiting for FIN, because in pingora's normal flow
/// it sits inside a `select!` whose other branch handles the
/// upstream-write side. Awaiting it sequentially is a deadlock — the
/// request body bytes never come, and FIN never arrives because curl
/// is also waiting on the response.
///
/// Why the existing tunnel e2e suite missed it: `harness::raw_request`
/// always emits `Content-Length: 0`, which makes pingora initialise
/// the body reader with `cl=0` and return `Ok(None)` on the first
/// poll. Real curl GETs ship no body-framing headers at all, taking
/// the `cl=None` → idle-wait branch (RFC 9112 §6.3) that hangs.
///
/// Fix: switch to `session.read_request_body()` in a loop. That call
/// returns `Ok(None)` immediately when there is no more body to read,
/// regardless of which header path pingora initialised. The loop is
/// because chunked or streamed bodies arrive as multiple chunks.
///
/// This test uses `raw_request_no_content_length` — a deliberately
/// header-minimal request — to mirror what curl actually puts on the
/// wire. A regression that re-introduces `read_body_or_idle(false)`
/// (or any other call that idles on FIN) trips the 5 s read timeout
/// in the helper and fails the test rather than hanging the suite.
#[tokio::test]
async fn real_e2e_tunnel_get_without_content_length() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
        seed_site(
            &conn,
            "office-site",
            &format!("office:http://{backend_addr}"),
        );
        seed_domain(&conn, "office.test", "office-site");
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    // GET with NO `Content-Length`, NO `Transfer-Encoding`, NO body.
    // Pre-fix this hung the entire request flow; the 5 s read timeout
    // in `raw_request_no_content_length` would surface it as a panic.
    let (status, body) =
        crate::harness::raw_request_no_content_length(&addr, "office.test", "GET", "/").await;

    assert_eq!(
        status,
        200,
        "GET without Content-Length must complete (not hang). \
         got status={status}, body={body:?}. ngx log:\n{}",
        ngx.log_string()
    );

    // Backend must have actually received the request — proves ngx
    // forwarded it through the tun rather than silently dropping it
    // on the way.
    let seen = backend.seen().await;
    assert_eq!(
        seen.len(),
        1,
        "backend should have seen exactly 1 request, saw {}. ngx log:\n{}",
        seen.len(),
        ngx.log_string()
    );
    assert_eq!(seen[0].method, "GET");
    assert_eq!(seen[0].path, "/");
}

/// Two requests to the same tunnelled backend share **one** upstream
/// connection.
///
/// The gateway pools its upstream connections per peer, and a tunnel
/// backend's peer is keyed by (tun, host, port, scheme). The pool
/// reuses a pooled connection only when the socket's file descriptor
/// still belongs to the peer — the check that issue #348's
/// `socketpair(AF_UNIX)` has to keep passing.
///
/// The observable is the backend's **connection count**: the tun dials
/// the backend once per tunnel stream, so one connection for two
/// requests means the second request rode the pooled tunnel stream,
/// and two connections mean the pool never hit and every request
/// opened a tunnel stream of its own.
///
/// The backend keeps its connections alive (the shared
/// [`InspectingBackend`] answers with `Connection: close`, which
/// would hide the difference), so the second request has somewhere to
/// go.
#[tokio::test]
async fn real_e2e_tunnel_reuses_the_pooled_connection() {
    let backend = KeepAliveBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
        seed_site(
            &conn,
            "office-site",
            &format!("office:http://{backend_addr}"),
        );
        seed_domain(&conn, "office.test", "office-site");
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    for path in ["/one", "/two"] {
        let (status, body) = raw_get(&addr, "office.test", path).await;
        assert_eq!(
            status,
            200,
            "the request to {path} must complete, got status={status}, body={body:?}. \
             ngx log:\n{}",
            ngx.log_string()
        );
    }

    let seen = backend.seen().await;
    assert_eq!(
        seen.len(),
        2,
        "the backend must have served both requests, saw {}. ngx log:\n{}",
        seen.len(),
        ngx.log_string()
    );

    assert_eq!(
        backend.connections(),
        1,
        "the second request must ride the pooled tunnel stream — the backend saw {} \
         connections, so the pool never hit",
        backend.connections()
    );
}

/// **Regression test — multiple `Set-Cookie` headers must reach the
/// browser through the tunnel path.**
///
/// Symptom (from production): kinnit's login flow POSTs to `/login`
/// and the backend replies `302` with two `Set-Cookie` headers
/// (`uid=…` and `sid=…`). With the pre-fix `write_response_to_session`
/// using `ResponseHeader::insert_header`, the second `Set-Cookie`
/// silently overwrote the first — the browser only saw one cookie,
/// the session lookup failed, and the follow-up `GET /chat` redirected
/// straight back to `/login`. The user described it as "the cookie
/// doesn't take effect."
///
/// Cause: `insert_header` replaces all values under the same name
/// (pingora's `header_name_map` is a multi-map; `insert_header` does
/// a `remove + append`, dropping every prior value). `Set-Cookie` is
/// the one header where RFC 6265 §3 / RFC 7230 §3.2.2 explicitly
/// permits — and backends regularly rely on — multiple values on the
/// wire.
///
/// Fix: switch `write_response_to_session` to `append_header`, which
/// adds the new value without removing existing ones. Every other
/// header keeps the same behaviour (most are single-value; for
/// multi-value-permitted headers like `Vary` / `Cache-Control` the
/// append semantics are what a transparent proxy should provide).
///
/// Why this test catches it: the mock backend replies with two
/// `Set-Cookie` lines. The assertion uses `raw_request_capture` (or
/// its in-test equivalent) to read the **raw bytes** the client
/// received — a TLS-free HTTP/1.1 dump — and fails immediately if
/// only one `Set-Cookie` line is present. The pre-fix proxy would
/// emit exactly one; the post-fix proxy emits both.
#[tokio::test]
async fn real_e2e_tunnel_preserves_multiple_set_cookie() {
    // Mock backend that replies with two Set-Cookie headers.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(s) => s,
                Err(_) => return,
            };
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                // Drain the request, we don't care about it.
                let mut sink = vec![0u8; 8192];
                let _ = stream.read(&mut sink).await;
                // Empty body, so Content-Length is a literal 0 — no need to
                // interpolate body.len().
                let resp = "HTTP/1.1 302 Found\r\n\
                     Location: /chat\r\n\
                     Set-Cookie: uid=44; Path=/; Max-Age=2592000\r\n\
                     Set-Cookie: sid=46; Path=/; Max-Age=2592000\r\n\
                     Date: Mon, 15 Jun 2026 09:00:00 GMT\r\n\
                     Content-Length: 0\r\n\
                     \r\n";
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office", true);
            seed_site(
                &conn,
                "office-site",
                &format!("office:http://{backend_addr}"),
            );
            seed_domain(&conn, "office.test", "office-site");
        }
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;

    // Issue a raw HTTP/1.1 request and capture the full raw response
    // bytes (we want to count *wire* Set-Cookie lines, not parse
    // headers — headers can fold, but a Set-Cookie line is a
    // Set-Cookie line).
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpStream;
    use tokio::time::{Duration, timeout};

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let mut stream = timeout(Duration::from_secs(5), TcpStream::connect(&addr))
        .await
        .expect("connect to ngx (5s timeout)")
        .expect("connect to ngx");
    let req = b"GET / HTTP/1.1\r\nHost: office.test\r\nConnection: close\r\n\r\n";
    stream.write_all(req).await.expect("write request");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read response");
    let text = String::from_utf8_lossy(&buf);

    let set_cookie_lines: Vec<&str> = text
        .split("\r\n")
        .filter(|l| l.to_ascii_lowercase().starts_with("set-cookie:"))
        .collect();

    assert_eq!(
        set_cookie_lines.len(),
        2,
        "exactly 2 Set-Cookie lines must reach the client, got {}: {:?}. \
         raw response:\n{}",
        set_cookie_lines.len(),
        set_cookie_lines,
        text
    );
    let joined = set_cookie_lines.join("|");
    assert!(
        joined.contains("uid=44"),
        "uid cookie missing from forwarded Set-Cookie: {joined}"
    );
    assert!(
        joined.contains("sid=46"),
        "sid cookie missing from forwarded Set-Cookie: {joined}"
    );
}

/// **Regression test for the HTTPS → tunnel path-construction bug.**
///
/// Symptom (from production): `curl http://yaitoo.cn` works, but
/// `curl https://yaitoo.cn` returns HTTP/2 404 with body
/// `404 page not found` (Go `http.NotFound`'s signature: 19 bytes,
/// `content-type: text/plain; charset=utf-8`,
/// `x-content-type-options: nosniff`). TLS, ALPN, cert, routing all
/// look fine — the backend simply doesn't recognise the path it
/// received.
///
/// Cause: `AppProxy::request_filter` was building the tunnel-side URL
/// from `session.req_header().uri.to_string()`. That call does NOT
/// round-trip across HTTP/1.1 and HTTP/2:
///
///   * H1 `GET /api HTTP/1.1` → `uri.to_string() == "/api"`.
///   * H2 `:scheme=https`, `:authority=yaitoo.cn`, `:path=/api` →
///     pingora reconstructs an absolute-form URI, so
///     `uri.to_string() == "https://yaitoo.cn/api"`.
///
/// The proxy then concatenated that onto the backend prefix, giving
/// `http://127.0.0.1:9020/https://yaitoo.cn/api` — a path the backend
/// has never heard of, hence 404.
///
/// Fix: use `uri.path_and_query()` (always path-only,
/// regardless of how the request arrived) when building the tunnel
/// target.
///
/// Why this test catches it: we drive a real HTTPS request through
/// curl (`--http2`, no `--http2-prior-knowledge`) against the
/// proxy's TLS port. The tun uses the default transport selector
/// (QUIC first), so the request may arrive as h2 — the dynamic ALPN
/// callback negotiates h2 for a QUIC-tunneled site (issue #210) —
/// and the path has to survive the h2 → tunnel hand-off. The mock
/// backend records the path it actually received; the assertion
/// `path == "/api/profile"` (not
/// `path == "/https://office.test/api/profile"`) catches a regression
/// in `path_and_query()` regardless of which protocol the request
/// actually used.
#[tokio::test]
async fn real_e2e_tunnel_h2_path_preserved() {
    use std::process::Stdio;

    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
        seed_site(
            &conn,
            "office-site",
            &format!("office:http://{backend_addr}"),
        );
        seed_domain(&conn, "office.test", "office-site");
        // fix/cert_www: seed the cert row so the in-memory
        // `CertLinkCache` (built at startup) has a link for
        // `office.test`. The actual cert blob lands on disk below.
        seed_cert(&conn, "office.test");
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;

    // Generate a self-signed ECDSA cert for `office.test` and install
    // it as `{cert_dir}/office.test` in autocert DirCache blob layout
    // (key PEM, then cert chain). Mirrors `real_e2e_h2_authority_fallback`
    // — the cert pipeline doesn't care that the request is going through
    // the tunnel rather than direct backend.
    let cert_dir = ngx.cert_dir();
    let cert_path = cert_dir.join("office.test");
    let status = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "/tmp/office_tunnel.key",
            "-out",
            "/tmp/office_tunnel.crt",
            "-days",
            "36500",
            "-subj",
            "/CN=office.test",
        ])
        .status()
        .expect("spawn openssl");
    assert!(status.success(), "openssl cert generation failed");
    let key = std::fs::read_to_string("/tmp/office_tunnel.key").expect("read key");
    let crt = std::fs::read_to_string("/tmp/office_tunnel.crt").expect("read crt");
    std::fs::write(
        &cert_path,
        format!("{}\n{}", key.trim_end(), crt.trim_end()),
    )
    .expect("write cert blob");

    // `--http2` (no `--http2-prior-knowledge`): curl honours the
    // server's ALPN advertisement. The dynamic ALPN callback in
    // `crates/ngx/src/tls.rs` offers h2 for a QUIC-tunneled site and
    // h1 for a WebSocket-tunneled one, so the protocol this request
    // ends up on depends on the transport the tun picked. The test
    // does not care: it pins the *path* the backend sees, and that
    // is the same either way. The protocol itself is pinned by
    // `real_e2e_tunnel_quic_negotiates_h2`.
    //
    // `--resolve` so we don't touch /etc/hosts; `--insecure` because
    // the cert is self-signed.
    let url = format!("https://office.test:{}/api/profile?id=42", ngx.tls_port);
    let output = tokio::process::Command::new("curl")
        .arg("--http2")
        .arg("--insecure")
        .arg("--max-time")
        .arg("5")
        .arg("--silent")
        .arg("--show-error")
        .arg("--output")
        .arg("-")
        .arg("--write-out")
        .arg("HTTP_CODE:%{http_code}\n")
        .arg("--resolve")
        .arg(format!("office.test:{}:127.0.0.1", ngx.tls_port))
        .arg(&url)
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("spawn curl");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (_body, meta) = stdout.split_once("HTTP_CODE:").unwrap_or_else(|| {
        panic!(
            "curl did not emit HTTP_CODE marker. exit={:?}\nstdout: {stdout}\nstderr: {stderr}\nngx log:\n{}",
            output.status,
            ngx.log_string()
        )
    });
    let status: u16 = meta
        .trim()
        .lines()
        .next()
        .unwrap_or("0")
        .parse()
        .expect("parse http_code");
    assert_eq!(
        status,
        200,
        "HTTPS+H2 → tunnel should return 200, got {status}. \
         If 404, the proxy probably built the backend URL from a full \
         URI (https://office.test/api/profile?id=42) and the backend \
         didn't recognise it. stdout: {stdout}\nstderr: {stderr}\nngx log:\n{}",
        ngx.log_string()
    );

    // The decisive assertion: the backend must have seen the path
    // exactly as the client sent it, NOT `/https://office.test/...`.
    let seen = backend.seen().await;
    assert_eq!(
        seen.len(),
        1,
        "backend should have seen exactly 1 request, saw {}. ngx log:\n{}",
        seen.len(),
        ngx.log_string()
    );
    assert_eq!(
        seen[0].path, "/api/profile",
        "H2 path leaked through unchanged: the proxy must use path_and_query() \
         (not uri.to_string()) when building the tunnel target, otherwise the \
         backend sees `/https://office.test/api/profile`. Actual: {:?}",
        seen[0].path
    );
    assert_eq!(
        seen[0].query, "id=42",
        "H2 query string must reach the backend byte-exact"
    );
}

/// **Regression test for the per-SNI dynamic ALPN policy:**
/// h2 client + a tunnel on the WebSocket/TCP fallback must
/// transparently fall back to h1.
///
/// Pre-fix (PR #66 / commit `0c35ede`): the listener advertised h2
/// for every connection. Browsers and `curl --http2` (without
/// `--http2-prior-knowledge`) tried h2, the proxy accepted it, and
/// the request then fell into the upstream `tokio-yamux 0.3.18`
/// stream-state race (`debug!("this branch should be unreachable")`
/// in `stream.rs:506`), which tore the yamux stream down and made
/// pingora fall back to `400 Bad Request: missing required Host
/// header`.
///
/// Post-fix: `crates/ngx/src/tls.rs` installs a per-SNI ALPN
/// callback that offers h2 only where it is safe — a direct site, or
/// a tunnel whose session runs on the QUIC transport (issue #210).
/// The WebSocket/TCP fallback still layers `tokio-yamux` over the
/// WebSocket, so it keeps the h1-only policy; this test pins the tun
/// to that transport. Curl's `--http2` mode (which respects the
/// server's ALPN advertisement) silently falls back to h1 and the
/// request goes through.
///
/// This test asserts three things together:
///
/// 1. The end-to-end request succeeds (200) when the client tries
///    `--http2`. Pre-fix, this was a 400.
/// 2. The protocol the client ended up with is HTTP/1.1 — curl's
///    `%{http_version}` reports the negotiated protocol, so a silent
///    h2 would be visible here.
/// 3. The server's ALPN did NOT pick h2 — confirmed by grepping
///    `curl -v` stderr for the `ALPN … server accepted` line. When
///    the running curl cannot emit that line, the `%{http_version}`
///    assertion above still pins the protocol.
#[tokio::test]
async fn real_e2e_h2_tunnel_tcp_fallback_stays_on_http11() {
    use std::process::Stdio;

    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
        seed_site(
            &conn,
            "office-site",
            &format!("office:http://{backend_addr}"),
        );
        seed_domain(&conn, "office.test", "office-site");
        // fix/cert_www: seed the cert row so the in-memory
        // `CertLinkCache` (built at startup) has a link for
        // `office.test`. The actual cert blob lands on disk below.
        seed_cert(&conn, "office.test");
    })
    .await;

    // The tun is pinned to the **WebSocket/TCP fallback** — the
    // transport that still layers yamux over the WebSocket, and the
    // one the h1-only policy is about.
    let _tun = TunProcess::start_with_transport(&ngx, "office", "test-token", "tcp").await;

    // Issue a self-signed cert for `office.test` and install it in
    // the per-test cert dir.
    let cert_dir = ngx.cert_dir();
    let cert_path = cert_dir.join("office.test");
    let status = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "/tmp/office_tunnel_alpn.key",
            "-out",
            "/tmp/office_tunnel_alpn.crt",
            "-days",
            "36500",
            "-subj",
            "/CN=office.test",
        ])
        .status()
        .expect("spawn openssl");
    assert!(status.success(), "openssl cert generation failed");
    let key = std::fs::read_to_string("/tmp/office_tunnel_alpn.key").expect("read key");
    let crt = std::fs::read_to_string("/tmp/office_tunnel_alpn.crt").expect("read crt");
    std::fs::write(
        &cert_path,
        format!("{}\n{}", key.trim_end(), crt.trim_end()),
    )
    .expect("write cert blob");

    // `curl -v` writes the negotiated ALPN to stderr in the form
    //   `* ALPN: offers <proto>`
    // (libcurl with debug builds). We use this to assert h2 was
    // NOT offered. The `http2` flag is present so curl tries h2
    // first; the absence of h2 in the ALPN line forces the
    // downgrade to h1. `%{http_version}` reports the protocol the
    // client ended up with, so the downgrade is asserted even when
    // the running curl cannot print the ALPN line.
    let url = format!("https://office.test:{}/api/profile?id=42", ngx.tls_port);
    let output = tokio::process::Command::new("curl")
        .arg("--http2")
        .arg("-v")
        .arg("--insecure")
        .arg("--max-time")
        .arg("10")
        .arg("--silent")
        .arg("--output")
        .arg("-")
        .arg("--write-out")
        .arg("HTTP_CODE:%{http_code}\nHTTP_VERSION:%{http_version}\n")
        .arg("--resolve")
        .arg(format!("office.test:{}:127.0.0.1", ngx.tls_port))
        .arg(&url)
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("spawn curl");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    let (body, meta) = stdout.split_once("HTTP_CODE:").unwrap_or_else(|| {
        panic!(
            "curl did not emit HTTP_CODE marker. exit={:?}\nstdout: {stdout}\nstderr: {stderr}\nngx log:\n{}",
            output.status,
            ngx.log_string()
        )
    });
    let status: u16 = meta
        .trim()
        .lines()
        .next()
        .unwrap_or("0")
        .parse()
        .expect("parse http_code");
    assert_eq!(
        status,
        200,
        "h2 + tunnel site must auto-fallback to h1 and return 200; got {status}. \
         Pre-fix this was a 400 Bad Request from pingora. \
         body: {body}\nstderr: {stderr}\nngx log:\n{}",
        ngx.log_string()
    );

    // The protocol the client actually got. `%{http_version}` is the
    // negotiated protocol, so this pins the downgrade even when the
    // running curl cannot print its ALPN line.
    let version = meta
        .split_once("HTTP_VERSION:")
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_default();
    assert_eq!(
        version,
        "1.1",
        "a tunnel on the WebSocket/TCP fallback must stay on HTTP/1.1; \
         the client negotiated {version:?}. \
         stderr: {stderr}\nngx log:\n{}",
        ngx.log_string()
    );

    // Look for curl's ALPN negotiation line. Curl's wording varies across
    // versions and build flags:
    //
    //   `* ALPN, server accepted to use <proto>`  — debug-capable curl, modern
    //   `* ALPN: server accepted <proto>`         — older variants
    //   `* ALPN, offering <proto>`                — client offer (modern)
    //   `* ALPN: offers h2,http/1.1`              — older single-line offer
    //
    // The "server accepted" form is what we want for the strict assertion —
    // it tells us exactly what the server picked. We deliberately do NOT
    // match the "offering"/"offers" forms because those are the client's
    // own offers; matching them would silently pass even when the server
    // actually picked h2.
    //
    // When the running curl can't emit "server accepted" (non-debug build
    // or a really old version), the `%{http_version}` assertion above
    // still pins the protocol, and the request-level signal below
    // (status==200 + exactly one backend observation) catches the
    // h2+tunnel bug, which produces a 400 from pingora.
    let server_alpn_line = stderr
        .lines()
        .find(|l| l.contains("ALPN") && l.contains("accepted"));
    if let Some(server_alpn_line) = server_alpn_line {
        // Strict assertion: server picked http/1.1, not h2.
        assert!(
            server_alpn_line.contains("http/1.1"),
            "server did not accept http/1.1 for the tunnel site; \
             ALPN override did not work. line: {server_alpn_line}\n\
             stderr:\n{stderr}\nngx log:\n{}",
            ngx.log_string()
        );
        assert!(
            !server_alpn_line.contains("h2"),
            "server accepted h2 for a tunnel site; ALPN override did not work. \
             line: {server_alpn_line}\nstderr:\n{stderr}\nngx log:\n{}",
            ngx.log_string()
        );
    } else {
        // No "server accepted" line — curl is probably a build that only
        // emits client-offer lines. Log once so the operator knows the
        // strict ALPN check was skipped; the negotiated protocol is
        // still pinned by `%{http_version}` above.
        eprintln!(
            "note: curl -v did not emit an `ALPN ... server accepted` line; \
             the negotiated protocol is pinned by `%{{http_version}}` instead. \
             Install libcurl with --enable-debug for stricter \
             ALPN checking. stderr:\n{stderr}"
        );
    }

    // Backend should have seen exactly one request with the
    // expected path (regression for `path_and_query()`).
    let seen = backend.seen().await;
    assert_eq!(
        seen.len(),
        1,
        "backend should have seen exactly 1 request, saw {}. ngx log:\n{}",
        seen.len(),
        ngx.log_string()
    );
    assert_eq!(seen[0].path, "/api/profile");
    assert_eq!(seen[0].query, "id=42");
}

/// **Regression test for h2 over a non-tunnel (direct) backend:**
/// h2 must still be advertised so the client can use multiplexing.
///
/// This is the symmetric counterpart to
/// `real_e2e_h2_tunnel_tcp_fallback_stays_on_http11`. The dynamic ALPN
/// callback must:
///   - Not affect non-tunnel sites (still offer h2).
///   - Still successfully proxy over h2.
#[tokio::test]
async fn real_e2e_h2_direct_backend_keeps_h2() {
    use std::process::Stdio;

    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        // No `tun` here — this site has a direct backend.
        seed_site(&conn, "direct-site", &format!("http://{backend_addr}"));
        seed_domain(&conn, "direct.test", "direct-site");
        // fix/cert_www: seed the cert row so the in-memory
        // `CertLinkCache` (built at startup) has a link for
        // `direct.test`. The actual cert blob lands on disk below.
        seed_cert(&conn, "direct.test");
    })
    .await;

    // Self-signed cert for direct.test.
    let cert_dir = ngx.cert_dir();
    let cert_path = cert_dir.join("direct.test");
    let status = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "/tmp/direct_h2.key",
            "-out",
            "/tmp/direct_h2.crt",
            "-days",
            "36500",
            "-subj",
            "/CN=direct.test",
        ])
        .status()
        .expect("spawn openssl");
    assert!(status.success(), "openssl cert generation failed");
    let key = std::fs::read_to_string("/tmp/direct_h2.key").expect("read key");
    let crt = std::fs::read_to_string("/tmp/direct_h2.crt").expect("read crt");
    std::fs::write(
        &cert_path,
        format!("{}\n{}", key.trim_end(), crt.trim_end()),
    )
    .expect("write cert blob");

    // For a non-tunnel site the server's ALPN must include h2 so
    // the browser / curl can use HTTP/2 multiplexing. With
    // `--http2-prior-knowledge` (no ALPN upgrade dance) we
    // exercise the h2 hot path end-to-end: the request must
    // succeed and the backend must have seen an h2-style request
    // (path preserved byte-exact — see PR #43 regression).
    let url = format!("https://direct.test:{}/api/profile?id=42", ngx.tls_port);
    let output = tokio::process::Command::new("curl")
        .arg("--http2")
        .arg("--http2-prior-knowledge")
        .arg("--insecure")
        .arg("--max-time")
        .arg("10")
        .arg("--silent")
        .arg("--show-error")
        .arg("--output")
        .arg("-")
        .arg("--write-out")
        .arg("HTTP_CODE:%{http_code}\n")
        .arg("--resolve")
        .arg(format!("direct.test:{}:127.0.0.1", ngx.tls_port))
        .arg(&url)
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("spawn curl");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    let (_body, meta) = stdout.split_once("HTTP_CODE:").unwrap_or_else(|| {
        panic!(
            "curl did not emit HTTP_CODE marker. exit={:?}\nstdout: {stdout}\nstderr: {stderr}\nngx log:\n{}",
            output.status,
            ngx.log_string()
        )
    });
    let status: u16 = meta
        .trim()
        .lines()
        .next()
        .unwrap_or("0")
        .parse()
        .expect("parse http_code");
    assert_eq!(
        status,
        200,
        "h2 + http-direct site must return 200. got {status}. \
         Pre-fix-style regressions (path mangling) would 404 here. \
         stderr: {stderr}\nngx log:\n{}",
        ngx.log_string()
    );

    let seen = backend.seen().await;
    assert_eq!(seen.len(), 1, "backend should have seen 1 request");
    assert_eq!(
        seen[0].path, "/api/profile",
        "H2 path must be byte-exact (no `https://host` prefix leak). \
         This was the bug fixed in PR #43; we keep the regression."
    );
    assert_eq!(seen[0].query, "id=42");
}

///
/// **Issue #153 — a `file://` backend over a tunnel is refused.**
///
/// Before issue #153 the tunnel carried a frame protocol, so the tun
/// could be asked to serve a local file: the frame carried the
/// `file://` target and the tun answered with the file's bytes.
///
/// The tunnel is a **splice** now: the gateway's pingora writes the
/// client's request bytes into a tunnel stream and the tun copies
/// them to a backend it dials by `host:port`. There is no
/// `host:port` for a local file, and the tun no longer speaks HTTP,
/// so it cannot synthesise an HTTP response for one either.
///
/// The gateway therefore refuses a tunnelled `file://` backend with a
/// 501 and a log line. The **direct** `file://` path is unchanged —
/// `real_e2e_static_file` still covers it.
#[tokio::test]
async fn real_e2e_tunnel_file_backend_is_refused() {
    // Build a temp directory holding a single file we want the
    // tun to serve. The path passed to seed_site must be the
    // **absolute** path (file:/// requires absolute).
    let static_dir = tempfile::Builder::new()
        .prefix("pangolin-e2e-tunnel-file-")
        .tempdir()
        .expect("tempdir for tunnel file backend");
    let index_path = static_dir.path().join("index.html");
    std::fs::write(&index_path, "tunnel-served-static-file").expect("write index.html");
    let backend_url = format!("file://{}", static_dir.path().display());

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
        seed_site(&conn, "file-site", &format!("office:{backend_url}"));
        seed_domain(&conn, "file.test", "file-site");
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    // The tunnel relays bytes to a host:port — there is nothing to
    // dial for a local file, so the gateway refuses the backend
    // instead of hanging or answering with something misleading.
    let (status, _body) = raw_request(&addr, "file.test", "GET", "/index.html", b"").await;
    assert_eq!(
        status,
        501,
        "a tunnelled file:// backend must be refused with 501. ngx log:\n{}",
        ngx.log_string()
    );
    // The log is captured asynchronously, so the line may not have
    // been read yet when the response arrived — wait for it instead of
    // racing the capture task.
    assert!(
        crate::harness::wait_for_log(
            &ngx.log,
            "refused a file:// backend",
            std::time::Duration::from_secs(5)
        )
        .await,
        "the gateway must log the refusal, got:\n{}",
        ngx.log_string()
    );
}

/// `file:///` backend serves a static file. Pre-seeds a `data/static/index.html`
/// and a site/domain mapping to it, then GETs via the public proxy.
#[tokio::test]
async fn real_e2e_static_file() {
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let backend = format!("file://{}/data/static", db_path.parent().unwrap().display());
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "static-site", &backend);
        seed_domain(&conn, "static.example.com", "static-site");

        let static_dir = db_path.parent().unwrap().join("data").join("static");
        std::fs::create_dir_all(&static_dir).expect("mkdir static");
        let index_path = static_dir.join("index.html");
        std::fs::write(&index_path, "hello world").expect("write index.html");
    })
    .await;

    // URL is always `127.0.0.1:port` (the harness refuses to put a
    // fake host in the URL because reqwest would DNS-resolve it to
    // some public IP); the proxy routes by the `Host` header.
    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, body) = raw_get(&addr, "static.example.com", "/").await;
    assert_eq!(status, 200, "expected 200, got {}: {}", status, body);
    assert!(
        body.contains("hello world"),
        "expected 'hello world' in body, got: {} (binary log: {})",
        body,
        ngx.log_string()
    );
}

/// The bytes of the file the static-file e2e tests serve.
///
/// The content is generated, not random: the test asserts on the
/// exact bytes, and a file that is written twice (once by the
/// gateway's fixture, once by the test) has to be the same file.
fn static_file_bytes(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i % 251) as u8).collect()
}

/// A big file reaches the client byte for byte, and a range of it is
/// the slice the client asked for.
///
/// The regression this pins (issue #332): the file backend read the
/// whole file into memory — on the worker thread — and wrote it in
/// one go. The answer is now the same bytes, read in chunks, and two
/// concurrent requests both get them.
#[tokio::test]
async fn real_e2e_static_file_large_file_streams() {
    let size = 4 * 1024 * 1024;
    let content = static_file_bytes(size);
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let backend = format!("file://{}/data/static", db_path.parent().unwrap().display());
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "static-site", &backend);
        seed_domain(&conn, "static.example.com", "static-site");

        let static_dir = db_path.parent().unwrap().join("data").join("static");
        std::fs::create_dir_all(&static_dir).expect("mkdir static");
        std::fs::write(static_dir.join("big.bin"), static_file_bytes(size)).expect("write big.bin");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);

    // The whole file.
    let resp = raw_request_raw(&addr, "static.example.com", "GET", "/big.bin", b"", &[]).await;
    assert_eq!(resp.status, 200, "ngx log:\n{}", ngx.log_string());
    assert_eq!(resp.header("Content-Length"), Some("4194304"));
    assert_eq!(
        resp.body.len(),
        size,
        "the body must carry every byte of the file"
    );
    assert!(resp.body == content, "the body is not the file");

    // A range of it.
    let resp = raw_request_raw(
        &addr,
        "static.example.com",
        "GET",
        "/big.bin",
        b"",
        &[("Range", "bytes=100-199")],
    )
    .await;
    assert_eq!(resp.status, 206, "ngx log:\n{}", ngx.log_string());
    assert_eq!(resp.header("Content-Range"), Some("bytes 100-199/4194304"));
    assert_eq!(resp.body, content[100..200].to_vec());

    // Two requests at the same time: neither may cut the other
    // short.
    let (first, second) = tokio::join!(
        raw_request_raw(&addr, "static.example.com", "GET", "/big.bin", b"", &[]),
        raw_request_raw(&addr, "static.example.com", "GET", "/big.bin", b"", &[]),
    );
    assert_eq!(first.status, 200);
    assert_eq!(second.status, 200);
    assert!(first.body == content, "the first body is not the file");
    assert!(second.body == content, "the second body is not the file");
}

/// A HEAD carries the headers a GET would carry, and no body.
#[tokio::test]
async fn real_e2e_static_file_head() {
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let backend = format!("file://{}/data/static", db_path.parent().unwrap().display());
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "static-site", &backend);
        seed_domain(&conn, "static.example.com", "static-site");

        let static_dir = db_path.parent().unwrap().join("data").join("static");
        std::fs::create_dir_all(&static_dir).expect("mkdir static");
        std::fs::write(static_dir.join("a.txt"), b"hello world").expect("write a.txt");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let resp = raw_request_raw(&addr, "static.example.com", "HEAD", "/a.txt", b"", &[]).await;
    assert_eq!(resp.status, 200, "ngx log:\n{}", ngx.log_string());
    assert_eq!(
        resp.header("Content-Length"),
        Some("11"),
        "the HEAD must announce the length of the representation"
    );
    assert!(
        resp.body.is_empty(),
        "a HEAD must not carry a body, got {} bytes",
        resp.body.len()
    );
}

/// A range that starts behind the end of the file cannot be
/// satisfied: the answer is a 416 that says how long the file is.
#[tokio::test]
async fn real_e2e_static_file_range_not_satisfiable() {
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let backend = format!("file://{}/data/static", db_path.parent().unwrap().display());
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "static-site", &backend);
        seed_domain(&conn, "static.example.com", "static-site");

        let static_dir = db_path.parent().unwrap().join("data").join("static");
        std::fs::create_dir_all(&static_dir).expect("mkdir static");
        std::fs::write(static_dir.join("a.txt"), b"hello world").expect("write a.txt");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let resp = raw_request_raw(
        &addr,
        "static.example.com",
        "GET",
        "/a.txt",
        b"",
        &[("Range", "bytes=100-200")],
    )
    .await;
    assert_eq!(resp.status, 416, "ngx log:\n{}", ngx.log_string());
    assert_eq!(resp.header("Content-Range"), Some("bytes */11"));
}

/// Only GET and HEAD are served by a `file://` backend, and the 405
/// says which ones are.
#[tokio::test]
async fn real_e2e_static_file_method_not_allowed() {
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let backend = format!("file://{}/data/static", db_path.parent().unwrap().display());
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "static-site", &backend);
        seed_domain(&conn, "static.example.com", "static-site");

        let static_dir = db_path.parent().unwrap().join("data").join("static");
        std::fs::create_dir_all(&static_dir).expect("mkdir static");
        std::fs::write(static_dir.join("a.txt"), b"hello world").expect("write a.txt");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let resp = raw_request_raw(&addr, "static.example.com", "POST", "/a.txt", b"", &[]).await;
    assert_eq!(resp.status, 405, "ngx log:\n{}", ngx.log_string());
    assert_eq!(resp.header("Allow"), Some("GET, HEAD"));
}

/// The request path is percent-decoded before it is used, so a file
/// whose name carries a space is reachable.
#[tokio::test]
async fn real_e2e_static_file_percent_encoded_path() {
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let backend = format!("file://{}/data/static", db_path.parent().unwrap().display());
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "static-site", &backend);
        seed_domain(&conn, "static.example.com", "static-site");

        let static_dir = db_path.parent().unwrap().join("data").join("static");
        std::fs::create_dir_all(&static_dir).expect("mkdir static");
        std::fs::write(static_dir.join("a b.txt"), b"hello world").expect("write a b.txt");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let resp = raw_request_raw(&addr, "static.example.com", "GET", "/a%20b.txt", b"", &[]).await;
    assert_eq!(resp.status, 200, "ngx log:\n{}", ngx.log_string());
    assert_eq!(resp.body, b"hello world".to_vec());
}

/// A conditional GET that carries the `ETag` of the representation is
/// answered with a 304.
#[tokio::test]
async fn real_e2e_static_file_conditional_get() {
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let backend = format!("file://{}/data/static", db_path.parent().unwrap().display());
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "static-site", &backend);
        seed_domain(&conn, "static.example.com", "static-site");

        let static_dir = db_path.parent().unwrap().join("data").join("static");
        std::fs::create_dir_all(&static_dir).expect("mkdir static");
        std::fs::write(static_dir.join("a.txt"), b"hello world").expect("write a.txt");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let first = raw_request_raw(&addr, "static.example.com", "GET", "/a.txt", b"", &[]).await;
    assert_eq!(first.status, 200, "ngx log:\n{}", ngx.log_string());
    let etag = first
        .header("ETag")
        .expect("the response carries an ETag")
        .to_string();

    let second = raw_request_raw(
        &addr,
        "static.example.com",
        "GET",
        "/a.txt",
        b"",
        &[("If-None-Match", etag.as_str())],
    )
    .await;
    assert_eq!(second.status, 304, "ngx log:\n{}", ngx.log_string());
    assert!(
        second.body.is_empty(),
        "a 304 must not carry a body, got {} bytes",
        second.body.len()
    );
}

/// The "tunnel is wired up" test from CHECKLIST.md: a real
/// `pangolin-ngx` + real `pangolin-tun` with a valid token. The tun
/// performs the WebSocket upgrade + auth handshake, ngx marks the
/// tun online in the in-memory `tun_sessions` registry, and the
/// admin API can then list the online tun.
///
/// This deliberately does NOT exercise the full request-relay path
/// (proxy → tun → backend → response). That requires either a real
/// WebSocket backend (for the WS relay path) or a working HTTP
/// tunnel relay (which is a separate code path under active
/// development). Verifying connection + auth is the high-value
/// production check that no other test in this repo exercises.
#[tokio::test]
async fn real_e2e_tunnel_full() {
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
    })
    .await;

    let tun = TunProcess::start(&ngx, "office", "test-token").await;
    let log = tun.log_string();
    assert!(
        log.contains("connected to ngx"),
        "tun did not complete WS upgrade + auth. log:\n{}",
        log
    );

    // Ask the admin UI whether the tun is online. Login first, then
    // GET the tunnels list and assert the row shows the online state.
    // The previous JSON-API-based check (`GET /api/tun`) was removed
    // along with the JSON API itself in the dashboard URL refactor
    // (see issue #31); the UI HTML page is now the only way to read
    // this state externally.
    let admin = crate::admin_harness::AdminClient::new(&ngx);
    admin.login("admin", "admin").await.expect("login");
    let resp = admin.get("/tun").await.expect("GET /tun");
    assert_eq!(
        resp.status().as_u16(),
        200,
        "admin /tun non-200: {}",
        ngx.log_string()
    );
    let body = resp.text().await.expect("read body");
    assert!(
        body.contains("office"),
        "tunnels page should list the 'office' tun, got: {}",
        body
    );
    assert!(
        body.contains("online"),
        "tunnels page should show 'office' as online after WS handshake, got: {}",
        body
    );
}

/// Two sessions of the **same** tunnel node coexist: the first one
/// carries the traffic, the second one is a Standby, and the `/tun`
/// page shows both (issue #291, R2, R14).
///
/// Before issue #291 the gateway refused the second connection under
/// the same name — and it refused it *after* it had already answered
/// the tun, so the tun believed it was connected while the gateway
/// had dropped it.
#[tokio::test]
async fn real_e2e_two_sessions_of_one_tunnel_node_coexist() {
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
    })
    .await;

    // Two real tun processes, one name, one token.
    let first = TunProcess::start(&ngx, "office", "test-token").await;
    let second = TunProcess::start(&ngx, "office", "test-token").await;
    assert!(
        first.log_string().contains("connected to ngx"),
        "the first tun did not connect"
    );
    assert!(
        second.log_string().contains("connected to ngx"),
        "the second tun did not connect"
    );

    let admin = crate::admin_harness::AdminClient::new(&ngx);
    admin.login("admin", "admin").await.expect("login");

    // The fragment the page polls lists both sessions: one Active and
    // one Standby.
    let body = admin
        .get("/api/tun/sessions")
        .await
        .expect("GET /api/tun/sessions")
        .text()
        .await
        .expect("read body");
    assert!(
        body.contains("Active"),
        "the sessions fragment must show the active session: {body}"
    );
    assert!(
        body.contains("Standby"),
        "the sessions fragment must show the standby session: {body}"
    );
    // Two sessions of the one node.
    assert!(
        body.contains("Live sessions: 2"),
        "the node holds two sessions: {body}"
    );
    // The tunnel node is online — it holds a live session.
    let page = admin
        .get("/tun")
        .await
        .expect("GET /tun")
        .text()
        .await
        .expect("read body");
    assert!(page.contains("office"), "the page lists the node: {page}");
    assert!(page.contains("online"), "the node is online: {page}");

    // The gateway did not record a failure for the second connection:
    // a second session under the same name is not an error any more.
    let log = ngx.log_string();
    assert!(
        !log.contains("duplicate name"),
        "the gateway must not refuse a second session: {log}"
    );
}

/// The operator picks the Active session, and the tunnel's traffic
/// follows it (issue #291, R11, R15).
///
/// The test drives the **admin** endpoint: the server decides, not the
/// page — the request names the node and the session, and the gateway
/// checks that both exist.
#[tokio::test]
async fn real_e2e_the_operator_can_select_the_active_session() {
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
    })
    .await;

    let _first = TunProcess::start(&ngx, "office", "test-token").await;
    let _second = TunProcess::start(&ngx, "office", "test-token").await;

    let admin = crate::admin_harness::AdminClient::new(&ngx);
    admin.login("admin", "admin").await.expect("login");

    let body = admin
        .get("/api/tun/sessions")
        .await
        .expect("GET /api/tun/sessions")
        .text()
        .await
        .expect("read body");

    // The Standby is the one the page offers: the fragment names the
    // session it belongs to. The session id is the number right
    // before the "/activate" of its button.
    let at = body
        .find("/activate")
        .expect("the fragment offers a session");
    let before = &body[..at];
    let id_start = before.rfind('/').expect("the session id is after a slash") + 1;
    let standby = body[id_start..at].to_string();
    assert!(
        standby.chars().all(|c| c.is_ascii_digit()),
        "the session id is a number: {standby}"
    );
    assert!(
        body.contains(&format!("/api/tun/office/sessions/{standby}/activate")),
        "the fragment offers the session for activation: {body}"
    );

    // Select it. The answer is the refreshed fragment.
    let page = admin
        .get("/tun")
        .await
        .expect("GET /tun")
        .text()
        .await
        .expect("read body");
    let csrf = admin
        .csrf_token(&page)
        .expect("the page carries a csrf token");
    let resp = admin
        .post_form(
            &format!("/api/tun/office/sessions/{standby}/activate"),
            &[("_csrf", &csrf)],
        )
        .await
        .expect("POST activate");
    assert_eq!(
        resp.status().as_u16(),
        200,
        "the activation failed: {}",
        ngx.log_string()
    );
    let body = resp.text().await.expect("read body");
    assert!(body.contains("Active"), "{body}");
    assert!(body.contains("Standby"), "{body}");

    // An action for a session that is gone is an error — not a panic.
    // The answer is a 200 with the message in the fragment: htmx
    // swaps only a successful response, so a 4xx would leave the
    // operator with no feedback at all.
    let resp = admin
        .post_form(
            "/api/tun/office/sessions/999999/activate",
            &[("_csrf", &csrf)],
        )
        .await
        .expect("POST activate");
    assert_eq!(
        resp.status().as_u16(),
        200,
        "a session that is gone must be refused"
    );
    let body = resp.text().await.expect("read body");
    assert!(
        body.contains("The tunnel session no longer exists."),
        "the operator is told what happened: {body}"
    );
}

/// The operator disconnects the **Active** session: the session
/// leaves the registry and the Standby takes the traffic over
/// (issue #291, R5, R15).
///
/// The regression this pins: the closer aborts the tunnel's bridge
/// task, and the abort skips the end-of-session notification that
/// task would have fired itself — so the session used to stay
/// registered forever, the node was blackholed, and no Standby was
/// ever promoted.
#[tokio::test]
async fn real_e2e_the_operator_can_disconnect_the_active_session() {
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office", true);
    })
    .await;

    // The **WebSocket/TCP** transport on purpose: its closer aborts
    // the tunnel's bridge task, and the abort skips the end-of-session
    // notification that task would have fired itself. The QUIC
    // closer closes the connection, and the connection's own end
    // resolves the wait — the bug this test pins was on the TCP path
    // only.
    let _first = TunProcess::start_with_transport(&ngx, "office", "test-token", "tcp").await;
    let _second = TunProcess::start_with_transport(&ngx, "office", "test-token", "tcp").await;

    let admin = crate::admin_harness::AdminClient::new(&ngx);
    admin.login("admin", "admin").await.expect("login");

    let body = admin
        .get("/api/tun/sessions")
        .await
        .expect("GET /api/tun/sessions")
        .text()
        .await
        .expect("read body");
    assert!(
        body.contains("Active"),
        "the node has an active session: {body}"
    );
    assert!(
        body.contains("Standby"),
        "the node has a standby session: {body}"
    );

    // The Active session is the first one the fragment names.
    let marker = "/api/tun/office/sessions/";
    let at = body.find(marker).expect("the fragment names a session");
    let id: String = body[at + marker.len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    assert!(!id.is_empty(), "the session id is a number: {body}");

    let page = admin
        .get("/tun")
        .await
        .expect("GET /tun")
        .text()
        .await
        .expect("read body");
    let csrf = admin
        .csrf_token(&page)
        .expect("the page carries a csrf token");
    let resp = admin
        .post_form(
            &format!("/api/tun/office/sessions/{id}/disconnect"),
            &[("_csrf", &csrf)],
        )
        .await
        .expect("POST disconnect");
    assert_eq!(
        resp.status().as_u16(),
        200,
        "the disconnect failed: {}",
        ngx.log_string()
    );

    // The session leaves the registry — the node keeps the other one,
    // which becomes the Active session.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let body = admin
            .get("/api/tun/sessions")
            .await
            .expect("GET /api/tun/sessions")
            .text()
            .await
            .expect("read body");
        if !body.contains(&format!("/api/tun/office/sessions/{id}/")) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the disconnected session is still registered: {body}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let body = admin
        .get("/api/tun/sessions")
        .await
        .expect("GET /api/tun/sessions")
        .text()
        .await
        .expect("read body");
    assert!(
        body.contains("Live sessions: 1"),
        "the node keeps its other session: {body}"
    );
    assert!(
        body.contains("Active"),
        "the remaining session took the traffic over: {body}"
    );
}

/// Auth rejection: `pangolin-tun` connecting with an expired token.
/// The gateway refuses the session: it never logs the "tun office
/// connected" line (the server-side log line emitted only after
/// `validate_token` passes) and it says why in its own log.
///
/// How the tun *reports* that refusal is the crate's behaviour and is
/// asserted by `pangolin-tun`'s own suite; what this repository owns
/// is the gateway's half of the handshake.
#[tokio::test]
async fn real_e2e_tunnel_token_rejected() {
    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        // v2: the tun row carries the token AND its expiry. An
        // expired token is now `expires_at` in the past on the
        // tun row.
        let past = (Utc::now() - ChronoDuration::hours(1)).to_rfc3339();
        seed_tun_with_token(&conn, "office", "expired-token", true, Some(&past.as_str()));
    })
    .await;

    // Keep the handle bound (`let _tun`, not `let _`): dropping it
    // kills the tun before the handshake, and the gateway would
    // never see a session to refuse.
    let _tun = TunProcess::start(&ngx, "office", "expired-token").await;
    // The gateway must have refused the session, not merely stayed
    // silent — the refusal is the gateway's own log line. The log is
    // captured asynchronously, so wait for the line instead of racing
    // the capture task.
    crate::tunnel_transport::assert_log_contains(
        &ngx.log,
        "gateway",
        "tunnel auth failed for office",
    )
    .await;
    // Having refused it, the gateway must not have accepted it
    // either: "tun office connected" is logged only after
    // `validate_token` passes. Checked *after* the refusal so the
    // snapshot is not racing the capture task.
    let ngx_log = ngx.log_string();
    assert!(
        !ngx_log.contains("tun office connected"),
        "ngx accepted a tun with an expired token. ngx log:\n{}",
        ngx_log
    );
}

// ---------------------------------------------------------------------------
// Method-echoing mock backend for proxy forwarding tests.
// ---------------------------------------------------------------------------

/// A mock HTTP backend that replies 200 with a JSON body echoing
/// the incoming `method` and `path`. Used to verify that the
/// proxy forwards arbitrary HTTP methods + paths to the configured
/// upstream without filtering or rewriting.
struct EchoBackend {
    addr: String,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl EchoBackend {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_for_task = requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(s) => s,
                    Err(_) => return,
                };
                let reqs = reqs_for_task.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = match stream.read(&mut buf).await {
                        Ok(n) if n > 0 => n,
                        _ => return,
                    };
                    let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = raw.lines().next().unwrap_or("").to_string();
                    // first_line is e.g. "POST /api/foo HTTP/1.1"
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    reqs.lock().await.push((method.clone(), path.clone()));
                    let body = format!(
                        "{{\"method\":\"{}\",\"path\":\"{}\"}}",
                        method.replace('"', "\\\""),
                        path.replace('"', "\\\""),
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            addr,
            requests,
            handle,
        }
    }

    async fn seen(&self) -> Vec<(String, String)> {
        self.requests.lock().await.clone()
    }

    fn addr(&self) -> &str {
        &self.addr
    }
}

impl Drop for EchoBackend {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

// ---------------------------------------------------------------------------
// Inspecting mock backend: parses full request (method/path/query/headers/
// body) and returns a JSON echo.  Used by the per-feature forwarding tests
// below to make precise assertions on what the proxy actually delivered.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Mock WebSocket backend: performs a server-side WS handshake (101 Switching
// Protocols) and echoes text/binary frames bidirectionally. Records the WS
// upgrade HTTP request and every received WS frame for assertion.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedWsHandshake {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecordedWsFrame {
    Text(String),
    Binary(Vec<u8>),
    Close,
    Ping,
    Pong,
}

#[derive(Default)]
struct WsBackendRecord {
    handshake: Option<RecordedWsHandshake>,
    frames_in: Vec<RecordedWsFrame>,
}

struct MockWsBackend {
    addr: String,
    record: Arc<Mutex<WsBackendRecord>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockWsBackend {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let record: Arc<Mutex<WsBackendRecord>> = Arc::new(Mutex::new(WsBackendRecord::default()));
        let record_for_task = record.clone();
        let handle = tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(s) => s,
                    Err(_) => return,
                };
                let rec = record_for_task.clone();
                tokio::spawn(async move {
                    let _ = serve_ws_connection(stream, rec).await;
                });
            }
        });
        Self {
            addr,
            record,
            handle,
        }
    }

    fn addr(&self) -> &str {
        &self.addr
    }

    async fn handshake(&self) -> Option<RecordedWsHandshake> {
        self.record.lock().await.handshake.clone()
    }

    async fn frames_in(&self) -> Vec<RecordedWsFrame> {
        self.record.lock().await.frames_in.clone()
    }
}

impl Drop for MockWsBackend {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Drives a single WebSocket connection: reads the upgrade request, writes
/// the 101 response, then echoes frames. Returns when the peer closes or
/// the stream errors. Hand-rolled RFC 6455 frame codec (no tungstenite on
/// the server side so the test exercises the wire bytes the proxy actually
/// produces, byte for byte).
async fn serve_ws_connection(
    mut stream: TcpStream,
    rec: Arc<Mutex<WsBackendRecord>>,
) -> std::io::Result<()> {
    // 1. Read until end-of-headers.
    let mut buf = Vec::with_capacity(4096);
    let header_end = loop {
        let mut tmp = [0u8; 1024];
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "EOF before WS upgrade headers",
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_double_crlf(&buf) {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "WS upgrade headers exceeded 64 KiB",
            ));
        }
    };
    let head_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut sec_key: Option<String> = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_string();
            let v = v.trim().to_string();
            if k.eq_ignore_ascii_case("Sec-WebSocket-Key") {
                sec_key = Some(v.clone());
            }
            headers.push((k, v));
        }
    }
    let key = sec_key.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "missing Sec-WebSocket-Key")
    })?;
    let accept = pangolin_tun::compute_ws_accept(&key);

    // 2. Write 101 Switching Protocols.
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n\r\n",
        accept
    );
    stream.write_all(resp.as_bytes()).await?;

    // 3. Record the handshake.
    {
        let mut r = rec.lock().await;
        r.handshake = Some(RecordedWsHandshake {
            method,
            path,
            headers,
        });
    }

    // 4. Frame loop. Any bytes past the header go into `leftover` so we
    //    don't lose a half-received frame across read() boundaries.
    let mut leftover: Vec<u8> = buf.split_off(header_end + 4);

    loop {
        let frame = match read_ws_frame(&mut stream, &mut leftover).await {
            Ok(f) => f,
            Err(_) => return Ok(()),
        };
        match &frame {
            RecordedWsFrame::Text(_) | RecordedWsFrame::Binary(_) => {
                rec.lock().await.frames_in.push(frame.clone());
                write_ws_frame(&mut stream, &frame).await?;
            }
            RecordedWsFrame::Ping => {
                write_ws_frame(&mut stream, &RecordedWsFrame::Pong).await?;
            }
            RecordedWsFrame::Close => {
                let _ = write_ws_frame(&mut stream, &RecordedWsFrame::Close).await;
                return Ok(());
            }
            RecordedWsFrame::Pong => {
                // unsolicited — just record and move on
                rec.lock().await.frames_in.push(frame);
            }
        }
    }
}

/// Read one RFC 6455 frame from `stream` (using `leftover` as a buffer for
/// bytes that arrived past the header). Supports opcodes 0x1 (text),
/// 0x2 (binary), 0x8 (close), 0x9 (ping), 0xA (pong). Decodes the
/// client→server mask.
async fn read_ws_frame(
    stream: &mut TcpStream,
    leftover: &mut Vec<u8>,
) -> std::io::Result<RecordedWsFrame> {
    // Ensure we have at least 2 bytes for the basic header.
    while leftover.len() < 2 {
        let mut tmp = [0u8; 256];
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "EOF in WS frame header",
            ));
        }
        leftover.extend_from_slice(&tmp[..n]);
    }
    let b0 = leftover[0];
    let b1 = leftover[1];
    let _fin = (b0 & 0x80) != 0;
    let opcode = b0 & 0x0F;
    let masked = (b1 & 0x80) != 0;
    let mut payload_len = (b1 & 0x7F) as usize;
    let mut header_len = 2usize;
    if payload_len == 126 {
        while leftover.len() < 4 {
            let mut tmp = [0u8; 16];
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "EOF in WS ext len (u16)",
                ));
            }
            leftover.extend_from_slice(&tmp[..n]);
        }
        payload_len = u16::from_be_bytes([leftover[2], leftover[3]]) as usize;
        header_len = 4;
    } else if payload_len == 127 {
        while leftover.len() < 10 {
            let mut tmp = [0u8; 32];
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "EOF in WS ext len (u64)",
                ));
            }
            leftover.extend_from_slice(&tmp[..n]);
        }
        let mut len_bytes = [0u8; 8];
        len_bytes.copy_from_slice(&leftover[2..10]);
        payload_len = u64::from_be_bytes(len_bytes) as usize;
        header_len = 10;
    }
    let mask_len = if masked { 4 } else { 0 };
    let payload_offset = header_len + mask_len;
    let total = payload_offset + payload_len;
    while leftover.len() < total {
        let need = total - leftover.len();
        let mut tmp = vec![0u8; need.max(256)];
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "EOF in WS payload",
            ));
        }
        leftover.extend_from_slice(&tmp[..n]);
    }
    let payload_slice = &leftover[payload_offset..total];
    let payload: Vec<u8> = if masked {
        let mut unmasked = vec![0u8; payload_len];
        for i in 0..payload_len {
            unmasked[i] = payload_slice[i] ^ leftover[header_len + (i % 4)];
        }
        unmasked
    } else {
        payload_slice.to_vec()
    };
    leftover.drain(..total);
    Ok(match opcode {
        0x1 => RecordedWsFrame::Text(String::from_utf8_lossy(&payload).into_owned()),
        0x2 => RecordedWsFrame::Binary(payload),
        0x8 => RecordedWsFrame::Close,
        0x9 => RecordedWsFrame::Ping,
        0xA => RecordedWsFrame::Pong,
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unsupported WS opcode: 0x{other:x}"),
            ));
        }
    })
}

/// Write one RFC 6455 frame to `stream`. Server → client frames are NOT
/// masked (RFC 6455 §5.3: "A server MUST NOT mask any frames that it
/// sends to the client.").
async fn write_ws_frame(stream: &mut TcpStream, frame: &RecordedWsFrame) -> std::io::Result<()> {
    let (opcode, payload): (u8, Vec<u8>) = match frame {
        RecordedWsFrame::Text(s) => (0x1, s.as_bytes().to_vec()),
        RecordedWsFrame::Binary(b) => (0x2, b.clone()),
        RecordedWsFrame::Close => (0x8, Vec::new()),
        RecordedWsFrame::Ping => (0x9, Vec::new()),
        RecordedWsFrame::Pong => (0xA, Vec::new()),
    };
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.push(0x80 | opcode); // FIN=1, opcode
    let len = payload.len();
    if len < 126 {
        out.push(len as u8);
    } else if len < 65536 {
        out.push(126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&payload);
    stream.write_all(&out).await
}

/// Regression: the proxy must forward arbitrary HTTP methods to the
/// configured upstream without filtering.  The `/api/*` prefix is
/// reserved on the *admin* port (9081); on the *proxy* port (80) the
/// proxy must be transparent.  The previous implementation had
/// `AppProxy::request_filter` short-circuiting every `/api/*` path
/// into the admin API handler, which broke any backend whose public
/// API surface also lived under `/api/` (e.g. frtpilot's
/// `POST /api/channels/weixin/qr/start` returned 404 through the
/// proxy but 200 directly).
#[tokio::test]
async fn real_e2e_proxy_forwards_all_methods_on_api_path() {
    let backend = EchoBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "echo-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "echo.test", "echo-site");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);

    // All five core HTTP verbs, each on a /api/ path.  The proxy
    // must let every one through to the upstream.  We also cover
    // HEAD (cache validation, file-size probes) and OPTIONS (CORS
    // preflight, fired on every cross-origin fetch in modern web
    // apps) — the latter in particular was a real bug source for
    // the frtpilot integration: OPTIONS to /api/* would have been
    // swallowed by the admin handler pre-fix, breaking every
    // cross-origin call from the browser.
    let cases: &[(&str, &str)] = &[
        ("GET", "/api/foo"),
        ("POST", "/api/channels/weixin/qr/start"),
        ("PUT", "/api/items/42"),
        ("DELETE", "/api/items/42"),
        ("PATCH", "/api/items/42"),
        ("HEAD", "/api/foo"),
        ("OPTIONS", "/api/channels/weixin/qr/start"),
    ];

    for (method, path) in cases {
        let (status, body) = raw_request(&addr, "echo.test", method, path, b"").await;
        assert_eq!(
            status,
            200,
            "{method} {path} expected 200, got {status} (body={body:?}). ngx log:\n{}",
            ngx.log_string()
        );
        // Backend must have actually received the request (proves
        // the request reached the upstream, not just the proxy).
        // HEAD responses are required by RFC 9110 §15.3.2 to have
        // no body, so we skip the body assertion for that one.
        if *method != "HEAD" {
            let expected_body = format!("{{\"method\":\"{method}\",\"path\":\"{path}\"}}");
            assert_eq!(
                body, expected_body,
                "backend didn't echo back method+path correctly for {method} {path}"
            );
        }
    }

    // Sanity: the backend saw all requests, with the right
    // (method, path) pairs.
    let seen = backend.seen().await;
    assert_eq!(
        seen.len(),
        cases.len(),
        "backend expected to see {} requests, saw {}",
        cases.len(),
        seen.len()
    );
    for (i, (method, path)) in cases.iter().enumerate() {
        assert_eq!(seen[i].0, *method, "request {i} method mismatch");
        assert_eq!(seen[i].1, *path, "request {i} path mismatch");
    }
}

// ---------------------------------------------------------------------------
// Comprehensive proxy forwarding tests.
// ---------------------------------------------------------------------------

/// Request body must be forwarded byte-exact.  POST with a JSON
/// payload, PUT with a larger body — both must reach the upstream
/// unchanged.  A regression here would silently corrupt API calls.
#[tokio::test]
async fn real_e2e_proxy_forwards_request_body() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "body-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "body.test", "body-site");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);

    // Two payloads of different sizes (the second is larger than
    // the typical single-read buffer to verify Content-Length-driven
    // body read works).
    let small = br#"{"name":"alice","age":30}"#;
    let large = vec![b'X'; 64 * 1024]; // 64 KiB of 'X'

    for (method, body) in [("POST", &small[..]), ("PUT", &large[..])] {
        let (status, _resp_body) =
            raw_request(&addr, "body.test", method, "/api/items", body).await;
        assert_eq!(status, 200, "{method} with body expected 200, got {status}");
    }

    let seen = backend.seen().await;
    assert_eq!(
        seen.len(),
        2,
        "backend expected 2 requests, saw {}",
        seen.len()
    );
    assert_eq!(seen[0].method, "POST");
    assert_eq!(
        seen[0].body, small,
        "POST body must reach backend byte-exact"
    );
    assert_eq!(seen[1].method, "PUT");
    assert_eq!(
        seen[1].body, large,
        "PUT body must reach backend byte-exact"
    );
}

/// Query strings must survive the proxy intact.  Real APIs rely on
/// `?a=1&b=2` for filtering, pagination, search, etc.
#[tokio::test]
async fn real_e2e_proxy_preserves_query_string() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "q-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "q.test", "q-site");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, _) = raw_request(
        &addr,
        "q.test",
        "GET",
        "/api/items?limit=10&offset=20&q=hello%20world&tag=a%26b",
        b"",
    )
    .await;
    assert_eq!(status, 200);

    let seen = backend.seen().await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/api/items", "path part must be split off");
    assert_eq!(
        seen[0].query, "limit=10&offset=20&q=hello%20world&tag=a%26b",
        "query string must survive proxy byte-exact (incl. URL encoding and &)"
    );
}

/// The user's *original* suspicion for the frtpilot 404: cookies
/// and auth headers not surviving the proxy.  Verify both pass
/// through unchanged.
#[tokio::test]
async fn real_e2e_proxy_forwards_authorization_and_cookies() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "auth-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "auth.test", "auth-site");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);

    // Use a low-level raw request so we can set Cookie + Authorization
    // headers exactly.  raw_request doesn't take headers, so we
    // hand-write the wire bytes here.
    let mut stream = TcpStream::connect(&addr).await.expect("connect");
    let req = concat!(
        "GET /api/profile HTTP/1.1\r\n",
        "Host: auth.test\r\n",
        "Connection: close\r\n",
        "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.signature\r\n",
        "Cookie: session=abc123; theme=dark\r\n",
        "X-Api-Key: sk-test-1234567890\r\n",
        "\r\n",
    );
    use tokio::io::AsyncWriteExt;
    stream.write_all(req.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    use tokio::io::AsyncReadExt;
    stream.read_to_end(&mut buf).await.expect("read");
    let _status_line = String::from_utf8_lossy(&buf[..buf.len().min(64)]).into_owned();

    let seen = backend.seen().await;
    assert_eq!(seen.len(), 1);

    // Pull specific headers from the recorded request and check
    // they were forwarded byte-exact.
    let h = |name: &str| -> String {
        seen[0]
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        h("Authorization"),
        "Bearer eyJhbGciOiJIUzI1NiJ9.payload.signature",
        "Authorization must pass through byte-exact"
    );
    assert_eq!(
        h("Cookie"),
        "session=abc123; theme=dark",
        "Cookie header must pass through byte-exact"
    );
    assert_eq!(h("X-Api-Key"), "sk-test-1234567890");
}

/// The core feature of pangolin: the proxy routes by `Host` header.
/// Spin up TWO backends, register TWO domains, and verify that
/// requests to each domain land at the right backend (and not
/// the other one).
#[tokio::test]
async fn real_e2e_proxy_routes_hosts_to_different_backends() {
    let backend_a = InspectingBackend::start().await;
    let backend_b = InspectingBackend::start().await;

    let a_addr = backend_a.addr().to_string();
    let b_addr = backend_b.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "site-a", &format!("http://{a_addr}"));
        seed_domain(&conn, "a.example.com", "site-a");
        seed_site(&conn, "site-b", &format!("http://{b_addr}"));
        seed_domain(&conn, "b.example.com", "site-b");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);

    // Request to a.example.com → backend_a only.
    let (status_a, _) = raw_request(&addr, "a.example.com", "GET", "/", b"").await;
    assert_eq!(status_a, 200);
    // Request to b.example.com → backend_b only.
    let (status_b, _) = raw_request(&addr, "b.example.com", "GET", "/", b"").await;
    assert_eq!(status_b, 200);

    let seen_a = backend_a.seen().await;
    let seen_b = backend_b.seen().await;
    assert_eq!(seen_a.len(), 1, "backend_a should see exactly 1 request");
    assert_eq!(seen_b.len(), 1, "backend_b should see exactly 1 request");
    assert_eq!(seen_a[0].path, "/");
    assert_eq!(seen_b[0].path, "/");
}

/// 5xx and 4xx responses from the upstream must propagate to the
/// client unchanged.  A common bug is the proxy swallowing 5xx
/// and returning 200, which masks real backend failures.
#[tokio::test]
async fn real_e2e_proxy_propagates_backend_error_codes() {
    for (status, reason) in [
        (401, "Unauthorized"),
        (403, "Forbidden"),
        (500, "Internal Server Error"),
        (502, "Bad Gateway"),
        (404, "Not Found"),
    ] {
        let body = format!("{{\"error\":\"{reason}\"}}");
        let backend =
            InspectingBackend::start_with(status, "application/json", body.as_bytes()).await;

        let ngx = NgxProcess::start(|db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "err-site", &format!("http://{}", backend.addr()));
            seed_domain(&conn, "err.test", "err-site");
        })
        .await;

        let addr = format!("127.0.0.1:{}", ngx.http_port);
        let (got_status, got_body) =
            raw_request(&addr, "err.test", "GET", "/api/whatever", b"").await;
        assert_eq!(
            got_status, status,
            "expected {status} from backend, got {got_status}"
        );
        assert_eq!(
            got_body, body,
            "expected backend body to be forwarded unchanged"
        );
    }
}

/// A reverse proxy must surface the hop path / scheme / host to
/// the upstream so log analysis and per-IP policy can run.  The
/// contract: on every delivery path (direct + tun, every
/// host_mode), the proxy must inject
///   - `X-Forwarded-For: <incoming chain>, <tcp peer>`  (append)
///   - `X-Forwarded-Proto: <http|https>`
///   - `X-Forwarded-Host: <original_public_host>`
///
/// and the visitor's own address travels in the four `P-*`
/// gateway headers (`P-Client-Ip`, `P-Known-Bot`,
/// `P-Client-Country`, `P-Client-Region` — issue #115).
///
/// These are the headers every well-behaved upstream
/// (frtpilot, kinnit, standard nginx) inspects.
///
/// Implementation note: the `X-Forwarded-*` injection lives in
/// `pangolin_core::apply_proxy_policy` so the direct path
/// (ngx → upstream TCP) and the tunnel path (ngx → tun →
/// upstream) are both covered. The TCP peer is detected
/// from `session.client_addr()` on the ngx side and added to the
/// upstream request on the gateway — since issue #153 the tun
/// forwards the bytes unchanged.
#[tokio::test]
async fn real_e2e_proxy_adds_x_forwarded_for() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "xff-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "xff.test", "xff-site");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    // We don't control the local source IP from the test client
    // (it'll be 127.0.0.1 by definition), but we can verify the
    // header is PRESENT and contains a syntactically valid IP.
    let (status, _) = raw_request(&addr, "xff.test", "GET", "/api/x", b"").await;
    assert_eq!(status, 200);

    let seen = backend.seen().await;
    assert_eq!(seen.len(), 1);
    let xff = seen[0]
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("X-Forwarded-For"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    assert!(
        !xff.is_empty(),
        "X-Forwarded-For must be added by the proxy, but it was missing. headers: {:?}",
        seen[0].headers
    );
    // The header should contain at least one IP-looking token.
    assert!(
        xff.split(',')
            .any(|tok| tok.trim().parse::<std::net::IpAddr>().is_ok()),
        "X-Forwarded-For value must contain at least one parseable IP, got: {xff:?}"
    );
}

/// The X-Forwarded-* family must be injected on every path
/// variant.  This matrix test seeds four sites (one per
/// host_mode × transport pair) and verifies the headers
/// (X-Forwarded-For, X-Forwarded-Proto, X-Forwarded-Host)
/// appear on every backend request, that `X-Real-IP` is gone
/// (issue #115) and that the four `P-*` gateway headers are
/// present exactly once.
#[tokio::test]
async fn real_e2e_proxy_injects_x_forwarded_headers_all_paths() {
    // 4 sites: 1 direct, 1 tun; 1 Passthrough, 1 Backend.
    let direct_pt = InspectingBackend::start().await;
    let direct_bk = InspectingBackend::start().await;
    let tun_pt = InspectingBackend::start().await;
    let tun_bk = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let direct_pt_addr = direct_pt.addr().to_string();
        let direct_bk_addr = direct_bk.addr().to_string();
        let tun_pt_addr = tun_pt.addr().to_string();
        let tun_bk_addr = tun_bk.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office", true);
            seed_site(&conn, "site-direct-pt", &format!("http://{direct_pt_addr}"));
            seed_domain(&conn, "direct-pt.test", "site-direct-pt");
            seed_site(&conn, "site-direct-bk", &format!("http://{direct_bk_addr}"));
            seed_domain(&conn, "direct-bk.test", "site-direct-bk");
            seed_site_with_host_mode(
                &conn,
                "site-tun-pt",
                &format!("office:http://{tun_pt_addr}"),
                "passthrough",
                None,
            );
            seed_domain(&conn, "tun-pt.test", "site-tun-pt");
            seed_site_with_host_mode(
                &conn,
                "site-tun-bk",
                &format!("office:http://{tun_bk_addr}"),
                "backend",
                None,
            );
            seed_domain(&conn, "tun-bk.test", "site-tun-bk");
        }
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;
    let addr = format!("127.0.0.1:{}", ngx.http_port);

    // Each case: (host, expected_backend, expected_xfp, expect_xfh)
    // We pass the InspectingBackend ref directly so the test
    // never has to second-guess which backend saw the request
    // based on host header text. (Tun+passthrough: Host stays
    // as public host; tun+backend: Host rewritten to backend
    // authority. Direct mirrors the same.)
    let cases: &[(&str, &InspectingBackend, &str, &str)] = &[
        ("direct-pt.test", &direct_pt, "http", "direct-pt.test"),
        ("direct-bk.test", &direct_bk, "http", "direct-bk.test"),
        ("tun-pt.test", &tun_pt, "http", "tun-pt.test"),
        ("tun-bk.test", &tun_bk, "http", "tun-bk.test"),
    ];

    for (host, backend, expected_xfp, expected_xfh) in cases {
        let (status, _) = raw_request(&addr, host, "GET", "/api/x", b"").await;
        assert_eq!(status, 200, "{host}: expected 200, got {status}");

        let seen = backend.seen().await;
        let last = seen.last().expect("backend saw request");
        let h = |name: &str| -> String {
            last.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };

        assert!(
            h("X-Forwarded-For").contains("127.0.0.1"),
            "{host}: X-Forwarded-For must contain 127.0.0.1, got {:?}",
            h("X-Forwarded-For")
        );
        // `X-Real-IP` was removed in issue #115: the client IP has
        // exactly one name now — `P-Client-Ip`.
        assert!(
            !last
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("X-Real-IP")),
            "{host}: X-Real-IP must not be emitted, got {:?}",
            last.headers
        );
        // The four gateway headers must be present exactly once.
        for name in [
            "P-Known-Bot",
            "P-Client-Ip",
            "P-Client-Country",
            "P-Client-Region",
        ] {
            let count = last
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .count();
            assert_eq!(count, 1, "{host}: expected exactly one {name}, got {count}");
        }
        // direct mode → the TCP peer is the visitor, the geo values
        // stay empty.
        assert_eq!(
            h("P-Client-Ip"),
            "127.0.0.1",
            "{host}: P-Client-Ip must be the peer IP in direct mode"
        );
        assert_eq!(
            h("P-Known-Bot"),
            "",
            "{host}: P-Known-Bot must be empty without a verified bot"
        );
        assert_eq!(
            h("P-Client-Country"),
            "",
            "{host}: P-Client-Country must be empty in direct mode"
        );
        assert_eq!(
            h("P-Client-Region"),
            "",
            "{host}: P-Client-Region must be empty in direct mode"
        );
        assert_eq!(
            h("X-Forwarded-Proto"),
            expected_xfp.to_string(),
            "{host}: X-Forwarded-Proto must be {expected_xfp}"
        );
        assert_eq!(
            h("X-Forwarded-Host"),
            expected_xfh.to_string(),
            "{host}: X-Forwarded-Host must be {expected_xfh}"
        );
    }
}

// ---------------------------------------------------------------------------
// Gateway headers (issue #115) — the four `P-*` headers.
// ---------------------------------------------------------------------------

/// Issue a raw HTTP/1.1 GET with extra request headers, returning
/// the response status.
///
/// The gateway-header tests need to send first-level headers
/// (`CF-Connecting-IP`, …) and *forged* `P-*` headers, so the
/// shared `raw_request` helper (which sends a fixed header set) is
/// not enough.
async fn raw_request_with_headers(
    addr: &str,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> u16 {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write request");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read response");
    String::from_utf8_lossy(&buf)
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0)
}

/// Count the occurrences of `name` in the recorded request headers
/// (case-insensitive).
fn header_count(req: &RecordedRequest, name: &str) -> usize {
    req.headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .count()
}

/// The value of `name` in the recorded request headers
/// (case-insensitive), or "" when the header is absent.
fn header_value(req: &RecordedRequest, name: &str) -> String {
    req.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// A client that sends the gateway header names itself must not be
/// able to influence what the backend sees: every occurrence is
/// stripped and exactly one copy of each header — carrying
/// pangolin's value — is forwarded (R3).
#[tokio::test]
async fn real_e2e_gateway_headers_replace_client_supplied_values() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "pgl-site", &format!("http://{addr}"));
            seed_domain(&conn, "pgl.test", "pgl-site");
        }
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let status = raw_request_with_headers(
        &addr,
        "pgl.test",
        "/api/x",
        &[
            // The same name twice, with different cases.
            ("P-Client-Ip", "9.9.9.9"),
            ("p-client-ip", "8.8.8.8"),
            ("P-Known-Bot", "1"),
            ("P-Client-Country", "DE"),
            ("P-Client-Region", "BE"),
        ],
    )
    .await;
    assert_eq!(status, 200, "expected 200, got {status}");

    let seen = backend.seen().await;
    let last = seen.last().expect("backend saw request");
    for name in [
        "P-Known-Bot",
        "P-Client-Ip",
        "P-Client-Country",
        "P-Client-Region",
    ] {
        assert_eq!(
            header_count(last, name),
            1,
            "expected exactly one {name}, got {:?}",
            last.headers
        );
    }
    // direct mode → the TCP peer is the visitor and the geo values
    // stay empty (a client cannot smuggle them in).
    assert_eq!(
        header_value(last, "P-Client-Ip"),
        "127.0.0.1",
        "the forged P-Client-Ip must be replaced by pangolin's value"
    );
    assert_eq!(
        header_value(last, "P-Known-Bot"),
        "",
        "the forged P-Known-Bot must be replaced by pangolin's value"
    );
    assert_eq!(
        header_value(last, "P-Client-Country"),
        "",
        "the forged P-Client-Country must be replaced by pangolin's value"
    );
    assert_eq!(
        header_value(last, "P-Client-Region"),
        "",
        "the forged P-Client-Region must be replaced by pangolin's value"
    );
}

/// In `cloudflare` mode the visitor's address and geo come from the
/// Cloudflare first-level headers (R6, R16).
#[tokio::test]
async fn real_e2e_gateway_headers_read_cloudflare_first_level_headers() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "pgl-cf-site", &format!("http://{addr}"));
            seed_domain(&conn, "pgl-cf.test", "pgl-cf-site");
            db::update_system_config(
                &conn,
                &pangolin_core::SystemConfig {
                    provider: pangolin_core::ProviderKey::Cloudflare,
                    pgl_headers_enabled: true,
                    client_ip_header: None,
                    client_country_header: None,
                    client_region_header: None,
                    origin_guard_enabled: false,
                    log_access_retention_days: 7,
                    log_bot_retention_days: 30,
                    log_referer_retention_days: 30,
                    log_cleanup_interval_secs: 3600,
                    revision: 0,
                    synced_revision: 0,
                    updated_at: Utc::now(),
                },
                pangolin_core::ConfigWriteSource::Admin,
            )
            .expect("seed system config");
        }
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let status = raw_request_with_headers(
        &addr,
        "pgl-cf.test",
        "/api/x",
        &[
            ("CF-Connecting-IP", "203.0.113.7"),
            ("CF-IPCountry", "DE"),
            ("CF-Region-Code", "BE"),
        ],
    )
    .await;
    assert_eq!(status, 200, "expected 200, got {status}");

    let seen = backend.seen().await;
    let last = seen.last().expect("backend saw request");
    assert_eq!(header_value(last, "P-Client-Ip"), "203.0.113.7");
    assert_eq!(header_value(last, "P-Client-Country"), "DE");
    assert_eq!(header_value(last, "P-Client-Region"), "BE");
}

/// In `custom_lb` mode the operator names the first-level header
/// per value; each key is independent (R14, R15).
#[tokio::test]
async fn real_e2e_gateway_headers_read_custom_lb_first_level_headers() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "pgl-lb-site", &format!("http://{addr}"));
            seed_domain(&conn, "pgl-lb.test", "pgl-lb-site");
            db::update_system_config(
                &conn,
                &pangolin_core::SystemConfig {
                    provider: pangolin_core::ProviderKey::CustomLb,
                    pgl_headers_enabled: true,
                    client_ip_header: Some("X-Client-IP".into()),
                    client_country_header: Some("X-Client-Country".into()),
                    client_region_header: None,
                    origin_guard_enabled: false,
                    log_access_retention_days: 7,
                    log_bot_retention_days: 30,
                    log_referer_retention_days: 30,
                    log_cleanup_interval_secs: 3600,
                    revision: 0,
                    synced_revision: 0,
                    updated_at: Utc::now(),
                },
                pangolin_core::ConfigWriteSource::Admin,
            )
            .expect("seed system config");
        }
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let status = raw_request_with_headers(
        &addr,
        "pgl-lb.test",
        "/api/x",
        &[
            ("X-Client-IP", "198.51.100.9"),
            ("X-Client-Country", "FR"),
            // The country key must not be consulted to find the IP.
            ("CF-Connecting-IP", "203.0.113.7"),
        ],
    )
    .await;
    assert_eq!(status, 200, "expected 200, got {status}");

    let seen = backend.seen().await;
    let last = seen.last().expect("backend saw request");
    assert_eq!(
        header_value(last, "P-Client-Ip"),
        "198.51.100.9",
        "custom_lb must read the configured client_ip_header"
    );
    assert_eq!(header_value(last, "P-Client-Country"), "FR");
    assert_eq!(
        header_value(last, "P-Client-Region"),
        "",
        "an unconfigured region key yields an empty value"
    );
}

/// The tunnel WebSocket relay builds the backend's upgrade request
/// from scratch, so it has to carry the gateway headers over
/// explicitly — otherwise a WS backend sees none of them (R25).
#[tokio::test]
async fn real_e2e_tunnel_ws_upgrade_carries_gateway_headers() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let backend = MockWsBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office", true);
            seed_site(
                &conn,
                "office-ws-pgl-site",
                &format!("office:http://{backend_addr}"),
            );
            seed_domain(&conn, "office.test", "office-ws-pgl-site");
        }
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;

    let (mut ws, response) = open_ws_client(ngx.http_port, "office.test", "/chat").await;
    assert_eq!(
        response.status().as_u16(),
        101,
        "tun WS relay must answer 101, got {}\nngx log:\n{}\n-- tun log --\n{}",
        response.status(),
        ngx.log_string(),
        _tun.log_string()
    );

    // Send one frame so we know the relay is running end-to-end
    // before we inspect the recorded handshake.
    ws.send(Message::Text("over-tun".into()))
        .await
        .expect("ws.send");
    let echoed = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("frame timeout")
        .expect("ws stream end")
        .expect("ws frame");
    assert_eq!(echoed, Message::Text("over-tun".into()));

    let h = backend.handshake().await.expect("backend saw WS upgrade");
    let header_lookup = |name: &str| -> Option<String> {
        h.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    for name in [
        "P-Known-Bot",
        "P-Client-Ip",
        "P-Client-Country",
        "P-Client-Region",
    ] {
        assert_eq!(
            h.headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .count(),
            1,
            "the WS upgrade must carry exactly one {name}, got {:?}",
            h.headers
        );
    }
    assert_eq!(
        header_lookup("P-Client-Ip").as_deref(),
        Some("127.0.0.1"),
        "the WS upgrade must carry the resolved client IP"
    );
    let xff = header_lookup("X-Forwarded-For").unwrap_or_default();
    assert!(
        xff.ends_with("127.0.0.1"),
        "the forwarded-for chain must end with the TCP peer, got {xff:?}"
    );
}

/// The tunnel path must carry the same four headers as the direct
/// path — the gateway computes them once and the tun forwards them
/// verbatim (R1).
#[tokio::test]
async fn real_e2e_gateway_headers_reach_the_backend_through_the_tunnel() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office", true);
            seed_site(&conn, "pgl-tun-site", &format!("office:http://{addr}"));
            seed_domain(&conn, "pgl-tun.test", "pgl-tun-site");
        }
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;
    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let status = raw_request_with_headers(
        &addr,
        "pgl-tun.test",
        "/api/x",
        &[("P-Client-Ip", "9.9.9.9")],
    )
    .await;
    assert_eq!(status, 200, "expected 200, got {status}");

    let seen = backend.seen().await;
    let last = seen.last().expect("backend saw request");
    for name in [
        "P-Known-Bot",
        "P-Client-Ip",
        "P-Client-Country",
        "P-Client-Region",
    ] {
        assert_eq!(
            header_count(last, name),
            1,
            "expected exactly one {name} on the tunnel path, got {:?}",
            last.headers
        );
    }
    assert_eq!(
        header_value(last, "P-Client-Ip"),
        "127.0.0.1",
        "the tunnel path must carry the same client IP as the direct path"
    );
}

/// With `pgl_headers_enabled = false` the four headers are not
/// added — but their names are still stripped, so a client can never
/// impersonate them (R14).
#[tokio::test]
async fn real_e2e_gateway_headers_disabled_strips_client_values() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "pgl-off-site", &format!("http://{addr}"));
            seed_domain(&conn, "pgl-off.test", "pgl-off-site");
            db::update_system_config(
                &conn,
                &pangolin_core::SystemConfig {
                    provider: pangolin_core::ProviderKey::Direct,
                    pgl_headers_enabled: false,
                    client_ip_header: None,
                    client_country_header: None,
                    client_region_header: None,
                    origin_guard_enabled: false,
                    log_access_retention_days: 7,
                    log_bot_retention_days: 30,
                    log_referer_retention_days: 30,
                    log_cleanup_interval_secs: 3600,
                    revision: 0,
                    synced_revision: 0,
                    updated_at: Utc::now(),
                },
                pangolin_core::ConfigWriteSource::Admin,
            )
            .expect("seed system config");
        }
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let status = raw_request_with_headers(
        &addr,
        "pgl-off.test",
        "/api/x",
        &[("P-Client-Ip", "9.9.9.9"), ("P-Known-Bot", "1")],
    )
    .await;
    assert_eq!(status, 200, "expected 200, got {status}");

    let seen = backend.seen().await;
    let last = seen.last().expect("backend saw request");
    for name in [
        "P-Known-Bot",
        "P-Client-Ip",
        "P-Client-Country",
        "P-Client-Region",
    ] {
        assert_eq!(
            header_count(last, name),
            0,
            "{name} must not be forwarded when the gateway headers are disabled, got {:?}",
            last.headers
        );
    }
}

/// X-Forwarded-For must be appended, not replaced, when an
/// upstream proxy has already added one.  This preserves the
/// chain so a multi-hop setup (CDN → pangolin → origin) still
/// shows the full path.
#[tokio::test]
async fn real_e2e_proxy_appends_to_existing_x_forwarded_for() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(
            &conn,
            "xff-chain-site",
            &format!("http://{}", backend.addr()),
        );
        seed_domain(&conn, "xffchain.test", "xff-chain-site");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    // Build a raw request that includes an existing X-Forwarded-For.
    let mut stream = TcpStream::connect(&addr).await.expect("connect");
    let req = b"GET /api/x HTTP/1.1\r\n\
                Host: xffchain.test\r\n\
                X-Forwarded-For: 1.2.3.4, 5.6.7.8\r\n\
                Connection: close\r\n\r\n";
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream.write_all(req).await.expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read");
    assert!(
        String::from_utf8_lossy(&buf).contains("200 OK"),
        "expected 200, got: {}",
        String::from_utf8_lossy(&buf)
    );

    let seen = backend.seen().await;
    assert_eq!(seen.len(), 1);
    let xff = seen[0]
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("X-Forwarded-For"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    // The chain should preserve 1.2.3.4 and 5.6.7.8, then
    // append 127.0.0.1 (our client).
    let parts: Vec<&str> = xff.split(',').map(|s| s.trim()).collect();
    assert!(
        parts.contains(&"1.2.3.4") && parts.contains(&"5.6.7.8") && parts.contains(&"127.0.0.1"),
        "X-Forwarded-For chain must preserve 1.2.3.4 and 5.6.7.8 and append 127.0.0.1, got: {xff:?}"
    );
    // Order: original chain first, our IP last.
    assert_eq!(parts.last(), Some(&"127.0.0.1"));
}

/// `X-Forwarded-Proto: https` is set when the request arrived
/// on the TLS listener.  Drives the WSS / h2 path so the
/// proxy sees the scheme as https, not http.
#[tokio::test]
async fn real_e2e_proxy_injects_x_forwarded_proto_https_for_tls() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "xfp-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "xfp.test", "xfp-site");
            seed_cert(&conn, "xfp.test");
        }
    })
    .await;
    let _ = install_test_cert(&ngx.cert_dir(), "xfp.test");

    let url = format!("https://xfp.test:{}/api/x", ngx.tls_port);
    let output = tokio::process::Command::new("curl")
        .arg("--insecure")
        .arg("--max-time")
        .arg("5")
        .arg("--silent")
        .arg("--output")
        .arg("-")
        .arg("--write-out")
        .arg("HTTP_CODE:%{http_code}\n")
        .arg("--resolve")
        .arg(format!("xfp.test:{}:127.0.0.1", ngx.tls_port))
        .arg(&url)
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .output()
        .await
        .expect("spawn curl");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (_body, meta) = stdout
        .split_once("HTTP_CODE:")
        .expect("curl should emit HTTP_CODE marker");
    let status: u16 = meta
        .trim()
        .lines()
        .next()
        .unwrap_or("0")
        .parse()
        .expect("parse http_code");
    assert_eq!(status, 200, "TLS request should be 200, got {status}");

    let seen = backend.seen().await;
    let last = seen.last().expect("backend saw request");
    let xfp = last
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("X-Forwarded-Proto"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    assert_eq!(
        xfp, "https",
        "X-Forwarded-Proto over TLS must be https, got {xfp:?}"
    );
}

/// Response headers from the upstream must reach the client
/// unchanged.  Backend sets `X-Backend-Marker`, client must
/// receive it.  Important for things like `Set-Cookie`, CORS,
/// rate-limit headers, custom API headers.
#[tokio::test]
async fn real_e2e_proxy_forwards_response_headers() {
    // We need a backend that returns CUSTOM headers, not the
    // canned ones InspectingBackend sends.  Write a tiny one-off
    // backend here.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let handle = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            // Drain the request, ignore it.
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let body = b"{\"ok\":true}";
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {len}\r\n\
                 X-Backend-Marker: backend-says-hi\r\n\
                 X-RateLimit-Remaining: 42\r\n\
                 Set-Cookie: backend_cookie=abc; Path=/\r\n\
                 Connection: close\r\n\r\n",
                len = body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.write_all(body).await;
        }
    });

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "hdr-site", &format!("http://{addr}"));
        seed_domain(&conn, "hdr.test", "hdr-site");
    })
    .await;

    let proxy_addr = format!("127.0.0.1:{}", ngx.http_port);
    // Read the full response headers + body.
    let mut stream = TcpStream::connect(&proxy_addr).await.expect("connect");
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let req = "GET /api/x HTTP/1.1\r\nHost: hdr.test\r\nConnection: close\r\n\r\n";
    stream.write_all(req.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read");
    let response = String::from_utf8_lossy(&buf).into_owned();

    // Each marker header must appear verbatim (case-insensitive).
    assert!(
        response
            .to_lowercase()
            .contains("x-backend-marker: backend-says-hi"),
        "X-Backend-Marker must be forwarded, full response:\n{response}"
    );
    assert!(
        response
            .to_lowercase()
            .contains("x-ratelimit-remaining: 42"),
        "X-RateLimit-Remaining must be forwarded"
    );
    assert!(
        response
            .to_lowercase()
            .contains("set-cookie: backend_cookie=abc"),
        "Set-Cookie must be forwarded (this was part of the user's original concern)"
    );

    handle.abort();
}

/// CORS preflight (OPTIONS with `Origin` + `Access-Control-Request-*`
/// headers) must reach the upstream so it can answer with the right
/// CORS response headers.  If the proxy intercepts OPTIONS, every
/// cross-origin browser call fails.
#[tokio::test]
async fn real_e2e_proxy_forwards_cors_preflight() {
    // One-off backend that replies to OPTIONS with CORS headers.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let handle = tokio::spawn(async move {
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(s) => s,
                Err(_) => return,
            };
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let first = String::from_utf8_lossy(&buf).into_owned();
                let is_options = first.starts_with("OPTIONS ");
                let body = b"";
                let (status, reason) = if is_options {
                    ("204", "No Content")
                } else {
                    ("200", "OK")
                };
                let cors_headers = if is_options {
                    "Access-Control-Allow-Origin: https://app.example.com\r\n\
                     Access-Control-Allow-Methods: GET, POST, PUT, DELETE, PATCH, OPTIONS\r\n\
                     Access-Control-Allow-Headers: Content-Type, Authorization, X-Api-Key\r\n\
                     Access-Control-Max-Age: 86400\r\n"
                } else {
                    "Access-Control-Allow-Origin: https://app.example.com\r\n"
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\n{cors}Content-Length: {len}\r\nConnection: close\r\n\r\n",
                    cors = cors_headers,
                    len = body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "cors-site", &format!("http://{addr}"));
        seed_domain(&conn, "cors.test", "cors-site");
    })
    .await;

    let proxy_addr = format!("127.0.0.1:{}", ngx.http_port);
    let mut stream = TcpStream::connect(&proxy_addr).await.expect("connect");
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let req = "OPTIONS /api/widgets HTTP/1.1\r\n\
               Host: cors.test\r\n\
               Connection: close\r\n\
               Origin: https://app.example.com\r\n\
               Access-Control-Request-Method: POST\r\n\
               Access-Control-Request-Headers: Content-Type, Authorization\r\n\r\n";
    stream.write_all(req.as_bytes()).await.expect("write");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read");
    let response = String::from_utf8_lossy(&buf).into_owned().to_lowercase();

    assert!(
        response.contains("204 no content"),
        "OPTIONS preflight should get 204, got:\n{response}"
    );
    assert!(
        response.contains("access-control-allow-origin: https://app.example.com"),
        "CORS Allow-Origin from upstream must be forwarded"
    );
    assert!(
        response.contains("access-control-allow-methods:"),
        "CORS Allow-Methods must be forwarded"
    );
    assert!(
        response.contains("access-control-allow-headers:")
            && response.contains("authorization")
            && response.contains("x-api-key"),
        "CORS Allow-Headers must be forwarded with all requested headers"
    );

    handle.abort();
}

/// When the configured upstream is unreachable (port closed /
/// connection refused), the proxy must return 502 Bad Gateway
/// rather than 200 (with empty body) or 500 (with a stack trace).
/// 502 is the standard "upstream gone" response code.
#[tokio::test]
async fn real_e2e_proxy_returns_502_when_backend_unreachable() {
    // Bind a listener, capture its port, immediately drop the
    // listener so the port is closed.  The proxy will then get
    // ECONNREFUSED when it tries to dial the configured backend.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = listener.local_addr().unwrap().to_string();
    drop(listener);

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "dead-site", &format!("http://{dead_addr}"));
        seed_domain(&conn, "dead.test", "dead-site");
    })
    .await;

    let proxy_addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, _body) = raw_request(&proxy_addr, "dead.test", "GET", "/api/foo", b"").await;
    assert_eq!(
        status,
        502,
        "expected 502 Bad Gateway when upstream is unreachable, got {status}. ngx log:\n{}",
        ngx.log_string()
    );
}

/// Regression test for the HTTP/2 host-lookup fix.
///
/// HTTP/2 clients don't send the `Host` header — the equivalent
/// is the `:authority` pseudo-header, which the proxy must fall
/// back to when looking up the site. Without that fallback the
/// proxy returns 404 for every H2 request, even when the SNI and
/// the backend route are otherwise correct.
///
/// Strategy:
/// 1. Generate a fresh self-signed ECDSA cert (won't expire, no
///    dependency on the workspace's `yaitoo.cn` Let's Encrypt
///    cert which would expire and break this test later).
/// 2. Seed a site mapping for the cert's CN and start the real
///    `pangolin-ngx` binary with the cert blob in place.
/// 3. `curl --http2 --http2-prior-knowledge` over TLS+SNI so the
///    request goes out as native H2, exercising the
///    `host_from_session` fallback path.
/// 4. Assert the response status + body match what the backend
///    returned, proving the proxy routed by `:authority`, not by
///    an empty `Host`.
#[tokio::test]
async fn real_e2e_h2_authority_fallback() {
    use std::process::Stdio;

    // Backend that responds 200 OK with a known marker body.
    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap().to_string();
    let backend_handle = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if let Ok((mut stream, _)) = backend_listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let body = b"h2-authority-fallback";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.write_all(body).await;
        }
    });

    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "h2-site", &format!("http://{backend_addr}"));
            // Domain matches the SNI we'll use in the curl request.
            seed_domain(&conn, "h2test.local", "h2-site");
            // fix/cert_www: seed the cert row so the in-memory
            // `CertLinkCache` (built at startup) has a link for
            // `h2test.local`. The actual cert blob lands on disk
            // below, after start.
            seed_cert(&conn, "h2test.local");
        }
    })
    .await;

    // Generate a fresh self-signed ECDSA cert for `h2test.local`.
    // Using ECDSA (not the harness's RSA default) because some
    // local LibreSSL/openssl builds reject the rcgen RSA cert
    // (an unrelated toolchain quirk that we sidestep by using
    // the same ECDSA algorithm path that the production cert
    // pipeline uses). Generated fresh per run → never expires.
    let cert_dir = ngx.cert_dir();
    let cert_path = cert_dir.join("h2test.local");
    let status = std::process::Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            "/tmp/h2test.key",
            "-out",
            "/tmp/h2test.crt",
            "-days",
            "36500",
            "-subj",
            "/CN=h2test.local",
        ])
        .status()
        .expect("spawn openssl to generate cert");
    assert!(status.success(), "openssl cert generation failed");
    // Convert to the autocert DirCache blob layout: key PEM
    // first, then cert chain. The TLS callback's `split_blob`
    // requires this order.
    let key = std::fs::read_to_string("/tmp/h2test.key").expect("read key");
    let crt = std::fs::read_to_string("/tmp/h2test.crt").expect("read crt");
    std::fs::write(
        &cert_path,
        format!("{}\n{}", key.trim_end(), crt.trim_end()),
    )
    .expect("write cert blob");
    eprintln!(
        "h2 test setup: cert_path={} size={}",
        cert_path.display(),
        std::fs::metadata(&cert_path).map(|m| m.len()).unwrap_or(0)
    );

    // `curl --http2 --http2-prior-knowledge` to actually exercise
    // the H2 client framing. `--resolve` overrides DNS so we
    // don't write to /etc/hosts. `--insecure` skips cert
    // verification (the cert is self-signed; the test is about
    // routing, not TLS).
    //
    // `env_remove` strips HTTPS_PROXY/HTTP_PROXY so the user's
    // outbound proxy env vars don't intercept the connection.
    let url = format!("https://h2test.local:{}/path", ngx.tls_port);
    let output = tokio::process::Command::new("curl")
        .arg("--http2")
        .arg("--http2-prior-knowledge") // skip H1→H2 upgrade
        .arg("--insecure")
        .arg("--max-time")
        .arg("5")
        .arg("--silent")
        .arg("--show-error")
        .arg("--output")
        .arg("-")
        .arg("--write-out")
        .arg("HTTP_CODE:%{http_code}\n")
        .arg("--resolve")
        .arg(format!("h2test.local:{}:127.0.0.1", ngx.tls_port))
        .arg(&url)
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("spawn curl");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // curl's `--write-out` line and the response body are both
    // written to stdout, with no separator, so the combined
    // string looks like `h2-authority-fallbackHTTP_CODE:200`.
    // Split on the marker; everything before is the body,
    // everything from the marker to the end is the curl metadata.
    let (body, meta) = stdout
        .split_once("HTTP_CODE:")
        .unwrap_or_else(|| {
            panic!(
                "curl did not emit HTTP_CODE marker. exit={:?}\nstdout: {stdout}\nstderr: {stderr}\nngx log:\n{}",
                output.status,
                ngx.log_string()
            )
        });
    let status: u16 = meta
        .trim()
        .lines()
        .next()
        .unwrap_or("0")
        .parse()
        .expect("parse http_code");
    let body = body.to_string();
    assert_eq!(
        status,
        200,
        "expected 200 OK from backend via H2, got {status}.\nbody: {stdout}\nstderr: {stderr}\nngx log:\n{}",
        ngx.log_string()
    );
    assert!(
        stdout.contains("h2-authority-fallback"),
        "expected backend marker body, got: {stdout}\nngx log:\n{}",
        ngx.log_string()
    );

    backend_handle.abort();
}

// ---------------------------------------------------------------------------
// ACME HTTP-01 challenge serving (issue #54)
// ---------------------------------------------------------------------------
//
// Why these tests are here:
//   The original ACME client wrote challenge files to
//   `{cert_dir}/.well-known/acme-challenge/{token}`, but the proxy
//   never served them — so Let's Encrypt (or Pebble in strict mode)
//   fetched the URL, fell through to site routing, hit a backend
//   that doesn't know about ACME, and the operator saw a 403/404
//   in the validator's logs.
//
//   Two of the three tests below are NOT `#[ignore]`'d because they
//   don't require Pebble — they plant a challenge file as the ACME
//   client would, then exercise the proxy directly. The third test
//   drives the full Pebble flow and is `#[ignore]`'d so the default
//   `make test-e2e` stays fast; CI runs it on Pebble.

/// Plant a challenge file under the proxy's cert_dir, then fetch it
/// from the public listener. The proxy must serve the file byte-for-
/// byte with `200 OK` and `text/plain`, **regardless of the
/// configured backend** — that's the whole bug from issue #54.
///
/// This is the cheapest reliable regression check for the missing
/// ACME HTTP-01 handler: it doesn't need Pebble, doesn't drive the
/// ACME state machine, and fails fast on the pre-fix code.
#[tokio::test]
async fn real_e2e_acme_http01_challenge_served() {
    let backend = EchoBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        // Configure a backend that, if the proxy ever falls through
        // to it, returns 200 with a marker body that does NOT match
        // the challenge. If we see the marker body, the proxy
        // short-circuited the ACME path to the backend (the bug).
        seed_site(&conn, "acme-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "acme.test", "acme-site");
    })
    .await;

    // Mimic what `AcmeClient::write_challenge` does during a real
    // issuance: write the key-authorization string to
    // `{cert_dir}/.well-known/acme-challenge/{token}`.
    let cert_dir = ngx.cert_dir();
    let ch_dir = cert_dir.join(".well-known").join("acme-challenge");
    std::fs::create_dir_all(&ch_dir).expect("mkdir .well-known/acme-challenge");
    let token = "test-token-abc123";
    let key_auth = format!("{}.thumbprint-def456", token);
    std::fs::write(ch_dir.join(token), &key_auth).expect("write challenge file");

    // Fetch via the public proxy. The `Host` header is intentionally
    // the configured domain — pre-fix the proxy would route to
    // `acme-site`'s backend and we'd see the EchoBackend's body
    // instead of our challenge. Post-fix the proxy short-circuits
    // and serves the challenge directly.
    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let path = format!("/.well-known/acme-challenge/{}", token);
    let (status, body) = raw_get(&addr, "acme.test", &path).await;

    assert_eq!(
        status,
        200,
        "ACME HTTP-01 challenge should return 200, got {status}. \
         If 404, the proxy is missing the short-circuit handler. \
         body={body:?}. ngx log:\n{}",
        ngx.log_string()
    );
    assert_eq!(
        body,
        key_auth,
        "ACME HTTP-01 challenge body must match what the ACME client wrote. \
         If you see JSON like {{\"method\":\"GET\",\"path\":...}}, the proxy \
         fell through to the configured backend instead of serving the \
         challenge file. ngx log:\n{}",
        ngx.log_string()
    );

    // The configured backend MUST NOT have received any request — the
    // short-circuit is supposed to bypass site routing entirely.
    let seen = backend.seen().await;
    assert!(
        seen.is_empty(),
        "ACME HTTP-01 short-circuit should bypass backend routing; \
         saw {} request(s) at backend: {:?}. ngx log:\n{}",
        seen.len(),
        seen,
        ngx.log_string()
    );
}

/// Missing challenge file → 404 from the proxy, not a fall-through
/// to the configured backend. The ACME server treats 404 as
/// "challenge not ready yet" (transient error) and retries; if the
/// proxy instead returned 200 with the backend's body, the validator
/// would mark the challenge invalid.
///
/// This test exercises the same short-circuit from a different
/// angle: instead of "is the file served?" it asks "does a missing
/// file produce a clean 404?".
#[tokio::test]
async fn real_e2e_acme_http01_missing_returns_404() {
    let backend = EchoBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "acme-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "missing.test", "acme-site");
    })
    .await;

    // Don't plant any challenge file.
    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, body) = raw_get(
        &addr,
        "missing.test",
        "/.well-known/acme-challenge/never-existed",
    )
    .await;

    assert_eq!(
        status,
        404,
        "Missing ACME HTTP-01 challenge must return 404, got {status} \
         (body={body:?}). If 200, the proxy fell through to the \
         configured backend. ngx log:\n{}",
        ngx.log_string()
    );

    // Backend must NOT have seen anything.
    let seen = backend.seen().await;
    assert!(
        seen.is_empty(),
        "ACME HTTP-01 short-circuit should bypass backend routing \
         even for missing tokens; saw {} request(s): {:?}",
        seen.len(),
        seen
    );
}

/// Full Pebble-driven HTTP-01 issuance (issue #54's primary regression
/// scenario): start a `pangolin-ngx` pointing at a local Pebble
/// server with `PEBBLE_VA_ALWAYS_VALID=0`, drive an issuance via the
/// admin API, and verify the cert blob appears on disk.
///
/// **Why this is `#[ignore]`'d:** the full flow requires Pebble
/// reachable at `https://localhost:14000/dir` with strict validation
/// (i.e. `PEBBLE_VA_ALWAYS_VALID=0`), `localhost.test` resolving to
/// `127.0.0.1`, and Pebble's validator able to reach the proxy's
/// HTTP listener on port 80 — Pebble hardcodes port 80 for HTTP-01
/// by default. CI runs Pebble as a service (`.github/workflows/ci.yml`)
/// but does not have the right port-80 wiring to exercise the full
/// loop. Run locally with:
///
/// ```text
/// podman run --rm -d --name pebble \
///   -p 14000:14000 -p 5001:5001 -p 15000:15000 \
///   -e PEBBLE_VA_NOSLEEP=1 \
///   -e PEBBLE_VA_ALWAYS_VALID=0 \
///   -e PEBBLE_WFE_OVERRIDE_DNS=127.0.0.1 \
///   -e PEBBLE_WFE_NONCEREJECT=0 \
///   ghcr.io/letsencrypt/pebble:latest
/// echo '127.0.0.1 localhost.test' | sudo tee -a /etc/hosts
/// cargo test --features integration -p pangolin-integration-tests \
///     real_e2e_acme_http01_full_pebble_flow -- --ignored
/// ```
#[tokio::test]
#[ignore = "requires Pebble on :14000 with strict validation; see comment"]
async fn real_e2e_acme_http01_full_pebble_flow() {
    use pangolin_core::db;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        // Use a domain Pebble can resolve. `localhost.test` resolves
        // to 127.0.0.1 only when /etc/hosts has the entry AND
        // Pebble was started with PEBBLE_WFE_OVERRIDE_DNS=127.0.0.1.
        // The site backend is intentionally unreachable so a
        // fall-through (the bug) would 502 instead of pretending to
        // succeed.
        seed_site(&conn, "acme-full-site", "http://127.0.0.1:1");
        // auto_issue=true so the ACME service picks it up.
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO domains (domain, site_name, enabled, auto_issue, created_at) \
             VALUES (?1, ?2, 1, 1, ?3)",
            rusqlite::params!["localhost.test", "acme-full-site", now],
        )
        .expect("insert domain with auto_issue=1");
    })
    .await;

    // Drive issuance via the admin retry endpoint. The handler
    // calls AcmeState::retry which calls ensure_one → AcmeClient.
    let admin = crate::admin_harness::AdminClient::new(&ngx);
    admin.login("admin", "admin").await.expect("login");
    let resp = admin
        .post_form("/certs/retry", &[("domain", "localhost.test")])
        .await
        .expect("POST /certs/retry");
    let status = resp.status().as_u16();
    assert!(
        (200..400).contains(&status),
        "POST /certs/retry failed with {status}; ngx log:\n{}",
        ngx.log_string()
    );

    // Poll the cert blob on disk. Issuing a cert via Pebble takes
    // ~3s end-to-end (order + challenge + finalize + cert polling).
    // 60s is a generous upper bound that still fails fast on a
    // stuck proxy.
    let cert_dir = ngx.cert_dir();
    let blob = cert_dir.join("localhost.test");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if blob.exists() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            panic!(
                "ACME HTTP-01 issuance never produced a cert blob at {} within 60s. \
                 Most likely cause: Pebble validator returned an error because the \
                 proxy failed to serve the challenge file. ngx log:\n{}",
                blob.display(),
                ngx.log_string()
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    // Sanity: the blob contains a real certificate, not a stub.
    let content = std::fs::read_to_string(&blob).expect("read blob");
    assert!(
        content.contains("-----BEGIN CERTIFICATE-----"),
        "issued blob must contain a cert PEM block, got first 200 bytes: {:?}",
        &content[..content.len().min(200)]
    );

    // And the certs row in the DB transitioned to `Issued` (or
    // `Pending` if the blob was written before the row update
    // landed — either is "not Failed"; the precise transition
    // depends on the runtime).
    let conn = Connection::open(ngx.db_path()).expect("open db");
    let row = db::get_cert(&conn, "localhost.test")
        .expect("db get_cert")
        .expect("cert row must exist after issuance");
    assert!(
        matches!(
            row.status,
            pangolin_core::CertStatus::Issued | pangolin_core::CertStatus::Issuing
        ),
        "expected Issued/Issuing after successful issuance, got {:?} \
         (last_error={:?}). This is the bug #54 regression — if the \
         validator returned a 403/404 the row would be Failed.",
        row.status,
        row.last_error
    );
}

// ---------------------------------------------------------------------------
// WebSocket reverse-proxy e2e tests (ws:// + wss://, direct + tun).
//
// As of issue #39 the WS upgrade is split between two paths in
// `AppProxy::request_filter`:
//   1. path == self.app.ws_path → yamux relay to the tun (the tun
//      control channel endpoint)
//   2. any other path → falls through to pingora (direct backends)
//      or to the tunnel path with `is_upgrade: false` (tun backends
//      — which is the bug the new branch at the top of the tunnel
//      path will fix)
//
// Coverage added by this file:
//   - real_e2e_proxy_ws_upgrade_to_direct_backend     (ws + direct, was untested)
//   - real_e2e_proxy_wss_upgrade_to_direct_backend    (wss + direct, was untested)
//   - real_e2e_tunnel_ws_upgrade_path_preserved       (doc I-21, was untested)
//   - real_e2e_tunnel_ws_upgrade_host_mode            (doc I-22, was untested)
// ---------------------------------------------------------------------------

/// Generate a self-signed cert for `domain` and write it to the harness's
/// `cert_dir/{domain}` in autocert DirCache blob layout (key PEM first,
/// then cert chain — same convention `real_e2e_h2_authority_fallback`
/// uses). Returns the DER-encoded leaf certificate bytes for use in a
/// per-test rustls root store.
fn install_test_cert(cert_dir: &std::path::Path, domain: &str) -> Vec<u8> {
    let cert = rcgen::generate_simple_self_signed(vec![domain.to_string()])
        .expect("rcgen self-signed cert");
    let cert_der = cert.cert.der().clone();
    let blob_path = cert_dir.join(domain);
    let body = format!("{}\n{}", cert.signing_key.serialize_pem(), cert.cert.pem());
    std::fs::write(&blob_path, body).expect("write cert blob");
    cert_der.to_vec()
}

/// Build a rustls ClientConfig that trusts exactly one root cert (the one
/// we just generated). Used by the wss:// client to verify the
/// `pangolin-ngx` TLS listener without falling back to webpki-roots.
fn client_config_with_root(cert_der: Vec<u8>) -> std::sync::Arc<rustls::ClientConfig> {
    use rustls::pki_types::CertificateDer;
    let mut root_store = rustls::RootCertStore::empty();
    root_store
        .add(CertificateDer::from(cert_der))
        .expect("add test root");
    std::sync::Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth(),
    )
}

/// Generate a 3-level cert chain (root → intermediate → leaf) using
/// the system `openssl` CLI, and write the leaf+intermediate to
/// `cert_dir/{domain}` in the autocert DirCache blob layout (key PEM
/// first, then leaf, then intermediate — root is **not** included,
/// matching the production layout: ACME certs come with leaf +
/// intermediates, the root is in the client trust store).
///
/// Returns `(leaf_der, root_der)` so the test can:
///
/// - drop `root_der` into a `rustls::RootCertStore` (so the chain
///   verifies), and
/// - keep `leaf_der` for an exact byte-level check against the cert
///   the server actually presented (so the test can't be fooled by a
///   flipped leaf/intermediate ordering).
fn install_test_cert_chain(cert_dir: &std::path::Path, domain: &str) -> (Vec<u8>, Vec<u8>) {
    use std::process::Command;

    let prefix = format!("/tmp/chain-{domain}");

    // Root (self-signed, CA:true, long-lived). Plain `openssl req
    // -x509` produces a v1 cert without extensions — webpki
    // requires v3, so we feed it a full config file (the bare
    // `-extfile + -extensions` combo errors with "Use -help for
    // summary" because `req` needs a `[req]` section + a
    // distinguished-name source — the config bundle below covers
    // all three: prompt=no + DN + v3 extensions).
    let root_extfile = format!("{prefix}-root.cnf");
    std::fs::write(
        &root_extfile,
        "\
[req]
distinguished_name = req_dn
prompt = no
[req_dn]
CN = pangolin-test-chain-root
[v3_ca]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
",
    )
    .expect("write root extfile");
    let status = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            &format!("{prefix}-root.key"),
            "-out",
            &format!("{prefix}-root.crt"),
            "-days",
            "36500",
            "-config",
            &root_extfile,
            "-extensions",
            "v3_ca",
        ])
        .status()
        .expect("spawn openssl root");
    assert!(status.success(), "openssl root generation failed");

    // Intermediate CSR + signed-by-root, CA:true. The CA extension
    // is stamped via `-extfile <file> -extensions <section>`, which
    // requires the file to have a section header — bare
    // `key=value` lines silently produce a v1 cert with no
    // extensions (the gotcha that motivated this comment).
    let status = Command::new("openssl")
        .args([
            "req",
            "-new",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            &format!("{prefix}-inter.key"),
            "-out",
            &format!("{prefix}-inter.csr"),
            "-subj",
            "/CN=pangolin-test-chain-intermediate",
        ])
        .status()
        .expect("spawn openssl intermediate csr");
    assert!(status.success(), "openssl intermediate CSR failed");
    let extfile = format!("{prefix}-inter.cnf");
    std::fs::write(
        &extfile,
        "\
[v3_inter]
basicConstraints = critical, CA:TRUE, pathlen:0
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
",
    )
    .expect("write intermediate extfile");
    let status = Command::new("openssl")
        .args([
            "x509",
            "-req",
            "-in",
            &format!("{prefix}-inter.csr"),
            "-CA",
            &format!("{prefix}-root.crt"),
            "-CAkey",
            &format!("{prefix}-root.key"),
            "-CAcreateserial",
            "-out",
            &format!("{prefix}-inter.crt"),
            "-days",
            "36500",
            "-extfile",
            &extfile,
            "-extensions",
            "v3_inter",
        ])
        .status()
        .expect("spawn openssl intermediate sign");
    assert!(status.success(), "openssl intermediate sign failed");

    // Leaf CSR + signed-by-intermediate, SAN=domain (so the SNI check
    // matches).
    let status = Command::new("openssl")
        .args([
            "req",
            "-new",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-nodes",
            "-keyout",
            &format!("{prefix}-leaf.key"),
            "-out",
            &format!("{prefix}-leaf.csr"),
            "-subj",
            &format!("/CN={domain}"),
            "-addext",
            &format!("subjectAltName=DNS:{domain}"),
        ])
        .status()
        .expect("spawn openssl leaf CSR");
    assert!(status.success(), "openssl leaf CSR failed");
    // webpki needs a v3 leaf with `subjectAltName` for hostname
    // matching — CN-only matching was deprecated years ago. The
    // CSR's `-addext` only stamps the request, not the issued
    // cert, so we re-stamp via `-extfile` at sign time.
    let leaf_extfile = format!("{prefix}-leaf.cnf");
    std::fs::write(
        &leaf_extfile,
        format!(
            "\
[v3_leaf]
basicConstraints = CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = DNS:{domain}
subjectKeyIdentifier = hash
"
        ),
    )
    .expect("write leaf extfile");
    let output = Command::new("openssl")
        .args([
            "x509",
            "-req",
            "-in",
            &format!("{prefix}-leaf.csr"),
            "-CA",
            &format!("{prefix}-inter.crt"),
            "-CAkey",
            &format!("{prefix}-inter.key"),
            "-CAcreateserial",
            "-out",
            &format!("{prefix}-leaf.crt"),
            "-days",
            "90",
            "-extfile",
            &leaf_extfile,
            "-extensions",
            "v3_leaf",
        ])
        .output()
        .expect("spawn openssl leaf sign");
    assert!(
        output.status.success(),
        "openssl leaf sign failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Write the blob in the autocert DirCache layout: leaf key, then
    // leaf, then intermediate. The root is intentionally absent —
    // matches what Let's Encrypt returns (root lives in the client
    // trust store, never sent on the wire).
    let key = std::fs::read_to_string(format!("{prefix}-leaf.key")).expect("read leaf key");
    let leaf_pem = std::fs::read_to_string(format!("{prefix}-leaf.crt")).expect("read leaf cert");
    let inter_pem =
        std::fs::read_to_string(format!("{prefix}-inter.crt")).expect("read intermediate");
    let blob_path = cert_dir.join(domain);
    std::fs::write(
        &blob_path,
        format!(
            "{}\n{}\n{}",
            key.trim_end(),
            leaf_pem.trim_end(),
            inter_pem.trim_end(),
        ),
    )
    .expect("write chain blob");

    // DER for the rustls trust store + the byte-level equality check.
    let root_der = Command::new("openssl")
        .args([
            "x509",
            "-in",
            &format!("{prefix}-root.crt"),
            "-outform",
            "DER",
        ])
        .output()
        .expect("openssl root -> DER")
        .stdout;
    let leaf_der = Command::new("openssl")
        .args([
            "x509",
            "-in",
            &format!("{prefix}-leaf.crt"),
            "-outform",
            "DER",
        ])
        .output()
        .expect("openssl leaf -> DER")
        .stdout;
    (leaf_der, root_der)
}

/// Open a `ws://` connection against the proxy's HTTP listener using
/// tokio-tungstenite, with a custom Host header so the proxy routes by
/// domain instead of by DNS-resolved IP.
async fn open_ws_client(
    port: u16,
    public_host: &str,
    path: &str,
) -> (
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    tokio_tungstenite::tungstenite::handshake::client::Response,
) {
    open_ws_client_with_headers(port, public_host, path, &[]).await
}

/// [`open_ws_client`] with extra handshake headers.
///
/// The extra headers ride on the same request as the upgrade — the
/// point of the variant is a request that carries **both** an
/// `Upgrade` and a streaming marker (issue #91).
async fn open_ws_client_with_headers(
    port: u16,
    public_host: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> (
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    tokio_tungstenite::tungstenite::handshake::client::Response,
) {
    try_open_ws_client_with_headers(port, public_host, path, extra_headers)
        .await
        .expect("WS handshake")
}

/// Open a WS connection against the proxy, returning the handshake
/// **error** instead of panicking when the server does not upgrade.
///
/// The tunnel-path exemption covers the WebSocket *upgrade*; a plain
/// request to the same path is ordinary site traffic, so the test
/// needs to observe the non-101 answer.
async fn try_open_ws_client(
    port: u16,
    public_host: &str,
    path: &str,
) -> Result<
    (
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    tokio_tungstenite::tungstenite::Error,
> {
    try_open_ws_client_with_headers(port, public_host, path, &[]).await
}

/// [`try_open_ws_client`] with extra handshake headers.
///
/// The caller gets the tungstenite error, so a failed handshake can be
/// reported with the **actual** status code the proxy answered — the
/// regression signature of issue #91 was a 200 instead of a 101.
async fn try_open_ws_client_with_headers(
    port: u16,
    public_host: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> Result<
    (
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    tokio_tungstenite::tungstenite::Error,
> {
    use tokio_tungstenite::client_async;
    use tokio_tungstenite::tungstenite::handshake::client::Request;
    let url = format!("ws://127.0.0.1:{}{}", port, path);
    let mut req = Request::builder()
        .method("GET")
        .uri(&url)
        .header("Host", public_host)
        .header("Upgrade", "websocket")
        .header("Connection", "Upgrade")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="); // matches RFC 6455 vector
    for (name, value) in extra_headers {
        req = req.header(*name, *value);
    }
    let req = req.body(()).expect("build WS request");
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("tcp connect");
    client_async(req, tcp).await
}

/// Open a `wss://` connection against the proxy's TLS listener. Uses a
/// custom rustls ClientConfig that trusts the per-test self-signed root
/// (so the SNI/cert presented by `pangolin-ngx` validates).
async fn open_wss_client(
    port: u16,
    public_host: &str,
    path: &str,
    client_config: std::sync::Arc<rustls::ClientConfig>,
) -> (
    tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::handshake::client::Response,
) {
    use tokio_tungstenite::client_async;
    use tokio_tungstenite::tungstenite::handshake::client::Request;
    let url = format!("wss://127.0.0.1:{}{}", port, path);
    let req = Request::builder()
        .method("GET")
        .uri(&url)
        .header("Host", public_host)
        .header("Upgrade", "websocket")
        .header("Connection", "Upgrade")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .body(())
        .expect("build WSS request");
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("tcp connect");
    let connector = tokio_rustls::TlsConnector::from(client_config);
    let server_name =
        rustls::pki_types::ServerName::try_from(public_host.to_string()).expect("server name");
    let tls = connector
        .connect(server_name, tcp)
        .await
        .expect("TLS handshake");
    client_async(req, tls).await.expect("WSS handshake")
}

// ---------------------------------------------------------------------------
// Test 1: ws://host/ws → direct HTTP backend (pingora native path)
// ---------------------------------------------------------------------------

/// **Issue #39 + new coverage — public `ws://` reverse-proxy to a direct
/// backend.**
///
/// Before this test, the public `ws://` → direct-backend code path in
/// `AppProxy::request_filter` (line 479-480: "Direct WS: let pingora
/// handle the 101 upgrade") was completely untested — every `real_e2e_*`
/// test in this file drove HTTP requests, never a WebSocket upgrade.
///
/// This test seeds a site with a direct HTTP backend (a `MockWsBackend`),
/// opens a `ws://` connection through the proxy's HTTP listener, and
/// verifies that:
///   1. The handshake succeeds (proxy returns 101, not 502/400).
///   2. The backend saw the upgrade headers (`Upgrade: websocket`,
///      `Sec-WebSocket-Key`, `Sec-WebSocket-Version`).
///   3. The path on the backend side matches the public path byte-exact.
///   4. Text frames flow client → backend → client via the proxy
///      (the proxy's job is to be transparent for direct backends).
#[tokio::test]
async fn real_e2e_proxy_ws_upgrade_to_direct_backend() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let backend = MockWsBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "ws-direct-site", &format!("http://{backend_addr}"));
        seed_domain(&conn, "wsdirect.test", "ws-direct-site");
    })
    .await;

    let (mut ws, response) = open_ws_client(ngx.http_port, "wsdirect.test", "/chat").await;
    assert_eq!(
        response.status().as_u16(),
        101,
        "proxy must answer 101 Switching Protocols for ws://, got {}",
        response.status()
    );

    // Send 2 text frames, expect 2 echoes.
    ws.send(Message::Text("hello-1".into())).await.unwrap();
    ws.send(Message::Text("hello-2".into())).await.unwrap();
    let mut received = Vec::new();
    for _ in 0..2 {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("frame timeout")
            .expect("ws stream end")
            .expect("ws error");
        if let Message::Text(t) = msg {
            received.push(t.to_string());
        }
    }
    received.sort();
    assert_eq!(
        received,
        vec!["hello-1".to_string(), "hello-2".to_string()],
        "backend must echo both frames; got {received:?}"
    );

    // Backend must have seen the upgrade with the right headers.
    let h = backend.handshake().await.expect("backend saw handshake");
    assert_eq!(h.method, "GET");
    assert_eq!(h.path, "/chat", "path preserved byte-exact");
    let header_lookup = |name: &str| -> Option<String> {
        h.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        header_lookup("Upgrade").as_deref(),
        Some("websocket"),
        "backend must see Upgrade: websocket"
    );
    assert!(
        header_lookup("Connection").is_some(),
        "backend must see Connection header"
    );
    assert!(
        header_lookup("Sec-WebSocket-Key").is_some(),
        "backend must see Sec-WebSocket-Key"
    );
    assert_eq!(
        header_lookup("Sec-WebSocket-Version").as_deref(),
        Some("13"),
        "backend must see Sec-WebSocket-Version: 13"
    );

    // Backend should have recorded the 2 text frames.
    let frames_in = backend.frames_in().await;
    let text_count = frames_in
        .iter()
        .filter(|f| matches!(f, RecordedWsFrame::Text(_)))
        .count();
    assert_eq!(
        text_count, 2,
        "backend must have received 2 text frames, got {text_count}"
    );

    ws.close(None).await.ok();
}

// ---------------------------------------------------------------------------
// Test 2: wss://host/ws → direct HTTP backend (TLS termination + pingora)
// ---------------------------------------------------------------------------

/// **Issue #39 + new coverage — public `wss://` reverse-proxy to a direct
/// backend.**
///
/// Same as test 1 but over TLS: the connection lands on the proxy's TLS
/// listener, terminates, and then runs through the same pingora-native
/// 101 path as the `ws://` case. We use `rcgen` to mint a per-test
/// self-signed cert for `wssdirect.test`, drop it in the harness's
/// `cert_dir`, and configure the test WS client with a `rustls::ClientConfig`
/// that trusts exactly that cert.
///
/// On success the test locks in:
///   1. TLS termination at the SNI callback for `wssdirect.test`.
///   2. ALPN allows h1 (so WS over TLS works; see issue #66 / commit
///      `0c35ede` which forces h1 for tun sites — but `wssdirect.test`
///      is a direct site, not tun, so h2 is also fine).
///   3. The 101 handshake + frame echo round-trip through the proxy.
#[tokio::test]
async fn real_e2e_proxy_wss_upgrade_to_direct_backend() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let backend = MockWsBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "wss-direct-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "wssdirect.test", "wss-direct-site");
            // fix/cert_www: seed the cert row so the in-memory
            // CertLinkCache (built at startup) has a link for
            // wssdirect.test. The cert blob lands on disk below.
            seed_cert(&conn, "wssdirect.test");
        }
    })
    .await;

    let cert_der = install_test_cert(&ngx.cert_dir(), "wssdirect.test");
    let client_config = client_config_with_root(cert_der);

    let (mut ws, response) =
        open_wss_client(ngx.tls_port, "wssdirect.test", "/secure", client_config).await;
    assert_eq!(
        response.status().as_u16(),
        101,
        "proxy must answer 101 Switching Protocols for wss://, got {}",
        response.status()
    );

    ws.send(Message::Text("tls-frame".into())).await.unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("frame timeout")
        .expect("ws stream end")
        .expect("ws error");
    let payload = match msg {
        Message::Text(t) => t.to_string(),
        other => panic!("expected text echo, got {other:?}"),
    };
    assert_eq!(payload, "tls-frame");

    let h = backend.handshake().await.expect("backend saw handshake");
    assert_eq!(h.path, "/secure");
    let frames_in = backend.frames_in().await;
    let text_count = frames_in
        .iter()
        .filter(|f| matches!(f, RecordedWsFrame::Text(t) if t == "tls-frame"))
        .count();
    assert_eq!(
        text_count, 1,
        "backend must have received the wss text frame, got frames_in: {frames_in:?}"
    );

    ws.close(None).await.ok();
}

// ---------------------------------------------------------------------------
// Test 3: ws://host/<non-ws_path> → tun → direct HTTP backend (doc I-21)
// ---------------------------------------------------------------------------

/// **Doc invariant I-21 — `real_e2e_tunnel_ws_upgrade_path_preserved`.**
///
/// A public client opens `ws://office.test/chat` (a non-`/tunnel` path)
/// against a site whose backend is `office:http://<mock-backend>`. The
/// request must reach the backend over the yamux relay with the WS
/// upgrade intact: full headers (`Upgrade`, `Connection`,
/// `Sec-WebSocket-Key`, `Sec-WebSocket-Version`) and the path
/// `/chat` byte-exact.
///
/// Pre-fix, `AppProxy::request_filter` would only relay the WS upgrade
/// to the tun when `path == self.app.ws_path` (i.e. `/tunnel`); for any
/// other path the request fell into the tunnel path with
/// `is_upgrade: false`, the tun's `handle_http_request` would replay it
/// as a plain HTTP request, and the backend would reply 400 / 404. This
/// test asserts the post-fix behaviour: the WS upgrade reaches the
/// backend, the path is preserved, frames round-trip.
#[tokio::test]
async fn real_e2e_tunnel_ws_upgrade_path_preserved() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let backend = MockWsBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office", true);
            // The path `/chat` is intentionally NOT equal to the
            // configured ws_path (`/tunnel`) — this is the regression
            // path the new branch in proxy.rs handles.
            seed_site(
                &conn,
                "office-ws-site",
                &format!("office:http://{backend_addr}"),
            );
            seed_domain(&conn, "office.test", "office-ws-site");
        }
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;

    let (mut ws, response) = open_ws_client(ngx.http_port, "office.test", "/chat").await;
    assert_eq!(
        response.status().as_u16(),
        101,
        "tun WS relay must answer 101, got {} (body of failure below)\n\
         ngx log:\n{}\n-- tun log --\n{}",
        response.status(),
        ngx.log_string(),
        _tun.log_string()
    );

    if let Err(e) = ws.send(Message::Text("over-tun".into())).await {
        panic!(
            "ws.send failed: {e}\nngx log:\n{}\n-- tun log --\n{}",
            ngx.log_string(),
            _tun.log_string()
        );
    }
    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("frame timeout")
        .expect("ws stream end")
        .unwrap_or_else(|e| {
            panic!(
                "ws error: {e}\nngx log:\n{}\n-- tun log --\n{}",
                ngx.log_string(),
                _tun.log_string()
            )
        });
    let payload = match msg {
        Message::Text(t) => t.to_string(),
        other => panic!("expected text echo, got {other:?}"),
    };
    assert_eq!(payload, "over-tun", "echoed frame must round-trip");

    let h = backend.handshake().await.expect("backend saw WS upgrade");
    assert_eq!(h.method, "GET");
    assert_eq!(
        h.path, "/chat",
        "path preserved byte-exact through the tun (was the I-21 invariant)"
    );
    let header_lookup = |name: &str| -> Option<String> {
        h.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        header_lookup("Upgrade").as_deref(),
        Some("websocket"),
        "backend must see Upgrade: websocket over the tun"
    );
    assert!(
        header_lookup("Sec-WebSocket-Key").is_some(),
        "Sec-WebSocket-Key must survive the tun relay"
    );
    assert_eq!(
        header_lookup("Sec-WebSocket-Version").as_deref(),
        Some("13"),
        "Sec-WebSocket-Version must survive the tun relay"
    );
    // Passthrough: the Host header should be the public host.
    assert_eq!(
        header_lookup("Host").as_deref(),
        Some("office.test"),
        "Passthrough host_mode must leave Host as the public host"
    );

    ws.close(None).await.ok();
}

// ---------------------------------------------------------------------------
// Test: an upgrade outranks the streaming marker (issue #91)
// ---------------------------------------------------------------------------

/// **Issue #91 — an upgrade outranks the streaming marker (tunnelled
/// backend).**
///
/// A client that sends `Upgrade: websocket` **and**
/// `Accept: text/event-stream` in the same request is doing a
/// WebSocket handshake; the streaming marker must not take the request
/// over. The proxy answers 101 Switching Protocols and the frames
/// flow.
///
/// This is the regression test for the original #91 report, where the
/// streaming byte-pump on the tunnel path answered 200 chunked and the
/// upgrade never completed. That pump is gone since issue #153 (the
/// tunnel became a byte splice) — this test pins the invariant so a
/// future short-circuit cannot bring it back.
///
/// On success the test locks in:
///   1. The proxy answers 101 for the dual-header request.
///   2. The backend saw **both** headers.
///   3. A text frame round-trips through the tunnel.
#[tokio::test]
async fn real_e2e_tunnel_ws_upgrade_survives_event_stream_accept() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let backend = MockWsBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office", true);
            seed_site(
                &conn,
                "office-ws-site",
                &format!("office:http://{backend_addr}"),
            );
            seed_domain(&conn, "office.test", "office-ws-site");
        }
    })
    .await;

    let tun = TunProcess::start(&ngx, "office", "test-token").await;

    // The status code is the point of the test, so a failed handshake
    // has to name it: before issue #153 the proxy answered 200 here.
    let (mut ws, response) = match try_open_ws_client_with_headers(
        ngx.http_port,
        "office.test",
        "/chat",
        &[("Accept", "text/event-stream")],
    )
    .await
    {
        Ok(pair) => pair,
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => panic!(
            "proxy must answer 101 Switching Protocols, got HTTP {}\n\
             ngx log:\n{}\n-- tun log --\n{}",
            resp.status(),
            ngx.log_string(),
            tun.log_string()
        ),
        Err(e) => panic!(
            "WS handshake failed: {e}\nngx log:\n{}\n-- tun log --\n{}",
            ngx.log_string(),
            tun.log_string()
        ),
    };
    assert_eq!(
        response.status().as_u16(),
        101,
        "tun WS relay must answer 101, got {}\nngx log:\n{}\n-- tun log --\n{}",
        response.status(),
        ngx.log_string(),
        tun.log_string()
    );

    // The backend must have seen **both** headers: the request was
    // forwarded as an upgrade that also carries a streaming marker,
    // not rewritten into a plain SSE request.
    let h = backend.handshake().await.expect("backend saw WS upgrade");
    let header_lookup = |name: &str| -> Option<String> {
        h.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        header_lookup("Upgrade").as_deref(),
        Some("websocket"),
        "backend must see Upgrade: websocket over the tun"
    );
    assert_eq!(
        header_lookup("Accept").as_deref(),
        Some("text/event-stream"),
        "backend must see Accept: text/event-stream over the tun"
    );

    // The upgraded connection must still carry frames.
    ws.send(Message::Text("dual-header-over-tun".into()))
        .await
        .unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("frame timeout")
        .expect("ws stream end")
        .unwrap_or_else(|e| {
            panic!(
                "ws error: {e}\nngx log:\n{}\n-- tun log --\n{}",
                ngx.log_string(),
                tun.log_string()
            )
        });
    let payload = match msg {
        Message::Text(t) => t.to_string(),
        other => panic!("expected text echo, got {other:?}"),
    };
    assert_eq!(
        payload, "dual-header-over-tun",
        "echoed frame must round-trip"
    );

    ws.close(None).await.ok();
}

/// **Issue #91 — an upgrade outranks the streaming marker (direct
/// backend).**
///
/// The same invariant as
/// `real_e2e_tunnel_ws_upgrade_survives_event_stream_accept`, on the
/// other kind of backend: a request carrying both `Upgrade: websocket`
/// and `Accept: text/event-stream` is still an upgrade, so the proxy
/// answers 101 and the frames flow.
#[tokio::test]
async fn real_e2e_direct_ws_upgrade_survives_event_stream_accept() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let backend = MockWsBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "ws-direct-site", &format!("http://{backend_addr}"));
        seed_domain(&conn, "wsdirect.test", "ws-direct-site");
    })
    .await;

    let (mut ws, response) = match try_open_ws_client_with_headers(
        ngx.http_port,
        "wsdirect.test",
        "/chat",
        &[("Accept", "text/event-stream")],
    )
    .await
    {
        Ok(pair) => pair,
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => panic!(
            "proxy must answer 101 Switching Protocols, got HTTP {}\nngx log:\n{}",
            resp.status(),
            ngx.log_string()
        ),
        Err(e) => panic!("WS handshake failed: {e}\nngx log:\n{}", ngx.log_string()),
    };
    assert_eq!(
        response.status().as_u16(),
        101,
        "proxy must answer 101 Switching Protocols for the dual-header request, got {}\n\
         ngx log:\n{}",
        response.status(),
        ngx.log_string()
    );

    // The backend must have seen **both** headers.
    let h = backend.handshake().await.expect("backend saw handshake");
    let header_lookup = |name: &str| -> Option<String> {
        h.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        header_lookup("Upgrade").as_deref(),
        Some("websocket"),
        "backend must see Upgrade: websocket"
    );
    assert_eq!(
        header_lookup("Accept").as_deref(),
        Some("text/event-stream"),
        "backend must see Accept: text/event-stream"
    );

    // The upgraded connection must still carry frames.
    ws.send(Message::Text("dual-header-direct".into()))
        .await
        .unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("frame timeout")
        .expect("ws stream end")
        .unwrap_or_else(|e| panic!("ws error: {e}\nngx log:\n{}", ngx.log_string()));
    let payload = match msg {
        Message::Text(t) => t.to_string(),
        other => panic!("expected text echo, got {other:?}"),
    };
    assert_eq!(
        payload, "dual-header-direct",
        "echoed frame must round-trip"
    );

    ws.close(None).await.ok();
}

// ---------------------------------------------------------------------------
// Test: TLS handshake serves the full cert chain (leaf + intermediate)
// ---------------------------------------------------------------------------

/// **Regression test for the "Your connection is not secure" bug.**
///
/// The SNI cert callback (`SniCertCallback::certificate_callback`)
/// must install **every** `-----BEGIN CERTIFICATE-----` block from
/// the on-disk blob onto the SSL handshake — not just the leaf.
/// Without intermediates in the TLS `Certificate` message, browsers
/// (Chrome especially, which has disabled AIA fetching) cannot
/// build the chain and report the site as untrusted even though the
/// leaf itself is valid.
///
/// Test plan:
/// 1. Build a 3-level chain (root → intermediate → leaf) via the
///    system `openssl` CLI.
/// 2. Write the autocert DirCache blob `key + leaf + intermediate`
///    under `cert_dir/{domain}` (root intentionally omitted, matching
///    what Let's Encrypt delivers — the root lives in the client
///    trust store, never on the wire).
/// 3. Start `pangolin-ngx` against a trivial HTTP backend.
/// 4. Connect with `rustls`, putting **only** the test root into the
///    trust store (no intermediate, no leaf). If the handshake
///    succeeds, the server MUST have sent the intermediate as part
///    of the TLS `Certificate` message — otherwise rustls/webpki
///    reports `UnknownIssuer`.
/// 5. Assert the chain the server actually sent has length 2 and
///    that the first cert matches the leaf we wrote byte-for-byte
///    (guards against a flipped leaf/intermediate ordering).
#[tokio::test]
async fn real_e2e_tls_handshake_serves_intermediate_certificate() {
    use rustls::pki_types::CertificateDer;

    let backend = MockBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let domain = "chain-test.example";
    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "chain-test-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, domain, "chain-test-site");
            // The in-memory CertLinkCache is built at startup from the
            // certs table; without the seed the SNI callback wouldn't
            // even know to look at the on-disk blob.
            seed_cert(&conn, domain);
        }
    })
    .await;

    let (leaf_der, root_der) = install_test_cert_chain(&ngx.cert_dir(), domain);

    // rustls ClientConfig trusts ONLY the test root. If the server
    // sends just the leaf (the pre-fix bug), webpki fails with
    // `UnknownIssuer` and the handshake errors out below — exactly
    // what we want a regression here to look like.
    let client_config = client_config_with_root(root_der);
    let connector = tokio_rustls::TlsConnector::from(client_config);
    let server_name =
        rustls::pki_types::ServerName::try_from(domain.to_string()).expect("server name");
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", ngx.tls_port))
        .await
        .expect("tcp connect");
    let tls = connector.connect(server_name, tcp).await.expect(
        "TLS handshake must succeed — chain has leaf + intermediate, \
             so webpki can verify against the trusted root. If this errors \
             with `UnknownIssuer`, the SNI callback dropped the \
             intermediate (see tls.rs `split_blob` / \
             `ssl_add_chain_cert`).",
    );

    // Belt-and-braces: pull the chain the server actually sent and
    // assert its shape. This catches a future bug where the
    // handshake still happens to succeed (e.g. the client cache
    // happens to have the intermediate from another test) but the
    // server isn't actually sending it.
    let peer_certs: &[CertificateDer<'_>] = tls
        .get_ref()
        .1
        .peer_certificates()
        .expect("server sent at least the leaf cert");
    assert_eq!(
        peer_certs.len(),
        2,
        "server must send leaf + intermediate (got {} cert(s))",
        peer_certs.len()
    );
    assert_eq!(
        peer_certs[0].as_ref(),
        leaf_der.as_slice(),
        "first cert the server sent must be the leaf (not the intermediate)"
    );
}

// ---------------------------------------------------------------------------
// Test 4: ws://host/<non-ws_path> → tun + host_mode=Backend (doc I-22)
// ---------------------------------------------------------------------------

/// **Doc invariant I-22 — `real_e2e_tunnel_ws_upgrade_host_mode`.**
///
/// Companion to test 3, with `host_mode = Backend`. The WS upgrade's
/// `Host` header must be rewritten to the backend's authority
/// (`host:port`) before the tun performs the upgrade against the backend.
/// This mirrors `real_e2e_tunnel_host_mode_backend_overrides_host` for
/// the HTTP path.
#[tokio::test]
async fn real_e2e_tunnel_ws_upgrade_host_mode() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let backend = MockWsBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office", true);
            seed_site_with_host_mode(
                &conn,
                "office-ws-hm-site",
                &format!("office:http://{backend_addr}"),
                "backend",
                None,
            );
            seed_domain(&conn, "officehm.test", "office-ws-hm-site");
        }
    })
    .await;

    let _tun = TunProcess::start(&ngx, "office", "test-token").await;

    let (mut ws, response) = open_ws_client(ngx.http_port, "officehm.test", "/chat").await;
    assert_eq!(
        response.status().as_u16(),
        101,
        "tun WS relay + host_mode=Backend must answer 101, got {}\n\
         ngx log:\n{}\n-- tun log --\n{}",
        response.status(),
        ngx.log_string(),
        _tun.log_string()
    );

    ws.send(Message::Text("hm-frame".into())).await.unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("frame timeout")
        .expect("ws stream end")
        .expect("ws error");
    let payload = match msg {
        Message::Text(t) => t.to_string(),
        other => panic!("expected text echo, got {other:?}"),
    };
    assert_eq!(payload, "hm-frame");

    let h = backend.handshake().await.expect("backend saw WS upgrade");
    let host_hdr = h
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Host"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    assert_eq!(
        host_hdr, backend_addr,
        "host_mode=Backend must rewrite the WS Host header to backend authority. \
         got {host_hdr:?}, expected {backend_addr:?}"
    );

    ws.close(None).await.ok();
}

// ---------------------------------------------------------------------------
// Per-site rate limiting + IP rules (issue #117).
// ---------------------------------------------------------------------------

/// Seed the per-site rate-limit policy (the `site_rate_limits` table
/// added by the V9 migration).
fn seed_rate_limit(conn: &Connection, site_name: &str, req_limit: i64, window_secs: i64) {
    seed_rate_limit_with_body(conn, site_name, req_limit, window_secs, None);
}

/// Seed the per-site rate-limit policy with a custom 429 page.
fn seed_rate_limit_with_body(
    conn: &Connection,
    site_name: &str,
    req_limit: i64,
    window_secs: i64,
    custom_429_body: Option<&str>,
) {
    conn.execute(
        "INSERT INTO site_rate_limits (site_name, enabled, req_limit, req_window_secs,
                page_limit, page_window_secs, ip_capacity, throttle_capacity, throttle_secs,
                custom_429_body)
         VALUES (?1, 1, ?2, ?3, 0, 3600, 1024, 1024, 600, ?4)",
        rusqlite::params![site_name, req_limit, window_secs, custom_429_body],
    )
    .expect("insert site_rate_limits");
}

/// Seed the per-site rate-limit policy with a custom 429 **and** 403
/// page.
///
/// The 403 page is the one an escalated client receives (issue #141):
/// the reputation check turns a throttled client's `429` into a `403`
/// that carries the site's own page, exactly like the `403` the
/// gateway produces for a blocked client.
fn seed_rate_limit_with_bodies(
    conn: &Connection,
    site_name: &str,
    req_limit: i64,
    window_secs: i64,
    custom_429_body: Option<&str>,
    custom_403_body: Option<&str>,
) {
    conn.execute(
        "INSERT INTO site_rate_limits (site_name, enabled, req_limit, req_window_secs,
                page_limit, page_window_secs, ip_capacity, throttle_capacity, throttle_secs,
                custom_429_body, custom_403_body)
         VALUES (?1, 1, ?2, ?3, 0, 3600, 1024, 1024, 600, ?4, ?5)",
        rusqlite::params![
            site_name,
            req_limit,
            window_secs,
            custom_429_body,
            custom_403_body
        ],
    )
    .expect("insert site_rate_limits");
}

/// Seed the per-site list of known bots that are **not** exempt from
/// that site's rate limits (the `site_rate_limit_bots` table added by
/// the V11 migration).
fn seed_rate_limit_bots(conn: &Connection, site_name: &str, bot_name: &str) {
    conn.execute(
        "INSERT INTO site_rate_limit_bots (site_name, bot_name) VALUES (?1, ?2)",
        rusqlite::params![site_name, bot_name],
    )
    .expect("insert site_rate_limit_bots");
}

/// Seed a global IP rule (the `ip_rules` table added by V9).
fn seed_ip_rule(conn: &Connection, kind: &str, cidr: &str) {
    conn.execute(
        "INSERT INTO ip_rules (id, scope, kind, cidr, note, created_at)
         VALUES (?1, 'global', ?2, ?3, NULL, ?4)",
        rusqlite::params![
            format!("global|{kind}|{cidr}"),
            kind,
            cidr,
            Utc::now().to_rfc3339()
        ],
    )
    .expect("insert ip_rules");
}

/// Issue a raw HTTP/1.1 GET and return `(status, full response text)`.
///
/// The full text is needed to assert on response headers — the
/// `Retry-After` of a 429 in particular.
async fn raw_get_full(addr: &str, host: &str, path: &str) -> (u16, String) {
    raw_get_full_with_timeout(addr, host, path, Duration::from_secs(5)).await
}

/// The same, with the deadline under the caller's control.
///
/// A request that has to **wait** for the gateway — for the upstream
/// connect timeout, say — needs more than the five seconds the shared
/// helper allows.
async fn raw_get_full_with_timeout(
    addr: &str,
    host: &str,
    path: &str,
    timeout: Duration,
) -> (u16, String) {
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
        .await
        .expect("connect (the caller's timeout)")
        .expect("connect");
    // The harness's user agent, shared: it has to be browser-shaped
    // (the gateway's reputation check treats a non-browser user agent
    // as a bot and escalates a throttled client to 403), and the
    // constant carries the reason.
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nUser-Agent: {}\r\n\r\n",
        crate::harness::DEFAULT_USER_AGENT
    );
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write request");
    let mut buf = Vec::new();
    tokio::time::timeout(timeout, stream.read_to_end(&mut buf))
        .await
        .expect("read response (the caller's timeout)")
        .expect("read response");
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, text)
}

/// Read a header value out of a raw HTTP response.
fn response_header(response: &str, name: &str) -> Option<String> {
    response.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        if k.trim().eq_ignore_ascii_case(name) {
            Some(v.trim().to_string())
        } else {
            None
        }
    })
}

/// A site whose request limit is 2 per minute must serve the first two
/// requests and answer the third with 429 + `Retry-After` — without
/// letting it reach the backend.
#[tokio::test]
async fn real_e2e_rate_limit_rejects_the_third_request_with_429() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "rl-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "rl.test", "rl-site");
        seed_rate_limit(&conn, "rl-site", 2, 60);
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);

    for i in 0..2 {
        let (status, body) = raw_get(&addr, "rl.test", "/").await;
        assert_eq!(
            status,
            200,
            "request {i} must be served, got {status} ({body})\nngx log:\n{}",
            ngx.log_string()
        );
    }

    let (status, text) = raw_get_full(&addr, "rl.test", "/").await;
    assert_eq!(
        status,
        429,
        "the third request must be throttled, got {status}\n{text}\nngx log:\n{}",
        ngx.log_string()
    );

    let retry_after = response_header(&text, "Retry-After").expect("Retry-After header on a 429");
    let secs: u64 = retry_after.parse().expect("numeric Retry-After");
    assert!(
        (1..=60).contains(&secs),
        "Retry-After must be within the counting window, got {secs}"
    );

    let seen = backend.seen().await;
    assert_eq!(
        seen.len(),
        2,
        "the rejected request must never reach the backend, saw {} request(s)",
        seen.len()
    );
}

/// A static asset is counted by neither dimension: a burst of images
/// must leave the request limit intact, and the content requests that
/// follow must still be throttled once they exceed it.
///
/// This is the test that pins the **wiring**: the limiter has to be
/// handed the client's own request target, with the path's extension
/// intact — not the backend's rewritten path, and not the query
/// string alone.
#[tokio::test]
async fn real_e2e_static_assets_are_not_counted_by_the_rate_limit() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "rl-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "rl.test", "rl-site");
        seed_rate_limit(&conn, "rl-site", 2, 60);
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);

    // Three images: the third one would be over the limit of two if
    // the images were counted.
    for i in 0..3 {
        let (status, body) = raw_get(&addr, "rl.test", &format!("/img/{i}.png")).await;
        assert_eq!(
            status,
            200,
            "image {i} must be served, got {status} ({body})\nngx log:\n{}",
            ngx.log_string()
        );
    }

    // The images took none of the two requests the limit allows, so
    // the first two content requests are within it …
    for i in 0..2 {
        let (status, body) = raw_get(&addr, "rl.test", &format!("/page-{i}")).await;
        assert_eq!(
            status,
            200,
            "content request {i} must be served, got {status} ({body})\nngx log:\n{}",
            ngx.log_string()
        );
    }

    // … and the third one is over it.
    let (status, text) = raw_get_full(&addr, "rl.test", "/page-2").await;
    assert_eq!(
        status,
        429,
        "the third content request must be throttled, got {status}\n{text}\nngx log:\n{}",
        ngx.log_string()
    );

    // The images reached the backend: they were served, just not
    // counted.
    let seen = backend.seen().await;
    assert_eq!(
        seen.len(),
        5,
        "the throttled request must never reach the backend, saw {} request(s)",
        seen.len()
    );
}

/// A blacklisted client IP is rejected with 403 — even when the site
/// has no limits at all.
#[tokio::test]
async fn real_e2e_rate_limit_blacklist_returns_403() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "rl-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "rl.test", "rl-site");
        // The e2e client connects over loopback.
        seed_ip_rule(&conn, "blacklist", "127.0.0.0/8");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, text) = raw_get_full(&addr, "rl.test", "/").await;
    assert_eq!(
        status,
        403,
        "a blacklisted client must get 403, got {status}\n{text}\nngx log:\n{}",
        ngx.log_string()
    );
    assert!(
        backend.seen().await.is_empty(),
        "a blocked request must never reach the backend"
    );
    // R14 (issue #122): the 403 is now an HTML page — the site's own
    // when it has one, the built-in default otherwise.
    assert!(
        text.contains("text/html; charset=utf-8"),
        "the 403 must be served as HTML, got:\n{text}"
    );
    assert!(
        text.contains("<h1>Forbidden</h1>"),
        "a site without a custom page must get the built-in default, got:\n{text}"
    );
}

/// A whitelisted client IP is exempt: it is served even while the
/// site's limit is exhausted.
#[tokio::test]
async fn real_e2e_rate_limit_whitelist_is_exempt() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "rl-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "rl.test", "rl-site");
        seed_rate_limit(&conn, "rl-site", 1, 60);
        seed_ip_rule(&conn, "whitelist", "127.0.0.0/8");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    for i in 0..5 {
        let (status, body) = raw_get(&addr, "rl.test", "/").await;
        assert_eq!(
            status, 200,
            "request {i} must be served — the client is whitelisted, got {status} ({body})"
        );
    }
    assert_eq!(backend.seen().await.len(), 5);
}

/// A verified known bot that the site lists is counted against the
/// site's limits (issue #131): the second request is answered 429,
/// while a bot the site does not list stays exempt.
///
/// The request that is served also carries the bot's registry id in
/// `P-Known-Bot` — the value the site's list matches against.
#[tokio::test]
async fn real_e2e_a_listed_known_bot_is_rate_limited() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "rl-bot-site", &format!("http://{addr}"));
            seed_domain(&conn, "rl-bot.test", "rl-bot-site");
            seed_rate_limit(&conn, "rl-bot-site", 1, 60);
            // The site subjects `googlebot` to its limits.
            seed_rate_limit_bots(&conn, "rl-bot-site", "googlebot");
            // The registry the verifier reads lives in the cache root.
            let cache_root = db_path
                .parent()
                .expect("the db lives in the tempdir")
                .join("logs/bots/cache");
            seed_googlebot_registry(&cache_root);
        }
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let ua = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";

    // The first request fits the limit of 1 per window and is served.
    let status = raw_request_with_headers(&addr, "rl-bot.test", "/", &[("User-Agent", ua)]).await;
    assert_eq!(
        status,
        200,
        "the first request must be served, got {status}\nngx log:\n{}",
        ngx.log_string()
    );

    // The served request carries the bot's registry id.
    let seen = backend.seen().await;
    let last = seen.last().expect("the backend saw the request");
    assert_eq!(
        header_value(last, "P-Known-Bot"),
        "googlebot",
        "P-Known-Bot must carry the verified bot's registry id"
    );

    // The second request is over the limit — the bot is counted.
    let status = raw_request_with_headers(&addr, "rl-bot.test", "/", &[("User-Agent", ua)]).await;
    assert_eq!(
        status,
        429,
        "the second request of a listed bot must be throttled, got {status}\nngx log:\n{}",
        ngx.log_string()
    );
    assert_eq!(
        backend.seen().await.len(),
        1,
        "the throttled request must never reach the backend"
    );
}

/// A verified known bot the site does **not** list stays exempt — the
/// exemption is per site, not global (issue #131).
#[tokio::test]
async fn real_e2e_an_unlisted_known_bot_stays_exempt() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "rl-bot-site", &format!("http://{addr}"));
            seed_domain(&conn, "rl-bot.test", "rl-bot-site");
            seed_rate_limit(&conn, "rl-bot-site", 1, 60);
            // The site subjects some *other* bot to its limits.
            seed_rate_limit_bots(&conn, "rl-bot-site", "gptbot");
            let cache_root = db_path
                .parent()
                .expect("the db lives in the tempdir")
                .join("logs/bots/cache");
            seed_googlebot_registry(&cache_root);
        }
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let ua = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
    for i in 0..5 {
        let status =
            raw_request_with_headers(&addr, "rl-bot.test", "/", &[("User-Agent", ua)]).await;
        assert_eq!(
            status,
            200,
            "request {i} must be served — the bot is not listed, got {status}\nngx log:\n{}",
            ngx.log_string()
        );
    }
    assert_eq!(backend.seen().await.len(), 5);
}

/// A throttled client whose user agent declares itself a bot is
/// escalated from `429` to `403` (issue #141).
///
/// The reputation check is on by default, so the gateway asks the
/// library about the client on the throttle path. The **user agent**
/// is the signal that fires here: the address is a loopback address,
/// which the library never assesses (it has no public reputation),
/// but a user agent that declares itself an automation tool is
/// enough to escalate.
///
/// The escalated answer carries the site's own `403` page — the same
/// page the gateway serves for a blocked client — and no
/// `Retry-After`: a rejected client is not expected to become
/// acceptable by waiting.
#[tokio::test]
async fn real_e2e_rate_limit_escalates_a_bot_user_agent_to_403() {
    let backend = InspectingBackend::start().await;
    let custom_403 = "<!DOCTYPE html><html><body><h1 id=\"custom403\">Blocked</h1></body></html>";

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        // The check is off in the e2e by default — this test is the
        // one that turns it on.
        crate::harness::enable_badbots(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "rl-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "rl.test", "rl-site");
        seed_rate_limit_with_bodies(&conn, "rl-site", 1, 60, None, Some(custom_403));
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    // The first request is within the limit.
    let (status, _) = raw_get(&addr, "rl.test", "/").await;
    assert_eq!(status, 200, "the first request must be served");

    // The second one is over the limit, and the client announces
    // itself as an automation tool.
    let (status, text) =
        crate::harness::raw_request_with_user_agent(&addr, "rl.test", "GET", "/", &[], "curl/8.0")
            .await;
    assert_eq!(
        status,
        403,
        "a throttled bot must be escalated to 403, got {status}\n{text}\nngx log:\n{}",
        ngx.log_string()
    );
    assert!(
        text.contains("custom403"),
        "the escalated answer must carry the site's own 403 page: {text}"
    );
    assert!(
        response_header(&text, "Retry-After").is_none(),
        "a 403 carries no Retry-After: {text}"
    );

    // The rejected request never reached the backend.
    assert_eq!(
        backend.seen().await.len(),
        1,
        "the escalated request must never reach the backend"
    );
}

/// A throttled request is answered with the built-in default 429
/// page — a self-contained HTML document.
#[tokio::test]
async fn real_e2e_rate_limit_serves_the_default_429_page() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "rl-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "rl.test", "rl-site");
        seed_rate_limit(&conn, "rl-site", 1, 60);
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, _) = raw_get(&addr, "rl.test", "/").await;
    assert_eq!(status, 200);

    let (status, text) = raw_get_full(&addr, "rl.test", "/").await;
    assert_eq!(status, 429, "{text}");
    assert!(
        text.contains("Content-Type: text/html"),
        "the default page must be served as HTML: {text}"
    );
    assert!(
        text.contains("<!DOCTYPE html>"),
        "the default page must be a full HTML document: {text}"
    );
    assert!(
        text.contains("Too Many Requests"),
        "the default page must name the status: {text}"
    );
}

/// A site can serve its own 429 page — the operator writes the raw
/// HTML in the admin UI and it is sent verbatim.
#[tokio::test]
async fn real_e2e_rate_limit_serves_the_custom_429_page() {
    let backend = InspectingBackend::start().await;
    let custom = "<!DOCTYPE html><html><body><h1 id=\"custom\">Slow down</h1></body></html>";

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "rl-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "rl.test", "rl-site");
        seed_rate_limit_with_body(&conn, "rl-site", 1, 60, Some(custom));
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, _) = raw_get(&addr, "rl.test", "/").await;
    assert_eq!(status, 200);

    let (status, text) = raw_get_full(&addr, "rl.test", "/").await;
    assert_eq!(status, 429, "{text}");
    assert!(
        text.contains("Content-Type: text/html"),
        "the custom page must be served as HTML: {text}"
    );
    assert!(
        text.contains(r#"id="custom""#),
        "the custom page must be served verbatim: {text}"
    );
    // The status line itself says "429 Too Many Requests" — the body
    // must be the custom page only, not the built-in default.
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
    assert_eq!(body, custom, "the custom page must be served verbatim");
}

/// The ACME HTTP-01 challenge is answered **before** the site is
/// resolved, so it is never rate limited — a validation request must
/// succeed even while the site's limit is exhausted (issue #117,
/// R15).
#[tokio::test]
async fn real_e2e_acme_http01_challenge_is_not_rate_limited() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start(|db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "acme-site", &format!("http://{}", backend.addr()));
        seed_domain(&conn, "acme.test", "acme-site");
        seed_rate_limit(&conn, "acme-site", 1, 60);
    })
    .await;

    // Exhaust the site's limit with an ordinary request.
    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, _) = raw_get(&addr, "acme.test", "/").await;
    assert_eq!(status, 200, "the first request must be served");
    let (status, _) = raw_get(&addr, "acme.test", "/").await;
    assert_eq!(status, 429, "the limit must be exhausted");

    // Plant the challenge file like the ACME client does.
    let cert_dir = ngx.cert_dir();
    let ch_dir = cert_dir.join(".well-known").join("acme-challenge");
    std::fs::create_dir_all(&ch_dir).expect("mkdir .well-known/acme-challenge");
    let token = "rate-limited-token-abc123";
    let key_auth = format!("{}.thumbprint-def456", token);
    std::fs::write(ch_dir.join(token), &key_auth).expect("write challenge file");

    // The challenge must still be served.
    let path = format!("/.well-known/acme-challenge/{}", token);
    let (status, body) = raw_get(&addr, "acme.test", &path).await;
    assert_eq!(
        status,
        200,
        "the ACME challenge must not be rate limited, got {status}. \
         body={body:?}. ngx log:\n{}",
        ngx.log_string()
    );
    assert_eq!(
        body,
        key_auth,
        "the challenge body must be served verbatim. ngx log:\n{}",
        ngx.log_string()
    );
}

// ---------------------------------------------------------------------------
// Origin guard + custom 403 page e2e tests (issue #122).
//
// The guard compares the **TCP peer** against the site's effective
// allowlist. Over loopback the peer is always 127.0.0.1, so the two
// cases are:
//   - the allowlist contains 127.0.0.0/8 → the request is forwarded,
//   - it does not → the request is answered 403 and never reaches
//     the backend.
// ---------------------------------------------------------------------------

/// Seed the per-site provider configuration of a site.
fn seed_site_provider(conn: &Connection, site_name: &str, provider: &str, guard: Option<bool>) {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT OR REPLACE INTO site_providers (
            site_name, provider, client_ip_header, country_header,
            region_header, origin_guard_enabled, updated_at)
         VALUES (?1, ?2, NULL, NULL, NULL, ?3, ?4)",
        rusqlite::params![site_name, provider, guard.map(|g| g as i64), now],
    )
    .expect("insert site_providers");
}

/// Seed the manual allow ranges of a site.
fn seed_site_origin_allow(conn: &Connection, site_name: &str, cidrs: &[&str]) {
    for cidr in cidrs {
        conn.execute(
            "INSERT OR IGNORE INTO site_origin_allow (site_name, cidr) VALUES (?1, ?2)",
            rusqlite::params![site_name, cidr],
        )
        .expect("insert site_origin_allow");
    }
}

/// A peer outside the site's allowlist is rejected with 403 and the
/// request never reaches the backend.
#[tokio::test]
async fn real_e2e_origin_guard_rejects_a_peer_outside_the_allowlist() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let backend_addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "guard-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "guard.test", "guard-site");
            // The guard is on; the allowlist holds a range the
            // loopback peer is not part of.
            seed_site_provider(&conn, "guard-site", "cloudflare", Some(true));
            seed_site_origin_allow(&conn, "guard-site", &["203.0.113.0/24"]);
        }
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, text) = raw_get_full(&addr, "guard.test", "/").await;
    assert_eq!(
        status,
        403,
        "a peer outside the allowlist must get 403, got {status}\n{text}\nngx log:\n{}",
        ngx.log_string()
    );
    assert!(
        backend.seen().await.is_empty(),
        "a rejected request must never reach the backend"
    );
}

/// A peer inside the site's allowlist is forwarded unchanged.
#[tokio::test]
async fn real_e2e_origin_guard_forwards_a_peer_inside_the_allowlist() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let backend_addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "guard-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "guard.test", "guard-site");
            seed_site_provider(&conn, "guard-site", "cloudflare", Some(true));
            // The e2e client connects over loopback.
            seed_site_origin_allow(&conn, "guard-site", &["127.0.0.0/8"]);
        }
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, text) = raw_get_full(&addr, "guard.test", "/").await;
    assert_eq!(
        status,
        200,
        "a peer inside the allowlist must be forwarded, got {status}\n{text}\nngx log:\n{}",
        ngx.log_string()
    );
    assert_eq!(
        backend.seen().await.len(),
        1,
        "the request must reach the backend"
    );
}

/// The guard compares the **peer**, never the resolved visitor IP: a
/// forged `CF-Connecting-IP` header does not widen the allowlist.
#[tokio::test]
async fn real_e2e_origin_guard_ignores_a_forged_cf_connecting_ip() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let backend_addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "guard-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "guard.test", "guard-site");
            seed_site_provider(&conn, "guard-site", "cloudflare", Some(true));
            seed_site_origin_allow(&conn, "guard-site", &["203.0.113.0/24"]);
        }
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let status = raw_request_with_headers(
        &addr,
        "guard.test",
        "/",
        &[("CF-Connecting-IP", "203.0.113.7")],
    )
    .await;
    assert_eq!(
        status,
        403,
        "a forged CF-Connecting-IP must not bypass the guard, got {status}\nngx log:\n{}",
        ngx.log_string()
    );
    assert!(
        backend.seen().await.is_empty(),
        "a rejected request must never reach the backend"
    );
}

/// The ACME HTTP-01 challenge is exempt from the guard: it is
/// answered normally even though the peer is outside the allowlist.
///
/// The tunnel's control channel needs no exemption — it lives on the
/// tunnel listener (`tunnel.addr`), not on the proxy port, so it never
/// reaches the proxy. A WebSocket upgrade to `/tunnel` on the **proxy**
/// port is ordinary site traffic and stays guarded, like any other
/// request from an outside peer.
#[tokio::test]
async fn real_e2e_origin_guard_exempts_the_acme_challenge() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let backend_addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "guard-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "guard.test", "guard-site");
            seed_site_provider(&conn, "guard-site", "cloudflare", Some(true));
            seed_site_origin_allow(&conn, "guard-site", &["203.0.113.0/24"]);
        }
    })
    .await;

    // The ACME challenge file lives under the proxy's cert_dir.
    let token = "guardtesttoken";
    let key_auth = format!("{}.thumbprint-def456", token);
    let ch_dir = ngx.cert_dir.join(".well-known").join("acme-challenge");
    std::fs::create_dir_all(&ch_dir).expect("mkdir .well-known/acme-challenge");
    std::fs::write(ch_dir.join(token), &key_auth).expect("write challenge file");

    let addr = format!("127.0.0.1:{}", ngx.http_port);

    // The ACME challenge is answered normally.
    let path = format!("/.well-known/acme-challenge/{}", token);
    let (status, body) = raw_get(&addr, "guard.test", &path).await;
    assert_eq!(
        status,
        200,
        "the ACME challenge must be exempt from the guard, got {status}\nngx log:\n{}",
        ngx.log_string()
    );
    assert_eq!(body, key_auth);

    // A WebSocket **upgrade** to the tunnel path on the proxy port is
    // ordinary site traffic: the control channel lives on the tunnel
    // listener, so there is nothing to exempt here.
    let handshake = try_open_ws_client(ngx.http_port, "guard.test", "/tunnel").await;
    let status = match &handshake {
        Ok((_ws, resp)) => resp.status().as_u16(),
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => resp.status().as_u16(),
        Err(e) => panic!("unexpected handshake error: {e}"),
    };
    assert_eq!(
        status,
        403,
        "a ws upgrade to the tunnel path on the proxy port must be guarded, got {status}\nngx log:\n{}",
        ngx.log_string()
    );

    // A **plain** request to the same path is guarded too.
    let (status, _) = raw_get_full(&addr, "guard.test", "/tunnel").await;
    assert_eq!(
        status,
        403,
        "a plain request to the tunnel path must still be guarded, got {status}\nngx log:\n{}",
        ngx.log_string()
    );

    // An ordinary request from the same peer is still rejected.
    let (status, _) = raw_get_full(&addr, "guard.test", "/").await;
    assert_eq!(
        status,
        403,
        "an ordinary request must still be rejected, got {status}\nngx log:\n{}",
        ngx.log_string()
    );
}

/// The gateway's own 403 carries the site's custom page.
#[tokio::test]
async fn real_e2e_blacklisted_client_gets_the_site_custom_403_page() {
    let backend = InspectingBackend::start().await;

    let ngx = NgxProcess::start({
        let backend_addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "rl-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "rl.test", "rl-site");
            // The e2e client connects over loopback.
            seed_ip_rule(&conn, "blacklist", "127.0.0.0/8");
            // The site's own 403 page.
            conn.execute(
                "INSERT OR REPLACE INTO site_rate_limits (
                    site_name, enabled, req_limit, req_window_secs,
                    page_limit, page_window_secs, ip_capacity,
                    throttle_capacity, throttle_secs, custom_429_body,
                    custom_403_body, updated_at)
                 VALUES ('rl-site', 0, 0, 60, 0, 3600, 1024, 1024, 600,
                         NULL, '<h1>Site says no</h1>', ?1)",
                rusqlite::params![Utc::now().to_rfc3339()],
            )
            .expect("insert site_rate_limits");
        }
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, text) = raw_get_full(&addr, "rl.test", "/").await;
    assert_eq!(
        status,
        403,
        "a blacklisted client must get 403, got {status}\n{text}\nngx log:\n{}",
        ngx.log_string()
    );
    assert!(
        text.contains("text/html; charset=utf-8"),
        "the 403 must be served as HTML, got:\n{text}"
    );
    assert!(
        text.contains("<h1>Site says no</h1>"),
        "the 403 must carry the site's own page, got:\n{text}"
    );
    assert!(
        backend.seen().await.is_empty(),
        "a blocked request must never reach the backend"
    );
}

/// A 403 produced by the upstream backend is passed through unchanged
/// — the site's page is the gateway's answer to its own policy, not a
/// rewrite of the backend's.
#[tokio::test]
async fn real_e2e_upstream_403_body_reaches_the_client_untouched() {
    let backend =
        InspectingBackend::start_with(403, "text/plain; charset=utf-8", b"upstream says no").await;

    let ngx = NgxProcess::start({
        let backend_addr = backend.addr().to_string();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "up-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "up.test", "up-site");
            // The site has its own 403 page — it must NOT replace the
            // upstream's answer.
            conn.execute(
                "INSERT OR REPLACE INTO site_rate_limits (
                    site_name, enabled, req_limit, req_window_secs,
                    page_limit, page_window_secs, ip_capacity,
                    throttle_capacity, throttle_secs, custom_429_body,
                    custom_403_body, updated_at)
                 VALUES ('up-site', 0, 0, 60, 0, 3600, 1024, 1024, 600,
                         NULL, '<h1>Site says no</h1>', ?1)",
                rusqlite::params![Utc::now().to_rfc3339()],
            )
            .expect("insert site_rate_limits");
        }
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);
    let (status, text) = raw_get_full(&addr, "up.test", "/").await;
    assert_eq!(
        status,
        403,
        "got {status}\n{text}\nngx log:\n{}",
        ngx.log_string()
    );
    assert!(
        text.contains("upstream says no"),
        "the upstream body must reach the client untouched, got:\n{text}"
    );
    assert!(
        !text.contains("Site says no"),
        "the site's page must not replace the upstream's answer, got:\n{text}"
    );
}

// ---------------------------------------------------------------------------
// A backend that never answers (issue #325).
// ---------------------------------------------------------------------------

/// A loopback listener whose accept queue is full.
///
/// Every connection to it stays in the TCP handshake: the kernel drops
/// the SYNs that arrive after the queue is full, so the connection is
/// never established. That is the state a **blackholed** backend
/// leaves a client in — the packets go nowhere, and the connect waits
/// for the kernel's own retry schedule.
///
/// The listener is never accepted on: the queue stays full for the
/// life of the test.
///
/// **The kernel's sysctls decide whether this works.** The default
/// `net.ipv4.tcp_syncookies=1` and
/// `net.ipv4.tcp_abort_on_overflow=0` drop the SYN and keep the
/// connection hanging — which is what the fixture needs. A host with
/// `tcp_abort_on_overflow=1` answers with an RST instead: the
/// fixture's fill loop then ends on the failed connect, the gateway's
/// own connection is refused, and the test fails on its **timing**
/// assertion (the request ends too early) rather than hanging.
struct BlackholeBackend {
    addr: SocketAddr,
    /// The listener itself — held so the socket stays open for the
    /// life of the test. Nothing is ever accepted on it.
    _socket: Socket,
    /// The connections that fill the accept queue.
    ///
    /// They have to stay **open**: a closed one frees its slot, the
    /// queue takes the next SYN, and the gateway's connection would
    /// be established instead of hanging.
    _fill: Vec<TcpStream>,
}

impl BlackholeBackend {
    /// Start the listener and fill its accept queue.
    async fn start() -> Self {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))
            .expect("create the blackhole socket");
        socket
            .set_reuse_address(true)
            .expect("set SO_REUSEADDR on the blackhole socket");
        socket
            .bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())
            .expect("bind the blackhole listener");
        // A backlog of one: the accept queue fills after a couple of
        // connections.
        socket.listen(1).expect("listen on the blackhole socket");
        let addr = socket
            .local_addr()
            .expect("the blackhole address")
            .as_socket()
            .expect("the blackhole address is an IP address");

        // Fill the queue. The attempt that does **not** complete is
        // the one that says the queue is full: from then on the
        // kernel drops the SYN and the connection hangs.
        //
        // A connect that *fails* says the same thing on a host with
        // `net.ipv4.tcp_abort_on_overflow=1` (the overflow becomes an
        // immediate RST), so it ends the loop as well — the gateway's
        // own connection then fails fast instead of hanging, and the
        // test's timing assertion catches it.
        let mut fill = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(1), TcpStream::connect(addr)).await {
                Ok(Ok(stream)) => fill.push(stream),
                Ok(Err(_)) => break,
                Err(_) => break,
            }
            assert!(fill.len() < 16, "the blackhole accept queue never filled");
        }
        assert!(
            !fill.is_empty(),
            "the blackhole accept queue holds the connections that fill it"
        );
        // The queue has to be **full**, not merely filling: a probe
        // that completes now would mean the gateway's connection would
        // be established too, and the request would never reach the
        // connect timeout. The probe hangs while the queue is full.
        assert!(
            tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr))
                .await
                .is_err(),
            "the blackhole accept queue is not full — the gateway's \
             connection would be established instead of hanging"
        );

        Self {
            addr,
            _socket: socket,
            _fill: fill,
        }
    }

    /// The backend URL a site is seeded with.
    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

/// A backend that never answers ends the request in a 502.
///
/// The upstream peers carried **no** timeout before issue #325, so a
/// request to a blackholed backend hung until the kernel gave up on
/// the SYN — about two minutes — and the client waited with it. The
/// connect timeout ends the request in five seconds, and the client
/// gets the 502 a gateway owes a client whose backend is unreachable.
#[tokio::test]
async fn real_e2e_blackholed_backend_times_out_with_502() {
    let backend = BlackholeBackend::start().await;
    let backend_url = backend.url();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "blackhole-site", &backend_url);
        seed_domain(&conn, "blackhole.test", "blackhole-site");
    })
    .await;

    let addr = format!("127.0.0.1:{}", ngx.http_port);

    let started = Instant::now();
    let (status, text) =
        raw_get_full_with_timeout(&addr, "blackhole.test", "/", Duration::from_secs(30)).await;
    let elapsed = started.elapsed();
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();

    assert_eq!(
        status,
        502,
        "a backend that never answers is a 502, got {status}\n{body}\nngx log:\n{}",
        ngx.log_string()
    );
    // The connect timeout is five seconds. The lower bound is well
    // below it (the timer may fire a little early) and the upper
    // bound is well above it (a loaded machine may be late).
    assert!(
        elapsed >= Duration::from_secs(4),
        "the request has to wait for the connect timeout, it took {elapsed:?}\nngx log:\n{}",
        ngx.log_string()
    );
    assert!(
        elapsed < Duration::from_secs(20),
        "the request has to end at the connect timeout, it took {elapsed:?}\nngx log:\n{}",
        ngx.log_string()
    );
}

/// The startup log names the process model the gateway runs with.
///
/// The line is the only place the effective values are visible: an
/// operator who wonders why the gateway uses four threads has to be
/// able to see the answer — and the folding of the keepalive pool
/// (the configured value is a **per-thread** share) with it.
#[tokio::test]
async fn real_e2e_the_startup_log_names_the_worker_threads() {
    let ngx = NgxProcess::start_with_config(
        |db_path| {
            init_pangolin_db(db_path);
        },
        "workers: 2\n",
    )
    .await;

    let log = ngx.log_string();
    assert!(
        log.contains("workers=2"),
        "the startup log has to name the worker count:\n{log}"
    );
    assert!(
        log.contains("listener_tasks_per_fd=2"),
        "the startup log has to name the accept tasks:\n{log}"
    );
    assert!(
        log.contains("upstream_keepalive_pool=512"),
        "the startup log has to name the global pool:\n{log}"
    );
    assert!(
        log.contains("256 per thread"),
        "the startup log has to name the per-thread share:\n{log}"
    );
}
