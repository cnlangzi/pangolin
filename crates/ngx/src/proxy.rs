//! HTTP proxy via pingora `ProxyHttp` trait.
//!
//! `AppProxy` implements `ProxyHttp` and handles domain-routed proxying.
//! `request_filter` short-circuits for the admin API and for `file://`
//! backends. Everything else — direct **and** tunnelled — goes
//! through pingora's normal upstream path.
//!
//! ## Architecture (issue #153 — the tunnel is a splice)
//!
//! `request_filter` does:
//!   1. ACME HTTP-01 short-circuit
//!   2. Site lookup
//!   3. Build a `BackendTarget` (Http / Https / File)
//!   4. Dispatch:
//!        - file:// direct → `serve_file_target` (pangolin-core)
//!        - everything else → fall through to pingora (return Ok(false))
//!
//! `upstream_peer` then picks the delivery path:
//!   - a direct backend → pingora's own TCP/TLS peer;
//!   - a tun backend   → a peer whose `custom_l4` connector opens a
//!     **tunnel byte stream** and writes the `CONNECT` instruction on
//!     it (see `crate::tunnel::connector`).
//!
//! Because the tunnel is a splice, pingora's HTTP client writes the
//! client's request bytes into the stream and reads the backend's
//! bytes out of it. There is exactly **one** HTTP path for every
//! backend, and the tun never speaks HTTP.
//!
//! `upstream_request_filter` (called by pingora on every upstream
//! request, tunnelled or not) runs `apply_proxy_policy`
//! (pangolin-core), so the Host header and the `X-Forwarded-*` set a
//! tunneled request carries are the same ones a direct request
//! carries.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http::HeaderMap;
use http::Method;
use http::header::HeaderValue;
use log::{debug, error, warn};
use pingora::cache::cache_control::CacheControl;
use pingora::cache::key::HashBinary;
use pingora::cache::{CacheKey, CacheMeta, NoCacheReason, RespCacheable};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::{HttpProxy, ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;
use pingora_core::apps::{HttpServerApp, ReusedHttpStream};
use pingora_core::prelude::*;
use pingora_core::protocols::http::ServerSession;
use pingora_core::server::ShutdownWatch;

use pangolin_core::tun_log::error_kind;
use pangolin_core::{
    BackendTarget, FileChunkReader, HeaderPolicy, HttpRequest, HttpResponse, ProxyCtx,
    ResponseBody, Scheme, TunLogEntry, TunLogKind, apply_proxy_policy, error_response,
    serve_file_target,
};

use crate::App;
use crate::backend_resolver::BackendResolver;
use crate::cache::{self, EdgeCache};
use crate::tunnel::connector::{TunnelConnectorCache, tun_error_kind, tunnel_group_key};

/// Longest `Referer` header value the gateway will look at.
///
/// The HTTP header parser already bounds the total header size, so
/// this is a second, tighter guard against a client making the
/// gateway copy a multi-kilobyte string on every request. Any real
/// linking URL is orders of magnitude shorter; a longer value is a
/// sign of abuse and is treated as "no referer".
const MAX_REFERRER_HEADER_LEN: usize = 4_096;

/// The `PURGE` method, as it arrives on the wire.
///
/// `http::Method` carries a constant for every standard method, and
/// `PURGE` is not one of them — it is a cache-control method, not a
/// standard one — so the gateway compares the method's text.
const PURGE_METHOD: &str = "PURGE";

// ─────────────────────────────────────────────────────────────────
//  The upstream timeouts (issue #325)
// ─────────────────────────────────────────────────────────────────

/// How long the gateway waits for the **TCP connection** to an
/// upstream.
///
/// Five seconds is the connect timeout the common reverse proxies
/// use (HAProxy's `connect` defaults to 5s). Without a timeout a
/// blackholed backend holds the request until the kernel gives up on
/// the SYN — about two minutes — and the client waits with it.
///
/// The timeout does not apply to the tunnel path: pingora's
/// `custom_l4` connector bypasses it (the tunnel's connector bounds
/// its own exchange — see [`TUNNEL_TOTAL_CONNECTION_TIMEOUT`]).
const UPSTREAM_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the whole connection setup may take: the TCP connection
/// **and** the TLS handshake.
///
/// Ten seconds covers the connect (five) plus a handshake on a loaded
/// backend. It bounds the **direct** paths; the tunnel path has its
/// own budget, below.
const UPSTREAM_TOTAL_CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the tunnel path's whole connection setup may take.
///
/// The tunnel's CONNECT exchange is bounded by the connector itself
/// (`CONNECT_TIMEOUT` in `tunnel/connector.rs`: the tun resolves and
/// dials the backend before it answers), and that error carries the
/// tunnel's own classification.
///
/// pingora's `total_connection_timeout` wraps the **whole**
/// `custom_l4` connect, so a *smaller* value here would pre-empt the
/// connector's timeout: the request would fail with pingora's generic
/// `ConnectTimedout` instead, and the tun log would lose its
/// `connect_timeout` classification (issue #293's contract).
///
/// The value is therefore the connector's own budget plus a margin:
/// the connector's timeout fires first and keeps its classification,
/// and this one is the backstop for a connector that hangs outside
/// it.
const TUNNEL_TOTAL_CONNECTION_TIMEOUT: Duration = Duration::from_secs(35);

/// How long an **idle** upstream connection stays in the keepalive
/// pool.
///
/// Thirty seconds is below the 60 seconds nginx keeps an idle
/// *upstream* connection, and well above the five seconds that would
/// rebuild the connection on every burst of traffic.
///
/// It constrains the **idle** pooled connections only: a connection
/// that carries a request is not touched by it, so a slow SSE stream
/// and a WebSocket are never killed by it.
const UPSTREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Apply the upstream timeouts to a peer.
///
/// The three paths that build an upstream peer — the direct HTTP one,
/// the direct HTTPS one and the tunnel one — all go through
/// [`upstream_peer`], so the semantics of a backend do not depend on
/// how it is reached.
///
/// **No read and no write timeout is set.** An SSE stream, a
/// WebSocket and a slow upload have to survive as long as the client
/// keeps them open (see `real_e2e_direct_sse_streams_through`), and a
/// read timeout would kill them. The timeouts here bound the *setup*
/// of a connection and the *idle* time of a pooled one.
fn apply_upstream_timeouts(peer: &mut HttpPeer) {
    peer.options.connection_timeout = Some(UPSTREAM_CONNECTION_TIMEOUT);
    peer.options.total_connection_timeout = Some(UPSTREAM_TOTAL_CONNECTION_TIMEOUT);
    peer.options.idle_timeout = Some(UPSTREAM_IDLE_TIMEOUT);
}

/// Build an upstream peer for a backend address.
///
/// The one constructor every path uses: the direct HTTP one, the
/// direct HTTPS one and the tunnel one. `sni` is the name the
/// certificate is issued for — empty for a plain-HTTP backend.
///
/// The address is a **numeric** one: pingora resolves the argument
/// of `HttpPeer::new` eagerly, and a name would be resolved on the
/// request path (or panic, when it does not resolve).
fn upstream_peer(addr: std::net::SocketAddr, tls: bool, sni: &str) -> HttpPeer {
    let mut peer = HttpPeer::new(addr, tls, sni.to_string());
    apply_upstream_timeouts(&mut peer);
    peer
}

// ─────────────────────────────────────────────────────────────────
//  AppProxy (pingora)
// ─────────────────────────────────────────────────────────────────

/// Per-request state for access logging (Issue #73).
/// Captures start time, method, path, host and backend so
/// [`record_access_log`] can build a fully populated
/// [`AccessLogEntry`](pangolin_core::AccessLogEntry).
///
/// The `User-Agent` is deliberately **not** one of them (issue #224):
/// the per-request context has to be `Send + Sync + 'static`, so it
/// cannot hold a borrow of *this* request's headers. The value is read
/// in place from the session by each of its consumers instead.
#[derive(Debug, Clone)]
pub struct RequestState {
    pub start: std::time::Instant,
    pub method: String,
    pub path: String,
    pub host: String,
    /// The backend the request was routed to: `tun:office` |
    /// `direct:1.2.3.4:8080` | `file://…`.
    ///
    /// The label is **precomputed** with the routing revision (issue
    /// #338), so the request path does not format it per request; the
    /// access-log entry copies it when it is built.
    pub backend: Arc<str>,
    /// The authoritative client IP, resolved **once** per request
    /// in `request_filter` (issue #115). `None` when there is no
    /// trusted source for it — behind a CDN / LB without the
    /// configured first-level header, the TCP peer is a proxy hop
    /// and must not be reported as the visitor.
    ///
    /// The same value feeds the `P-Client-Ip` header, the
    /// knownbots verification and (as the fallback) the access
    /// log, so all three agree by construction.
    pub client_ip: Option<std::net::IpAddr>,
    /// The access-log `client_ip` value: the authoritative client
    /// IP when there is one, otherwise the TCP peer.
    ///
    /// `None` until `request_filter` resolves it — and `None` for a
    /// request that never got that far, whose entry carries the
    /// literal `"unknown"` (issue #338). The value is **optional**
    /// because the default used to be an owned `"unknown"` that the
    /// routed path overwrote: an allocation per request for a string
    /// nobody read.
    pub log_client_ip: Option<String>,
    /// The TCP peer address, normalized (no port). This is the
    /// value appended to `X-Forwarded-For` — the hop path, not
    /// the visitor.
    pub peer_ip: Option<String>,
    /// Traffic side-channel classification. Written at site lookup
    /// so `logging` never re-takes the indexes lock.
    pub traffic_route: pangolin_core::TrafficRoute,
    pub traffic_kind: pangolin_core::TrafficKind,
    /// The **effective** provider of the site that serves the
    /// request: `direct`, `cloudflare` or `custom_lb`.
    ///
    /// Read once, with the routing revision the site lookup already
    /// holds, and carried here because the response filter needs it:
    /// the `Alt-Svc` header is advertised only for a site the
    /// client talks to directly (issue #377, R6).
    pub provider: pangolin_core::provider::ProviderKey,
    pub host_known: bool,
    /// The raw `Referer` header, captured once per request in
    /// `request_filter`. `None` when the client sent none, when the
    /// value was empty, when it was not **visible ASCII** (the
    /// header parser only yields `0x20..=0x7e` plus tab), or when it
    /// was longer than [`MAX_REFERRER_HEADER_LEN`].
    ///
    /// Kept raw because the classification needs the full URL: the
    /// parsed form ([`Self::referer_hit`]) is derived from it at the
    /// site lookup, and a request that turns out to be ineligible
    /// never pays for the parse.
    ///
    /// The access log and the bot log record the same value — the
    /// bytes the capture accepted, unchanged. The analyst parses it
    /// off the proxy path; the proxy does not.
    pub referer: Option<String>,
    /// The resolved external referral, or `None` when the request
    /// is not an external document navigation.
    ///
    /// Written at the site lookup, inside the index-lock scope
    /// `request_filter` already holds — the classification needs the
    /// current site *and* the owning site of the referer host, and
    /// both live in the index. Resolving it here is what keeps the
    /// logging path from taking the index lock a second time.
    pub referer_hit: Option<pangolin_core::RefererHit>,
    /// The site the request was routed to, resolved **once** in
    /// `request_filter`.
    ///
    /// `upstream_peer` and `upstream_request_filter` read it from
    /// here instead of looking the site up again: the routing
    /// revision they would read could be a **newer** one than the one
    /// that served the request, so a request could be routed to one
    /// backend and sent to another (issue #253).
    pub site: Option<Arc<pangolin_core::Site>>,
    /// The backend target, parsed **once** in `request_filter`.
    ///
    /// The upstream hooks used to parse the site's backend again,
    /// which was a second parse per request — and a second chance to
    /// disagree with the routing revision.
    pub target: Option<Arc<BackendTarget>>,
    /// The backend's authority (`host:port`) — the `Host` header of a
    /// `host_mode = Backend` request.
    ///
    /// Precomputed with the routing revision (issue #338): the
    /// upstream hook used to format it per request.
    pub host_authority: Option<Arc<str>>,
    /// The tunnel the backend is reached through; empty for a direct
    /// backend.
    pub tun_name: Arc<str>,
    /// The **verified** bot identity, computed once per request
    /// (issue #253).
    ///
    /// The `P-Known-Bot` header, the rate limiter's bot exemption
    /// and the bot log all need it; verifying it once and carrying
    /// the verdict is what keeps the three from disagreeing — and
    /// what keeps the request path from verifying the same crawler
    /// twice.
    pub bot: Option<pangolin_core::BotIdentity>,
    /// How many times the request's host was extracted.
    ///
    /// One, always: the upstream hooks read the host from here
    /// instead of asking the session again (issue #253).
    pub host_extractions: u32,
    /// How many times the upstream peer was selected for this
    /// request.
    ///
    /// pingora re-enters `upstream_peer` when it retries, and the
    /// attempt number walks the addresses of a backend name that
    /// resolved to several — so a retry reaches the next address
    /// instead of the same dead one.
    pub upstream_attempt: usize,
    /// The access-log entry, once it was built.
    ///
    /// The entry takes **ownership** of the request's strings, so the
    /// traffic sample reads them from here when the entry exists
    /// (issue #253).
    pub entry: Option<Arc<pangolin_core::AccessLogEntry>>,
    /// Whether the edge cache was wired up for this request.
    ///
    /// `false` for every request the cache does not serve — a
    /// request that is not a `GET`, a path whose extension is not on
    /// the whitelist, a request that carries a cookie or an
    /// authorization header, or a gateway that runs without the cache
    /// (issue #259). The flag is what keeps the `X-Cache` header off
    /// the responses the cache never had a hand in.
    ///
    /// A `PURGE` is not a `GET` and does not set it either: the
    /// request is refused before the site lookup, so it neither
    /// serves nor stores a body (issue #418).
    pub cache_enabled: bool,
    /// Whether the response was served from the cache.
    ///
    /// Written in `response_filter`, where the cache's phase says
    /// whether the body came from the cache or from the origin, and
    /// read by the access log — the operator sees which requests the
    /// cache answered (issue #259).
    pub cache_hit: bool,
    /// Whether the tun log already carries this request's failure row
    /// (issue #293).
    ///
    /// The `logging` hook is pingora's single end-of-request hook, so
    /// one request ends there once — but the flag makes "at most one
    /// failure row per request" a property of the state rather than a
    /// property of pingora's call graph.
    pub tun_error_logged: bool,
}

/// The empty label every request starts with.
///
/// The request state carries an empty backend label and an empty
/// tunnel name until the routing tells it otherwise. A fresh
/// `Arc<str>` for either of them would be an allocation per request
/// (issue #338) — the empty one is shared instead.
static EMPTY_LABEL: std::sync::LazyLock<Arc<str>> = std::sync::LazyLock::new(|| Arc::from(""));

/// The client IP the access log carries for a request.
///
/// The resolved value when there is one, the literal `"unknown"`
/// otherwise — the fallback the log has always carried.
fn access_log_client_ip(ctx: &RequestState) -> String {
    ctx.log_client_ip
        .clone()
        .unwrap_or_else(|| pangolin_core::client_ip::UNKNOWN.to_string())
}

impl Default for RequestState {
    fn default() -> Self {
        Self {
            start: std::time::Instant::now(),
            method: String::new(),
            path: String::new(),
            host: String::new(),
            backend: EMPTY_LABEL.clone(),
            client_ip: None,
            log_client_ip: None,
            peer_ip: None,
            traffic_route: pangolin_core::TrafficRoute::Unknown,
            traffic_kind: pangolin_core::TrafficKind::Http,
            provider: pangolin_core::provider::ProviderKey::Direct,
            host_known: false,
            referer: None,
            referer_hit: None,
            site: None,
            target: None,
            host_authority: None,
            tun_name: EMPTY_LABEL.clone(),
            bot: None,
            host_extractions: 0,
            upstream_attempt: 0,
            entry: None,
            cache_enabled: false,
            cache_hit: false,
            tun_error_logged: false,
        }
    }
}

/// `ProxyHttp` implementation for pangolin.
pub struct AppProxy {
    pub app: Arc<App>,
    /// The resolver that turns a backend's name into the addresses
    /// the gateway dials (issue #253).
    ///
    /// The request path reads its cache; it never resolves a name.
    pub resolver: Arc<BackendResolver>,
    /// The edge cache (issue #259).
    ///
    /// `None` when the operator turned the cache off — then the
    /// request path never touches it and pays nothing for it.
    pub cache: Option<Arc<EdgeCache>>,
    /// The tunnel connectors, one per backend (issue #347).
    ///
    /// The cache belongs to the proxy, so it dies with the
    /// generation and needs no invalidation logic — see
    /// [`TunnelConnectorCache`].
    pub tunnel_connectors: TunnelConnectorCache,
}

#[async_trait]
impl ProxyHttp for AppProxy {
    type CTX = RequestState;

    fn new_ctx(&self) -> Self::CTX {
        // Inflight +1. Wait-free; paired with `logging` → on_finish.
        self.app.traffic.on_start();
        RequestState::default()
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<bool> {
        // Issue #73: capture request start time + basics for access log
        ctx.start = std::time::Instant::now();
        ctx.method = session.req_header().method.as_str().to_string();
        // The path is copied **once**: the ACME short-circuit and the
        // access log both read it, and the second copy was an
        // allocation per request (issue #338).
        ctx.path = session.req_header().uri.path().to_string();
        ctx.host = host_from_session(session, ctx);

        // ── The `PURGE` refusal (issue #418) ──────────────────
        //
        // The cache has **no** clearing entry point that does not
        // require an admin session, so the public listener refuses the
        // method for every path.
        //
        // The refusal comes **before** the site lookup: the answer
        // must not depend on the cache being enabled, must not
        // consume a site's rate-limit budget, and must never reach
        // the origin. The site's traffic counters do not move either:
        // the host is not known to be one of ours at this point.
        if ctx.method == PURGE_METHOD {
            debug!(
                "PROXY: refusing a PURGE for {}: the cache is managed by the admin UI",
                ctx.path
            );
            refuse_purge(session).await;
            return Ok(true);
        }

        let is_upgrade = session.is_upgrade_req();
        log::debug!(
            "PROXY: request_filter path={} is_ws_upgrade={}",
            ctx.path,
            is_upgrade
        );

        // Referer log (inbound external referrals): capture the
        // header the classification needs, in one place on the hot
        // path.
        //
        // The capture is unconditional — the referer log is always on
        // (issue #227), so there is no configuration that turns it
        // off.
        //
        // `Referer` is a client-supplied value: it is truncated by
        // the header parser, but we still keep it short. A referer
        // URL longer than this is a sign of abuse, not of a real
        // link, and the referrer *host* — the only thing the
        // classification and the rollup use — is already captured
        // in the first few bytes.
        //
        // The `Referer` value is copied because the access log takes
        // its ownership. The other two — `Sec-Fetch-Dest` and
        // `Accept` — are read **in place**, at the moment the
        // classification needs them: the state carried a copy of
        // each for a single read (issue #338).
        ctx.referer = session
            .req_header()
            .headers
            .get("referer")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty() && v.len() <= MAX_REFERRER_HEADER_LEN)
            .map(String::from);

        // The TCP peer, resolved once per request.
        let peer = peer_addr_std(session);
        // The **normalized** peer address, resolved once per request:
        // it is the hop the `X-Forwarded-For` chain names, the
        // visitor's own address in direct mode, and the fallback of
        // the rate limiter's client address (issue #338).
        let peer_ip = peer.map(|a| pangolin_core::client_ip::normalize_addr(a.ip()));

        // ── ACME HTTP-01 short-circuit (issue #54) ─────────────
        //
        // Answered before the site lookup: an ACME challenge is
        // about a domain, not about a site, and it is exempt from
        // the origin guard by construction.
        if let Some(token) = crate::acme::parse_http01_path(&ctx.path) {
            // The answer comes from the certificate provider (issue
            // #371): the local file first, and — on a cluster node —
            // the dashboard when the file is not there. A peer node
            // holds no copy of the issuer's challenge file.
            let answer = match self.app.cert_provider().await {
                Some(provider) => provider.challenge_response(token).await,
                None => {
                    // No provider installed: the node answers from its
                    // own file, the way it always did.
                    let cert_dir = self.app.cert_manager.cert_dir.clone();
                    crate::acme::read_http01_challenge(&cert_dir, token)
                        .await
                        .ok()
                        .flatten()
                }
            };
            match answer {
                Some(body) => {
                    debug!("ACME HTTP-01 served token={}", token);
                    let mut hdr = match ResponseHeader::build(200, None) {
                        Ok(h) => h,
                        Err(e) => {
                            error!("failed to build ACME challenge response: {}", e);
                            let _ = session.respond_error(500).await;
                            return Ok(true);
                        }
                    };
                    hdr.insert_header("Content-Type", "text/plain; charset=utf-8")
                        .ok();
                    hdr.insert_header("Content-Length", body.len().to_string().as_bytes())
                        .ok();
                    if let Err(e) = session.write_response_header(Box::new(hdr), false).await {
                        error!("failed to write ACME challenge response header: {}", e);
                        return Ok(true);
                    }
                    if let Err(e) = session
                        .write_response_body(Some(Bytes::from(body)), true)
                        .await
                    {
                        error!("failed to write ACME challenge response body: {}", e);
                    }
                    return Ok(true);
                }
                None => {
                    debug!("ACME HTTP-01 not found: path={}", ctx.path);
                    let _ = session.respond_error(404).await;
                    return Ok(true);
                }
            }
        }

        // ── Site lookup ────────────────────────────────────────
        //
        // The site, its rate-limit configuration and its provider
        // configuration are read from **one** routing revision: the
        // visitor IP has to be resolved with the site's own
        // provider, and the revision needs the same provider's range
        // set. Reading them together keeps the number of lookups
        // per request unchanged.
        //
        // The host was extracted once, at the top of this function —
        // the upstream hooks read it from the request state instead
        // of asking the session again (issue #253). It is **borrowed**
        // here: the lookup normalizes it into a `Cow`, and a copy of
        // the raw host was an allocation per request (issue #338).
        let indexes = self.app.indexes.load_full();
        let site = match pangolin_core::index::lookup_site(&indexes, &ctx.host) {
            Some(s) => s.clone(),
            None => {
                debug!("No site found for host: {}", ctx.host);
                let _ = session.respond_error(404).await;
                return Ok(true);
            }
        };
        // Issue #117: fetch the site's rate-limit configuration from
        // the same revision as the routing entry, so the policy and
        // the IP rules always come from the same revision.
        let limit_cfg = indexes.limits.get(&site.name).cloned();
        // Issue #122: the site's effective provider configuration
        // (provider, custom header names, origin-guard switch,
        // manual allow ranges). A site without an override inherits
        // the global defaults, which the index build already
        // applied.
        let provider_cfg = indexes
            .providers
            .get(&site.name)
            .cloned()
            .unwrap_or_else(|| Arc::new(pangolin_core::provider::SiteProviderConfig::default()));
        // The effective provider travels with the request: the
        // response filter needs it to decide whether the `Alt-Svc`
        // header may be advertised (issue #377, R6).
        ctx.provider = provider_cfg.provider;

        // ── Referer classification (inbound external referrals) ──
        //
        // The verdict needs two things that both live in the index:
        // the *current* site (just resolved above) and the *owning*
        // site of the referer host. Resolving it here — from the
        // revision `request_filter` already holds — keeps the
        // logging path from taking the index lock a second time and
        // from resolving the referer host against a *newer* revision
        // than the one that served the request.
        //
        // A referral is external when the referer host belongs to a
        // different site of ours — or to no site of ours at all. A
        // referral inside the current site is internal and is not
        // recorded.
        ctx.referer_hit = classify_referer(
            ctx,
            &site.name,
            &indexes.domain,
            // The two signals the classification reads, borrowed from
            // the request headers: they are read once, right here
            // (issue #338).
            session
                .req_header()
                .headers
                .get("sec-fetch-dest")
                .and_then(|v| v.to_str().ok()),
            session
                .req_header()
                .headers
                .get("accept")
                .and_then(|v| v.to_str().ok()),
        );

        // The host is known from here on — a rate-limited request is
        // still attributed to its host in the traffic side-channel.
        ctx.host_known = true;

        // ── Client IP resolution + gateway headers (issue #115) ──
        //
        // The client IP is resolved **once** per request, here. The
        // single result feeds the access log, the four `P-*` gateway
        // headers and the knownbots verification, so the three can
        // never disagree (R10).
        //
        // The resolution is **provider-driven**: the header names come
        // from the effective provider of the site being served, so a
        // site's header source and its range source can never
        // disagree.
        //
        // The first-level headers have to be snapshotted before the
        // resolver reads them: the resolver borrows them immutably
        // while we are about to mutate the request header. The
        // snapshot is a fixed-length structure and the names come
        // from the routing revision, so the request path allocates
        // neither a name list nor a map (issue #253).
        let cfg = self.app.system_config.load_full();
        let first_level_names = indexes
            .provider_headers
            .get(&site.name)
            .map(|names| names.as_ref())
            .unwrap_or_default();
        let first_level = snapshot_first_level_headers(first_level_names, session);
        let mut pgl = pangolin_core::pgl::resolve_headers_from_snapshot(
            &provider_cfg,
            peer,
            &first_level,
            request_user_agent(session.req_header()),
            // No verifier when the gateway headers are disabled: the
            // result would be thrown away, so skip the verification
            // work entirely.
            self.app
                .bot_verifier
                .as_deref()
                .filter(|_| cfg.pgl_headers_enabled),
        );
        ctx.client_ip = pgl.client_ip;
        ctx.log_client_ip = Some(pangolin_core::client_ip::log_value(pgl.client_ip, peer));
        ctx.peer_ip = peer_ip.map(|ip| ip.to_string());
        // The gateway header values are built **before** the bot
        // identity is taken out of them: the country and the region
        // are borrowed from the request headers, and the header map
        // cannot be borrowed mutably while they are alive (issue
        // #338).
        //
        // They are only built when the headers are enabled: a value
        // that is never written must not warn about being illegal.
        let pgl_values = cfg.pgl_headers_enabled.then(|| pgl_header_values(&pgl));
        // The verified bot identity travels with the request: the
        // rate limiter and the bot log need it, and the gateway
        // headers above already used it (issue #253).
        ctx.bot = pgl.bot.take();

        // ── SSE / streaming response detection ────────────────
        // A streaming response (SSE) used to need a hand-written
        // byte-relay on the tunnel path, because the tun's buffering
        // `HttpResponse` path deadlocked on an infinite chunked
        // body. Since issue #153 the tunnel is a splice, so pingora's
        // own HTTP client streams the response natively — the same
        // way it does for a direct backend.
        //
        // The detection is delegated to the shared
        // `pangolin_core::is_streaming_header` so the heuristic
        // has exactly one home — extending it (chunked
        // responses, custom headers, path patterns) touches
        // pangolin-core and reaches both transports at once.
        // See `is_streaming_headers_detects_the_marker_in_the_request_headers`
        // and `is_streaming_headers_agree_with_the_core_rule`
        // for the unit-test contract.
        //
        // The headers are read where they already are: the request
        // path must not copy them into an owned `Vec` just to run
        // the shared rule.
        let is_streaming = is_streaming_headers(&session.req_header().headers);

        // A WebSocket upgrade is marked as such for the traffic
        // histogram — the connection's lifetime is the upgrade's,
        // not a request's. Since issue #153 both the direct and the
        // tunnelled upgrade go through pingora's normal path.
        //
        // The class comes from `traffic_kind_for` — the one place
        // that ranks an upgrade above the streaming marker
        // (issue #91) — so the two assignment sites cannot disagree.
        if is_upgrade {
            ctx.traffic_kind = traffic_kind_for(is_upgrade, is_streaming);
        }

        // ── Origin guard (issue #122) ──────────────────────────
        //
        // The guard refuses a request whose **TCP peer** is outside
        // the site's effective allowlist — the provider's published
        // ranges ∪ the site's manual ranges. The peer is compared,
        // never the resolved visitor IP: behind a CDN / LB the
        // visitor IP comes from a header a bypassing client can
        // forge, so comparing it would not stop a bypass.
        //
        // The decision is taken after the site lookup (the guard
        // needs the site's provider and its range set) and before the
        // request is forwarded — a rejected request never reaches
        // the backend. The ACME HTTP-01 challenge is answered before
        // the site lookup, so it is exempt by construction.
        //
        // The tunnel's control channel needs no exemption: it lives
        // on the tunnel listener (`tunnel.addr`), not on the proxy
        // port, so it never reaches this code. A WebSocket upgrade
        // to `/tunnel` on the *proxy* port is ordinary site traffic
        // and stays guarded.
        if provider_cfg.origin_guard_enabled {
            // The whole provider table is read once, through a guard
            // that lives only as long as the two synchronous
            // questions below (issue #331): a provider without
            // published ranges answers with the shared empty set, so
            // the common `direct` case allocates nothing.
            let (allowlist_empty, allowed) = {
                let ranges = self.app.provider_ranges.load();
                let provider_ranges =
                    pangolin_core::provider::ranges_for(&ranges, provider_cfg.provider);
                (
                    provider_cfg.has_empty_allowlist(provider_ranges),
                    provider_cfg.allows_peer(peer_ip, provider_ranges),
                )
            };
            if allowlist_empty {
                // The guard fails open on an empty allowlist (the
                // provider publishes no list, or the list has never
                // been fetched). That must not be silent — the
                // operator has to know the guard is not protecting
                // anything.
                //
                // The warning is written **once per routing
                // revision** (issue #327): the condition is a static
                // configuration error, and a warning per request is
                // a `write(2)` under a global lock on every request
                // that reaches the site. The admin UI shows the same
                // state on the provider's status page, so nothing is
                // lost by writing it once.
                if self
                    .app
                    .warn_once
                    .should_warn(&site.name, "origin-guard/empty-allowlist")
                {
                    warn!(
                        "origin guard: {} has an empty allowlist (provider {}) — \
                         the guard is not rejecting anything",
                        site.name, provider_cfg.provider
                    );
                }
            }
            if !allowed {
                // The rejection is counted per provider and logged at
                // a bounded rate — a rejected request never reaches
                // the access log, so the counter is the only place
                // the operator sees it.
                let provider = provider_cfg.provider;
                if self.app.guard_rejections.record(provider) {
                    warn!(
                        "origin guard: rejected request to {} from peer {:?} \
                         (provider {})",
                        site.name,
                        peer_ip.map(|ip| ip.to_string()),
                        provider
                    );
                }
                respond_rejection(
                    session,
                    403,
                    None,
                    "text/html; charset=utf-8",
                    site_custom_403_body(limit_cfg.as_deref()),
                )
                .await;
                return Ok(true);
            }
        }

        // ── Per-site rate limiting + IP rules (issue #117) ────
        //
        // The decision is taken after the routing entry has been
        // resolved and before the request is forwarded: a rejected
        // request never reaches the backend. The ACME HTTP-01
        // challenge is answered before the site lookup and the
        // tunnel control channel before this point, so neither is
        // limited.
        //
        // The client IP is the authoritative one (the CDN / LB
        // header, or the TCP peer in direct mode); when it is
        // unavailable the TCP peer is used instead. A request
        // without any client IP is neither counted nor limited.
        let limit_ip = ctx.client_ip.or(peer_ip);
        // The bot identity is the one the `P-Known-Bot` computation
        // produced — but only when the gateway headers are on:
        // `resolve_headers` skips the verification when they are off,
        // so its verdict would be unusable. In that case the limiter
        // verifies the bot itself (the verifier is always present —
        // the bot log is always on).
        //
        // Either way the crawler is verified **once** per request:
        // the verdict travels with the request, so the bot log does
        // not have to verify it a second time (issue #253).
        //
        // The identity is the bot's **registry id** (`googlebot`), the
        // same string the `P-Known-Bot` header carries — the limiter
        // needs the name to match the site's bot-limited list.
        if !cfg.pgl_headers_enabled {
            ctx.bot = match (
                self.app.bot_verifier.as_deref(),
                request_user_agent(session.req_header()),
                limit_ip,
            ) {
                (Some(v), Some(ua), Some(ip)) => pangolin_core::verify_bot(v, ua, ip),
                _ => None,
            };
        }
        let bot_name: Option<Cow<'_, str>> =
            ctx.bot.as_ref().map(|b| Cow::Borrowed(b.name.as_str()));
        if let Some(limit_cfg) = limit_cfg {
            let decision = {
                let target = session.req_header().uri.path_and_query();
                // The geo is the one the gateway already resolved for
                // the `P-Client-Country` / `P-Client-Region` headers
                // — the limiter records it for a rejected client, so
                // no second header read is needed.
                let geo = pangolin_core::ratelimit::ClientGeo {
                    country: pgl.country,
                    region: pgl.region,
                };
                self.app.rate_limiter.check(
                    &site.name,
                    &limit_cfg,
                    limit_ip,
                    bot_name.as_deref(),
                    target.map(|p| p.as_str()),
                    geo,
                )
            };
            // The evidence of a rejection — the user agent (issue
            // #149) and the reputation verdict (issue #141) — is
            // recorded in **one** call, under one lock (issue #330).
            // The address is the one the rejection was filed under —
            // the peer fallback when there is no authoritative client
            // IP.
            //
            // The throttle path records it **after** the reputation
            // check below has answered, so an escalated client is
            // recorded exactly once.
            match decision {
                pangolin_core::LimitDecision::Allow => {}
                pangolin_core::LimitDecision::Blocked => {
                    if let Some(ip) = limit_ip {
                        self.app.rate_limiter.record_rejection_details(
                            &site.name,
                            Some(limit_cfg.as_ref()),
                            ip,
                            request_user_agent(session.req_header()),
                            None,
                        );
                    }
                    // Issue #122: every 403 the gateway itself
                    // produces carries the site's own page.
                    respond_rejection(
                        session,
                        403,
                        None,
                        "text/html; charset=utf-8",
                        site_custom_403_body(Some(limit_cfg.as_ref())),
                    )
                    .await;
                    return Ok(true);
                }
                pangolin_core::LimitDecision::Throttled { retry_after } => {
                    // Issue #141: a second opinion on the client. The
                    // gateway has already decided to reject it; the
                    // reputation library says whether the address is
                    // hostile and whether the user agent declares
                    // itself a bot.
                    //
                    // The library is consulted **here** and nowhere
                    // else: a request that passed the limiter never
                    // reaches it, so the upstream quota is spent on
                    // clients that already tripped a limit and on
                    // nobody else. The call is synchronous and reads
                    // the library's local state — the upstream
                    // verification it schedules runs in the library's
                    // own worker thread, so the answer never waits.
                    let verdict = {
                        let library = self.app.badbots.load();
                        pangolin_core::reputation::assess(
                            library.as_deref(),
                            ctx.client_ip,
                            request_user_agent(session.req_header()),
                            bot_name.as_deref(),
                        )
                    };
                    // The user agent of a throttled client is recorded
                    // for the operator, and so is the verdict — the
                    // verdict is recorded even when it does not
                    // escalate, because the rate-limit page shows
                    // what the library said about every throttled
                    // client.
                    //
                    // The return value is the limiter's own cadence:
                    // the first rejection of a client and then every
                    // LOG_EVERY-th one, so an attack cannot flood the
                    // log.
                    let escalation_is_due = match limit_ip {
                        Some(ip) => self.app.rate_limiter.record_rejection_details(
                            &site.name,
                            Some(limit_cfg.as_ref()),
                            ip,
                            request_user_agent(session.req_header()),
                            verdict,
                        ),
                        None => false,
                    };
                    if let Some(verdict) = verdict
                        && verdict.escalates()
                        && let Some(ip) = limit_ip
                    {
                        if escalation_is_due {
                            warn!(
                                "ratelimit: site={} ip={} reason=badbot action=403 verdict={}",
                                site.name, ip, verdict,
                            );
                        }
                        // The same 403 the gateway produces for a
                        // blocked client: the site's own page, and
                        // no `Retry-After` — a rejected address is
                        // not expected to become acceptable by
                        // waiting.
                        respond_rejection(
                            session,
                            403,
                            None,
                            "text/html; charset=utf-8",
                            site_custom_403_body(Some(limit_cfg.as_ref())),
                        )
                        .await;
                        return Ok(true);
                    }
                    // The site's own page wins; otherwise the
                    // built-in default page is served. The page was
                    // built with the routing revision, so a rejection
                    // does not copy it (issue #338).
                    let body = match limit_cfg.pages.custom_429.as_ref() {
                        Some(custom) => custom.clone(),
                        None => pangolin_core::ratelimit::default_429_page_bytes(retry_after),
                    };
                    respond_rejection(
                        session,
                        429,
                        Some(retry_after),
                        "text/html; charset=utf-8",
                        &body,
                    )
                    .await;
                    return Ok(true);
                }
            }
        }

        // ── The gateway headers ─────────────────────────────────
        //
        // Strip any client-supplied copies of the four gateway
        // headers and write pangolin's own values. The stripping is
        // unconditional — a client must never be able to impersonate
        // a gateway header, even when the headers are disabled.
        //
        // The write happens **here**, after the rate limiter and not
        // next to the resolution above: the country and the region
        // are borrowed from the request headers, and a header map
        // cannot be borrowed mutably while they are alive. The rate
        // limiter reads the geo, so it has to come first (issue
        // #338).
        //
        // A request the gateway rejects above never reaches a
        // backend, so its gateway headers are never seen by anybody.
        apply_pgl_headers(session, pgl_values.as_ref());

        // The backend, parsed when the routing revision was built.
        //
        // The target travels with the request: the upstream hooks used
        // to parse the site's backend again — a second parse per
        // request, and a second chance to disagree with the routing
        // revision (issue #253). The parse itself moved into the
        // revision, so the request path only reads the result
        // (issue #338).
        let Some(backend) = indexes.backends.get(&site.name) else {
            error!(
                "Invalid backend for site {}: no backend in the revision",
                site.name
            );
            let _ = session.respond_error(502).await;
            return Ok(true);
        };
        let target = match &backend.target {
            Ok(target) => target.clone(),
            Err(e) => {
                error!("Invalid backend for site {}: {}", site.name, e);
                let _ = session.respond_error(502).await;
                return Ok(true);
            }
        };
        ctx.tun_name = backend.tun_name.clone();
        // The site's backend authority travels with the request: the
        // `Host` header of a `host_mode = Backend` request is the
        // backend's authority, and formatting it per request was an
        // allocation per request (issue #338).
        ctx.host_authority = backend.host_authority.clone();
        // The site travels with the request for the same reason: the
        // upstream hooks read the routing entry from here, so they
        // cannot see a newer revision than the one that served the
        // request.
        ctx.site = Some(site.clone());

        // Issue #73: record backend string for access log. The label
        // is precomputed with the revision (issue #338).
        ctx.backend = backend.label.clone();
        let is_file_backend = matches!(target.as_ref(), BackendTarget::File { .. });
        ctx.traffic_route = if !ctx.tun_name.is_empty() {
            pangolin_core::TrafficRoute::Tunnel
        } else if is_file_backend {
            pangolin_core::TrafficRoute::File
        } else {
            pangolin_core::TrafficRoute::Direct
        };
        // The target travels with the request under a handle, so the
        // upstream hooks read the very same value instead of parsing
        // the site's backend again.
        ctx.target = Some(target.clone());

        // ── SSE / streaming response ──────────────────────────
        // A streaming response used to need a hand-written byte-relay
        // on the tunnel path, because the tun's buffering
        // `HttpResponse` path deadlocked on an infinite chunked body.
        // Since issue #153 the tunnel is a splice, so pingora's own
        // HTTP client streams the response natively — for a direct
        // backend **and** for a tunnelled one.
        //
        //   - file://    refuse with 415 Unsupported Media Type (a
        //     file://    single file response has no streaming
        //                concept; and with a small JSON body
        //                explaining why, so callers can
        //                distinguish this from a generic 400).
        //   - direct +   fall through to the standard path (the
        //     tunneled   `Ok(false)` branch at the bottom of
        //                `request_filter`).
        if is_streaming {
            if is_file_backend {
                // The warning is written **once per routing revision**
                // (issue #327). Its level stays `warn`: this refusal
                // has **no** side-channel equivalent — it writes
                // neither an access-log row nor a tun-log row, so
                // the log line is the only trace of it. Only the
                // repetition is throttled.
                if self
                    .app
                    .warn_once
                    .should_warn(&site.name, "sse-on-file-backend")
                {
                    warn!(
                        "SSE: refused on file:// backend for {} (file:// has no streaming concept)",
                        ctx.host
                    );
                }
                respond_streaming_unsupported_on_file(session).await;
                return Ok(true);
            }
            // Mark Stream so the traffic histogram / RPS rings
            // ignore the hang time of a long-lived SSE response.
            //
            // The assignment stays **after** the `file://` refusal
            // above on purpose: a rejected SSE request is counted as
            // plain HTTP, not as a stream. An upgrade keeps its own
            // class — `traffic_kind_for` ranks it above the
            // streaming marker (issue #91).
            ctx.traffic_kind = traffic_kind_for(is_upgrade, is_streaming);
            debug!(
                "SSE: pingora-native streaming {} → {}",
                ctx.host,
                target.authority()
            );
        }

        // ── A WebSocket upgrade on a file:// backend ───────────
        // Since issue #153 the tunnel is a splice, so a WebSocket
        // upgrade is just another byte stream: pingora performs the
        // 101 handshake with the backend over the tunnel stream and
        // then relays the frames. There is no separate relay path
        // any more — the old one built a `TunnelHttpFrame` with
        // `is_upgrade: true` and pumped the bytes by hand.
        //
        // The one case that cannot work is a `file://` backend: it
        // has no host:port to dial. The check sits **before** the
        // file branch — the direct branch used to answer an upgrade
        // with the file's bytes, as if the request were a plain GET
        // (issue #332).
        if is_upgrade && is_file_backend {
            // The warning is written **once per routing revision**
            // (issue #327); the side channel below keeps the
            // per-request trace.
            if self
                .app
                .warn_once
                .should_warn(&site.name, "ws-upgrade-on-file-backend")
            {
                warn!(
                    "WS upgrade: refused on file:// backend for {} (no host:port to dial)",
                    ctx.host
                );
            }
            if ctx.tun_name.is_empty() {
                // The direct path has no tunnel to refuse: the
                // access log is the side channel that keeps the
                // per-request trace.
                record_access_log(
                    &self.app,
                    ctx,
                    400,
                    request_user_agent(session.req_header()),
                );
            } else {
                record_tun_refusal(
                    &self.app,
                    ctx,
                    400,
                    "a WebSocket upgrade cannot be relayed to a file:// backend through a tunnel",
                );
            }
            let _ = session.respond_error(400).await;
            return Ok(true);
        }

        // ── file:// direct (no tun) ──────────────────────────
        // Only when tun_name is empty — otherwise the file
        // lives on the tun's machine and must be served
        // from there.
        if ctx.tun_name.is_empty()
            && let BackendTarget::File { doc_root } = &*target
        {
            let path_and_query = session
                .req_header()
                .uri
                .path_and_query()
                .map(|pq| pq.as_str().to_string())
                .unwrap_or_else(|| "/".to_string());
            let mut req = match build_request_from_session(session, &path_and_query).await {
                Ok(r) => r,
                Err(e) => {
                    error!("file backend: build request: {}", e);
                    let _ = session.respond_error(500).await;
                    return Ok(true);
                }
            };
            // Apply the same proxy policy (hop-by-hop stripping,
            // X-Forwarded-*) the direct and tunnel paths do, so
            // the file-serve path stays consistent with the
            // v8 invariant of "all 18 combinations behave
            // identically."
            let scheme = match session.req_header().uri.scheme_str() {
                Some("https") => Scheme::Https,
                _ => Scheme::Http,
            };
            {
                // The policy context **borrows** the values the
                // request state already holds: the host, the site's
                // custom host name and the peer address (issue #338).
                let proxy_ctx = ProxyCtx {
                    original_host: &ctx.host,
                    original_scheme: scheme,
                    host_mode: site.host_mode,
                    host_custom: site.host_custom.as_deref(),
                    // The TCP peer, resolved once in `request_filter`.
                    peer_ip: ctx.peer_ip.as_deref(),
                };
                apply_proxy_policy(&mut req, &proxy_ctx);
            }
            // The file is resolved and read off the worker thread
            // (issue #332): the answer is the whole response, and a
            // big file is streamed rather than held in memory.
            let resp = serve_file_target(&req, doc_root).await;
            let HttpResponse {
                version: _,
                status_line,
                headers,
                body,
            } = resp;
            // The body of a file answer is opened **before** the
            // answer is logged: a file the gateway cannot read is a
            // 500, and the access log has to carry the status the
            // client receives — not the status the answer was born
            // with (issue #332).
            let (status_line, headers, source) =
                open_response_body(status_line, headers, body).await;
            // Issue #73: file:// requests also short-circuit pingora
            // — record the access log here for parity with the
            // tunnel + direct paths. `ctx` (the trait's
            // `RequestState`) is unaffected because the proxy
            // policy `ProxyCtx` was renamed to `proxy_ctx` above.
            record_access_log(
                &self.app,
                ctx,
                parse_status_from_line(&status_line),
                request_user_agent(session.req_header()),
            );
            write_response_to_session(session, status_line, headers, source).await;
            return Ok(true);
        }

        // ── tunnel path ───────────────────────────────────────
        // The tunnel is a splice: the request falls through to
        // pingora, whose upstream peer carries a `custom_l4`
        // connector that opens a tunnel byte stream and writes the
        // `CONNECT <host>:<port>` instruction on it (see
        // `crate::tunnel::connector`).
        //
        // A `file://` backend is the one case the splice cannot
        // carry: the file lives on the tun's machine and the tunnel
        // only dials a host:port, so there is nothing to relay.
        if !ctx.tun_name.is_empty() {
            if is_file_backend {
                // The warning is written **once per routing revision**
                // (issue #327); the tun log's refusal row below is the
                // side channel that keeps the per-request trace.
                if self
                    .app
                    .warn_once
                    .should_warn(&site.name, "tunnel-on-file-backend")
                {
                    warn!(
                        "tunnel: refused a file:// backend for {} — the tunnel relays \
                         bytes to a host:port and cannot serve a local file",
                        ctx.host
                    );
                }
                record_tun_refusal(
                    &self.app,
                    ctx,
                    501,
                    "a file:// backend cannot be served through a tunnel",
                );
                let _ = session.respond_error(501).await;
                return Ok(true);
            }
            // The default level is `info`, and a line per tun request
            // is a `write(2)` under a global lock on every request
            // the tunnel carries (issue #327). The same facts are
            // already in the tun log (`record_tun_request`) and in
            // the access log, so the line drops to `debug` — where it
            // is still there for an operator who asks for it.
            debug!(
                "Tunnel: {} → tun {} ({})",
                ctx.host,
                ctx.tun_name,
                target.authority()
            );
        }

        // ── direct path (Http/Https) → fall through to pingora ──
        debug!("Direct proxy: {} → {}", ctx.host, target.authority());
        Ok(false)
    }

    /// Select the upstream peer based on the site backend URL.
    ///
    /// The site and the backend target come from the request state —
    /// `request_filter` resolved them from **one** routing revision.
    /// Reading the index again here could see a *newer* revision, so
    /// a request could be routed by one revision and sent to another
    /// (issue #253).
    ///
    /// A tun backend gets a peer whose `custom_l4` connector opens a
    /// **tunnel byte stream** — from pingora's point of view that is
    /// an ordinary upstream connection, so the tunnel path uses
    /// pingora's own HTTP machinery (chunked bodies, upgrades,
    /// connection reuse) instead of a hand-written counterpart.
    ///
    /// A direct backend is dialled at an address the **resolver**
    /// produced: a name is resolved once and cached, an IP literal is
    /// parsed. The peer carries that **numeric** address, so
    /// pingora's own resolution (`HttpPeer::new` resolves its
    /// argument eagerly) is a numeric parse and not a name lookup:
    /// the request path does no name resolution at all (issue #253).
    async fn upstream_peer(
        &self,
        _session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> Result<Box<HttpPeer>> {
        upstream_peer_for(&self.app, &self.resolver, &self.tunnel_connectors, ctx).await
    }

    /// Rewrite the upstream request's headers per the site's
    /// `host_mode`, and add the `X-Forwarded-*` family.
    ///
    /// The rules live in [`pangolin_core::HeaderPolicy`] — the same
    /// rules the `file://` path applies — and they are applied **in
    /// place** to pingora's own header map. The headers used to be
    /// materialised into an owned `Vec<(String, String)>`, rewritten
    /// there and written back: O(n²) time and O(n) allocations per
    /// request, and a rewrite that blanked every header value that
    /// was not visible ASCII (issue #253).
    ///
    /// The site and the backend target come from the request state —
    /// `request_filter` resolved them from **one** routing revision
    /// (issue #253).
    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream: &mut RequestHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        let scheme = match session.req_header().uri.scheme_str() {
            Some("https") => Scheme::Https,
            _ => Scheme::Http,
        };
        // The `Host` header of the upstream request.
        //
        // An HTTP/3 request carries its host in the `:authority`
        // pseudo-header and no `Host` header at all — RFC 9114 §4.3
        // forbids the header — so the request the upstream sees has
        // no `Host` of its own. The authority *is* the host, and the
        // h1 upstream needs the header.
        //
        // The rule is "no `Host` header yet": an h1 request always
        // carries one, and pingora synthesizes one for an h2
        // request, so the fallback only ever fires for HTTP/3
        // (issue #377).
        if !upstream.headers.contains_key("host") && !ctx.host.is_empty() {
            upstream.insert_header("Host", ctx.host.as_bytes()).ok();
        }

        let Some(site) = ctx.site.clone() else {
            // No site: the request never got past the site lookup.
            // Keep the client's Host.
            return Ok(());
        };

        // The proxy context the policy rules read. It **borrows** the
        // values the request state already holds — the host, the
        // site's custom host name and the peer address (issue #338).
        let policy_ctx = ProxyCtx {
            original_host: &ctx.host,
            original_scheme: scheme,
            host_mode: site.host_mode,
            host_custom: site.host_custom.as_deref(),
            // The TCP peer, resolved once in `request_filter`. It is
            // the value appended to `X-Forwarded-For` — the hop
            // path, not the visitor (the visitor travels in
            // `P-Client-Ip`). `None` only happens in tests that
            // fabricate a session without a peer address, in which
            // case we degrade gracefully.
            peer_ip: ctx.peer_ip.as_deref(),
        };

        // host_mode=Backend: the executor (pingora upstream peer)
        // dials the backend, so the Host header should be the
        // backend's authority. It was computed with the routing
        // revision, so the request path does not format it (issue
        // #338).
        let backend_authority = ctx.host_authority.as_deref();

        // The `X-Forwarded-For` chain the client sent, if any: the
        // policy appends the hop to it.
        // A tunnelled backend's URL may carry a **path prefix**
        // (`office:http://10.0.0.1:8080/apis`). The prefix is part
        // of the backend's identity, so the upstream request has to
        // carry it: the pre-#153 tunnel path joined the prefix onto
        // the request path before handing the request to the tun.
        //
        // The tunnel path needs it explicitly because the CONNECT
        // instruction only carries a `host:port` — the path is the
        // request's own.
        if let Some(BackendTarget::Http { base_path, .. } | BackendTarget::Https { base_path, .. }) =
            ctx.target.as_deref()
            && !ctx.tun_name.is_empty()
            && !base_path.is_empty()
        {
            prepend_base_path(upstream, base_path)?;
        }

        // Apply the rewrites.
        rewrite_upstream_headers(upstream, &policy_ctx, backend_authority);
        Ok(())
    }

    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> Result<()> {
        // The `X-Cache` header says where the body came from: the
        // cache or the origin. It is written only for the requests
        // the cache was wired up for, so the responses it never had a
        // hand in stay untouched (issue #259).
        if ctx.cache_enabled {
            let phase = session.cache.phase();
            let hit = matches!(
                phase,
                pingora::cache::CachePhase::Hit
                    | pingora::cache::CachePhase::Stale
                    | pingora::cache::CachePhase::StaleUpdating
            );
            ctx.cache_hit = hit;
            upstream_response
                .insert_header("X-Cache", if hit { "HIT" } else { "MISS" })
                .ok();
            // A request the **predictor** bypassed never reaches the
            // storage: it went to the origin, and the storage did not
            // see it. The counter is the operator's window on the
            // traffic the cache did not serve, so the miss is counted
            // here (issue #334).
            if phase == pingora::cache::CachePhase::Bypass
                && let Some(cache) = self.cache.as_ref()
            {
                cache.counters().record_miss();
            }
        }
        // The `Alt-Svc` header (issue #377, R6): it tells the client
        // that the same origin is reachable over HTTP/3 on another
        // port.
        //
        // It is advertised only when the operator said which UDP port
        // the **client** reaches (`tls.alt_svc_port`) — the gateway
        // cannot know it, and a wrong port would make every client
        // try a dead endpoint before it falls back to TCP — and only
        // for a site the client talks to **directly**. A site behind
        // a front CDN or load balancer never sees the client, so an
        // `Alt-Svc` would send it to a port the front end does not
        // serve.
        //
        // The header is written when HTTP/3 is actually on: an
        // `Alt-Svc` for a protocol the gateway does not serve is a
        // lie the client pays for on every connection. The endpoint
        // being **bound** is the test — the operator's port and the
        // configuration's switch say nothing about whether the
        // socket could be taken (issue #377, R6).
        if crate::http3::endpoint_bound()
            && let Some(port) = self.app.config.tls.alt_svc_port
            && ctx.site.is_some()
            && ctx.provider == pangolin_core::provider::ProviderKey::Direct
        {
            upstream_response
                .insert_header("Alt-Svc", alt_svc_value(port).as_bytes())
                .ok();
        }

        // Issue #73: construct AccessLogEntry and push to App
        let status = upstream_response.status.as_u16();
        record_access_log(
            &self.app,
            ctx,
            status,
            request_user_agent(session.req_header()),
        );
        Ok(())
    }

    // ── The edge cache (issue #259) ────────────────────────────
    //
    // The cache is a **data-plane** component: it takes part in the
    // forwarding decision, so every hook below fails *open*. A cache
    // that cannot serve a request lets the request go to the origin;
    // it never turns a request into an error.

    /// Decide whether the request may use the cache, and wire the
    /// cache up when it may.
    ///
    /// The cache is enabled only for the requests it can serve: a
    /// `GET` for a path whose extension is on the `cache.types`
    /// whitelist, sent without a `Cookie` or an `Authorization`
    /// header. Every other request never touches the cache at all —
    /// the engine's cache stays disabled and the request path pays
    /// nothing for it.
    ///
    fn request_cache_filter(&self, session: &mut Session, ctx: &mut Self::CTX) -> Result<()> {
        let Some(cache) = self.cache.as_ref() else {
            return Ok(());
        };
        let request = session.req_header();
        // Only `GET` is cacheable: a `HEAD` answers with the same
        // headers but no body, and the other methods change the
        // origin's state.
        if request.method != Method::GET {
            return Ok(());
        }
        // The whitelist is the guard that says "the response of this
        // path does not depend on the visitor".
        if !cache.types.allows(request.uri.path()) {
            return Ok(());
        }
        // A request that carries a session or credentials is not the
        // same for every visitor: it bypasses the cache, and its
        // answer is not stored either.
        if request.headers.contains_key("cookie") || request.headers.contains_key("authorization") {
            return Ok(());
        }
        ctx.cache_enabled = true;
        // The **predictor** is the engine's own: it remembers the keys
        // whose response turned out to be uncacheable, and the next
        // request for one of them bypasses the cache — and with it
        // the cache lock (issue #334).
        session.cache.enable(
            cache.storage,
            None,
            Some(cache.predictor),
            Some(cache.lock),
            None,
        );
        session.cache.set_admission_policy(cache.admission);
        session.cache.set_max_file_size_bytes(
            usize::try_from(cache.config.max_object_size).unwrap_or(usize::MAX),
        );
        Ok(())
    }

    /// The cache key of a request: the scheme, the normalized host
    /// and the path — **without** the query string.
    ///
    /// Two requests for the same path with different queries share an
    /// entry: the whitelist is the guard that says the answer does not
    /// depend on the query (issue #259).
    fn cache_key_callback(&self, session: &Session, ctx: &mut Self::CTX) -> Result<CacheKey> {
        let request = session.req_header();
        let scheme = request.uri.scheme_str().unwrap_or("http");
        let host = pangolin_core::normalize::normalize_host(&ctx.host);
        let mut key = cache::key::primary_key(scheme, &host, request.uri.path());
        // The label rides along with the key: the storage is keyed by
        // a digest and by nothing else, so an entry that does not
        // carry its own address could not be listed (issue #418).
        //
        // The encoding is the request's own `Accept-Encoding` — the
        // header the variance is computed from, so the label and the
        // variance always agree.
        let encoding = request
            .headers
            .get("accept-encoding")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        cache::key::set_label(
            &mut key,
            pangolin_core::cache::CacheEntryLabel::new(host.as_ref(), request.uri.path(), encoding),
        );
        Ok(key)
    }

    /// Decide whether a response may be stored, and how fresh it is.
    ///
    /// The order of the checks is the order of the contract: the
    /// method and the status, the response's own privacy headers, the
    /// whitelist, and only then the freshness.
    fn response_cache_filter(
        &self,
        session: &Session,
        resp: &ResponseHeader,
        _ctx: &mut Self::CTX,
    ) -> Result<RespCacheable> {
        let Some(cache) = self.cache.as_ref() else {
            return Ok(RespCacheable::Uncacheable(NoCacheReason::Custom(
                "cache off",
            )));
        };
        if session.req_header().method != Method::GET {
            return Ok(RespCacheable::Uncacheable(NoCacheReason::Custom("method")));
        }
        // Only a complete `200` is stored: a `206` is a slice of
        // something else, a `101` is an upgrade, and an error is not
        // an asset.
        if resp.status != http::StatusCode::OK {
            return Ok(RespCacheable::Uncacheable(NoCacheReason::OriginNotCache));
        }
        // A response that sets a cookie is per-visitor by definition.
        if resp.headers.contains_key("set-cookie") {
            return Ok(RespCacheable::Uncacheable(NoCacheReason::Custom(
                "set-cookie",
            )));
        }
        // An event stream never ends: caching it would pin the
        // connection open forever.
        if is_event_stream(resp) {
            return Ok(RespCacheable::Uncacheable(NoCacheReason::Custom(
                "event-stream",
            )));
        }
        // The origin's own verdict comes before the whitelist: it is
        // the origin that knows the response is private.
        let cache_control = CacheControl::from_resp_headers(resp);
        if let Some(cache_control) = cache_control.as_ref()
            && (cache_control.no_store() || cache_control.private())
        {
            return Ok(RespCacheable::Uncacheable(NoCacheReason::OriginNotCache));
        }
        if !cache.types.allows(session.req_header().uri.path()) {
            return Ok(RespCacheable::Uncacheable(NoCacheReason::Custom("type")));
        }
        let now = std::time::SystemTime::now();
        let freshness = cache::freshness::resolve(
            now,
            cache_control.as_ref(),
            Duration::from_secs(cache.config.ttl),
        );
        let meta = CacheMeta::new(
            freshness.fresh_until,
            now,
            freshness.stale_while_revalidate_sec,
            freshness.stale_if_error_sec,
            resp.clone(),
        );
        Ok(RespCacheable::Cacheable(meta))
    }

    /// The cache varies on the request's `Accept-Encoding` and on
    /// nothing else.
    ///
    /// The origin's own `Vary` declaration takes no part in it: the
    /// cache serves the static-asset whitelist, whose responses are
    /// the same for every visitor, so the only difference a client
    /// can provoke is the encoding (issue #259).
    fn cache_vary_filter(
        &self,
        _meta: &CacheMeta,
        _ctx: &mut Self::CTX,
        request: &RequestHeader,
    ) -> Option<HashBinary> {
        let encoding = request
            .headers
            .get("accept-encoding")
            .and_then(|value| value.to_str().ok());
        Some(cache::key::encoding_variance(encoding))
    }

    /// Single emit point for traffic stats. Pingora calls this on
    /// every request end — `request_filter` short-circuit, success
    /// `finish`, and `handle_error`. `try_send` only; see
    /// `docs/design/traffic.md`.
    async fn logging(
        &self,
        session: &mut Session,
        e: Option<&pingora::Error>,
        ctx: &mut Self::CTX,
    ) {
        self.app.traffic.on_finish(traffic_sample(session, ctx));
        // The tun log's failure row (issue #293).
        //
        // The hook is where the error, the session and the request
        // state meet: the connector has no session, and the error
        // alone carries no method, path or client address. The
        // request fields come from the access-log entry when
        // `record_access_log` already ran (the entry took ownership of
        // the request's strings), and from the request state
        // otherwise — the same arrangement the traffic sample uses.
        if let Some(e) = e
            && !ctx.tun_name.is_empty()
            && !ctx.tun_error_logged
        {
            ctx.tun_error_logged = true;
            record_tun_error_row(&self.app, session, ctx, e);
        }
    }
}

/// Record the failure of a tun request in the tun log (issue #293).
///
/// The classification is the error's own type — the connector builds
/// its errors with `ErrorType::new_code(kind, 0)`, so the kind rides
/// along with the error (see `tunnel::connector::tun_error`).
/// Anything the gateway cannot classify is an `upstream_error`.
///
/// The reason is the error's **context**: `pingora_error::Error`
/// exposes it as a public field, so this is the text the connector
/// wrote — not a line parsed back out of a rendered message.
fn record_tun_error_row(app: &Arc<App>, session: &Session, ctx: &RequestState, e: &pingora::Error) {
    let (method, path, host, client_ip) = match ctx.entry.as_ref() {
        Some(entry) => (
            Some(entry.method.clone()),
            Some(entry.path.clone()),
            Some(entry.host.clone()),
            Some(entry.client_ip.clone()),
        ),
        None => (
            Some(ctx.method.clone()),
            Some(ctx.path.clone()),
            Some(ctx.host.clone()),
            Some(access_log_client_ip(ctx)),
        ),
    };
    app.push_tun_log(TunLogEntry {
        target: tun_target(ctx),
        method,
        path,
        host,
        // The status the **client** was answered with — the 502
        // pingora wrote, not the upstream's. Zero when nothing was
        // written (the connection died before the answer).
        status: Some(
            session
                .response_written()
                .map(|h| h.status.as_u16())
                .unwrap_or(0),
        ),
        duration_ms: Some(ctx.start.elapsed().as_millis() as u64),
        client_ip,
        error_kind: Some(tun_error_kind(e.etype().as_str()).to_string()),
        error: error_reason(e),
        ..TunLogEntry::new(TunLogKind::Error, ctx.tun_name.to_string())
    });
}

/// The reason the gateway wrote, found on the innermost error of the
/// chain.
///
/// `pingora_error::Error` exposes its context as a public field, so
/// the reason is the text the connector wrote — but pingora wraps an
/// error that happens *after* the connection with
/// `more_context("Peer: …")`, and that wrapper moves the original
/// text into the **cause**. The innermost error is the one the
/// gateway built, so its context is the reason.
fn error_reason(e: &pingora::Error) -> Option<String> {
    let mut current = e;
    while let Some(cause) = current.cause.as_deref() {
        let Some(inner) = cause.downcast_ref::<pingora::Error>() else {
            break;
        };
        current = inner;
    }
    current.context.as_ref().map(|c| c.as_str().to_string())
}

/// The traffic class of a request.
///
/// An upgrade outranks the streaming marker: a client that sends both
/// `Upgrade: websocket` and `Accept: text/event-stream` is doing a
/// WebSocket handshake, not an SSE stream (issue #91). Both classes
/// are excluded from the latency histogram and the RPS rings, so the
/// only difference is the `ws_req` / `stream_req` counters on the
/// traffic page.
fn traffic_kind_for(is_upgrade: bool, is_streaming: bool) -> pangolin_core::TrafficKind {
    if is_upgrade {
        pangolin_core::TrafficKind::Websocket
    } else if is_streaming {
        pangolin_core::TrafficKind::Stream
    } else {
        pangolin_core::TrafficKind::Http
    }
}

/// Whether a response is an event stream.
///
/// An event stream never ends, so it must never be cached: the entry
/// would pin the connection open and serve a stale event forever
/// (issue #259).
///
/// The rule is the shared one — the same marker the gateway uses to
/// recognize a streaming *request* — so the two cannot disagree about
/// what an event stream is.
fn is_event_stream(resp: &ResponseHeader) -> bool {
    resp.headers
        .get_all("content-type")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| pangolin_core::is_streaming_header("content-type", value))
}

/// Whether the request's headers mark it as a streaming request.
///
/// The shared rule is `pangolin_core::is_streaming_header` — the
/// same predicate `pangolin_core::is_streaming_request` applies to
/// a whole request, so the gateway and the core can never disagree
/// about what a streaming request is.
///
/// The header map is asked for exactly the header names the rule
/// names (`pangolin_core::STREAMING_HEADER_NAMES`): a header that
/// cannot carry the marker is never converted to a string, and the
/// map is never copied into an owned `Vec` to be scanned.
///
/// A header value that is not valid UTF-8 is read as an empty value
/// — the reading the owned-copy path had.
fn is_streaming_headers(headers: &HeaderMap) -> bool {
    pangolin_core::STREAMING_HEADER_NAMES.iter().any(|name| {
        headers
            .get_all(*name)
            .iter()
            .any(|value| pangolin_core::is_streaming_header(name, value.to_str().unwrap_or("")))
    })
}

/// The request's `User-Agent`, borrowed from the request headers.
///
/// The hot path must not copy the value out of the header map: every
/// consumer takes a borrow, and the access log copies it once — when
/// it builds the entry (issue #224).
///
/// `HeaderMap::get` does the case-insensitive lookup in O(1) (vs. an
/// O(n) `.iter().find(...)` linear scan) and returns the first
/// matching value, which is what the owned copy used to see.
///
/// A value that is not **visible ASCII** reads as "no user agent":
/// `HeaderValue::to_str` rejects anything outside `0x20..=0x7e` plus
/// tab, so a non-ASCII value — invalid UTF-8 or valid UTF-8 with
/// non-ASCII bytes in it — is dropped. The bot rules are ASCII, so
/// such a value cannot match one anyway, and unwrapping the
/// conversion would panic on the request path.
fn request_user_agent(req_header: &RequestHeader) -> Option<&str> {
    req_header
        .headers
        .get("user-agent")
        .and_then(|value| value.to_str().ok())
}

/// Build the upstream peer for a tunnelled backend.
///
/// The peer carries a **numeric** address: `HttpPeer::new` resolves
/// its argument eagerly and panics when the resolution fails, and the
/// target host is resolved by the **tun** — in the operator's own
/// network — not by the gateway. The address therefore carries the
/// target's port and nothing else; the host travels in the `CONNECT`
/// instruction.
///
/// `group_key` is derived from (tun, host, port, scheme): pingora
/// pools upstream connections per peer and `HttpPeer::hash` includes
/// the group key, so two backends that differ only by host must not
/// share a pooled connection — a stream opened for one backend would
/// otherwise be handed to a request for another.
fn tunnel_peer(
    app: &Arc<App>,
    connectors: &TunnelConnectorCache,
    tun_name: &str,
    target: &BackendTarget,
) -> Result<HttpPeer> {
    let (host, port, tls) = match target {
        BackendTarget::Http { host, port, .. } => (host.clone(), *port, false),
        BackendTarget::Https { host, port, .. } => (host.clone(), *port, true),
        BackendTarget::File { .. } => {
            return Err(Error::explain(ErrorType::ReadError, "file:// not a peer"));
        }
    };
    // A numeric address — `HttpPeer::new` resolves eagerly, and the
    // target host is resolved by the **tun** (in the operator's own
    // network), not here. The address carries the target's port and
    // nothing else; the host lives in the CONNECT instruction.
    //
    // The address is `0.0.0.0` on purpose: pingora checks a pooled
    // connection's file descriptor against the peer address, and
    // `0.0.0.0` is the one address that matches any fd (it is a
    // source address, never a destination). That check is what keeps
    // the pooled tunnel stream usable — and it is also why the
    // `group_key` below has to separate the backends explicitly.
    let mut peer = upstream_peer(std::net::SocketAddr::from(([0, 0, 0, 0], port)), tls, &host);
    // The tunnel's connect has its own budget: the connector bounds
    // the CONNECT exchange itself, and its error carries the tunnel's
    // own classification. The peer-level total must not pre-empt it
    // (see `TUNNEL_TOTAL_CONNECTION_TIMEOUT`).
    peer.options.total_connection_timeout = Some(TUNNEL_TOTAL_CONNECTION_TIMEOUT);
    // The group key is the **explicit** separator between two
    // backends' pooled connections. The SNI also ends up in
    // pingora's peer hash, but the SNI is a TLS concept — relying on
    // it for a plain-HTTP backend would be an accident, not a
    // contract. The key is derived from everything that identifies
    // the backend, so it holds whatever the hash happens to include.
    let group_key = tunnel_group_key(tun_name, &host, port, tls);
    peer.group_key = group_key;
    // The connector comes from the cache: one per
    // `(tun, host, port, scheme)`, for the life of the generation
    // (issue #347). The key is the group key the peer computed
    // anyway, so the lookup costs no extra hashing.
    peer.options.custom_l4 = Some(connectors.connector(app, tun_name, &host, port, tls, group_key));
    Ok(peer)
}

/// Build the upstream peer for a request's backend target.
///
/// The target comes from the **request state** — `request_filter`
/// resolved it from one routing revision. Reading the index here
/// could see a *newer* revision, so a request could be routed by one
/// revision and sent to another (issue #253).
///
/// A tun backend gets a peer whose `custom_l4` connector opens a
/// **tunnel byte stream** — from pingora's point of view that is an
/// ordinary upstream connection, so the tunnel path uses pingora's
/// own HTTP machinery (chunked bodies, upgrades, connection reuse)
/// instead of a hand-written counterpart.
///
/// A direct backend is dialled at an address the **resolver**
/// produced: a name is resolved once and cached, an IP literal is
/// parsed. The peer carries that **numeric** address, so pingora's
/// own resolution (`HttpPeer::new` resolves its argument eagerly) is
/// a numeric parse and not a name lookup: the request path does no
/// name resolution at all (issue #253).
async fn upstream_peer_for(
    app: &Arc<App>,
    resolver: &Arc<BackendResolver>,
    connectors: &TunnelConnectorCache,
    ctx: &mut RequestState,
) -> Result<Box<HttpPeer>> {
    // pingora re-enters this hook when it retries. The attempt
    // number walks the addresses of a name that resolved to several,
    // so a retry reaches the next address instead of the same dead
    // one.
    let attempt = ctx.upstream_attempt;
    ctx.upstream_attempt += 1;

    let Some(target) = ctx.target.clone() else {
        return Err(Error::new_str("no backend target"));
    };
    let tun_name: &str = &ctx.tun_name;
    if !tun_name.is_empty() {
        return Ok(Box::new(tunnel_peer(app, connectors, tun_name, &target)?));
    }
    match &*target {
        BackendTarget::Http { host, port, .. } => {
            let addr = resolver.address(host, *port, attempt).await.map_err(|e| {
                // A backend that does not resolve is a gateway error,
                // not a crash: the client gets a 502.
                error!("backend {}:{} could not be resolved: {}", host, port, e);
                Error::explain(ErrorType::ReadError, format!("bad backend: {e}"))
            })?;
            let peer = upstream_peer(addr, false, "");
            Ok(Box::new(peer))
        }
        BackendTarget::Https { host, port, .. } => {
            let addr = resolver.address(host, *port, attempt).await.map_err(|e| {
                error!("backend {}:{} could not be resolved: {}", host, port, e);
                Error::explain(ErrorType::ReadError, format!("bad backend: {e}"))
            })?;
            // The SNI stays the backend's **name**, never the address
            // it resolved to: the certificate is issued for the name.
            let peer = upstream_peer(addr, true, host);
            Ok(Box::new(peer))
        }
        BackendTarget::File { .. } => {
            Err(Error::explain(ErrorType::ReadError, "file:// not a peer"))
        }
    }
}

/// Prepend a backend's path prefix to the upstream request path.
///
/// `base_path` is the prefix of the backend URL (`/apis`); the request
/// keeps its query string. The prefix is joined the way the pre-#153
/// tunnel path joined it: the prefix without its trailing slash, then
/// the request path as it arrived.
fn prepend_base_path(upstream: &mut RequestHeader, base_path: &str) -> Result<()> {
    // A request target that is not valid UTF-8 is kept verbatim by
    // pingora and written to the wire byte for byte; the URI only
    // carries its lossy rendering.  Rewriting the URI would replace
    // those bytes with the replacement characters, so the prefix is
    // not applied — the same outcome the pre-0.9 code had, where the
    // URI was assigned through `DerefMut` while the raw target was
    // left alone (pingora 0.9 dropped `DerefMut` on `RequestHeader`;
    // `set_uri` is its replacement, and it drops the stored target
    // bytes along with it).
    //
    // An **absolute-form** target (RFC 9112 §3.2.2) *is* rewritten:
    // `set_uri` drops the verbatim absolute-form target, and the
    // request goes upstream in origin-form with the prefix applied.
    // pingora 0.8 rejected absolute-form targets outright, so there
    // is no pre-0.9 behaviour to preserve here — see the behaviour
    // deltas in `docs/design/pingora-dependency.md`.
    if !upstream.raw_path_is_utf8() {
        return Ok(());
    }
    let prefix = base_path.trim_end_matches('/');
    let path = upstream.uri.path();
    let query = upstream.uri.query();
    let mut path_and_query = format!("{prefix}{path}");
    if let Some(query) = query {
        path_and_query.push('?');
        path_and_query.push_str(query);
    }
    let mut parts = upstream.uri.clone().into_parts();
    parts.path_and_query = Some(
        path_and_query
            .parse()
            .map_err(|e| Error::explain(ErrorType::ReadError, format!("bad base path: {e}")))?,
    );
    upstream.set_uri(
        http::Uri::from_parts(parts)
            .map_err(|e| Error::explain(ErrorType::ReadError, format!("bad base path: {e}")))?,
    );
    Ok(())
}

/// Rewrite the upstream request's headers per the proxy policy.
///
/// The **rules** live in [`pangolin_core::HeaderPolicy`] — the same
/// rules the `file://` path applies — and they are applied **in
/// place** to pingora's own header map. The headers used to be
/// materialised into an owned `Vec<(String, String)>`, rewritten
/// there and written back: O(n²) time and O(n) allocations per
/// request, and a rewrite that blanked every header value that was
/// not visible ASCII (issue #253).
///
/// Pingora handles the hop-by-hop headers itself, so only the `Host`
/// header and the `X-Forwarded-*` family are touched here — and only
/// the headers the policy actually rewrote. Every other header — the
/// client's `Cookie`, `Via`, an RFC 7239 `Forwarded` chain, the four
/// `P-*` gateway headers the downstream request already carried — is
/// left exactly as it was.
pub fn rewrite_upstream_headers(
    upstream: &mut RequestHeader,
    policy_ctx: &ProxyCtx<'_>,
    backend_authority: Option<&str>,
) {
    // The `X-Forwarded-For` chain the client sent, if any: the
    // policy appends the hop to it.
    let current_xff = upstream
        .headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok());
    let policy = HeaderPolicy::for_request(policy_ctx, backend_authority, current_xff);
    if let Some(host) = &policy.host {
        set_first_header(upstream, "Host", host);
    }
    if let Some(xff) = &policy.forwarded_for {
        set_first_header(upstream, "X-Forwarded-For", xff);
    }
    if let Some(xfh) = &policy.forwarded_host {
        set_first_header(upstream, "X-Forwarded-Host", xfh);
    }
    if let Some(xfp) = &policy.forwarded_proto {
        set_first_header(upstream, "X-Forwarded-Proto", xfp);
    }
}

/// The `Alt-Svc` value the gateway advertises for `port`.
///
/// `ma` is the number of seconds the client may remember the
/// advertisement: a bounded window, so a UDP port that later becomes
/// unreachable stops being tried after five minutes.
fn alt_svc_value(port: u16) -> String {
    format!("h3=\":{port}\"; ma={ALT_SVC_MAX_AGE}")
}

/// How long the client may remember the `Alt-Svc` advertisement.
const ALT_SVC_MAX_AGE: u16 = 300;

/// Replace the **first** value under `name` and keep the rest.
///
/// The name and the value are written through pingora's own
/// mutators: touching `upstream.headers` directly desyncs the
/// header name/case map, and pingora-http asserts on it at
/// iteration time.
///
/// The rest of the values are kept because a header may legitimately
/// carry several of them (`Set-Cookie`, an RFC 7239 `Forwarded`
/// chain) — dropping them would lose the client's data.
///
/// The values are **counted** before they are collected: a header
/// with zero or one value is the common case, and collecting it into
/// a `Vec` was an allocation per rewritten header (issue #338).
fn set_first_header(upstream: &mut RequestHeader, name: &'static str, value: &str) {
    let existing = upstream.headers.get_all(name);
    // `insert_header` replaces **every** value under the name, so
    // the ones we want to keep have to be collected first — but only
    // when there is more than the value the insert overwrites.
    if existing.iter().count() <= 1 {
        upstream.insert_header(name, value).ok();
        return;
    }
    let existing: Vec<HeaderValue> = existing.iter().cloned().collect();
    if upstream.insert_header(name, value).is_err() {
        return;
    }
    // … so the ones we want to keep are appended back.
    for kept in existing.into_iter().skip(1) {
        upstream.append_header(name, kept).ok();
    }
}

// ─────────────────────────────────────────────────────────────────
//  Helpers — build HttpRequest from pingora Session, write
//  HttpResponse back to pingora Session
// ─────────────────────────────────────────────────────────────────

/// Build an `HttpRequest` from a pingora `Session`. The `target`
/// argument is the full URL form (used for tunnel paths) or the
/// path (for file://).
async fn build_request_from_session(
    session: &mut Session,
    target: &str,
) -> Result<HttpRequest, String> {
    let method = session.req_header().method.as_str().to_string();

    let mut body_bytes = Vec::new();
    loop {
        match session.read_request_body().await {
            Ok(Some(data)) => body_bytes.extend_from_slice(&data),
            Ok(None) => break,
            Err(e) => return Err(format!("read_request_body: {e}")),
        }
    }

    let mut headers: Vec<(String, String)> = Vec::new();
    for (k, v) in &session.req_header().headers {
        headers.push((k.to_string(), v.to_str().unwrap_or("").to_string()));
    }

    Ok(HttpRequest {
        method,
        target: target.to_string(),
        version: "HTTP/1.1".to_string(),
        headers,
        body: body_bytes,
    })
}

/// Write an `HttpResponse` to a pingora `Session`. Translates
/// our shared wire format into pingora's `ResponseHeader` +
/// `write_response_body`.
///
/// **Why `append_header` (not `insert_header`)**: a backend may send
/// multiple headers under the same name — the canonical example is
/// `Set-Cookie` (RFC 6265 §3 / RFC 7230 §3.2.2 explicitly carves out
/// `Set-Cookie` as the one header where multi-line wire format is
/// meaningful). `insert_header` **replaces** all existing values
/// under the same name, silently dropping every `Set-Cookie` after
/// the first one. The user-visible symptom was a login flow where
/// only the last `Set-Cookie` reached the browser, the session
/// cookie got overwritten, and `/chat` immediately redirected back
/// to `/login`.
///
/// `append_header` adds the new value without removing existing
/// ones. For single-value headers like `Content-Length` it behaves
/// identically to `insert_header` for the common case (one value
/// in, one value out); if a misbehaving upstream sends duplicate
/// `Content-Length`, surfacing both to the client matches the raw
/// wire bytes the upstream sent — the right thing for a transparent
/// proxy.
///
/// See `real_e2e_tunnel_preserves_multiple_set_cookie`.
///
/// The answer arrives in its parts, the body already opened: the
/// file body of a `file://` answer is opened before the access log
/// is written, so that a file the gateway cannot read is a 500 the
/// log carries, and not a 500 only the client sees.
async fn write_response_to_session(
    session: &mut Session,
    status_line: String,
    headers: Vec<(String, String)>,
    source: BodySource,
) {
    let status = parse_status_from_line(&status_line);
    let mut hdr = match ResponseHeader::build(status, None) {
        Ok(h) => h,
        Err(e) => {
            error!("failed to build response header: {}", e);
            let _ = session.respond_error(500).await;
            return;
        }
    };
    for (k, v) in &headers {
        if let Ok(value) = HeaderValue::from_str(v) {
            // We can't pass `k.as_str()` here even though it's cheaper
            // — pingora's `ResponseHeader::append_header` requires
            // `'static` for the name (its internal `IntoCaseHeaderName`
            // bound bottoms out in `bytes::Bytes`/`HeaderName`, which
            // both need owned storage).  `k.clone()` is the cheapest
            // path that satisfies the bound: a single short-string
            // allocation per header.
            //
            // `value` is already an owned `HeaderValue` from
            // `HeaderValue::from_str` above — no extra clone there.
            hdr.append_header(k.clone(), value).ok();
        }
    }
    // Only synthesise `Content-Length` when neither a `Content-Length` nor a
    // `Transfer-Encoding` header is already present.  RFC 7230 §3.3.3 forbids
    // both being set on the same message — some clients treat the combination
    // as a request-smuggling signal — and `encode_http_response` in
    // `pangolin-core` makes the same dual check.  Mirroring that guard keeps
    // the two code paths consistent for chunked upstream responses.
    let has_content_length = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
    let has_transfer_encoding = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"));
    if !has_content_length && !has_transfer_encoding {
        hdr.append_header("Content-Length", source.len().to_string())
            .ok();
    }
    if let Err(e) = session.write_response_header(Box::new(hdr), false).await {
        error!("failed to write response header: {}", e);
        return;
    }
    match source {
        BodySource::Buffered(bytes) => {
            if let Err(e) = session.write_response_body(Some(bytes), true).await {
                error!("failed to write response body: {}", e);
            }
        }
        BodySource::File(mut reader, _) => {
            // The bytes are read in chunks and written as they
            // arrive: the file never sits in memory in full
            // (issue #332).
            loop {
                match reader.next_chunk().await {
                    Ok(Some(chunk)) => {
                        if let Err(e) = session
                            .write_response_body(Some(Bytes::from(chunk)), false)
                            .await
                        {
                            log_body_failure(&e);
                            return;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        // The status code is already on the wire:
                        // the transfer cannot be turned into an
                        // error response. The answer stays short of
                        // the `Content-Length` it announced, so
                        // pingora's own length check fails the
                        // response and the connection is not reused.
                        warn!("failed to read the response body: {}", e);
                        return;
                    }
                }
            }
            if reader.remaining() > 0 {
                // The file ended before the bytes the response
                // promised — it was truncated under the gateway. The
                // answer is short, and the length check below closes
                // the connection.
                warn!(
                    "the file ended {} bytes short of the announced length",
                    reader.remaining()
                );
            }
            if let Err(e) = session.write_response_body(None, true).await {
                log_body_failure(&e);
            }
        }
    }
}

/// Open the body of an answer.
///
/// A file body is opened here — **before** the answer is logged — so
/// that a file the gateway cannot read is a 500 the access log
/// carries, and not a 500 only the client sees.
async fn open_response_body(
    status_line: String,
    headers: Vec<(String, String)>,
    body: ResponseBody,
) -> (String, Vec<(String, String)>, BodySource) {
    match body {
        ResponseBody::Bytes(bytes) => (
            status_line,
            headers,
            BodySource::Buffered(Bytes::from(bytes)),
        ),
        ResponseBody::File { path, offset, len } => {
            match FileChunkReader::open(&path, offset, len).await {
                Ok(reader) => (status_line, headers, BodySource::File(reader, len)),
                Err(e) => {
                    // The file cannot be opened: the answer is a 500
                    // with the same shape as every other error of
                    // the backend.
                    let error = error_response(500, &format!("read error: {e}"));
                    let HttpResponse {
                        version: _,
                        status_line,
                        headers,
                        body,
                    } = error;
                    let bytes = body
                        .as_bytes()
                        .map(Bytes::copy_from_slice)
                        .unwrap_or_default();
                    (status_line, headers, BodySource::Buffered(bytes))
                }
            }
        }
    }
}

/// The body of a response, ready to be written to the session.
enum BodySource {
    /// The whole body, in memory.
    Buffered(Bytes),
    /// A range of a file on disk, already opened, and how many
    /// bytes it carries.
    File(FileChunkReader<tokio::fs::File>, u64),
}

impl BodySource {
    /// How many bytes the body carries.
    fn len(&self) -> u64 {
        match self {
            BodySource::Buffered(bytes) => bytes.len() as u64,
            BodySource::File(_, len) => *len,
        }
    }
}

/// Log a failed body write.
///
/// A client that walks away in the middle of a transfer is not a
/// server error: the status code is already on the wire, the
/// connection is simply closed. Anything else is worth a warning.
fn log_body_failure(err: &pingora_core::Error) {
    if is_client_gone(err) {
        debug!("the client went away during the response body: {}", err);
    } else {
        warn!("failed to write the response body: {}", err);
    }
}

/// Whether a failure is the client hanging up.
///
/// The root cause of a write failure is the socket error the write
/// ran into, and a broken pipe is what a client that closed the
/// connection looks like.
fn is_client_gone(err: &pingora_core::Error) -> bool {
    err.root_cause()
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            )
        })
}

/// Build an [`AccessLogEntry`](pangolin_core::AccessLogEntry) from the
/// per-request [`RequestState`] and the client address from
/// `session`, and push it to [`App::push_access_log`]. Shared by
/// `response_filter` (direct / pingora path) and the tunnel +
/// file:// short-circuits in `request_filter` so every response
/// that the user actually sees is logged exactly once.
///
/// Tunnel and file paths in `request_filter` return `Ok(true)` to
/// short-circuit pingora, which means the proxy's `response_filter`
/// is never called for them — without this helper those requests
/// would silently disappear from the `/logs` page.
/// Respond with `415 Unsupported Media Type` and a small JSON
/// body explaining why a streaming request is not valid on a
/// `file://` backend.
///
/// 415 (not 400) is the right code per RFC 7231 §6.5.13: the
/// server *understands* the request and the `text/event-stream`
/// media type, but refuses to process it on this particular
/// resource. A bare 400 would lump "no streaming concept" in
/// with every other "this is malformed" failure and force the
/// caller to read the log to tell them apart. The body is
/// JSON so a programmatic client can branch on the
/// `error` field; the `message` is human-readable for anyone
/// reading the response in a browser devtools panel.
async fn respond_streaming_unsupported_on_file(session: &mut Session) {
    use serde_json::json;
    let body = json!({
        "error": "streaming_unsupported",
        "message": "Server-Sent Events (text/event-stream) are not \
                    supported on file:// backends. file:// serves a \
                    single on-disk file and has no concept of an \
                    infinite, chunked stream. Configure a tunnel or \
                    an HTTP(S) backend to stream responses.",
    })
    .to_string();
    let mut hdr = match ResponseHeader::build(415, None) {
        Ok(h) => h,
        Err(e) => {
            error!("failed to build 415 response: {e}");
            let _ = session.respond_error(500).await;
            return;
        }
    };
    hdr.insert_header("Content-Type", "application/json").ok();
    hdr.insert_header("Content-Length", body.len().to_string().as_bytes())
        .ok();
    if let Err(e) = session.write_response_header(Box::new(hdr), false).await {
        warn!("failed to write 415 response header: {e}");
        return;
    }
    if let Err(e) = session
        .write_response_body(Some(Bytes::from(body)), true)
        .await
    {
        warn!("failed to write 415 response body: {e}");
    }
}

/// The body of a `403` the gateway itself produces for this site.
///
/// The site's own page when it has one, the built-in default page
/// otherwise. Used for **every** gateway-produced 403 — the origin
/// guard and the IP-blacklist rule — while a 403 produced by the
/// upstream backend is passed through unchanged (issue #122).
///
/// The page is **borrowed**: it was built with the routing revision,
/// so a rejection does not copy it (issue #338).
fn site_custom_403_body(limit_cfg: Option<&pangolin_core::ratelimit::SiteLimitConfig>) -> &Bytes {
    limit_cfg
        .and_then(|c| c.pages.custom_403.as_ref())
        .unwrap_or(&pangolin_core::ratelimit::DEFAULT_403_PAGE_BYTES)
}

/// Answer a request the gateway itself rejected.
///
/// `status` is 403 (the origin guard or a blacklist rule matched) or
/// 429 (the client is over one of the site's limits). The 429 carries
/// a `Retry-After` header with the number of seconds left in the
/// counting window that tripped, and its body is the site's custom
/// page or the built-in default one.
///
/// The body is **bytes**: the page was built with the routing
/// revision, so a rejection does not copy it (issue #338).
async fn respond_rejection(
    session: &mut Session,
    status: u16,
    retry_after: Option<u64>,
    content_type: &str,
    body: &Bytes,
) {
    let mut hdr = match ResponseHeader::build(status, None) {
        Ok(h) => h,
        Err(e) => {
            error!("failed to build rejection response: {e}");
            let _ = session.respond_error(500).await;
            return;
        }
    };
    hdr.insert_header("Content-Type", content_type.as_bytes())
        .ok();
    if let Some(secs) = retry_after {
        hdr.insert_header("Retry-After", secs.to_string().as_bytes())
            .ok();
    }
    hdr.insert_header("Content-Length", body.len().to_string().as_bytes())
        .ok();
    if let Err(e) = session.write_response_header(Box::new(hdr), false).await {
        warn!("failed to write {status} response header: {e}");
        return;
    }
    if let Err(e) = session.write_response_body(Some(body.clone()), true).await {
        warn!("failed to write {status} response body: {e}");
    }
}

/// The answer to a `PURGE` on the public listener.
///
/// The method is not one the gateway serves: the cache is managed by
/// the admin UI, and the admin UI asks for a session (issue #418).
///
/// The body is a short plain text that names the endpoint that does
/// the job — the operator who sent the `PURGE` learns where to go.
async fn refuse_purge(session: &mut Session) {
    let body = "PURGE is not allowed on the public listener. The edge cache is managed by \
                the admin UI: open /cache and use the delete actions there.";
    let mut header = match ResponseHeader::build(405, None) {
        Ok(header) => header,
        Err(e) => {
            error!("failed to build the PURGE refusal: {}", e);
            let _ = session.respond_error(405).await;
            return;
        }
    };
    header
        .insert_header("Content-Type", "text/plain; charset=utf-8")
        .ok();
    header
        .insert_header("Content-Length", body.len().to_string().as_bytes())
        .ok();
    // A 405 has to name the methods the resource does serve
    // (RFC 9110, 15.5.6).
    header
        .insert_header("Allow", "GET, HEAD, POST, PUT, DELETE, PATCH, OPTIONS")
        .ok();
    if let Err(e) = session.write_response_header(Box::new(header), false).await {
        error!("failed to write the PURGE refusal header: {}", e);
        return;
    }
    if let Err(e) = session
        .write_response_body(Some(Bytes::from(body)), true)
        .await
    {
        error!("failed to write the PURGE refusal body: {}", e);
    }
}

/// Convert a pingora [`SocketAddr`] reference into a
/// `std::net::SocketAddr` (the type the
/// `pangolin_core::client_ip` / `pangolin_core::pgl` APIs consume).
///
/// Pingora's `SocketAddr` is an enum wrapping the standard type
/// plus a Unix-socket variant we never see in production. The
/// `Inet` arm is the only one we care about; Unix sockets fall
/// through to `None` (the resolver's peer-IP fallback chain).
///
/// `pangolin-core` deliberately avoids a pingora dependency, so
/// this conversion lives at the boundary in `ngx` instead of in
/// the resolver itself.
fn peer_addr_std(session: &Session) -> Option<std::net::SocketAddr> {
    use pingora::protocols::l4::socket::SocketAddr as PgSocketAddr;
    session.client_addr().and_then(|a| match a {
        PgSocketAddr::Inet(sa) => Some(*sa),
        #[cfg(unix)]
        PgSocketAddr::Unix(_) => None,
    })
}

/// Snapshot the first-level headers the resolver consults off the
/// request.
///
/// The resolver's header lookup borrows the values: the request
/// header cannot be borrowed immutably while it is being mutated (we
/// strip + write the gateway headers right after), so the values are
/// read out of the session first.
///
/// The snapshot is a **fixed-length** structure and the names come
/// from the routing revision, so the request path allocates neither
/// a name list nor a map (issue #253).
fn snapshot_first_level_headers<'a>(
    names: &'a [String],
    session: &'a Session,
) -> pangolin_core::pgl::FirstLevelHeaders<'a> {
    let mut headers = pangolin_core::pgl::FirstLevelHeaders::new();
    for name in names {
        if let Some(value) = session.get_header(name.as_str())
            && let Ok(value) = std::str::from_utf8(value.as_bytes())
        {
            headers.push(name, value);
        }
    }
    headers
}

/// Strip the four gateway header names from the request and write
/// pangolin's own values.
///
/// The strip is **unconditional**: a client-supplied `P-Client-Ip`
/// must never reach the backend, otherwise the unified headers are
/// just one more opinion the backend has to weigh. The write is
/// gated by `pgl_headers_enabled` — but the names are still
/// stripped when the headers are disabled, so a client can never
/// impersonate them.
///
/// The values are **owned** header values: they are built before the
/// header map is mutated, because the country and the region are
/// borrowed from that very map (issue #338).
fn apply_pgl_headers(session: &mut Session, values: Option<&[(&'static str, HeaderValue); 4]>) {
    let req = session.req_header_mut();
    for name in pangolin_core::pgl::PGL_HEADER_NAMES {
        req.remove_header(name);
    }
    let Some(values) = values else {
        return;
    };
    for (name, value) in values {
        req.insert_header(*name, value.clone()).ok();
    }
}

/// The four gateway header values, as owned header values.
///
/// The values are **copied** out of the request headers before the
/// header map is mutated: the country and the region are borrowed
/// from it, and a borrowed value cannot outlive the mutation (issue
/// #338). The client IP is the one value that has to be built
/// anyway — an address has no borrowed form.
fn pgl_header_values(pgl: &pangolin_core::PglHeaders<'_>) -> [(&'static str, HeaderValue); 4] {
    let pairs = pgl.to_pairs();
    std::array::from_fn(|index| {
        let (name, value) = &pairs[index];
        (*name, legal_header_value(name, value))
    })
}

/// The header values already warned about.
///
/// A value that cannot be written is *config* state — the operator's
/// own bot registry — not per-request data. Warning on every request
/// would flood the log, so one line per distinct value is enough.
static WARNED_VALUES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// The value to write for a gateway header.
///
/// An empty value is legal — the header must be present even when the
/// value is unknown — and `HeaderValue::from_str` accepts it.
///
/// A value that is *not* legal must not make the header disappear:
/// the contract is "the header is always present", and a backend
/// cannot tell an absent header from an empty one. Only the bot's
/// registry id can be illegal — it comes from the operator's own YAML
/// — so this is a misconfigured registry, and the operator has to hear
/// about it (once).
fn legal_header_value(name: &str, value: &str) -> HeaderValue {
    match HeaderValue::from_str(value) {
        Ok(v) => v,
        Err(_) => {
            warn_once_per_value(name, value);
            HeaderValue::from_static("")
        }
    }
}

/// Warn about a header value that cannot be written — once per
/// distinct value.
fn warn_once_per_value(name: &str, value: &str) {
    let seen = WARNED_VALUES.get_or_init(|| Mutex::new(HashSet::new()));
    let first = match seen.lock() {
        Ok(mut seen) => seen.insert(value.to_string()),
        // A poisoned lock must not take the request down — warn and
        // carry on.
        Err(_) => true,
    };
    if first {
        warn!(
            "pgl: {name} carries a value that is not a legal header value \
             — writing an empty one; check the bot registry"
        );
    }
}

/// Classify a request's `Referer` header into an external referral.
///
/// Returns `Some(hit)` when the request is a **top-level document
/// navigation** whose referrer belongs to a different site (or to no
/// site of ours at all). Returns `None` for every other request:
/// a subresource, a request without a referer, a referer without a
/// host, or a referer inside the current site.
///
/// Pure function over the request state and the domain index — the
/// caller holds the index lock.
///
/// The eligibility rule is decided from the **request**, not from the
/// response's `Content-Type`: the request-side signal is available
/// uniformly on every path that reaches the access log (including the
/// `file://` and tunnel short-circuits) and needs no upstream round
/// trip.
fn classify_referer(
    ctx: &RequestState,
    current_site: &str,
    domain: &std::collections::HashMap<String, Arc<pangolin_core::Site>>,
    sec_fetch_dest: Option<&str>,
    accept: Option<&str>,
) -> Option<pangolin_core::RefererHit> {
    let raw = ctx.referer.as_deref()?;
    // Document-ness is checked first: it is a header lookup plus a
    // substring compare, while the parse allocates two `String`s. A
    // subresource request carries the same `Referer` as its parent
    // page, so most requests that reach this point fail here.
    if !pangolin_core::referer::is_document_request(sec_fetch_dest, accept) {
        return None;
    }
    let hit = pangolin_core::referer::parse_referer(raw)?;
    if !pangolin_core::referer::is_external_referer(&hit.referer_host, current_site, domain) {
        return None;
    }
    Some(hit)
}

/// Append the access-log entry to the live broadcast + ring buffer
/// (issue #73 + fix-client-ip + issue #115).
///
/// The client IP is **not** resolved here: `request_filter` resolves
/// it once per request and stores the result on the
/// [`RequestState`], so the log, the `P-Client-Ip` header and the
/// knownbots verification all show the same string (R10). The
/// `unknown` literal is preserved as the final fallback so old
/// log-parsing scripts do not break.
///
/// The referer side-channel is fanned out from here too, through a
/// **separate** [`App::push_referer_log`] call: the bot branch of
/// `push_access_log` returns early in three places, so a referer
/// branch placed after it would never fire.
///
/// The `User-Agent` is **borrowed** from the request headers, not
/// copied out of them: it is the only copy the request path makes of
/// the value, and it happens here — once — when the entry is built
/// (issue #224).
///
/// The function is synchronous for the same reason: a borrow of the
/// request headers must not cross an `await`, which would demand
/// `Session: Sync`.
fn record_access_log(
    app: &Arc<App>,
    ctx: &mut RequestState,
    status: u16,
    user_agent: Option<&str>,
) {
    let duration_ms = ctx.start.elapsed().as_millis() as u64;
    // The entry takes **ownership** of the request's strings: they
    // are moved out of the request state, not copied into it. The
    // request path made a copy of every one of them before
    // (issue #253).
    //
    // The traffic sample reads them from the entry afterwards — see
    // [`traffic_sample`].
    let entry = Arc::new(pangolin_core::AccessLogEntry {
        timestamp: chrono::Utc::now(),
        method: std::mem::take(&mut ctx.method),
        path: std::mem::take(&mut ctx.path),
        host: std::mem::take(&mut ctx.host),
        status,
        duration_ms,
        backend: ctx.backend.to_string(),
        client_ip: std::mem::take(&mut ctx.log_client_ip)
            .unwrap_or_else(|| pangolin_core::client_ip::UNKNOWN.to_string()),
        // The only copy of the User-Agent on the request path: it is
        // read in place from the request headers and copied once,
        // here, into the entry. Consumed by `App::push_access_log`'s
        // bot side-channel; a missing UA simply skips the bot path.
        user_agent: user_agent.map(String::from),
        // The `Referer` header, verbatim. `request_filter` captured it
        // once (no parsing, no stripping — see `RequestState::referer`);
        // this is the copy that lands in the entry, and the bot log
        // inherits the very same string through the entry.
        referer: ctx.referer.take(),
        // Whether the edge cache answered this request (issue #259).
        // `None` when the cache was not involved at all.
        cache_hit: ctx.cache_enabled.then_some(ctx.cache_hit),
    });
    // The referer fan-out goes first: it needs a borrow of the
    // entry, and `push_access_log` consumes it.
    if let Some(hit) = ctx.referer_hit.as_ref() {
        app.push_referer_log(&entry, hit);
    }
    // The tun fan-out sits between the two: it borrows the entry too,
    // and it has to run before `push_access_log_verified` consumes it
    // (issue #293).
    record_tun_request(app, ctx, &entry);
    // The verified bot identity travels with the request: the
    // crawler was verified **once**, in `request_filter`, so the bot
    // side-channel does not verify it again (issue #253).
    let bot = ctx.bot.take();
    ctx.entry = Some(entry.clone());
    app.push_access_log_verified(entry, bot);
}

/// Record the request in the tun log (issue #293).
///
/// A request that went to a tun backend belongs in the tun log as
/// well: the operator's question about a tunnel is "what did it
/// carry?", and the access log alone cannot answer it — it does not
/// say which tun carried the request.
///
/// A request the **edge cache** answered is not a tun row: it never
/// touched the tunnel. A cache that was asked and answered by the
/// origin (`ctx.cache_enabled` is true and `ctx.cache_hit` is false)
/// is a tun row — the request did travel the tunnel.
fn record_tun_request(app: &Arc<App>, ctx: &RequestState, entry: &pangolin_core::AccessLogEntry) {
    if ctx.tun_name.is_empty() {
        return;
    }
    if ctx.cache_enabled && ctx.cache_hit {
        return;
    }
    app.push_tun_log(TunLogEntry {
        target: tun_target(ctx),
        method: Some(entry.method.clone()),
        path: Some(entry.path.clone()),
        host: Some(entry.host.clone()),
        status: Some(entry.status),
        duration_ms: Some(entry.duration_ms),
        client_ip: Some(entry.client_ip.clone()),
        ..TunLogEntry::new(TunLogKind::Request, ctx.tun_name.to_string())
    });
}

/// The `host:port` the request was headed for.
///
/// `None` for a `file://` backend: there is no authority to dial, and
/// the tun log's `target` is the address the tunnel was asked to
/// reach.
fn tun_target(ctx: &RequestState) -> Option<String> {
    match ctx.target.as_deref() {
        Some(target) if !target.is_file() => Some(target.authority()),
        _ => None,
    }
}

/// Record a tun-specific refusal in the tun log (issue #293).
///
/// The gateway refuses two tun requests itself: a `file://` backend
/// behind a tun (501) and a WebSocket upgrade over such a backend
/// (400). Neither reaches pingora's upstream path, so neither shows
/// up in the `logging` hook — the row is written at the refusal
/// itself, with the request fields the refusal had at hand.
fn record_tun_refusal(app: &Arc<App>, ctx: &RequestState, status: u16, reason: &str) {
    app.push_tun_log(TunLogEntry {
        target: tun_target(ctx),
        method: Some(ctx.method.clone()),
        path: Some(ctx.path.clone()),
        host: Some(ctx.host.clone()),
        status: Some(status),
        duration_ms: Some(ctx.start.elapsed().as_millis() as u64),
        client_ip: Some(access_log_client_ip(ctx)),
        error_kind: Some(error_kind::UNSUPPORTED_BACKEND.to_string()),
        error: Some(reason.to_string()),
        ..TunLogEntry::new(TunLogKind::Error, ctx.tun_name.to_string())
    });
}

/// Build a [`pangolin_core::TrafficSample`] for the side-channel.
/// Allocates only host + optional truncated path; everything else
/// is `Copy`. Called from `logging` — never awaits.
///
/// The access-log entry took **ownership** of the request's strings,
/// so the sample reads them from the entry when there is one — the
/// very same values the entry carries. A request that never reached
/// the log (a rejection, a 404) has no entry, and its own strings
/// are still in the request state.
fn traffic_sample(session: &Session, ctx: &RequestState) -> pangolin_core::TrafficSample {
    let (host_value, path_value, method_value) = match ctx.entry.as_ref() {
        Some(entry) => (
            entry.host.as_str(),
            entry.path.as_str(),
            entry.method.as_str(),
        ),
        None => (ctx.host.as_str(), ctx.path.as_str(), ctx.method.as_str()),
    };
    let host = if ctx.host_known && !host_value.is_empty() {
        host_value.to_string()
    } else {
        pangolin_core::traffic::UNKNOWN_HOST.to_string()
    };
    let path = if ctx.traffic_kind == pangolin_core::TrafficKind::Http && ctx.host_known {
        Some(pangolin_core::normalize_path(path_value))
    } else {
        None
    };
    let status = session
        .response_written()
        .map(|h| h.status.as_u16())
        .unwrap_or(0);
    let tls = session
        .digest()
        .and_then(|d| d.ssl_digest.as_ref())
        .is_some();
    // A request the cache answered never reached a backend: it is
    // counted under the cache route, not under the route the site
    // would have taken (issue #260).
    let route = if ctx.cache_hit {
        pangolin_core::TrafficRoute::Cache
    } else {
        ctx.traffic_route
    };
    pangolin_core::TrafficSample {
        host,
        path,
        method: pangolin_core::TrafficMethod::parse(method_value),
        status,
        duration_ms: ctx.start.elapsed().as_millis() as u64,
        bytes_in: session.body_bytes_read() as u64,
        bytes_out: session.body_bytes_sent() as u64,
        route,
        kind: ctx.traffic_kind,
        tls,
        host_known: ctx.host_known,
    }
}

/// Parse the status code from an `HttpResponse::status_line`
/// (format: `"200 OK"`, with the version carried separately in
/// `HttpResponse::version`). Returns 502 if the line is malformed
/// so a broken upstream cannot produce a 0-status response.
fn parse_status_from_line(status_line: &str) -> u16 {
    status_line
        .split(' ')
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502)
}

/// Extract the effective host from the request, preferring the
/// `Host` header but falling back to the HTTP/2 `:authority`
/// pseudo-header.
///
/// The count is the request's: the gateway extracts the host **once**
/// per request — the upstream hooks read it from the request state
/// instead of asking the session again — and the count is what makes
/// that observable (issue #253).
fn host_from_session(session: &Session, ctx: &mut RequestState) -> String {
    extract_host(session.req_header(), ctx)
}

/// Extract the request's host into the request state.
///
/// The count is the request's: the gateway extracts the host **once**
/// per request — the upstream hooks read the host from the state
/// instead of asking the session again — and the count is what makes
/// that observable (issue #253).
fn extract_host(req: &RequestHeader, ctx: &mut RequestState) -> String {
    ctx.host_extractions += 1;
    effective_host(req)
}

/// The effective host of a request header.
///
/// The `Host` header wins; an HTTP/2 request carries the authority
/// in the `:authority` pseudo-header instead, which pingora has
/// already turned into the request's URI.
fn effective_host(req: &RequestHeader) -> String {
    req.headers
        .get("host")
        .and_then(|v| std::str::from_utf8(v.as_bytes()).ok())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| req.uri.authority().map(|a| a.as_str().to_string()))
        .unwrap_or_default()
}

/// The pingora service that owns the shared proxy.
///
/// pingora's `http_proxy_service` takes the proxy **by value**, and
/// the HTTP/3 endpoint needs the very same instance: one `AppProxy`,
/// one upstream client and one keepalive pool for the whole process
/// (issue #377, R8 — the pool's global cap of
/// `min(workers × 256, 4096)` must not double).
///
/// The service therefore holds an `Arc` and forwards every request to
/// the proxy inside it.
pub struct SharedProxy {
    /// The proxy both the TCP and the HTTP/3 path use.
    proxy: Arc<HttpProxy<AppProxy, ()>>,
}

impl SharedProxy {
    /// Build the service around `proxy`.
    pub fn new(proxy: Arc<HttpProxy<AppProxy, ()>>) -> Self {
        Self { proxy }
    }
}

#[async_trait]
impl HttpServerApp for SharedProxy {
    /// Hand the request to the shared proxy.
    ///
    /// The blanket `ServerApp` implementation does the rest: it
    /// reads the request off the connection and calls this method,
    /// which is exactly what pingora's own service does.
    async fn process_new_http(
        self: &Arc<Self>,
        session: ServerSession,
        shutdown: &ShutdownWatch,
    ) -> Option<ReusedHttpStream> {
        self.proxy.process_new_http(session, shutdown).await
    }

    /// The proxy's own cleanup: it flags the shutdown so the
    /// keep-alive requests stop.
    async fn http_cleanup(&self) {
        self.proxy.http_cleanup().await;
    }
}

#[cfg(test)]
mod tests;
