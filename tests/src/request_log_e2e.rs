//! The request path does not write a log line per request
//! (issue #327).
//!
//! ## What we exercise
//!
//! A real `pangolin-ngx`, started with `RUST_LOG=debug` so every
//! captured line carries a `[LEVEL]` marker. The three tests pin the
//! three shapes of the change:
//!
//! 1. **A tun request writes no `info` line.** The default level is
//!    `info`, so the line the gateway used to write was one line per
//!    request on the busiest path. The same facts are in the tun log
//!    and in the access log.
//! 2. **An empty origin-guard allowlist warns once.** The condition
//!    is a static configuration error — the admin UI's provider page
//!    says the same thing — so the warning belongs to the routing
//!    revision, not to the request.
//! 3. **A refused `file://` backend warns once.** That refusal has
//!    **no** side channel of its own, so its level stays `warn`; only
//!    the repetition is throttled.
//!
//! Prerequisite: `make build` (the tests spawn `pangolin-ngx` from
//! `target/release/` or `bin/`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use pangolin_core::db;
use pangolin_core::provider::{ProviderKey, SiteProviderOverride};
use pangolin_core::types::{Domain, HostMode, Site};
use rusqlite::Connection;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;

use crate::harness::{
    NgxProcess, init_pangolin_db, raw_request, raw_request_with_headers, wait_for_log,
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

/// Insert a tun row with a known token. The tun is **offline**: the
/// tests below never need a live tunnel.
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

/// Give a site its own provider configuration.
fn seed_site_provider(conn: &Connection, site_name: &str, over: &SiteProviderOverride) {
    db::upsert_site_provider(conn, site_name, over).expect("insert site provider");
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
// Log helpers
// ─────────────────────────────────────────────────────────────────

/// The number of captured log lines that contain `needle`.
fn count_lines(log: &Arc<Mutex<Vec<u8>>>, needle: &str) -> usize {
    String::from_utf8_lossy(&log.lock().unwrap())
        .lines()
        .filter(|line| line.contains(needle))
        .count()
}

/// The number of lines that contain `needle`, once the captured log
/// has settled.
///
/// The log is captured **asynchronously** — a detached task drains the
/// process's pipes — so a count taken the moment the line appears can
/// miss the lines that are still in flight. The count is therefore
/// sampled twice, with a pause between the samples: a count that
/// grows between the two samples was not the final one.
async fn settled_count(log: &Arc<Mutex<Vec<u8>>>, needle: &str) -> usize {
    assert!(
        wait_for_log(log, needle, Duration::from_secs(10)).await,
        "the log never carried {needle:?}\nlog:\n{}",
        String::from_utf8_lossy(&log.lock().unwrap())
    );
    let first = count_lines(log, needle);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let second = count_lines(log, needle);
    assert_eq!(
        first, second,
        "the number of {needle:?} lines is still growing ({first} → {second}); \
         the captured log was not drained"
    );
    second
}

// ─────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────

/// real_e2e_a_tunnel_request_writes_no_info_line — the tunnel path
/// writes no `info` line.
///
/// The default level is `info`, so the line the gateway used to write
/// was one line per tun request: a `write(2)` and a global lock on
/// the busiest path in the gateway. The same facts are in the tun log
/// and in the access log, so the line belongs at `debug`.
#[tokio::test]
async fn real_e2e_a_tunnel_request_writes_no_info_line() {
    let ngx = NgxProcess::start({
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_tun(&conn, "office");
            // A backend nobody listens on — and no tun either, so the
            // request never gets that far. The line the test is about
            // is written **before** the upstream connection, so the
            // tunnel path is entered all the same.
            seed_site(&conn, "tun-site", "office:http://127.0.0.1:1");
            seed_domain(&conn, "tun.test", "tun-site");
        }
    })
    .await;

    let http_addr = format!("127.0.0.1:{}", ngx.http_port);

    for i in 0..20 {
        let (status, _) =
            raw_request(&http_addr, "tun.test", "GET", &format!("/tun-{i}"), b"").await;
        assert!(
            (500..600).contains(&status),
            "an offline tun must answer 5xx, got {status}\nngx log:\n{}",
            ngx.log_string()
        );
    }

    // One more request, so that the captured log is drained **past**
    // the requests above: the marker is written at the very start of
    // the request filter, and the previous request had already been
    // answered by then.
    let (status, _) = raw_request(&http_addr, "tun.test", "GET", "/drain", b"").await;
    assert!(
        (500..600).contains(&status),
        "an offline tun must answer 5xx, got {status}"
    );
    assert!(
        wait_for_log(
            &ngx.log,
            "PROXY: request_filter path=/drain ",
            Duration::from_secs(10)
        )
        .await,
        "the drain request never reached the request filter\nngx log:\n{}",
        ngx.log_string()
    );

    let captured = ngx.log_string();
    let offenders: Vec<&str> = captured
        .lines()
        .filter(|line| line.contains("[INFO]") && line.contains("Tunnel:"))
        .collect();
    assert!(
        offenders.is_empty(),
        "a tun request must not write an info line: {offenders:?}"
    );
}

/// real_e2e_the_empty_origin_guard_allowlist_warns_once — the
/// warning about an empty allowlist is written once.
///
/// The guard fails open on an empty allowlist, and the operator has
/// to know that the guard is not protecting anything — the provider's
/// status page in the admin UI says the same thing. The condition is
/// a static configuration error, so the line belongs to the routing
/// revision rather than to the request.
#[tokio::test]
async fn real_e2e_the_empty_origin_guard_allowlist_warns_once() {
    let backend = MockHttpBackend::start().await;
    let backend_addr = backend.addr().to_string();
    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "guard-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "guard.test", "guard-site");
            // `custom_lb` publishes no range list, so the site's
            // effective allowlist is empty — and it stays empty:
            // nothing fetches a list for a provider that has none.
            // (`cloudflare` would fetch one over the network, and the
            // allowlist would stop being empty.)
            seed_site_provider(
                &conn,
                "guard-site",
                &SiteProviderOverride {
                    provider: Some(ProviderKey::CustomLb),
                    origin_guard_enabled: Some(true),
                    ..Default::default()
                },
            );
        }
    })
    .await;

    let http_addr = format!("127.0.0.1:{}", ngx.http_port);

    for i in 0..20 {
        let (status, _) =
            raw_request(&http_addr, "guard.test", "GET", &format!("/guard-{i}"), b"").await;
        assert_eq!(
            status,
            200,
            "the guard fails open, so the request must reach the backend\nngx log:\n{}",
            ngx.log_string()
        );
    }

    let warnings = settled_count(&ngx.log, "has an empty allowlist").await;
    assert_eq!(
        warnings,
        1,
        "the empty allowlist must be reported once, not once per request\nngx log:\n{}",
        ngx.log_string()
    );
}

/// real_e2e_a_refused_file_backend_warns_once — the refusal of a
/// `file://` backend is reported once.
///
/// The refusal has **no** side channel of its own: it writes neither
/// an access-log row nor a tun-log row, so the log line is the only
/// trace of it and its level stays `warn`. Only the repetition is
/// throttled.
#[tokio::test]
async fn real_e2e_a_refused_file_backend_warns_once() {
    let ngx = NgxProcess::start({
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            // The doc root does not have to hold anything: the
            // refusal happens before the file is looked up.
            let doc_root = db_path.parent().expect("the tempdir").join("www");
            std::fs::create_dir_all(&doc_root).expect("mkdir doc root");
            seed_site(
                &conn,
                "file-site",
                &format!("file://{}", doc_root.display()),
            );
            seed_domain(&conn, "file.test", "file-site");
        }
    })
    .await;

    let http_addr = format!("127.0.0.1:{}", ngx.http_port);

    for i in 0..20 {
        // `Accept: text/event-stream` is the streaming marker, so the
        // request takes the SSE branch — the one refusal that has no
        // side channel of its own.
        let (status, _) = raw_request_with_headers(
            &http_addr,
            "file.test",
            "GET",
            &format!("/file-{i}"),
            b"",
            &[("Accept", "text/event-stream")],
        )
        .await;
        assert_eq!(
            status,
            415,
            "a streaming request for a file:// backend must be refused\nngx log:\n{}",
            ngx.log_string()
        );
    }

    let warnings = settled_count(&ngx.log, "refused on file:// backend").await;
    assert_eq!(
        warnings,
        1,
        "the refusal must be reported once, not once per request\nngx log:\n{}",
        ngx.log_string()
    );
}
