use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

fn mk(method: &str, target: &str, headers: &[(&str, &str)], body: &[u8]) -> HttpRequest {
    HttpRequest {
        method: method.into(),
        target: target.into(),
        version: "HTTP/1.1".into(),
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: body.to_vec(),
    }
}

// I-1
#[test]
fn apply_proxy_policy_never_touches_path() {
    let original = "/chat?x=1";
    for mode in [HostMode::Passthrough, HostMode::Backend, HostMode::Custom] {
        let mut req = mk("GET", original, &[("Host", "dev.yaitoo.cn")], &[]);
        let ctx = ProxyCtx {
            original_host: "dev.yaitoo.cn".into(),
            original_scheme: Scheme::Http,
            host_mode: mode,
            host_custom: Some("custom.example.com".into()),
            peer_ip: None,
        };
        apply_proxy_policy(&mut req, &ctx);
        assert_eq!(req.target, original, "path touched under {:?}", mode);
    }
}

// I-2
#[test]
fn apply_proxy_policy_backend_mode_passthrough_xfh() {
    // host_mode=Backend does NOT mutate Host directly here —
    // that is the executor's job (it knows the backend
    // authority). But it MUST add X-Forwarded-Host and
    // X-Forwarded-Proto.
    let mut req = mk("GET", "/", &[("Host", "dev.yaitoo.cn")], &[]);
    let ctx = ProxyCtx {
        original_host: "dev.yaitoo.cn".into(),
        original_scheme: Scheme::Http,
        host_mode: HostMode::Backend,
        host_custom: None,
        peer_ip: None,
    };
    apply_proxy_policy(&mut req, &ctx);
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k == "X-Forwarded-Host" && v == "dev.yaitoo.cn")
    );
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k == "X-Forwarded-Proto" && v == "http")
    );
    // Host unchanged
    assert_eq!(
        req.headers.iter().find(|(k, _)| k == "Host").unwrap().1,
        "dev.yaitoo.cn"
    );
}

// I-3
#[test]
fn apply_proxy_policy_custom_mode() {
    let mut req = mk("GET", "/", &[("Host", "dev.yaitoo.cn")], &[]);
    let ctx = ProxyCtx {
        original_host: "dev.yaitoo.cn".into(),
        original_scheme: Scheme::Https,
        host_mode: HostMode::Custom,
        host_custom: Some("custom.example.com".into()),
        peer_ip: None,
    };
    apply_proxy_policy(&mut req, &ctx);
    assert_eq!(
        req.headers.iter().find(|(k, _)| k == "Host").unwrap().1,
        "custom.example.com"
    );
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k == "X-Forwarded-Host" && v == "dev.yaitoo.cn")
    );
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k == "X-Forwarded-Proto" && v == "https")
    );
}

// I-4
#[test]
fn apply_proxy_policy_passthrough_leaves_host() {
    let mut req = mk("GET", "/", &[("Host", "dev.yaitoo.cn")], &[]);
    let ctx = ProxyCtx {
        original_host: "dev.yaitoo.cn".into(),
        original_scheme: Scheme::Http,
        host_mode: HostMode::Passthrough,
        host_custom: None,
        peer_ip: None,
    };
    apply_proxy_policy(&mut req, &ctx);
    // The I-4 invariant: Passthrough leaves Host alone.
    assert_eq!(
        req.headers.iter().find(|(k, _)| k == "Host").unwrap().1,
        "dev.yaitoo.cn"
    );
    // Even in Passthrough, the policy injects
    // X-Forwarded-Host + X-Forwarded-Proto so the upstream
    // always knows the public host + scheme. This is the
    // behavior post-#XFF work; the previous assertion
    // ("no X-Forwarded-* in Passthrough") is the old
    // artifact we deliberately removed because nginx-style
    // backends inspect these headers regardless of host_mode.
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k == "X-Forwarded-Host" && v == "dev.yaitoo.cn"),
        "X-Forwarded-Host must be set even in Passthrough"
    );
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k == "X-Forwarded-Proto" && v == "http"),
        "X-Forwarded-Proto must be set even in Passthrough"
    );
    // No peer_ip → no X-Forwarded-For (we can't make up an
    // IP that isn't there).
    assert!(!req.headers.iter().any(|(k, _)| k == "X-Forwarded-For"));
    // `X-Real-IP` is gone for good (issue #115): the client IP
    // has exactly one name now — `P-Client-Ip`.
    assert!(!req.headers.iter().any(|(k, _)| k == "X-Real-IP"));
}

/// `peer_ip = Some(...)` triggers the X-Forwarded-For
/// injection. The XFF chain is APPENDED (not replaced) so
/// multi-hop setups preserve upstream proxy entries. This is
/// the I-21 / I-22 behavior at the `apply_proxy_policy`
/// level; the e2e layer (`tests/`) covers the wire-level
/// flow.
#[test]
fn apply_proxy_policy_appends_peer_ip_to_xff_chain() {
    // 1. Fresh request (no XFF yet) → policy starts the chain.
    let mut req = mk("GET", "/", &[("Host", "dev.yaitoo.cn")], &[]);
    let ctx = ProxyCtx {
        original_host: "dev.yaitoo.cn".into(),
        original_scheme: Scheme::Http,
        host_mode: HostMode::Passthrough,
        host_custom: None,
        peer_ip: Some("203.0.113.42".into()),
    };
    apply_proxy_policy(&mut req, &ctx);
    let xff = req
        .headers
        .iter()
        .find(|(k, _)| k == "X-Forwarded-For")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    assert_eq!(
        xff, "203.0.113.42",
        "fresh request: chain starts with the peer IP"
    );
    // `X-Real-IP` is never emitted (issue #115).
    assert!(
        !req.headers.iter().any(|(k, _)| k == "X-Real-IP"),
        "X-Real-IP must not be emitted on any path"
    );

    // 2. Existing chain (upstream proxy already added an
    //    entry) → policy appends.
    let mut req = mk(
        "GET",
        "/",
        &[
            ("Host", "dev.yaitoo.cn"),
            ("X-Forwarded-For", "198.51.100.1"),
        ],
        &[],
    );
    apply_proxy_policy(&mut req, &ctx);
    let xff = req
        .headers
        .iter()
        .find(|(k, _)| k == "X-Forwarded-For")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    assert_eq!(
        xff, "198.51.100.1, 203.0.113.42",
        "existing chain: append, not replace"
    );

    // 3. Duplicate (peer_ip already at the chain tail) →
    //    policy does NOT add a second occurrence.
    let mut req = mk(
        "GET",
        "/",
        &[
            ("Host", "dev.yaitoo.cn"),
            ("X-Forwarded-For", "198.51.100.1, 203.0.113.42"),
        ],
        &[],
    );
    apply_proxy_policy(&mut req, &ctx);
    let xff = req
        .headers
        .iter()
        .find(|(k, _)| k == "X-Forwarded-For")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    assert_eq!(
        xff, "198.51.100.1, 203.0.113.42",
        "duplicate tail: no double-append"
    );
}

// I-5
#[test]
fn apply_proxy_policy_strips_hop_by_hop() {
    let mut req = mk(
        "GET",
        "/",
        &[
            ("Host", "dev.yaitoo.cn"),
            ("Connection", "close"),
            ("Keep-Alive", "timeout=5"),
            ("Proxy-Authorization", "Bearer x"),
            ("TE", "trailers"),
            ("Trailer", "Expires"),
            ("Transfer-Encoding", "chunked"),
            ("Upgrade", "h2c"),
        ],
        &[],
    );
    let ctx = ProxyCtx {
        original_host: "dev.yaitoo.cn".into(),
        original_scheme: Scheme::Http,
        host_mode: HostMode::Passthrough,
        host_custom: None,
        peer_ip: None,
    };
    apply_proxy_policy(&mut req, &ctx);
    let names: Vec<&str> = req.headers.iter().map(|(k, _)| k.as_str()).collect();
    for hop in [
        "Connection",
        "Keep-Alive",
        "Proxy-Authorization",
        "TE",
        "Trailer",
        "Transfer-Encoding",
        "Upgrade",
    ] {
        assert!(!names.contains(&hop), "hop-by-hop {hop} survived");
    }
}

// I-6
#[test]
fn parse_backend_to_target_roundtrips() {
    // direct http
    let (tun, t) = parse_backend_to_target("http://127.0.0.1:8080").unwrap();
    assert_eq!(tun, "");
    match t {
        BackendTarget::Http {
            host,
            port,
            base_path,
        } => {
            assert_eq!(host, "127.0.0.1");
            assert_eq!(port, 8080);
            assert_eq!(base_path, "");
        }
        _ => panic!("expected Http"),
    }
    // direct https
    let (tun, t) = parse_backend_to_target("https://x.example.com:443").unwrap();
    assert_eq!(tun, "");
    match t {
        BackendTarget::Https { host, port, .. } => {
            assert_eq!(host, "x.example.com");
            assert_eq!(port, 443);
        }
        _ => panic!("expected Https"),
    }
    // file
    let (tun, t) = parse_backend_to_target("file:///var/www/static").unwrap();
    assert_eq!(tun, "");
    match t {
        BackendTarget::File { doc_root } => {
            assert_eq!(doc_root, PathBuf::from("/var/www/static"));
        }
        _ => panic!("expected File"),
    }
    // tunnel + http
    let (tun, t) = parse_backend_to_target("office:http://10.0.0.1:9000").unwrap();
    assert_eq!(tun, "office");
    match t {
        BackendTarget::Http { host, port, .. } => {
            assert_eq!(host, "10.0.0.1");
            assert_eq!(port, 9000);
        }
        _ => panic!("expected Http"),
    }
    // tunnel + http with path
    let (tun, t) = parse_backend_to_target("office:http://10.0.0.1:9000/blogs").unwrap();
    assert_eq!(tun, "office");
    match t {
        BackendTarget::Http { base_path, .. } => {
            assert_eq!(base_path, "/blogs");
        }
        _ => panic!("expected Http"),
    }
    // unsupported scheme
    assert!(parse_backend_to_target("office:mailto:foo@bar.com").is_err());
}

// is_streaming_request: heuristics for SSE / streaming responses.
// Used by ngx to mark the request as a stream, so the traffic
// histogram ignores the hang time of a long-lived response.
#[test]
fn is_streaming_request_detects_text_event_stream() {
    // Accept header matches → streaming
    let req = mk("GET", "/events", &[("Accept", "text/event-stream")], &[]);
    assert!(is_streaming_request(&req));

    // Mixed-case value still matches
    let req = mk("GET", "/events", &[("Accept", "TEXT/EVENT-STREAM")], &[]);
    assert!(is_streaming_request(&req));

    // Accept with extra params (the browser default form)
    let req = mk(
        "GET",
        "/events",
        &[("Accept", "*/*, text/event-stream")],
        &[],
    );
    assert!(is_streaming_request(&req));

    // application/json is NOT streaming
    let req = mk("GET", "/api", &[("Accept", "application/json")], &[]);
    assert!(!is_streaming_request(&req));

    // No Accept header at all
    let req = mk("GET", "/", &[("Host", "x.test")], &[]);
    assert!(!is_streaming_request(&req));
}

// The per-header predicate the whole heuristic is made of. The
// gateway runs it on the headers it already holds, so the truth
// table here is the contract both entry points share.
#[test]
fn is_streaming_header_matches_the_marker_on_accept_or_content_type_only() {
    // The canonical marker, on either header name.
    assert!(is_streaming_header("Accept", "text/event-stream"));
    assert!(is_streaming_header("Content-Type", "text/event-stream"));

    // The header name is matched case-insensitively.
    assert!(is_streaming_header("accept", "text/event-stream"));
    assert!(is_streaming_header("ACCEPT", "text/event-stream"));
    assert!(is_streaming_header("content-type", "text/event-stream"));

    // The value is matched case-insensitively and as a substring
    // (the browser sends `*/*, text/event-stream`).
    assert!(is_streaming_header("Accept", "TEXT/EVENT-STREAM"));
    assert!(is_streaming_header("Accept", "*/*, text/event-stream"));

    // The marker in another header is not a streaming request.
    assert!(!is_streaming_header(
        "X-Accel-Buffering",
        "text/event-stream"
    ));

    // Another value on a streaming header name is not the marker.
    assert!(!is_streaming_header("Accept", "application/json"));

    // A value shorter than the marker cannot contain it.
    assert!(!is_streaming_header("Accept", "text/event"));

    // An empty value is not the marker.
    assert!(!is_streaming_header("Accept", ""));
}

// ── The file:// backend ───────────────────────────────────────
//
// The response contract of the `file://` backend is spelled out in
// `docs/design/reverse-proxy.md` §8. Every rule there has a test
// here; the test name says which rule it pins.

// I-8
#[tokio::test]
async fn serve_file_rejects_traversal() {
    let dir = tempfile::tempdir().unwrap();
    let req = mk("GET", "/../escape", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "400 Bad Request: path contains '..'");
}

// I-9
#[tokio::test]
async fn serve_file_rejects_hidden() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".hidden"), b"secret").unwrap();
    let req = mk("GET", "/.hidden", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert!(resp.status_line.starts_with("403"));
}

// I-10
#[tokio::test]
async fn serve_file_404_on_missing() {
    let dir = tempfile::tempdir().unwrap();
    let req = mk("GET", "/nope", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert!(resp.status_line.starts_with("404"));
}

// I-11
#[tokio::test]
async fn serve_file_index_html() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.html"), b"<h1>hi</h1>").unwrap();
    let req = mk("GET", "/", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "200 OK");
    assert_eq!(body_bytes(&resp), b"<h1>hi</h1>");
}

// I-12
#[tokio::test]
async fn serve_file_etag_304() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hi").unwrap();
    let etag = etag_of(&dir.path().join("a.txt"));
    let req = mk("GET", "/a.txt", &[("If-None-Match", &etag)], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "304 Not Modified");
    assert!(resp.body.is_empty());
}

// I-13
#[tokio::test]
async fn serve_file_range() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let req = mk("GET", "/a.txt", &[("Range", "bytes=2-5")], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "206 Partial Content");
    assert_eq!(body_bytes(&resp), b"2345");
}

// I-14
#[tokio::test]
async fn serve_file_mime() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.html"), b"<h1>hi</h1>").unwrap();
    let req = mk("GET", "/a.html", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    let ct = resp
        .headers
        .iter()
        .find(|(k, _)| k == "Content-Type")
        .unwrap();
    assert!(ct.1.contains("text/html"));
}

// ── Conditional requests ──────────────────────────────────────

/// The index file takes part in the conditional request too.
///
/// The index file used to be skipped by the 304 check — a client
/// that revalidates the index of a directory got a fresh 200 every
/// time, and the `ETag` the gateway had put in the response was
/// ignored.
#[tokio::test]
async fn serve_file_index_etag_304() {
    let dir = tempfile::tempdir().unwrap();
    let index = dir.path().join("index.html");
    std::fs::write(&index, b"<h1>hi</h1>").unwrap();
    let etag = etag_of(&index);
    let req = mk("GET", "/", &[("If-None-Match", &etag)], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "304 Not Modified");
    assert!(resp.body.is_empty());
}

/// A list of tags matches when **one** of them matches.
#[tokio::test]
async fn serve_file_if_none_match_list_matches_any_tag() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hi").unwrap();
    let etag = etag_of(&dir.path().join("a.txt"));
    let inm = format!("\"other\", {etag}");
    let req = mk("GET", "/a.txt", &[("If-None-Match", &inm)], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "304 Not Modified");
}

/// `If-None-Match` is compared with the **weak** comparison
/// function: `W/"x"` and `"x"` are the same tag (RFC 9110 §13.1.2).
#[tokio::test]
async fn serve_file_if_none_match_weak_tag_matches() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hi").unwrap();
    let etag = etag_of(&dir.path().join("a.txt"));
    let weak = format!("W/{etag}");
    let req = mk("GET", "/a.txt", &[("If-None-Match", &weak)], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "304 Not Modified");
}

/// `If-None-Match: *` asks for the resource, whatever it is.
#[tokio::test]
async fn serve_file_if_none_match_star_is_304() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hi").unwrap();
    let req = mk("GET", "/a.txt", &[("If-None-Match", "*")], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "304 Not Modified");
}

/// `If-None-Match` wins over `If-Modified-Since`.
///
/// The two validators can disagree — the entity-tag says "not the
/// representation you hold", the date says "not modified" — and
/// RFC 9110 §13.1.3 makes the entity-tag the one that counts. The
/// gateway answered the date before, which produced a 304 for a
/// representation the client never had.
#[tokio::test]
async fn serve_file_if_none_match_mismatch_ignores_if_modified_since() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hi").unwrap();
    let req = mk(
        "GET",
        "/a.txt",
        &[
            ("If-None-Match", "\"nope\""),
            ("If-Modified-Since", "Wed, 21 Oct 2099 07:28:00 GMT"),
        ],
        &[],
    );
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "200 OK");
    assert_eq!(body_bytes(&resp), b"hi");
}

/// A date older than the file's modification time is not a match.
#[tokio::test]
async fn serve_file_if_modified_since_older_than_mtime_is_200() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hi").unwrap();
    let req = mk(
        "GET",
        "/a.txt",
        &[("If-Modified-Since", "Wed, 21 Oct 2015 07:28:00 GMT")],
        &[],
    );
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "200 OK");
}

/// A date that is not older than the file's modification time is a
/// match: the client holds the representation.
#[tokio::test]
async fn serve_file_if_modified_since_match_is_304() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    std::fs::write(&path, b"hi").unwrap();
    let last_modified =
        httpdate::fmt_http_date(std::fs::metadata(&path).unwrap().modified().unwrap());
    let req = mk(
        "GET",
        "/a.txt",
        &[("If-Modified-Since", &last_modified)],
        &[],
    );
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "304 Not Modified");
}

/// An `If-Range` that matches the current validator lets the range
/// apply (RFC 9110 §13.1.5).
#[tokio::test]
async fn serve_file_if_range_match_applies_range() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let etag = etag_of(&dir.path().join("a.txt"));
    let req = mk(
        "GET",
        "/a.txt",
        &[("Range", "bytes=2-5"), ("If-Range", &etag)],
        &[],
    );
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "206 Partial Content");
    assert_eq!(body_bytes(&resp), b"2345");
}

/// An `If-Range` that does not match makes the gateway ignore the
/// range and send the whole representation — the client holds
/// another one, and a slice of it would be the wrong bytes.
#[tokio::test]
async fn serve_file_if_range_mismatch_ignores_range() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let req = mk(
        "GET",
        "/a.txt",
        &[("Range", "bytes=2-5"), ("If-Range", "\"other\"")],
        &[],
    );
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "200 OK");
    assert_eq!(body_bytes(&resp), b"0123456789");
}

// ── Range ─────────────────────────────────────────────────────

/// A range that starts behind the end of the file cannot be
/// satisfied: the answer is a 416 that says how long the
/// representation is.
#[tokio::test]
async fn serve_file_range_unsatisfiable_is_416() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let req = mk("GET", "/a.txt", &[("Range", "bytes=100-200")], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "416 Range Not Satisfiable");
    assert_eq!(header(&resp, "Content-Range"), Some("bytes */10"));
}

/// A ranges-specifier that cannot be parsed is refused with a 416
/// (nginx answers the same way).
#[tokio::test]
async fn serve_file_range_invalid_is_416() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    for range in ["bytes=abc", "bytes=5-3", "bytes="] {
        let req = mk("GET", "/a.txt", &[("Range", range)], &[]);
        let resp = serve_file_target(&req, dir.path()).await;
        assert_eq!(
            resp.status_line, "416 Range Not Satisfiable",
            "the range {range:?} must be refused"
        );
        assert_eq!(header(&resp, "Content-Range"), Some("bytes */10"));
    }
}

/// The suffix form asks for the last N bytes.
#[tokio::test]
async fn serve_file_range_suffix() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let req = mk("GET", "/a.txt", &[("Range", "bytes=-3")], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "206 Partial Content");
    assert_eq!(body_bytes(&resp), b"789");
    assert_eq!(header(&resp, "Content-Range"), Some("bytes 7-9/10"));
}

/// An end behind the end of the file is truncated to it
/// (RFC 9110 §14.1.2).
#[tokio::test]
async fn serve_file_range_end_is_clamped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let req = mk("GET", "/a.txt", &[("Range", "bytes=8-100")], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "206 Partial Content");
    assert_eq!(body_bytes(&resp), b"89");
    assert_eq!(header(&resp, "Content-Range"), Some("bytes 8-9/10"));
}

/// A range unit the backend does not know is ignored
/// (RFC 9110 §14.2).
#[tokio::test]
async fn serve_file_range_unknown_unit_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let req = mk("GET", "/a.txt", &[("Range", "items=0-1")], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "200 OK");
    assert_eq!(body_bytes(&resp), b"0123456789");
}

/// An empty representation has no range to satisfy: the range is
/// ignored and the whole (empty) representation is sent.
#[tokio::test]
async fn serve_file_range_on_empty_file_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"").unwrap();
    let req = mk("GET", "/a.txt", &[("Range", "bytes=0-0")], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "200 OK");
    assert_eq!(header(&resp, "Content-Length"), Some("0"));
}

/// Only GET has a defined range handling (RFC 9110 §14.2): a HEAD
/// ignores the range.
#[tokio::test]
async fn serve_file_range_is_ignored_for_head() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let req = mk("HEAD", "/a.txt", &[("Range", "bytes=2-5")], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "200 OK");
    assert_eq!(header(&resp, "Content-Length"), Some("10"));
    assert!(resp.body.is_empty());
}

/// A conditional hit wins over the range: RFC 9110 §14.2 says the
/// `Range` header is ignored when a conditional GET would have
/// answered 304.
#[tokio::test]
async fn serve_file_range_is_ignored_when_etag_matches() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let etag = etag_of(&dir.path().join("a.txt"));
    let req = mk(
        "GET",
        "/a.txt",
        &[("Range", "bytes=2-5"), ("If-None-Match", &etag)],
        &[],
    );
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "304 Not Modified");
}

// ── Headers and methods ───────────────────────────────────────

/// The client is told that the representation can be served in
/// pieces (RFC 9110 §14.3).
#[tokio::test]
async fn serve_file_accept_ranges_on_200() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hi").unwrap();
    let req = mk("GET", "/a.txt", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(header(&resp, "Accept-Ranges"), Some("bytes"));
}

/// A HEAD carries no body (RFC 9110 §9.3.2).
#[tokio::test]
async fn serve_file_head_has_no_body() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let req = mk("HEAD", "/a.txt", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "200 OK");
    assert!(resp.body.is_empty());
}

/// A HEAD carries the headers a GET would carry (RFC 9110 §9.3.2):
/// the `Content-Length` is the length of the representation, not
/// zero.
#[tokio::test]
async fn serve_file_head_content_length_matches_get() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let get = mk("GET", "/a.txt", &[], &[]);
    let head = mk("HEAD", "/a.txt", &[], &[]);
    let get_resp = serve_file_target(&get, dir.path()).await;
    let head_resp = serve_file_target(&head, dir.path()).await;
    assert_eq!(header(&get_resp, "Content-Length"), Some("10"));
    assert_eq!(header(&head_resp, "Content-Length"), Some("10"));
}

/// Only GET and HEAD are served. RFC 9110 §15.5.6 requires the 405
/// to carry the `Allow` header.
#[tokio::test]
async fn serve_file_method_not_allowed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hi").unwrap();
    for method in ["POST", "PUT", "DELETE", "OPTIONS"] {
        let req = mk(method, "/a.txt", &[], &[]);
        let resp = serve_file_target(&req, dir.path()).await;
        assert_eq!(
            resp.status_line, "405 Method Not Allowed",
            "the method {method} must not be served"
        );
        assert_eq!(header(&resp, "Allow"), Some("GET, HEAD"));
    }
}

/// A synthesised error carries no `Connection` header: the header
/// is hop-by-hop (RFC 9113 §8.2.2 forbids it in an h2 response) and
/// the connection belongs to the transport.
#[tokio::test]
async fn serve_file_errors_carry_no_connection_header() {
    let dir = tempfile::tempdir().unwrap();
    let req = mk("GET", "/nope", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert!(resp.status_line.starts_with("404"));
    assert_eq!(header(&resp, "Connection"), None);
    assert_eq!(
        header(&resp, "Content-Type"),
        Some("text/plain; charset=utf-8")
    );
}

/// The 304 carries the same freshness rule as the 200: the client
/// has to come back.
#[tokio::test]
async fn serve_file_304_carries_cache_control() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hi").unwrap();
    let etag = etag_of(&dir.path().join("a.txt"));
    let req = mk("GET", "/a.txt", &[("If-None-Match", &etag)], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "304 Not Modified");
    assert_eq!(header(&resp, "Cache-Control"), Some("no-cache"));
}

// ── The path ──────────────────────────────────────────────────

/// The path is percent-decoded before it is used: a file whose name
/// carries a space is reachable.
#[tokio::test]
async fn serve_file_decodes_percent_escapes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a b.txt"), b"hello").unwrap();
    let req = mk("GET", "/a%20b.txt", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "200 OK");
    assert_eq!(body_bytes(&resp), b"hello");
}

/// The traversal guard runs on the **decoded** path: an encoded
/// `..` is refused like a plain one.
#[tokio::test]
async fn serve_file_rejects_encoded_traversal() {
    let dir = tempfile::tempdir().unwrap();
    let req = mk("GET", "/%2e%2e/escape", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "400 Bad Request: path contains '..'");
}

/// An encoded slash is refused: it would make the path name another
/// resource than the one that was asked for.
#[tokio::test]
async fn serve_file_rejects_encoded_slash() {
    let dir = tempfile::tempdir().unwrap();
    let req = mk("GET", "/a%2Fb.txt", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "400 Bad Request: encoded slash in path");
}

/// A percent-escape that is not one is refused.
#[tokio::test]
async fn serve_file_rejects_invalid_percent_escape() {
    let dir = tempfile::tempdir().unwrap();
    for target in ["/a%zz.txt", "/a%2.txt", "/a%"] {
        let req = mk("GET", target, &[], &[]);
        let resp = serve_file_target(&req, dir.path()).await;
        assert_eq!(
            resp.status_line, "400 Bad Request: invalid percent-encoding in path",
            "the target {target:?} must be refused"
        );
    }
}

/// An encoded NUL byte is refused: it truncates the path for
/// everything that reads it as a C string.
#[tokio::test]
async fn serve_file_rejects_nul_byte() {
    let dir = tempfile::tempdir().unwrap();
    let req = mk("GET", "/a%00b.txt", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "400 Bad Request: NUL byte in path");
}

/// The hidden-file guard runs on the **decoded** path: an encoded
/// `h` does not hide the file.
#[tokio::test]
async fn serve_file_hidden_file_after_decoding_is_forbidden() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".hidden"), b"secret").unwrap();
    let req = mk("GET", "/.%68idden", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert!(resp.status_line.starts_with("403"));
}

// ── The body ──────────────────────────────────────────────────

/// A body that is bigger than the threshold is streamed: the reader
/// never holds more than one chunk, and it never reads the whole
/// source to produce the first chunk.
#[tokio::test]
async fn file_backend_streams_large_file_without_full_read() {
    let data: Vec<u8> = (0..4 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let counter = Arc::new(AtomicUsize::new(0));
    let reader = CountingReader {
        data: data.clone(),
        pos: 0,
        read_bytes: counter.clone(),
    };
    let mut reader = FileChunkReader::from_reader(reader, data.len() as u64);

    let first = reader
        .next_chunk()
        .await
        .expect("the first chunk")
        .expect("a chunk");
    assert!(
        first.len() <= FILE_STREAM_CHUNK_SIZE,
        "a chunk is bigger than the chunk size"
    );
    assert!(
        counter.load(Ordering::SeqCst) <= FILE_STREAM_CHUNK_SIZE,
        "the source was read past the first chunk: {} bytes",
        counter.load(Ordering::SeqCst)
    );

    let mut out = first;
    while let Some(chunk) = reader.next_chunk().await.expect("a chunk") {
        assert!(
            chunk.len() <= FILE_STREAM_CHUNK_SIZE,
            "a chunk is bigger than the chunk size"
        );
        out.extend_from_slice(&chunk);
    }
    assert_eq!(out, data, "the chunks do not carry the whole file");
}

/// A body that fits in the threshold is buffered: one read, one
/// write.
#[tokio::test]
async fn file_body_buffers_a_file_below_the_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let content = b"hello world".to_vec();
    std::fs::write(dir.path().join("a.txt"), &content).unwrap();
    let req = mk("GET", "/a.txt", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "200 OK");
    match &resp.body {
        ResponseBody::Bytes(bytes) => assert_eq!(bytes, &content),
        other => panic!("the body must be buffered, got {other:?}"),
    }
}

/// A range over a big file is streamed, and it streams **the range**
/// — the bytes before it are never read.
#[tokio::test]
async fn file_body_range_on_a_large_file_streams_only_the_range() {
    let dir = tempfile::tempdir().unwrap();
    let size = 1024 * 1024;
    let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    std::fs::write(dir.path().join("big.bin"), &data).unwrap();
    let req = mk("GET", "/big.bin", &[("Range", "bytes=1024-1048575")], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(resp.status_line, "206 Partial Content");
    match &resp.body {
        ResponseBody::File { path, offset, len } => {
            assert_eq!(path, &dir.path().join("big.bin"));
            assert_eq!(*offset, 1024);
            assert_eq!(*len, (size - 1024) as u64);
        }
        other => panic!("the body must be streamed, got {other:?}"),
    }
}

// ── Helpers ───────────────────────────────────────────────────

/// The value of the first response header called `name`.
fn header<'a>(resp: &'a HttpResponse, name: &str) -> Option<&'a str> {
    resp.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// The bytes of a buffered response body.
fn body_bytes(resp: &HttpResponse) -> &[u8] {
    match &resp.body {
        ResponseBody::Bytes(bytes) => bytes,
        ResponseBody::File { .. } => panic!("the body is not buffered"),
    }
}

/// The `ETag` the gateway gives the file at `path`.
fn etag_of(path: &std::path::Path) -> String {
    let meta = std::fs::metadata(path).expect("the file exists");
    let secs = meta
        .modified()
        .expect("the file has a modification time")
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("\"{}x{}\"", meta.len(), secs)
}

/// A source that counts how many bytes were read out of it.
struct CountingReader {
    /// The bytes the source carries.
    data: Vec<u8>,
    /// How far the source has been read.
    pos: usize,
    /// The counter the bytes are added to.
    read_bytes: Arc<AtomicUsize>,
}

impl tokio::io::AsyncRead for CountingReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let n = std::cmp::min(buf.remaining(), self.data.len() - self.pos);
        buf.put_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        self.read_bytes.fetch_add(n, Ordering::SeqCst);
        std::task::Poll::Ready(Ok(()))
    }
}

/// A path that does not decode into UTF-8 names no file the gateway
/// can serve: it is refused like an illegal escape.
#[tokio::test]
async fn serve_file_rejects_a_non_utf8_path() {
    let dir = tempfile::tempdir().unwrap();
    let req = mk("GET", "/%FF.html", &[], &[]);
    let resp = serve_file_target(&req, dir.path()).await;
    assert_eq!(
        resp.status_line,
        "400 Bad Request: invalid percent-encoding in path"
    );
}

/// A source that ends before the promised bytes says so: the reader
/// stops with a non-zero remainder, and the caller can tell the two
/// "the body is done" cases apart.
#[tokio::test]
async fn file_chunk_reader_reports_a_short_source() {
    let counter = Arc::new(AtomicUsize::new(0));
    let reader = CountingReader {
        data: vec![1u8; 10],
        pos: 0,
        read_bytes: counter.clone(),
    };
    let mut reader = FileChunkReader::from_reader(reader, 100);
    let mut delivered = 0usize;
    while let Some(chunk) = reader.next_chunk().await.expect("a chunk") {
        delivered += chunk.len();
    }
    assert_eq!(delivered, 10, "the source is shorter than the body");
    assert_eq!(
        reader.remaining(),
        90,
        "the reader must say that the body is short"
    );
}
