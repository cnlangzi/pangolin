//! E2E tests for HTTP/3 on the public edge (issue #377).
//!
//! The gateway terminates HTTP/3 itself and hands the request back to
//! pingora through its public custom-session seam, so an h3 request
//! has to come out of the **same** forwarding path as an h1 one: the
//! same status code, the same gateway headers, the same body.
//!
//! The client is an in-process h3 client (`h3` + `h3-quinn` + quinn),
//! because `curl --http3` is not available everywhere and the test
//! has to assert on the negotiated protocol and on the exact bytes.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Buf;
use chrono::Utc;
use rusqlite::Connection;
use rustls::pki_types::CertificateDer;

use crate::harness::{
    InspectingBackend, NgxProcess, TunProcess, init_pangolin_db, raw_request_raw,
};

/// Insert a site row.
fn seed_site(conn: &Connection, name: &str, backend: &str) {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO sites (name, backend, enabled, host_mode, host_custom, created_at, updated_at) \
         VALUES (?1, ?2, 1, 'passthrough', NULL, ?3, ?3)",
        rusqlite::params![name, backend, now],
    )
    .expect("insert site");
}

/// Insert a domain row.
fn seed_domain(conn: &Connection, domain: &str, site_name: &str) {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO domains (domain, site_name, enabled, created_at) VALUES (?1, ?2, 1, ?3)",
        rusqlite::params![domain, site_name, now],
    )
    .expect("insert domain");
}

/// Insert a `certs` row so the SNI callback has a link for the
/// domain.
fn seed_cert(conn: &Connection, domain: &str) {
    let now = Utc::now().to_rfc3339();
    let sans_json = serde_json::to_string(&vec![domain.to_string()]).expect("serialize sans");
    conn.execute(
        "INSERT INTO certs (domain, cert_file, key_file, created_at, sans, source, status)
         VALUES (?1, '/dev/null', '/dev/null', ?2, ?3, 'manual', 'issued')",
        rusqlite::params![domain, now, sans_json],
    )
    .expect("insert cert");
}

/// Insert the per-site provider override — the front CDN the site
/// sits behind.
fn seed_site_provider(conn: &Connection, site_name: &str, provider: &str) {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT OR REPLACE INTO site_providers (
            site_name, provider, client_ip_header, country_header,
            region_header, origin_guard_enabled, updated_at)
         VALUES (?1, ?2, NULL, NULL, NULL, NULL, ?3)",
        rusqlite::params![site_name, provider, now],
    )
    .expect("insert site provider");
}

/// Write the self-signed certificate the gateway presents for `host`
/// and hand back its DER — the client trusts exactly that one.
fn write_self_signed(cert_dir: &std::path::Path, host: &str) -> CertificateDer<'static> {
    let cert_key = rcgen::generate_simple_self_signed(vec![host.to_string()])
        .expect("generate the self-signed certificate");
    let cert_pem = cert_key.cert.pem();
    let key_pem = cert_key.signing_key.serialize_pem();
    // The autocert DirCache blob: the key PEM first, then the chain.
    std::fs::write(
        cert_dir.join(host),
        format!("{}\n{}\n", key_pem.trim_end(), cert_pem.trim_end()),
    )
    .expect("write the certificate blob");
    cert_key.cert.der().clone()
}

/// The answer to one HTTP/3 request.
struct H3Response {
    status: u16,
    headers: http::HeaderMap,
    body: Vec<u8>,
}

impl H3Response {
    /// The value of the header called `name` (case-insensitive).
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

/// Open a QUIC connection to the gateway and speak HTTP/3 on it.
///
/// `cert` is the DER of the certificate the gateway presents: the
/// client trusts exactly that one, the way a browser trusts a pinned
/// certificate.
async fn h3_request(
    addr: SocketAddr,
    host: &str,
    method: &str,
    path: &str,
    cert: CertificateDer<'static>,
    extra_headers: &[(&str, &str)],
) -> Result<H3Response, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(cert)
        .map_err(|e| format!("trust the gateway's certificate: {e}"))?;
    let mut config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h3".to_vec()];
    let quic_config = quinn::crypto::rustls::QuicClientConfig::try_from(config)
        .map_err(|e| format!("the quic client configuration: {e}"))?;
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().expect("the client address"))
        .map_err(|e| format!("the client endpoint: {e}"))?;
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic_config)));

    let connecting = endpoint
        .connect(addr, host)
        .map_err(|e| format!("connect to the gateway: {e}"))?;
    let connection = connecting
        .await
        .map_err(|e| format!("the quic handshake failed: {e}"))?;

    let (_conn, mut sender) = h3::client::builder()
        .build::<h3_quinn::Connection, h3_quinn::OpenStreams, bytes::Bytes>(
            h3_quinn::Connection::new(connection),
        )
        .await
        .map_err(|e| format!("the h3 connection: {e}"))?;

    let mut builder = http::Request::builder()
        .method(method)
        .uri(format!("https://{host}{path}"));
    for (name, value) in extra_headers {
        builder = builder.header(*name, *value);
    }
    let request = builder.body(()).map_err(|e| format!("the request: {e}"))?;

    let mut stream = sender
        .send_request(request)
        .await
        .map_err(|e| format!("send the request: {e}"))?;
    let response = stream
        .recv_response()
        .await
        .map_err(|e| format!("read the response: {e}"))?;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let mut body = Vec::new();
    while let Some(mut chunk) = stream
        .recv_data()
        .await
        .map_err(|e| format!("read the body: {e}"))?
    {
        body.extend_from_slice(chunk.chunk());
    }

    Ok(H3Response {
        status,
        headers,
        body,
    })
}

/// Wait until the gateway's HTTP/3 endpoint answers a handshake.
///
/// The endpoint is bound by a service of the data-plane runtime,
/// which starts next to the proxy: the test cannot assume it is up
/// the moment the HTTP port accepts.
async fn wait_for_h3(
    addr: SocketAddr,
    host: &str,
    cert: CertificateDer<'static>,
) -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..100 {
        match h3_request(addr, host, "GET", "/", cert.clone(), &[]).await {
            Ok(_) => return Ok(()),
            Err(e) => last = e,
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("the HTTP/3 endpoint did not come up: {last}"))
}

/// An HTTP/3 request travels the same forwarding path as an HTTP/1.1
/// one: the direct backend answers it exactly as it answers the h1
/// request (issue #377, R1).
#[tokio::test]
async fn real_e2e_http3_request_through_direct_backend() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "direct-site", &format!("http://{backend_addr}"));
        seed_domain(&conn, "direct.test", "direct-site");
        seed_cert(&conn, "direct.test");
    })
    .await;

    let der = write_self_signed(&ngx.cert_dir(), "direct.test");
    let addr: SocketAddr = format!("127.0.0.1:{}", ngx.tls_port)
        .parse()
        .expect("the address");
    wait_for_h3(addr, "direct.test", der.clone())
        .await
        .unwrap_or_else(|e| panic!("{e}\ngateway log:\n{}", ngx.log_string()));
    // The readiness probe is a request too: clear it before the
    // backend's request count is asserted.
    backend.reset().await;

    let response = h3_request(addr, "direct.test", "GET", "/api/profile?id=42", der, &[])
        .await
        .unwrap_or_else(|e| panic!("{e}\ngateway log:\n{}", ngx.log_string()));

    assert_eq!(
        response.status,
        200,
        "the h3 request must be forwarded to the backend (body={:?})",
        String::from_utf8_lossy(&response.body)
    );
    assert_eq!(
        response.body, b"{}",
        "the body is the backend's body, byte for byte"
    );

    // The backend saw the request — and it saw it as HTTP/1.1: the
    // upstream stays HTTP/1.1 (issue #377, R7). An HTTP/1.1 request
    // carries a `Host` header; an HTTP/2 one carries the authority
    // in the `:authority` pseudo-header instead.
    let seen = backend.seen().await;
    assert_eq!(seen.len(), 1, "the backend saw exactly one request");
    assert_eq!(seen[0].method, "GET", "the method survives");
    assert_eq!(seen[0].path, "/api/profile", "the path survives");
    assert_eq!(seen[0].query, "id=42", "the query survives");
    assert!(
        seen[0].header("host").is_some(),
        "the upstream request is an HTTP/1.1 request — it carries a Host header"
    );
}

/// The same request over HTTP/3 and over HTTP/1.1 comes out of the
/// gateway the same way: the same status code, the same body and the
/// same gateway headers.
///
/// The `P-*` family is the gateway's own contract with the operator
/// (see `docs/design/gateway-headers.md`); it has to be identical on
/// both paths. The transport headers (`Content-Length` against
/// `Transfer-Encoding`, `Date`) are the transport's business and are
/// not compared.
#[tokio::test]
async fn real_e2e_http3_matches_the_h1_response() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "direct-site", &format!("http://{backend_addr}"));
        seed_domain(&conn, "direct.test", "direct-site");
        seed_cert(&conn, "direct.test");
    })
    .await;

    let der = write_self_signed(&ngx.cert_dir(), "direct.test");
    let addr: SocketAddr = format!("127.0.0.1:{}", ngx.tls_port)
        .parse()
        .expect("the address");
    wait_for_h3(addr, "direct.test", der.clone())
        .await
        .unwrap_or_else(|e| panic!("{e}\ngateway log:\n{}", ngx.log_string()));

    let h3_response = h3_request(addr, "direct.test", "GET", "/api/profile?id=42", der, &[])
        .await
        .unwrap_or_else(|e| panic!("{e}\ngateway log:\n{}", ngx.log_string()));

    let h1 = raw_request_raw(
        &format!("127.0.0.1:{}", ngx.http_port),
        "direct.test",
        "GET",
        "/api/profile?id=42",
        b"",
        &[],
    )
    .await;

    assert_eq!(
        h3_response.status, h1.status,
        "the status code is the same on both paths"
    );
    assert_eq!(
        h3_response.body, h1.body,
        "the body is the same on both paths"
    );
    for name in [
        "P-Client-Ip",
        "P-Client-Ip-Source",
        "P-Forwarded-For",
        "P-Forwarded-Proto",
        "P-Host",
    ] {
        assert_eq!(
            h3_response.header(name),
            h1.header(name),
            "the gateway header {name} is the same on both paths"
        );
    }
}

/// A site behind a front CDN never sees HTTP/3: the CDN terminates
/// the client's connection itself. The gateway refuses the QUIC
/// handshake for it, and the same host keeps working over TCP
/// (issue #377, R3).
#[tokio::test]
async fn real_e2e_http3_front_cdn_site_is_refused() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "cdn-site", &format!("http://{backend_addr}"));
        seed_domain(&conn, "cdn.test", "cdn-site");
        seed_cert(&conn, "cdn.test");
        // The site sits behind Cloudflare.
        seed_site_provider(&conn, "cdn-site", "cloudflare");
    })
    .await;

    let der = write_self_signed(&ngx.cert_dir(), "cdn.test");
    let addr: SocketAddr = format!("127.0.0.1:{}", ngx.tls_port)
        .parse()
        .expect("the address");

    // The endpoint itself is up: the refusal is the provider gate,
    // not a missing listener.
    wait_for_h3(addr, "cdn.test", der.clone())
        .await
        .expect_err("the handshake of a front-CDN site must be refused");

    // The same host over TCP still works.
    let h1 = raw_request_raw(
        &format!("127.0.0.1:{}", ngx.http_port),
        "cdn.test",
        "GET",
        "/api/profile",
        b"",
        &[],
    )
    .await;
    assert_eq!(h1.status, 200, "the same host over TCP is served normally");
}

/// A WebSocket upgrade over HTTP/3 is refused with a `400` and a body
/// that says why: RFC 9220 is out of scope, and the same site still
/// upgrades over HTTP/1.1 (issue #377, R9).
#[tokio::test]
async fn real_e2e_http3_websocket_upgrade_is_refused() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "direct-site", &format!("http://{backend_addr}"));
        seed_domain(&conn, "direct.test", "direct-site");
        seed_cert(&conn, "direct.test");
    })
    .await;

    let der = write_self_signed(&ngx.cert_dir(), "direct.test");
    let addr: SocketAddr = format!("127.0.0.1:{}", ngx.tls_port)
        .parse()
        .expect("the address");
    wait_for_h3(addr, "direct.test", der.clone())
        .await
        .unwrap_or_else(|e| panic!("{e}\ngateway log:\n{}", ngx.log_string()));

    let response = h3_request(
        addr,
        "direct.test",
        "GET",
        "/ws",
        der,
        &[
            ("upgrade", "websocket"),
            ("connection", "upgrade"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ],
    )
    .await
    .unwrap_or_else(|e| panic!("{e}\ngateway log:\n{}", ngx.log_string()));

    assert_eq!(
        response.status, 400,
        "a websocket upgrade over HTTP/3 is refused"
    );
    let body = String::from_utf8_lossy(&response.body);
    assert!(
        body.contains("WebSocket over HTTP/3"),
        "the body says why, got {body:?}"
    );
}

/// An HTTP/3 request travels the tunnel as HTTP/1.1 bytes: the
/// tunnel is a byte splice and the upstream stays HTTP/1.1 (issue
/// #377, R7).
#[tokio::test]
async fn real_e2e_http3_request_through_tunnel() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_tun(&conn, "office");
        seed_site(
            &conn,
            "office-site",
            &format!("office:http://{backend_addr}"),
        );
        seed_domain(&conn, "office.test", "office-site");
        seed_cert(&conn, "office.test");
    })
    .await;

    let tun = TunProcess::start_with_transport(&ngx, "office", "test-token", "quic").await;

    let der = write_self_signed(&ngx.cert_dir(), "office.test");
    let addr: SocketAddr = format!("127.0.0.1:{}", ngx.tls_port)
        .parse()
        .expect("the address");
    wait_for_h3(addr, "office.test", der.clone())
        .await
        .unwrap_or_else(|e| {
            panic!(
                "{e}\ngateway log:\n{}\ntun log:\n{}",
                ngx.log_string(),
                tun.log_string()
            )
        });
    // The readiness probe is a request too: clear it before the
    // backend's request count is asserted.
    backend.reset().await;

    let response = h3_request(addr, "office.test", "GET", "/api/profile?id=42", der, &[])
        .await
        .unwrap_or_else(|e| {
            panic!(
                "{e}\ngateway log:\n{}\ntun log:\n{}",
                ngx.log_string(),
                tun.log_string()
            )
        });

    assert_eq!(
        response.status,
        200,
        "the h3 request must reach the backend through the tunnel (body={:?})",
        String::from_utf8_lossy(&response.body)
    );

    // The bytes in the tunnel are HTTP/1.1: the tunnel is a byte
    // splice and the upstream never speaks HTTP/3. An HTTP/1.1
    // request carries a `Host` header; an HTTP/2 one carries the
    // authority in the `:authority` pseudo-header instead.
    let seen = backend.seen().await;
    assert_eq!(seen.len(), 1, "the backend saw exactly one request");
    assert_eq!(seen[0].method, "GET", "the method survives");
    assert_eq!(seen[0].path, "/api/profile", "the path survives");
    assert_eq!(seen[0].query, "id=42", "the query survives");
    assert!(
        seen[0].header("host").is_some(),
        "the tunnel carries HTTP/1.1 bytes — the request has a Host header"
    );
}

/// Insert a tun row.
fn seed_tun(conn: &Connection, name: &str) {
    let now = Utc::now().to_rfc3339();
    // The bearer is stored as a hash: the tunnel hashes the inbound
    // token and matches against the hash.
    let hash = pangolin_core::db::sha256_hex("test-token");
    conn.execute(
        "INSERT INTO tun (name, token, token_hash, enabled, online, registered_at, last_seen_at, expires_at)
         VALUES (?1, 'test-token', ?2, 1, 0, ?3, ?3, NULL)",
        rusqlite::params![name, hash, now],
    )
    .expect("insert tun");
}

/// The `Alt-Svc` header is advertised when the operator says which
/// UDP port the client reaches — and only then (issue #377, R6).
///
/// The gateway cannot know the port the client sees, so the header
/// is not advertised by default: a client that tries a dead port
/// pays for it on every connection.
#[tokio::test]
async fn real_e2e_http3_alt_svc_is_advertised_when_the_port_is_set() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start_with_config(
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "direct-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "direct.test", "direct-site");
            seed_cert(&conn, "direct.test");
        },
        "tls:\n  alt_svc_port: 443\n",
    )
    .await;

    let response = raw_request_raw(
        &format!("127.0.0.1:{}", ngx.http_port),
        "direct.test",
        "GET",
        "/api/profile",
        b"",
        &[],
    )
    .await;

    assert_eq!(response.status, 200, "the request is served");
    assert_eq!(
        response.header("Alt-Svc"),
        Some("h3=\":443\"; ma=300"),
        "the response advertises the HTTP/3 endpoint"
    );
}

/// Without `tls.alt_svc_port` the gateway advertises **no** `Alt-Svc`
/// header at all: the client keeps using HTTP/1.1 and HTTP/2, and
/// nothing is tried and failed on every connection.
#[tokio::test]
async fn real_e2e_http3_alt_svc_is_absent_by_default() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "direct-site", &format!("http://{backend_addr}"));
        seed_domain(&conn, "direct.test", "direct-site");
        seed_cert(&conn, "direct.test");
    })
    .await;

    let response = raw_request_raw(
        &format!("127.0.0.1:{}", ngx.http_port),
        "direct.test",
        "GET",
        "/api/profile",
        b"",
        &[],
    )
    .await;

    assert_eq!(response.status, 200, "the request is served");
    assert_eq!(
        response.header("Alt-Svc"),
        None,
        "no Alt-Svc header without an operator's port"
    );
}

/// `tls.enable_h3: false` keeps UDP off the public edge: the
/// endpoint is not bound, the gateway says so, and a QUIC handshake
/// finds nobody (issue #377, R4).
#[tokio::test]
async fn real_e2e_http3_is_off_when_the_operator_turns_it_off() {
    let backend = InspectingBackend::start().await;
    let backend_addr = backend.addr().to_string();

    let ngx = NgxProcess::start_with_config(
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "direct-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "direct.test", "direct-site");
            seed_cert(&conn, "direct.test");
        },
        "tls:\n  enable_h3: false\n",
    )
    .await;

    let log = ngx.log_string();
    assert!(
        log.contains("h3: HTTP/3 is off"),
        "the gateway says that the endpoint is off:\n{log}"
    );

    // The handshake finds nobody: the UDP socket was never bound.
    let der = write_self_signed(&ngx.cert_dir(), "direct.test");
    let addr: SocketAddr = format!("127.0.0.1:{}", ngx.tls_port)
        .parse()
        .expect("the address");
    let result = h3_request(addr, "direct.test", "GET", "/", der, &[]).await;
    assert!(
        result.is_err(),
        "no QUIC handshake may succeed when HTTP/3 is off"
    );
}

/// One HTTP/3 request that carries a body **without** a
/// `Content-Length`.
///
/// RFC 9114 §4.1 makes the header optional: the body is delimited
/// by the DATA frames. A client that streams an upload does exactly
/// that — and the gateway must forward the bytes, not drop them
/// (issue #377).
async fn h3_post_streamed(
    addr: SocketAddr,
    host: &str,
    path: &str,
    body: &'static [u8],
    cert: CertificateDer<'static>,
) -> Result<H3Response, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(cert)
        .map_err(|e| format!("trust the gateway's certificate: {e}"))?;
    let mut config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h3".to_vec()];
    let quic_config = quinn::crypto::rustls::QuicClientConfig::try_from(config)
        .map_err(|e| format!("the quic client configuration: {e}"))?;
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().expect("the client address"))
        .map_err(|e| format!("the client endpoint: {e}"))?;
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic_config)));

    let connecting = endpoint
        .connect(addr, host)
        .map_err(|e| format!("connect to the gateway: {e}"))?;
    let connection = connecting
        .await
        .map_err(|e| format!("the quic handshake failed: {e}"))?;
    let (_conn, mut sender) = h3::client::builder()
        .build::<h3_quinn::Connection, h3_quinn::OpenStreams, bytes::Bytes>(
            h3_quinn::Connection::new(connection),
        )
        .await
        .map_err(|e| format!("the h3 connection: {e}"))?;

    // No `Content-Length`: the body is delimited by the DATA frames.
    let request = http::Request::builder()
        .method("POST")
        .uri(format!("https://{host}{path}"))
        .body(())
        .map_err(|e| format!("the request: {e}"))?;
    let mut stream = sender
        .send_request(request)
        .await
        .map_err(|e| format!("send the request: {e}"))?;
    stream
        .send_data(bytes::Bytes::from_static(body))
        .await
        .map_err(|e| format!("send the body: {e}"))?;
    stream
        .finish()
        .await
        .map_err(|e| format!("finish the request: {e}"))?;

    let response = stream
        .recv_response()
        .await
        .map_err(|e| format!("read the response: {e}"))?;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let mut answer = Vec::new();
    while let Some(mut chunk) = stream
        .recv_data()
        .await
        .map_err(|e| format!("read the body: {e}"))?
    {
        answer.extend_from_slice(chunk.chunk());
    }
    Ok(H3Response {
        status,
        headers,
        body: answer,
    })
}

/// A backend that records the **raw** bytes that follow the request
/// head.
///
/// It does not parse the body: the point of the test is that the
/// bytes are there at all, not how they are framed.
async fn start_raw_backend() -> (String, Arc<tokio::sync::Mutex<Vec<u8>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind backend");
    let addr = listener.local_addr().expect("backend addr").to_string();
    let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let seen_for_task = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let seen = seen_for_task.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                let head_end = loop {
                    match stream.read(&mut tmp).await {
                        Ok(0) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos;
                            }
                        }
                        Err(_) => return,
                    }
                };
                // Everything after the head is the body, however it is
                // framed.
                seen.lock().await.extend_from_slice(&buf[head_end + 4..]);
                // Read whatever else arrives, so a body that comes
                // in a second packet is caught too.  The reads are
                // bounded: the gateway keeps the connection in its
                // keepalive pool, so an unbounded read would wait for
                // ever.
                for _ in 0..8 {
                    match tokio::time::timeout(
                        std::time::Duration::from_millis(500),
                        stream.read(&mut tmp),
                    )
                    .await
                    {
                        Ok(Ok(0)) => break,
                        Ok(Ok(n)) => seen.lock().await.extend_from_slice(&tmp[..n]),
                        Ok(Err(_)) => break,
                        Err(_) => break,
                    }
                }
                let body = b"ok";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.write_all(body).await;
            });
        }
    });
    (addr, seen)
}

/// An HTTP/3 request whose body is streamed — no `Content-Length`.
///
/// The body must reach the backend: RFC 9114 §4.1 makes the length
/// header optional, and a request that is treated as bodyless would
/// drop the upload silently (issue #377).
#[tokio::test]
async fn real_e2e_http3_streams_a_request_body_without_a_content_length() {
    let (backend_addr, seen) = start_raw_backend().await;

    let ngx = NgxProcess::start(move |db_path| {
        init_pangolin_db(db_path);
        let conn = Connection::open(db_path).expect("open db");
        seed_site(&conn, "direct-site", &format!("http://{backend_addr}"));
        seed_domain(&conn, "direct.test", "direct-site");
        seed_cert(&conn, "direct.test");
    })
    .await;

    let der = write_self_signed(&ngx.cert_dir(), "direct.test");
    let addr: SocketAddr = format!("127.0.0.1:{}", ngx.tls_port)
        .parse()
        .expect("the address");
    wait_for_h3(addr, "direct.test", der.clone())
        .await
        .unwrap_or_else(|e| panic!("{e}\ngateway log:\n{}", ngx.log_string()));
    seen.lock().await.clear();

    let response = h3_post_streamed(addr, "direct.test", "/upload", b"streamed-payload", der)
        .await
        .unwrap_or_else(|e| panic!("{e}\ngateway log:\n{}", ngx.log_string()));

    assert_eq!(
        response.status,
        200,
        "the request is forwarded (body={:?})",
        String::from_utf8_lossy(&response.body)
    );

    let body = seen.lock().await.clone();
    assert!(
        body.windows(b"streamed-payload".len())
            .any(|w| w == b"streamed-payload"),
        "the streamed body must reach the backend, got {:?}",
        String::from_utf8_lossy(&body)
    );
}
