use super::*;

use crate::tunnel::connector::CONNECT_TIMEOUT;
use pangolin_core::parse_backend_to_target;

/// An upgrade outranks the streaming marker (issue #91): a client
/// that sends `Upgrade: websocket` **and** `Accept:
/// text/event-stream` is doing a WebSocket handshake, so it is
/// accounted as a WebSocket and not as an SSE stream.
///
/// The other three cells pin the classes that must not drift:
/// an upgrade alone is a WebSocket, the streaming marker alone is
/// a Stream, and a plain request is plain HTTP.
#[test]
fn traffic_kind_for_ranks_the_upgrade_over_the_streaming_marker() {
    use pangolin_core::TrafficKind;
    assert_eq!(traffic_kind_for(true, true), TrafficKind::Websocket);
    assert_eq!(traffic_kind_for(true, false), TrafficKind::Websocket);
    assert_eq!(traffic_kind_for(false, true), TrafficKind::Stream);
    assert_eq!(traffic_kind_for(false, false), TrafficKind::Http);
}

/// The streaming marker is read out of the request's own headers,
/// without copying them into an owned `Vec` first.
///
/// The header name is matched case-insensitively, the value as a
/// case-insensitive substring — and a value that is not valid
/// UTF-8 is read as an empty value, so a marker hiding in a
/// non-UTF-8 value does not match. That last cell is the trap:
/// unwrapping the conversion instead would panic on the request
/// path.
#[test]
fn is_streaming_headers_detects_the_marker_in_the_request_headers() {
    // The canonical marker on `Accept`. The name is spelled in
    // mixed case on purpose: the header map stores it lower-cased
    // anyway, and the rule matches the name case-insensitively.
    let mut header = RequestHeader::build("GET", b"/events", None).unwrap();
    header.insert_header("ACCEPT", "text/event-stream").unwrap();
    assert!(header.headers.contains_key("accept"));
    assert!(is_streaming_headers(&header.headers));

    // `Content-Type` carries the marker too, in a value that
    // mixes the marker with another type.
    let mut header = RequestHeader::build("GET", b"/events", None).unwrap();
    header
        .insert_header("Content-Type", "*/*, TEXT/EVENT-STREAM")
        .unwrap();
    assert!(is_streaming_headers(&header.headers));

    // An ordinary request is not a streaming one.
    let mut header = RequestHeader::build("GET", b"/api", None).unwrap();
    header.insert_header("Accept", "application/json").unwrap();
    assert!(!is_streaming_headers(&header.headers));

    // A request without any of the two header names is not a
    // streaming one either.
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header
        .insert_header("X-Accel-Buffering", "text/event-stream")
        .unwrap();
    assert!(!is_streaming_headers(&header.headers));

    // A value that is not valid UTF-8 reads as an empty value: the
    // marker inside it must not match.
    let mut header = RequestHeader::build("GET", b"/events", None).unwrap();
    header
        .insert_header(
            "Accept",
            HeaderValue::from_bytes(b"text/event-stream\xff").unwrap(),
        )
        .unwrap();
    assert!(!is_streaming_headers(&header.headers));
}

/// The `User-Agent` is read **in place** out of the request's own
/// headers — the request path must not copy it into the
/// per-request context (issue #224).
///
/// The truth table has four cells: a header that is there, a
/// header that is absent, a value that is not valid UTF-8, and a
/// value that is valid UTF-8 but not visible ASCII. The last two
/// are the traps: `HeaderValue::to_str` rejects anything outside
/// `0x20..=0x7e` plus tab, so both read as "no user agent" — as
/// they did when the value was copied into the request context.
/// Unwrapping the conversion instead would panic on the request
/// path.
#[test]
fn request_user_agent_reads_the_header_in_place() {
    // A request that carries a `User-Agent`.
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header.insert_header("User-Agent", "curl/8.0").unwrap();
    assert_eq!(request_user_agent(&header), Some("curl/8.0"));

    // The name is matched case-insensitively — the header map
    // stores the names lower-cased.
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header.insert_header("USER-AGENT", "wget").unwrap();
    assert_eq!(request_user_agent(&header), Some("wget"));

    // A request that carries none.
    let header = RequestHeader::build("GET", b"/", None).unwrap();
    assert_eq!(request_user_agent(&header), None);

    // A value that is not valid UTF-8 reads as "no user agent".
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header
        .insert_header(
            "User-Agent",
            HeaderValue::from_bytes(b"curl/8.0\xff").unwrap(),
        )
        .unwrap();
    assert_eq!(request_user_agent(&header), None);

    // Valid UTF-8, but not visible ASCII: dropped as well. A
    // non-ASCII byte is legal in a header value, so this cell is
    // reachable — it is not a malformed request.
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header
        .insert_header(
            "User-Agent",
            HeaderValue::from_bytes("ÜnicödeBot/1.0".as_bytes()).unwrap(),
        )
        .unwrap();
    assert_eq!(request_user_agent(&header), None);
}

/// The gateway and the core must never disagree about what a
/// streaming request is.
///
/// The gateway reads the headers it already holds; the core's
/// `is_streaming_request` reads an owned copy of the same
/// headers. Both apply the same per-header rule, and this pins
/// that they cannot drift apart — the rule has to have exactly
/// one home, or the two transports classify the same request
/// differently.
#[test]
fn is_streaming_headers_agree_with_the_core_rule() {
    // The headers of one request, per case. A name may repeat —
    // a request may carry several `Accept` headers.
    const CASES: &[&[(&str, &str)]] = &[
        &[("Accept", "text/event-stream")],
        &[("Accept", "TEXT/EVENT-STREAM")],
        &[("Accept", "application/json")],
        &[("Content-Type", "text/event-stream")],
        // The marker in a header that does not carry it.
        &[("X-Accel-Buffering", "text/event-stream")],
        // Two Accept headers: one of them carries the marker.
        &[
            ("Accept", "application/json"),
            ("Accept", "text/event-stream"),
        ],
        // No header at all.
        &[],
    ];

    for case in CASES {
        let mut header = RequestHeader::build("GET", b"/events", None).unwrap();
        for &(name, value) in *case {
            // `append_header`, not `insert_header`: the latter
            // replaces every value under the name, so the case
            // with two `Accept` headers would collapse into one.
            header.append_header(name, value).unwrap();
        }

        // The owned copy the core's entry point takes.
        let request = HttpRequest {
            method: "GET".into(),
            target: "/events".into(),
            version: "HTTP/1.1".into(),
            headers: header
                .headers
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_string(),
                        value.to_str().unwrap_or("").to_string(),
                    )
                })
                .collect(),
            body: Vec::new(),
        };

        assert_eq!(
            is_streaming_headers(&header.headers),
            pangolin_core::is_streaming_request(&request),
            "the gateway and the core disagree on {case:?}",
        );
    }

    // The repeated-header case has to be a repeated header: a
    // rule that only looked at the first value would answer the
    // same, and the agreement above would prove nothing.
    let mut header = RequestHeader::build("GET", b"/events", None).unwrap();
    header.append_header("Accept", "application/json").unwrap();
    header.append_header("Accept", "text/event-stream").unwrap();
    assert_eq!(header.headers.get_all("accept").iter().count(), 2);
    assert!(is_streaming_headers(&header.headers));
}

/// The four gateway headers are always written — an illegal value
/// must not make the header disappear, because a backend cannot
/// tell an absent header from an empty one (issue #131).
#[test]
fn an_illegal_header_value_still_yields_a_present_header() {
    // A bot id the operator wrote by hand can carry characters a
    // header value may not.
    assert_eq!(
        legal_header_value("P-Known-Bot", "gpt\nbot"),
        HeaderValue::from_static("")
    );
    // An ordinary value is written as-is.
    assert_eq!(
        legal_header_value("P-Known-Bot", "googlebot"),
        HeaderValue::from_static("googlebot")
    );
    // An empty value is legal and stays empty.
    assert_eq!(
        legal_header_value("P-Known-Bot", ""),
        HeaderValue::from_static("")
    );
}

/// The proxy context the policy rules read.
fn policy_ctx<'a>(
    host_mode: pangolin_core::types::HostMode,
    host_custom: Option<&'a str>,
    peer_ip: Option<&'a str>,
) -> ProxyCtx<'a> {
    ProxyCtx {
        original_host: "public.example.com",
        original_scheme: Scheme::Http,
        host_mode,
        host_custom,
        peer_ip,
    }
}

/// `host_mode = Backend`: the `Host` header becomes the
/// backend's authority — the executor dials the backend, so the
/// backend is who the request is for.
#[test]
fn the_host_header_becomes_the_backend_authority() {
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header.insert_header("Host", "public.example.com").unwrap();
    rewrite_upstream_headers(
        &mut header,
        &policy_ctx(pangolin_core::types::HostMode::Backend, None, None),
        Some("backend.internal:8080"),
    );
    assert_eq!(header.headers.get("host").unwrap(), "backend.internal:8080");
}

/// `host_mode = Custom`: the `Host` header becomes the site's own
/// value.
#[test]
fn the_host_header_becomes_the_custom_value() {
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header.insert_header("Host", "public.example.com").unwrap();
    rewrite_upstream_headers(
        &mut header,
        &policy_ctx(
            pangolin_core::types::HostMode::Custom,
            Some("custom.example.com"),
            None,
        ),
        None,
    );
    assert_eq!(header.headers.get("host").unwrap(), "custom.example.com");
}

/// `host_mode = Passthrough`: the client's `Host` survives.
#[test]
fn the_passthrough_mode_keeps_the_clients_host() {
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header.insert_header("Host", "public.example.com").unwrap();
    rewrite_upstream_headers(
        &mut header,
        &policy_ctx(pangolin_core::types::HostMode::Passthrough, None, None),
        None,
    );
    assert_eq!(header.headers.get("host").unwrap(), "public.example.com");
}

/// The `X-Forwarded-*` family carries the hop path: the peer
/// address, the public host and the scheme.
#[test]
fn the_forwarded_family_carries_the_hop_path() {
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header.insert_header("Host", "public.example.com").unwrap();
    rewrite_upstream_headers(
        &mut header,
        &policy_ctx(
            pangolin_core::types::HostMode::Passthrough,
            None,
            Some("203.0.113.9"),
        ),
        None,
    );
    assert_eq!(
        header.headers.get("x-forwarded-for").unwrap(),
        "203.0.113.9"
    );
    assert_eq!(
        header.headers.get("x-forwarded-host").unwrap(),
        "public.example.com"
    );
    assert_eq!(header.headers.get("x-forwarded-proto").unwrap(), "http");
}

/// A chain the client sent is **appended to**, not replaced.
#[test]
fn the_forwarded_chain_is_appended_to() {
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header
        .insert_header("X-Forwarded-For", "198.51.100.1")
        .unwrap();
    rewrite_upstream_headers(
        &mut header,
        &policy_ctx(
            pangolin_core::types::HostMode::Passthrough,
            None,
            Some("203.0.113.9"),
        ),
        None,
    );
    assert_eq!(
        header.headers.get("x-forwarded-for").unwrap(),
        "198.51.100.1, 203.0.113.9"
    );
}

/// A chain that already ends with the hop is left alone — the
/// policy never adds the same address twice.
#[test]
fn the_forwarded_chain_is_not_repeated() {
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header
        .insert_header("X-Forwarded-For", "198.51.100.1, 203.0.113.9")
        .unwrap();
    rewrite_upstream_headers(
        &mut header,
        &policy_ctx(
            pangolin_core::types::HostMode::Passthrough,
            None,
            Some("203.0.113.9"),
        ),
        None,
    );
    assert_eq!(
        header.headers.get("x-forwarded-for").unwrap(),
        "198.51.100.1, 203.0.113.9"
    );
}

/// The client's own headers are neither overwritten nor lost: a
/// multi-value `Via`, an RFC 7239 `Forwarded` chain and a
/// `Cookie` all survive the rewrite.
#[test]
fn the_clients_own_headers_survive_the_rewrite() {
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header.insert_header("Host", "public.example.com").unwrap();
    header.append_header("Via", "1.1 proxy-a").unwrap();
    header.append_header("Via", "1.1 proxy-b").unwrap();
    header
        .insert_header("Forwarded", "for=198.51.100.1;proto=http")
        .unwrap();
    header.insert_header("Cookie", "session=abc").unwrap();

    rewrite_upstream_headers(
        &mut header,
        &policy_ctx(
            pangolin_core::types::HostMode::Backend,
            None,
            Some("203.0.113.9"),
        ),
        Some("backend.internal:8080"),
    );

    let via: Vec<&str> = header
        .headers
        .get_all("via")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(via, vec!["1.1 proxy-a", "1.1 proxy-b"]);
    assert_eq!(
        header.headers.get("forwarded").unwrap(),
        "for=198.51.100.1;proto=http"
    );
    assert_eq!(header.headers.get("cookie").unwrap(), "session=abc");
}

/// The four gateway headers the downstream request already
/// carried reach the backend unchanged.
#[test]
fn the_gateway_headers_are_passed_through() {
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header.insert_header("Host", "public.example.com").unwrap();
    header.insert_header("P-Known-Bot", "googlebot").unwrap();
    header.insert_header("P-Client-Ip", "198.51.100.1").unwrap();
    header.insert_header("P-Client-Country", "DE").unwrap();
    header.insert_header("P-Client-Region", "BE").unwrap();

    rewrite_upstream_headers(
        &mut header,
        &policy_ctx(
            pangolin_core::types::HostMode::Backend,
            None,
            Some("203.0.113.9"),
        ),
        Some("backend.internal:8080"),
    );

    assert_eq!(header.headers.get("p-known-bot").unwrap(), "googlebot");
    assert_eq!(header.headers.get("p-client-ip").unwrap(), "198.51.100.1");
    assert_eq!(header.headers.get("p-client-country").unwrap(), "DE");
    assert_eq!(header.headers.get("p-client-region").unwrap(), "BE");
}

/// A header value that is not visible ASCII survives the
/// rewrite.
///
/// The rewrite used to materialise every header into a
/// `Vec<(String, String)>` with `to_str().unwrap_or("")`, so a
/// value that was not visible ASCII was **blanked** on its way
/// upstream (issue #253). The rewrite no longer converts the
/// values it does not touch.
#[test]
fn a_header_value_that_is_not_visible_ascii_survives() {
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header.insert_header("Host", "public.example.com").unwrap();
    header
        .insert_header("X-Custom", HeaderValue::from_bytes(b"caf\xc3\xa9").unwrap())
        .unwrap();

    rewrite_upstream_headers(
        &mut header,
        &policy_ctx(
            pangolin_core::types::HostMode::Passthrough,
            None,
            Some("203.0.113.9"),
        ),
        None,
    );

    assert_eq!(
        header.headers.get("x-custom").unwrap().as_bytes(),
        b"caf\xc3\xa9"
    );
}

/// The host is extracted **once** per request (issue #253).
///
/// The upstream hooks read the host from the request state, so
/// they never ask the session again.
#[test]
fn the_host_is_extracted_once() {
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header.insert_header("Host", "public.example.com").unwrap();

    let mut ctx = RequestState::default();
    ctx.host = extract_host(&header, &mut ctx);
    assert_eq!(ctx.host, "public.example.com");
    assert_eq!(ctx.host_extractions, 1, "one extraction, one count");
}

/// A request without a `Host` header falls back to the
/// authority — the HTTP/2 `:authority` pseudo-header, which
/// pingora has already turned into the request's URI.
#[test]
fn the_host_falls_back_to_the_authority() {
    let header = RequestHeader::build("GET", b"/", None).unwrap();
    let mut ctx = RequestState::default();
    assert_eq!(extract_host(&header, &mut ctx), "");
    assert_eq!(ctx.host_extractions, 1);
}

/// A gateway with one site, so the routing revision has an entry
/// to resolve.
async fn gateway_with_site(backend: &str) -> (Arc<App>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("pangolin.db");
    {
        let mut conn = rusqlite::Connection::open(&db_path).expect("open db");
        pangolin_core::db::migrate(&mut conn).expect("migrate");
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO sites (name, backend, enabled, host_mode, host_custom, created_at, updated_at) \
                 VALUES (?1, ?2, 1, 'passthrough', NULL, ?3, ?3)",
                rusqlite::params!["site", backend, now],
        )
        .expect("insert site");
        conn.execute(
            "INSERT INTO domains (domain, site_name, enabled, created_at) \
                 VALUES (?1, ?2, 1, ?3)",
            rusqlite::params!["site.example.com", "site", now],
        )
        .expect("insert domain");
    }
    let app = Arc::new(
        pangolin_core::App::new(
            &db_path,
            pangolin_core::config::Config::default(),
            pangolin_core::CertManager::default(),
        )
        .expect("build app"),
    );
    (app, dir)
}

/// The upstream peer is built from the request's target — the one
/// `request_filter` resolved from **one** routing revision
/// (issue #253).
///
/// A reload that publishes a new revision while the request is in
/// flight must not move the request to another backend: the
/// request was routed by the revision it started with.
#[tokio::test]
async fn the_upstream_peer_uses_the_targets_routing_revision() {
    let (app, _dir) = gateway_with_site("http://127.0.0.1:8080").await;

    // The routing entry, resolved the way `request_filter`
    // resolves it.
    let revision = app.indexes.load_full();
    let site = pangolin_core::index::lookup_site(&revision, "site.example.com")
        .expect("the site is in the revision");
    let (tun_name, target) = parse_backend_to_target(&site.backend).expect("the backend parses");
    let mut ctx = RequestState {
        tun_name: Arc::from(tun_name),
        target: Some(Arc::new(target)),
        ..Default::default()
    };

    // The site's backend is changed and a **new** revision is
    // published while the request is in flight.
    {
        let mut changed = (*site).clone();
        changed.backend = "http://127.0.0.1:9999".into();
        app.with_db_res(move |db| pangolin_core::db::upsert_site(db, &changed))
            .await
            .expect("update the site");
    }
    app.reload_indexes().await;

    // The request still goes to the backend it was routed to.
    let resolver = Arc::new(BackendResolver::from_system_conf().expect("the system resolver"));
    let peer = upstream_peer_for(&app, &resolver, &TunnelConnectorCache::new(), &mut ctx)
        .await
        .expect("the peer is built");
    assert_eq!(
        peer_address(&peer),
        "127.0.0.1:8080",
        "the request must keep the backend of the revision it started with"
    );
}

/// A backend addressed by an **IPv6 literal** gets a peer that
/// carries the address (issue #253).
///
/// The peer used to be built from the string `::1:8080`, which is
/// not an address — pingora's peer constructor resolves its
/// argument and **panics** when that fails.
#[tokio::test]
async fn an_ipv6_backend_gets_an_ipv6_peer() {
    let (app, _dir) = gateway_with_site("http://[::1]:8080").await;

    let revision = app.indexes.load_full();
    let site = pangolin_core::index::lookup_site(&revision, "site.example.com")
        .expect("the site is in the revision");
    let (tun_name, target) = parse_backend_to_target(&site.backend).expect("the backend parses");
    let mut ctx = RequestState {
        tun_name: Arc::from(tun_name),
        target: Some(Arc::new(target)),
        ..Default::default()
    };

    let resolver = Arc::new(BackendResolver::from_system_conf().expect("the system resolver"));
    let peer = upstream_peer_for(&app, &resolver, &TunnelConnectorCache::new(), &mut ctx)
        .await
        .expect("the peer is built");
    assert_eq!(
        peer_address(&peer),
        "[::1]:8080",
        "the peer must carry the IPv6 address"
    );
}

/// A backend whose name does not resolve is an **error**, not a
/// panic (issue #253).
#[tokio::test]
async fn a_backend_that_does_not_resolve_is_an_error() {
    let (app, _dir) = gateway_with_site("http://nowhere.invalid:8080").await;

    let revision = app.indexes.load_full();
    let site = pangolin_core::index::lookup_site(&revision, "site.example.com")
        .expect("the site is in the revision");
    let (tun_name, target) = parse_backend_to_target(&site.backend).expect("the backend parses");
    let mut ctx = RequestState {
        tun_name: Arc::from(tun_name),
        target: Some(Arc::new(target)),
        ..Default::default()
    };

    let resolver = Arc::new(BackendResolver::from_system_conf().expect("the system resolver"));
    let err = upstream_peer_for(&app, &resolver, &TunnelConnectorCache::new(), &mut ctx)
        .await
        .expect_err("the name does not resolve");
    let message = err.to_string();
    assert!(
        message.contains("nowhere.invalid"),
        "the error must name the backend: {message}"
    );
}

/// The access-log entry takes **ownership** of the request's
/// strings (issue #253).
///
/// The entry used to be built by copying every string out of the
/// request state. The strings are **moved** now, so the request
/// path makes no copy of them — and the traffic sample reads them
/// from the entry afterwards.
#[tokio::test]
async fn the_access_log_entry_takes_ownership_of_the_request_strings() {
    let (app, _dir) = gateway_with_site("http://127.0.0.1:8080").await;

    let mut ctx = RequestState {
        method: "GET".to_string(),
        path: "/api".to_string(),
        host: "site.example.com".to_string(),
        backend: Arc::from("direct:127.0.0.1:8080"),
        log_client_ip: Some("203.0.113.7".to_string()),
        ..Default::default()
    };
    record_access_log(&app, &mut ctx, 200, Some("curl/8.0"));

    // The strings were moved out of the request state …
    assert!(ctx.method.is_empty(), "the method was moved");
    assert!(ctx.path.is_empty(), "the path was moved");
    assert!(ctx.host.is_empty(), "the host was moved");
    assert!(ctx.log_client_ip.is_none(), "the client IP was moved");
    // … except the backend, which is a **shared** handle: the label
    // was computed with the routing revision, and the entry copies
    // it (issue #338).
    assert_eq!(&*ctx.backend, "direct:127.0.0.1:8080");

    // … and the entry carries them unchanged.
    let entry = ctx.entry.expect("the entry is kept for the traffic sample");
    assert_eq!(entry.method, "GET");
    assert_eq!(entry.path, "/api");
    assert_eq!(entry.host, "site.example.com");
    assert_eq!(entry.backend, "direct:127.0.0.1:8080");
    assert_eq!(entry.client_ip, "203.0.113.7");
    assert_eq!(entry.user_agent.as_deref(), Some("curl/8.0"));
    assert_eq!(entry.status, 200);
}

/// The address a peer carries, as text.
fn peer_address(peer: &HttpPeer) -> String {
    use pingora::protocols::l4::socket::SocketAddr as PgSocketAddr;
    match peer._address {
        PgSocketAddr::Inet(sa) => sa.to_string(),
        #[cfg(unix)]
        _ => "unix".to_string(),
    }
}

/// A UTF-8 request target gets the backend's path prefix, and
/// keeps its query string.
#[test]
fn prepend_base_path_prefixes_a_utf8_target() {
    let mut header = RequestHeader::build("GET", b"/api/users?page=2", None).unwrap();
    prepend_base_path(&mut header, "/apis").unwrap();
    assert_eq!(header.raw_path(), b"/apis/api/users?page=2");
}

/// A request target that is not valid UTF-8 is forwarded byte for
/// byte: the prefix is **not** applied, because applying it would
/// replace the original bytes with their lossy rendering.
///
/// This is the one branch the pingora 0.9 migration added
/// (issue #189) — `set_uri` drops the stored target bytes, so the
/// guard has to keep the request alone.
#[test]
fn prepend_base_path_leaves_a_non_utf8_target_alone() {
    let mut header = RequestHeader::build("GET", b"/\xff", None).unwrap();
    prepend_base_path(&mut header, "/apis").unwrap();
    assert_eq!(header.raw_path(), b"/\xff");
}

// ── The tun log (issue #293) ────────────────────────────────────────

/// A request state as `request_filter` leaves it for a tun
/// backend.
fn tun_request_state() -> RequestState {
    RequestState {
        method: "GET".into(),
        path: "/api/widgets".into(),
        host: "widgets.example.com".into(),
        backend: "tun:office".into(),
        log_client_ip: Some("203.0.113.42".into()),
        tun_name: "office".into(),
        target: Some(Arc::new(BackendTarget::Http {
            host: "10.0.0.7".into(),
            port: 8080,
            base_path: String::new(),
        })),
        ..Default::default()
    }
}

/// A request that went through a tun is in the tun log (issue
/// #293) — with the tun's name and the backend it was dialled
/// for.
#[tokio::test]
async fn a_tun_request_produces_a_tun_log_row() {
    let (app, _dir) = gateway_with_site("http://127.0.0.1:8080").await;
    let mut ctx = tun_request_state();

    record_access_log(&app, &mut ctx, 200, Some("curl/8.0"));

    let rows = app.recent_tun_log();
    assert_eq!(rows.len(), 1, "the tun request must leave one row");
    let row = &rows[0];
    assert_eq!(row.kind, pangolin_core::TunLogKind::Request);
    assert_eq!(row.tun, "office");
    assert_eq!(row.target.as_deref(), Some("10.0.0.7:8080"));
    assert_eq!(row.method.as_deref(), Some("GET"));
    assert_eq!(row.path.as_deref(), Some("/api/widgets"));
    assert_eq!(row.host.as_deref(), Some("widgets.example.com"));
    assert_eq!(row.status, Some(200));
    assert_eq!(row.client_ip.as_deref(), Some("203.0.113.42"));
}

/// A request the **edge cache** answered never touched the
/// tunnel, so it is not a tun row (issue #293, R9).
///
/// A cache that was asked and answered by the origin
/// (`ctx.cache_enabled` is true and `ctx.cache_hit` is false)
/// *did* travel the tunnel, and it stays a tun row.
#[tokio::test]
async fn a_cache_hit_produces_no_tun_log_row() {
    let (app, _dir) = gateway_with_site("http://127.0.0.1:8080").await;

    let mut hit = tun_request_state();
    hit.cache_enabled = true;
    hit.cache_hit = true;
    record_access_log(&app, &mut hit, 200, Some("curl/8.0"));
    assert!(
        app.recent_tun_log().is_empty(),
        "a request the cache answered never touched the tunnel"
    );

    let mut miss = tun_request_state();
    miss.cache_enabled = true;
    miss.cache_hit = false;
    record_access_log(&app, &mut miss, 200, Some("curl/8.0"));
    assert_eq!(
        app.recent_tun_log().len(),
        1,
        "a request the origin answered did travel the tunnel"
    );
}

/// A direct request is not a tun row: there is no tun in it.
#[tokio::test]
async fn a_direct_request_produces_no_tun_log_row() {
    let (app, _dir) = gateway_with_site("http://127.0.0.1:8080").await;
    let mut ctx = RequestState {
        method: "GET".into(),
        path: "/".into(),
        host: "site.example.com".into(),
        backend: "direct:127.0.0.1:8080".into(),
        ..Default::default()
    };
    record_access_log(&app, &mut ctx, 200, Some("curl/8.0"));
    assert!(app.recent_tun_log().is_empty());
}

/// The gateway's own refusal of a tun request — a `file://`
/// backend behind a tun — is an `unsupported_backend` row with
/// the request's own fields (issue #293).
#[tokio::test]
async fn a_tun_refusal_produces_an_unsupported_backend_row() {
    let (app, _dir) = gateway_with_site("http://127.0.0.1:8080").await;
    let mut ctx = tun_request_state();
    ctx.target = Some(Arc::new(BackendTarget::File {
        doc_root: std::path::PathBuf::from("/srv/www"),
    }));

    record_tun_refusal(
        &app,
        &ctx,
        501,
        "a file:// backend cannot be served through a tunnel",
    );

    let rows = app.recent_tun_log();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.kind, pangolin_core::TunLogKind::Error);
    assert_eq!(
        row.error_kind.as_deref(),
        Some(error_kind::UNSUPPORTED_BACKEND)
    );
    assert_eq!(row.status, Some(501));
    assert_eq!(row.method.as_deref(), Some("GET"));
    assert_eq!(row.path.as_deref(), Some("/api/widgets"));
    assert!(
        row.target.is_none(),
        "a file:// backend has no authority to dial: {row:?}"
    );
}

/// Every upstream peer carries the gateway's timeouts (issue #325).
///
/// The three paths that build a peer — the direct HTTP one, the direct
/// HTTPS one and the tunnel one — go through [`upstream_peer`], so the
/// semantics of a backend do not depend on how it is reached.
///
/// **No read and no write timeout**: an SSE stream, a WebSocket and a
/// slow upload have to survive as long as the client keeps them open
/// (see `real_e2e_direct_sse_streams_through`).
#[test]
fn upstream_peers_carry_the_connect_timeouts_and_no_read_timeout() {
    let peer = upstream_peer(
        std::net::SocketAddr::from(([127, 0, 0, 1], 8080)),
        false,
        "",
    );

    assert_eq!(
        peer.options.connection_timeout,
        Some(UPSTREAM_CONNECTION_TIMEOUT),
        "the TCP connect has to be bounded"
    );
    assert_eq!(
        peer.options.total_connection_timeout,
        Some(UPSTREAM_TOTAL_CONNECTION_TIMEOUT),
        "the whole setup has to be bounded"
    );
    assert_eq!(
        peer.options.idle_timeout,
        Some(UPSTREAM_IDLE_TIMEOUT),
        "a pooled connection may not idle for ever"
    );
    assert_eq!(
        peer.options.read_timeout, None,
        "a read timeout would kill an SSE stream"
    );
    assert_eq!(
        peer.options.write_timeout, None,
        "a write timeout would kill a slow upload"
    );
}

/// The tunnel path carries its **own** budget for the whole setup.
///
/// The tunnel's CONNECT exchange is bounded by the connector itself
/// (`CONNECT_TIMEOUT`), and that error carries the tunnel's own
/// classification (`connect_timeout`). pingora's
/// `total_connection_timeout` wraps the whole `custom_l4` connect, so
/// a smaller value would pre-empt the connector's timeout: the
/// request would fail with pingora's generic `ConnectTimedout` and
/// the tun log would lose its classification (issue #293).
///
/// So the tunnel peer's total has to be **above** the connector's own
/// budget — this is the regression test for that.
#[tokio::test]
async fn the_tunnel_peer_keeps_the_connectors_own_budget() {
    let (app, _dir) = gateway_with_site("office:http://backend.internal:9000").await;

    let target = BackendTarget::Http {
        host: "backend.internal".to_string(),
        port: 9000,
        base_path: String::new(),
    };
    let peer = tunnel_peer(&app, &TunnelConnectorCache::new(), "office", &target)
        .expect("the tunnel peer");

    assert_eq!(
        peer.options.connection_timeout,
        Some(UPSTREAM_CONNECTION_TIMEOUT)
    );
    let total = peer
        .options
        .total_connection_timeout
        .expect("the tunnel peer bounds the whole setup");
    assert!(
        total > CONNECT_TIMEOUT,
        "the peer's total ({total:?}) must not pre-empt the connector's \
         own budget ({CONNECT_TIMEOUT:?}) — the connector's error carries \
         the tunnel's classification"
    );
    assert_eq!(peer.options.idle_timeout, Some(UPSTREAM_IDLE_TIMEOUT));
    assert_eq!(peer.options.read_timeout, None);
    assert_eq!(peer.options.write_timeout, None);
}

/// Two requests for the same backend share one connector (issue #347).
///
/// The connector of a tun backend never changes — it holds the tun's
/// **name**, not a session — so the gateway builds one per
/// `(tun, host, port, scheme)` and keeps it for the life of the
/// generation. Building one per request cost two strings and an
/// `Arc` on every request.
#[tokio::test]
async fn tunnel_peer_reuses_cached_connector() {
    let (app, _dir) = gateway_with_site("office:http://backend.internal:9000").await;
    let cache = TunnelConnectorCache::new();
    let target = BackendTarget::Http {
        host: "backend.internal".to_string(),
        port: 9000,
        base_path: String::new(),
    };

    let first = tunnel_peer(&app, &cache, "office", &target).expect("the tunnel peer");
    let second = tunnel_peer(&app, &cache, "office", &target).expect("the tunnel peer");

    let first = first.options.custom_l4.expect("the first connector");
    let second = second.options.custom_l4.expect("the second connector");
    assert!(
        Arc::ptr_eq(&first, &second),
        "the same backend must reuse the same connector"
    );
}

/// The cached connector holds no session (issue #347).
///
/// The active session is looked up when the connector **connects**, so
/// a tun that goes offline and comes back is picked up by the next
/// connect — and the cached entry stays valid across the churn. That
/// is why the cache needs no invalidation logic, and why it cannot be
/// keyed by the session: an active session can be replaced from
/// outside the gateway's tunnel code.
#[tokio::test]
async fn the_cached_connector_survives_a_session_churn() {
    let (app, _dir) = gateway_with_site("office:http://backend.internal:9000").await;
    let cache = TunnelConnectorCache::new();
    let target = BackendTarget::Http {
        host: "backend.internal".to_string(),
        port: 9000,
        base_path: String::new(),
    };

    let before = tunnel_peer(&app, &cache, "office", &target)
        .expect("the tunnel peer")
        .options
        .custom_l4
        .expect("the connector");

    // The tun comes online, goes offline, and comes back.
    for _ in 0..2 {
        let session = pangolin_core::TunSession::new(
            "office",
            pangolin_tun::TransportKind::Quic,
            "127.0.0.1:1234".parse().expect("an address"),
            None,
            None,
        );
        let registration = app.register_tun_session(session, None);
        app.remove_tun_session(registration.id);
    }

    let after = tunnel_peer(&app, &cache, "office", &target)
        .expect("the tunnel peer")
        .options
        .custom_l4
        .expect("the connector");
    assert!(
        Arc::ptr_eq(&before, &after),
        "a session change must not invalidate the cached connector"
    );
}

/// Two backends that differ only by host do not share a connector.
///
/// The cache's bucket is found with the peer group key, and the
/// bucket is compared against the whole four-tuple — so a hash
/// collision cannot hand a request another backend's connector.
#[tokio::test]
async fn two_backends_do_not_share_a_connector() {
    let (app, _dir) = gateway_with_site("office:http://backend.internal:9000").await;
    let cache = TunnelConnectorCache::new();

    let first = BackendTarget::Http {
        host: "backend.internal".to_string(),
        port: 9000,
        base_path: String::new(),
    };
    let second = BackendTarget::Http {
        host: "other.internal".to_string(),
        port: 9000,
        base_path: String::new(),
    };

    let a = tunnel_peer(&app, &cache, "office", &first)
        .expect("the tunnel peer")
        .options
        .custom_l4
        .expect("the connector");
    let b = tunnel_peer(&app, &cache, "office", &second)
        .expect("the tunnel peer")
        .options
        .custom_l4
        .expect("the connector");
    assert!(
        !Arc::ptr_eq(&a, &b),
        "two backends must not share a connector"
    );
}

/// Concurrent requests for a new backend share one connector.
///
/// The cache takes the bucket for writing before it fills it, so two
/// requests that miss at the same moment cannot leave two connectors
/// behind for the same backend — the second one finds the first one's
/// connector and uses that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_misses_share_one_connector() {
    let (app, _dir) = gateway_with_site("office:http://backend.internal:9000").await;
    let cache = Arc::new(TunnelConnectorCache::new());
    let key = tunnel_group_key("office", "backend.internal", 9000, false);

    let mut tasks = Vec::new();
    for _ in 0..8 {
        let app = app.clone();
        let cache = cache.clone();
        tasks.push(tokio::spawn(async move {
            cache.connector(&app, "office", "backend.internal", 9000, false, key)
        }));
    }

    let mut connectors = Vec::new();
    for task in tasks {
        connectors.push(task.await.expect("the task finished"));
    }
    for connector in &connectors {
        assert!(
            Arc::ptr_eq(&connectors[0], connector),
            "every request for the same backend must get the same connector"
        );
    }
}

/// A file body the gateway cannot read is a 500 — and it becomes one
/// **before** the answer is logged.
///
/// The file backend announces a 200 for a file it has not opened yet,
/// and the open is what finds out that the file cannot be read. The
/// access log carries the status the client receives, so the open
/// has to happen before the log is written (issue #332).
#[tokio::test]
async fn a_file_body_that_cannot_be_opened_becomes_a_500() {
    let (status_line, headers, source) = open_response_body(
        "200 OK".into(),
        vec![("Content-Length".into(), "10".into())],
        ResponseBody::File {
            path: std::path::PathBuf::from("/nonexistent/pangolin/file"),
            offset: 0,
            len: 10,
        },
    )
    .await;

    assert!(
        status_line.starts_with("500 "),
        "a file that cannot be opened must be a 500, got {status_line:?}"
    );
    // The 500 carries its own length: the length the 200 announced
    // was the length of a body that is never sent.
    let announced: u64 = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
        .map(|(_, v)| v.parse().expect("a number"))
        .expect("the 500 announces its length");
    assert_eq!(announced, source.len());
}
