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

// I-8
#[test]
fn serve_file_rejects_traversal() {
    let dir = tempfile::tempdir().unwrap();
    let req = mk("GET", "/../escape", &[], &[]);
    let resp = serve_file_target(&req, dir.path());
    assert_eq!(resp.status_line, "400 Bad Request: path contains '..'");
}

// I-9
#[test]
fn serve_file_rejects_hidden() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".hidden"), b"secret").unwrap();
    let req = mk("GET", "/.hidden", &[], &[]);
    let resp = serve_file_target(&req, dir.path());
    assert!(resp.status_line.starts_with("403"));
}

// I-10
#[test]
fn serve_file_404_on_missing() {
    let dir = tempfile::tempdir().unwrap();
    let req = mk("GET", "/nope", &[], &[]);
    let resp = serve_file_target(&req, dir.path());
    assert!(resp.status_line.starts_with("404"));
}

// I-11
#[test]
fn serve_file_index_html() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.html"), b"<h1>hi</h1>").unwrap();
    let req = mk("GET", "/", &[], &[]);
    let resp = serve_file_target(&req, dir.path());
    assert_eq!(resp.status_line, "200 OK");
    assert_eq!(resp.body, b"<h1>hi</h1>");
}

// I-12
#[test]
fn serve_file_etag_304() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hi").unwrap();
    let meta = std::fs::metadata(dir.path().join("a.txt")).unwrap();
    let mtime = meta.modified().unwrap();
    let dur = mtime
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    let etag = format!("\"{}x{}\"", meta.len(), dur.as_secs());
    let req = mk("GET", "/a.txt", &[("If-None-Match", &etag)], &[]);
    let resp = serve_file_target(&req, dir.path());
    assert_eq!(resp.status_line, "304 Not Modified");
    assert!(resp.body.is_empty());
}

// I-13
#[test]
fn serve_file_range() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"0123456789").unwrap();
    let req = mk("GET", "/a.txt", &[("Range", "bytes=2-5")], &[]);
    let resp = serve_file_target(&req, dir.path());
    assert_eq!(resp.status_line, "206 Partial Content");
    assert_eq!(resp.body, b"2345");
}

// I-14
#[test]
fn serve_file_mime() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.html"), b"<h1>hi</h1>").unwrap();
    let req = mk("GET", "/a.html", &[], &[]);
    let resp = serve_file_target(&req, dir.path());
    let ct = resp
        .headers
        .iter()
        .find(|(k, _)| k == "Content-Type")
        .unwrap();
    assert!(ct.1.contains("text/html"));
}
