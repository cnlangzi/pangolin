//! E2E tests for the parsed-certificate cache (issue #328).
//!
//! The SNI callback used to read the certificate blob from disk and
//! parse the PEM on **every** handshake. The cache keeps the parsed
//! result, so a handshake for a certificate that was already seen
//! touches no file at all.
//!
//! The test pins that behaviour end to end: the blob is taken away
//! between the two handshakes, so the second one can only succeed if
//! the callback answered from the cache.

use std::process::Stdio;

use chrono::Utc;
use rusqlite::Connection;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::harness::{NgxProcess, gen_self_signed, init_pangolin_db};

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

/// A backend that answers every request with `200 OK`.
async fn start_backend() -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind backend");
    let addr = listener.local_addr().expect("backend addr").to_string();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let body = b"cached-cert";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.write_all(body).await;
            });
        }
    });
    addr
}

/// One HTTPS request through the gateway, with `host` as the SNI.
///
/// Returns the status code and the response body.
async fn https_get(ngx: &NgxProcess, host: &str, path: &str) -> (u16, String) {
    let url = format!("https://{host}:{}{}", ngx.tls_port, path);
    let output = tokio::process::Command::new("curl")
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
        .arg(format!("{host}:{}:127.0.0.1", ngx.tls_port))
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

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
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
    (status, body.to_string())
}

/// **The cached certificate serves the next handshake even after the
/// blob is gone from the disk.**
///
/// The regression this pins: the SNI callback read the blob and
/// parsed the PEM on every handshake. With the blob removed, the
/// second handshake had nothing to serve and failed with an
/// `unrecognized_name` alert. With the cache, the parsed certificate
/// is still there and the handshake succeeds.
///
/// This is the behaviour change the cache buys, and the one the
/// fallback revalidation bounds: for up to a minute after the blob
/// disappears, the gateway keeps serving the certificate it parsed
/// last.
#[tokio::test]
async fn real_e2e_tls_handshake_serves_cached_cert_after_blob_removed() {
    let backend_addr = start_backend().await;

    let ngx = NgxProcess::start({
        let backend_addr = backend_addr.clone();
        move |db_path| {
            init_pangolin_db(db_path);
            let conn = Connection::open(db_path).expect("open db");
            seed_site(&conn, "cache-site", &format!("http://{backend_addr}"));
            seed_domain(&conn, "cache.test", "cache-site");
            // The cert row has to exist before the gateway starts: the
            // in-memory `CertLinkCache` builds the SNI → cert link
            // from it.
            crate::real_e2e::seed_cert(&conn, "cache.test");
        }
    })
    .await;

    // The certificate blob, in the autocert layout the SNI callback
    // reads.
    let blob = gen_self_signed(&["cache.test"], "cache.test", &ngx.cert_dir());

    // The first handshake reads the blob and fills the cache.
    let (status, body) = https_get(&ngx, "cache.test", "/").await;
    assert_eq!(
        status,
        200,
        "the first handshake should serve the certificate from disk. \
         ngx log:\n{}",
        ngx.log_string()
    );
    assert_eq!(body, "cached-cert", "the backend answered");

    // The blob is taken away. The fallback revalidation has not run
    // yet, so the cached certificate is still in the cache.
    std::fs::rename(&blob, ngx.cert_dir().join("cache.test.away")).expect("rename the blob");

    // The second handshake is served from the cache: a callback that
    // read the disk would find nothing and the handshake would fail.
    let (status, body) = https_get(&ngx, "cache.test", "/").await;
    assert_eq!(
        status,
        200,
        "the cached certificate should still serve the handshake. \
         ngx log:\n{}",
        ngx.log_string()
    );
    assert_eq!(body, "cached-cert", "the backend answered");
}
