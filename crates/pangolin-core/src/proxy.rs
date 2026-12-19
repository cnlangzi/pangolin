//! Reverse-proxy policy shared by `ngx` and `tun`.
//!
//! **Layering**: this module sits between "site config" (higher) and
//! "transport" (lower). It does not know which transport (pingora
//! server, a tunnel stream, …) ultimately carries the request —
//! callers supply transport-specific executors that consume a
//! [`HttpRequest`] and return a [`HttpResponse`].
//!
//! **Single source of truth for Host rewriting**: [`apply_proxy_policy`]
//! is the only function in the workspace that mutates the `Host`
//! header (and adds `X-Forwarded-*`). Since issue #153 it runs on the
//! gateway only — the tunnel is a byte splice, so the tun has nothing
//! to apply the policy to.
//!
//! See `docs/design/reverse-proxy.md` for the full v8 design.

use std::borrow::Cow;
use std::path::PathBuf;

use crate::types::HostMode;
use crate::{ParseError, parse_backend};

// ── HTTP model ──────────────────────────────────────────────────
//
// The request/response shapes the gateway's proxy path works with.
// They are the gateway's model, not the tunnel's protocol: the tunnel
// is a byte splice (issue #153), so nothing in the tunnel speaks
// HTTP. They used to live in the tunnel module — with the protocol
// they were re-homed here when the protocol moved to the published
// `pangolin-tun` crate (issue #159).

/// A request, as the proxy path sees it: the head fields plus the
/// body it may already have buffered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub target: String,
    pub version: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// A response, as the proxy path builds it: the status line, the
/// headers and the body.
///
/// The body is a [`ResponseBody`]: a `file://` backend may answer
/// with a range of a file on disk, and the transport reads it in
/// bounded chunks instead of holding it all in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub version: String,
    pub status_line: String,
    pub headers: Vec<(String, String)>,
    pub body: ResponseBody,
}

/// Strip RFC 7230 §6.1 hop-by-hop headers.
///
/// Called by [`apply_proxy_policy`] — the only caller that re-writes
/// the request on its way upstream. The tunnel is a byte splice
/// (issue #153), so nothing re-serialises the request bytes on the
/// tun's side any more.
pub fn strip_hop_by_hop_headers(headers: &mut Vec<(String, String)>) {
    fn is_hop_by_hop(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "connection"
                | "keep-alive"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
        ) || lower.starts_with("proxy-")
    }
    headers.retain(|(k, _)| !is_hop_by_hop(k));
}

// ── Scheme ──────────────────────────────────────────────────────

/// The scheme the client used to reach the gateway. Forwarded as
/// `X-Forwarded-Proto` when `apply_proxy_policy` rewrites the Host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Scheme {
    #[default]
    Http,
    Https,
}

// ── ProxyCtx ────────────────────────────────────────────────────

/// Per-request policy context, built by the caller (ngx or tun).
///
/// `original_host` is preserved across the whole pipeline so that
/// `X-Forwarded-Host` can echo it back to the backend.
///
/// Every string the context carries is **borrowed**: the request path
/// already holds the values, and copying them per request was one
/// allocation each (issue #338). The context therefore borrows for as
/// long as the caller needs it — the request state it is built from
/// outlives the rewrite.
#[derive(Debug, Clone, Default)]
pub struct ProxyCtx<'a> {
    pub original_host: &'a str,
    pub original_scheme: Scheme,
    pub host_mode: HostMode,
    pub host_custom: Option<&'a str>,
    /// The TCP peer address (e.g. `203.0.113.42`) — the host
    /// pangolin accepted the connection from. When set, the
    /// proxy policy appends it to `X-Forwarded-For` (or starts
    /// the chain if absent). It is **not** the client's IP:
    /// behind a CDN / LB the peer is a proxy hop, and the
    /// visitor's address travels in the `P-Client-Ip` header
    /// instead (see `docs/design/gateway-headers.md`).
    ///
    /// Both direct and tunnel paths populate this from
    /// `session.client_addr()` on the ngx side; the tunnel
    /// path also ships it inside the tunnel request so the
    /// tun's `apply_proxy_policy` call sees it.
    pub peer_ip: Option<&'a str>,
}

// ── BackendTarget ──────────────────────────────────────────────

/// Disambiguated backend target, produced by [`parse_backend_to_target`].
///
/// `Http` and `Https` carry the host:port to connect to and the
/// `base_path` (the part of the URL after the authority) that
/// should be **prepended** to the request URI before sending.
/// `base_path` is the part of the backend URL **before** any
/// `?query`; it is the request-side path-prefix that turns
/// `GET /chat` into `GET <base>/chat`.
///
/// `File` carries the on-disk root. The path component of the
/// request URI is joined with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendTarget {
    Http {
        host: String,
        port: u16,
        base_path: String,
    },
    Https {
        host: String,
        port: u16,
        base_path: String,
    },
    File {
        doc_root: PathBuf,
    },
}

impl BackendTarget {
    /// True iff this target's `host_mode`-aware code path goes
    /// through [`serve_file_target`] instead of an HTTP client.
    pub fn is_file(&self) -> bool {
        matches!(self, BackendTarget::File { .. })
    }

    /// `host:port` (or the document root for file backends, which never
    /// dial). Caller can use this for logging / metrics — and for the
    /// `Host` header of a `host_mode = Backend` request, so it has to
    /// be the **authority** form.
    ///
    /// An IPv6 literal is bracketed: `parse_authority` strips the
    /// brackets, so the host alone is `::1` — and `::1:8080` is not
    /// an authority, it is an ambiguous mess (issue #253).
    pub fn authority(&self) -> String {
        match self {
            BackendTarget::Http { host, port, .. } | BackendTarget::Https { host, port, .. } => {
                authority_of(host, *port)
            }
            BackendTarget::File { doc_root } => doc_root.display().to_string(),
        }
    }

    /// True iff this target uses TLS when dialing.
    pub fn is_tls(&self) -> bool {
        matches!(self, BackendTarget::Https { .. })
    }
}

// ── parse_backend_to_target ───────────────────────────────────

/// The `host:port` authority of a backend.
///
/// An IPv6 literal is bracketed (RFC 3986 §3.2.2): `::1` becomes
/// `[::1]`, so the authority is `[::1]:8080` and not the ambiguous
/// `::1:8080`.
pub fn authority_of(host: &str, port: u16) -> String {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Wrap [`parse_backend`] (which returns a flat `tun_name:url`
/// pair) into a typed return.
///
/// The returned `BackendTarget` carries the **host, port, and
/// base_path** parsed out of the URL. `tun_name` is the routing
/// prefix — empty means "direct", non-empty means "route through
/// the named tun".
pub fn parse_backend_to_target(backend: &str) -> Result<(String, BackendTarget), ParseError> {
    let (tun_name, url) = parse_backend(backend)?;
    Ok((tun_name, parse_backend_url(&url)?))
}

/// The target of an already-split backend URL.
///
/// [`parse_backend_to_target`] splits the backend and calls this; the
/// routing revision needs the two halves separately — the tunnel name
/// says which tun serves the site's domains, the URL says what the
/// backend is — so the split is exposed (issue #338).
pub fn parse_backend_url(url: &str) -> Result<BackendTarget, ParseError> {
    if let Some(stripped) = url.strip_prefix("file://") {
        // `parse_backend` already validated the scheme; just turn
        // the URL into a PathBuf.
        return Ok(BackendTarget::File {
            doc_root: PathBuf::from(stripped),
        });
    }

    let (scheme_sep, rest) = if let Some(pos) = url.find("://") {
        (pos, &url[pos + 3..])
    } else {
        return Err(ParseError::UnsupportedScheme(url.to_string()));
    };
    let scheme = &url[..scheme_sep];

    // `rest` is `host[:port][/base_path]`
    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, String::new()),
    };
    let (host, port) = parse_authority(authority)
        .ok_or_else(|| ParseError::UnsupportedScheme(format!("bad authority in {url:?}")))?;

    let target = match scheme {
        "http" => BackendTarget::Http {
            host: host.to_string(),
            port,
            base_path,
        },
        "https" => BackendTarget::Https {
            host: host.to_string(),
            port,
            base_path,
        },
        _ => return Err(ParseError::UnsupportedScheme(url.to_string())),
    };
    Ok(target)
}

fn parse_authority(s: &str) -> Option<(&str, u16)> {
    // IPv6: bracketed form `[..]:port`. The closing `]` is
    // guaranteed to appear before the port separator (RFC 3986).
    if let Some(stripped) = s.strip_prefix('[') {
        let end = stripped.find(']')?;
        let host = &stripped[..end];
        let after = &stripped[end + 1..];
        let port: u16 = after.strip_prefix(':')?.parse().ok()?;
        return Some((host, port));
    }
    // Try host:port format for IPv4/hostname
    if let Some(colon) = s.rfind(':') {
        let host = &s[..colon];
        let port = s[colon + 1..].parse::<u16>().ok()?;
        // Reject bare IPv6 (no brackets) by checking if the host
        // portion contains colons — ambiguous and unsupported.
        if host.contains(':') {
            return None;
        }
        Some((host, port))
    } else {
        Some((s, 80))
    }
}

// ── apply_proxy_policy ─────────────────────────────────────────

/// Apply per-site policy to a request **in place**.
///
/// **INVARIANT**: this function never mutates `request.target`,
/// `request.method`, or `request.body`. It only mutates `headers`.
///
/// What it does, in order:
///   1. Strip RFC 7230 §6.1 hop-by-hop headers.
///   2. Rewrite `Host` per `ctx.host_mode`.
///   3. Inject the `X-Forwarded-*` family on **every** path
///      variant (direct + tun, all host_modes) so the
///      upstream always sees the hop path:
///        - `X-Forwarded-For`: append `ctx.peer_ip` to any
///          existing chain (RFC 7239); if absent, just the
///          peer IP.
///        - `X-Forwarded-Proto`: `http` or `https` per
///          `ctx.original_scheme`.
///        - `X-Forwarded-Host`: the public `Host` the client
///          used.
///
/// The visitor's own address travels in the `P-Client-Ip`
/// header instead (see `docs/design/gateway-headers.md`).
///
/// Caller is responsible for constructing `request.target` (the
/// path-prefix concat happens before this is called) and for
/// attaching the right `BackendTarget` to the chosen transport.
pub fn apply_proxy_policy(request: &mut HttpRequest, ctx: &ProxyCtx<'_>) {
    // 1. Hop-by-hop
    strip_hop_by_hop_headers(&mut request.headers);

    // 2-3. Host rewrite and X-Forwarded-*
    apply_host_and_forwarded_headers(request, ctx);
}

/// The header rewrites the proxy policy asks for.
///
/// The **rules** live here; the caller applies them to its own
/// header map. The upstream path used to materialise every request
/// header into an owned `Vec<(String, String)>`, run the policy over
/// it and write the result back — O(n²) time and O(n) allocations
/// per request (issue #253). A policy value plus the caller's own
/// header map keeps one home for the rules and no per-request copy.
///
/// The values are **borrowed** from the request wherever the policy
/// does not have to build a new one: the `Host` of a `Backend` mode
/// request is the backend's authority, the `X-Forwarded-Host` is the
/// host the client sent and the `X-Forwarded-For` of a request
/// without a chain is the peer address — all three are values the
/// request path already holds (issue #338). Only the chain that has
/// to be extended is built.
///
/// A `None` field means "leave the header alone".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeaderPolicy<'a> {
    /// The `Host` value the policy wants.
    pub host: Option<Cow<'a, str>>,
    /// The `X-Forwarded-For` value the policy wants.
    pub forwarded_for: Option<Cow<'a, str>>,
    /// The `X-Forwarded-Host` value the policy wants.
    pub forwarded_host: Option<Cow<'a, str>>,
    /// The `X-Forwarded-Proto` value the policy wants.
    pub forwarded_proto: Option<&'static str>,
}

impl<'a> HeaderPolicy<'a> {
    /// The policy for one request.
    ///
    /// `backend_authority` is the backend's authority (`host:port`) —
    /// the value `host_mode = Backend` puts into the `Host` header.
    /// It is `None` on the paths that do not rewrite `Host` to the
    /// backend: the `file://` path serves a local file, so the
    /// client's `Host` is what the file server sees.
    ///
    /// `current_forwarded_for` is the `X-Forwarded-For` chain the
    /// client sent, if any: the policy appends the hop to it. The
    /// chain is left alone when it already ends with the hop — the
    /// policy never adds the same address twice.
    pub fn for_request(
        ctx: &ProxyCtx<'a>,
        backend_authority: Option<&'a str>,
        current_forwarded_for: Option<&str>,
    ) -> Self {
        // 1. Host rewrite per host_mode. `Passthrough` is a no-op for
        // Host (we leave whatever the client sent — the executor
        // doesn't need to know about the rewrite in that case).
        // `Backend` and `Custom` set the Host to a deterministic
        // value. The executor still has the final say: when
        // `host_mode == Backend`, the executor overwrites Host with
        // the backend's actual authority (host:port), because the
        // proxy context only carries `original_host`. When `Custom`,
        // the executor copies the value the policy just set.
        let host = match ctx.host_mode {
            HostMode::Passthrough => None,
            HostMode::Backend => backend_authority.map(Cow::Borrowed),
            HostMode::Custom => Some(Cow::Borrowed(
                ctx.host_custom
                    .filter(|s| !s.is_empty())
                    .unwrap_or(ctx.original_host),
            )),
        };

        // 2. X-Forwarded-* — apply on EVERY host_mode (including
        // Passthrough) so upstreams can always see the hop path.
        // The headers are only meaningful when the client actually
        // went through this proxy; for direct internal traffic
        // (test fixtures), `ctx.peer_ip` is None and the chain
        // degrades to "no X-Forwarded-For" — the other two
        // (X-Forwarded-Proto, X-Forwarded-Host) are still set
        // because they're cheap and useful.
        //
        // Only the TCP peer is appended: the resolved client IP
        // travels in the `P-Client-Ip` header, never here. Two
        // headers claiming to be the client IP is exactly the
        // inconsistency the gateway-header contract removes.
        let forwarded_for = match ctx.peer_ip.filter(|s| !s.is_empty()) {
            Some(ip) => match current_forwarded_for {
                Some(existing) => {
                    // Append only if the chain doesn't already end
                    // with this IP (avoid duplicates if a buggy
                    // upstream added us to the chain and re-emitted).
                    let last = existing.rsplit(',').next().map(|s| s.trim()).unwrap_or("");
                    if last == ip {
                        None
                    } else {
                        // The chain is **built**: the buffer is sized
                        // for the result, so the extension costs one
                        // allocation (issue #338).
                        let mut chain = String::with_capacity(existing.len() + ip.len() + 2);
                        chain.push_str(existing);
                        chain.push_str(", ");
                        chain.push_str(ip);
                        Some(Cow::Owned(chain))
                    }
                }
                // No chain: the hop is the whole value, and the peer
                // address is a value the request path already holds.
                None => Some(Cow::Borrowed(ip)),
            },
            None => None,
        };

        let forwarded_host = if ctx.original_host.is_empty() {
            None
        } else {
            Some(Cow::Borrowed(ctx.original_host))
        };
        let forwarded_proto = Some(match ctx.original_scheme {
            Scheme::Http => "http",
            Scheme::Https => "https",
        });

        Self {
            host,
            forwarded_for,
            forwarded_host,
            forwarded_proto,
        }
    }
}

fn apply_host_and_forwarded_headers(request: &mut HttpRequest, ctx: &ProxyCtx<'_>) {
    // The current `X-Forwarded-For` chain, if the client sent one.
    let current_xff = request
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("X-Forwarded-For"))
        .map(|(_, v)| v.as_str());
    let policy = HeaderPolicy::for_request(ctx, None, current_xff);
    if let Some(host) = &policy.host {
        upsert_header(&mut request.headers, "Host", host);
    }
    if let Some(xff) = &policy.forwarded_for {
        upsert_header(&mut request.headers, "X-Forwarded-For", xff);
    }
    if let Some(xfh) = &policy.forwarded_host {
        upsert_header(&mut request.headers, "X-Forwarded-Host", xfh);
    }
    if let Some(xfp) = &policy.forwarded_proto {
        upsert_header(&mut request.headers, "X-Forwarded-Proto", xfp);
    }
}

/// Set or replace a header (case-insensitive name match).
fn upsert_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some(slot) = headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
    {
        slot.1 = value.to_string();
        return;
    }
    headers.push((name.to_string(), value.to_string()));
}

// ── is_streaming_request ──────────────────────────────────────

/// The token that marks a request as a streaming one.
///
/// It lives here so that the rule has exactly one home: both
/// [`is_streaming_request`] and the gateway's own per-header check
/// compare against this one constant.
const STREAMING_MARKER: &[u8] = b"text/event-stream";

/// The header names the streaming marker is looked for in.
///
/// The names are lower-case — that is how an `http::HeaderMap`
/// stores them — but the comparison in [`is_streaming_header`] is
/// case-insensitive, so a request may spell them any way.
///
/// The gateway asks the request's header map for exactly these two
/// names, so a header that cannot carry the marker is never even
/// converted to a string.
pub const STREAMING_HEADER_NAMES: [&str; 2] = ["accept", "content-type"];

/// Whether one request header marks the request as a streaming one.
///
/// The header **name** is compared case-insensitively (a request may
/// spell it `Accept` or `ACCEPT`), the **value** as a
/// case-insensitive **substring** — the browser sends
/// `*/*, text/event-stream`.
///
/// The comparison allocates nothing: the gateway runs it on every
/// candidate header of every request, and a lower-cased copy of the
/// value would cost one allocation per candidate header.
pub fn is_streaming_header(name: &str, value: &str) -> bool {
    if !STREAMING_HEADER_NAMES
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
    {
        return false;
    }
    value
        .as_bytes()
        .windows(STREAMING_MARKER.len())
        .any(|window| window.eq_ignore_ascii_case(STREAMING_MARKER))
}

/// Detect if `request` expects a streaming response that should
/// bypass the standard HttpResponse buffering path.
///
/// Heuristics (conservative — only matches things we can be
/// confident are streaming):
///   1. `Accept: text/event-stream` — the canonical SSE marker.
///   2. `Content-Type: text/event-stream` — some backends echo
///      this on the request side (less common, but harmless).
///
/// Future extensions (chunked responses, custom headers, path
/// patterns) can be added here without touching the transport
/// layer. The flag only decides how the response is *accounted*
/// for — since issue #153 both the direct and the tunnelled path
/// stream the response natively.
///
/// This is the framework-neutral **whole-request** entry point: it
/// takes the owned [`HttpRequest`] the framework-neutral code works
/// with. The gateway's request path does not go through it — it
/// applies [`is_streaming_header`] to the headers it already holds
/// (issue #217) — so the rule still has exactly one home.
pub fn is_streaming_request(request: &HttpRequest) -> bool {
    request
        .headers
        .iter()
        .any(|(name, value)| is_streaming_header(name, value))
}

// ── serve_file_target ─────────────────────────────────────────

/// The size above which a file body is streamed instead of buffered.
///
/// The threshold judges the number of bytes the response **sends**,
/// not the size of the file: a range over a huge file sends few
/// bytes and is buffered, and a small file is read in one go.
/// Below the threshold the body is one read and one write; above it
/// the body is read in [`FILE_STREAM_CHUNK_SIZE`] chunks, so the
/// memory one request holds does not grow with the size of the file
/// and is capped at the threshold.
///
/// It is a constant and not a configuration key on purpose: a new
/// configuration key is part of the published contract (AGENTS.md,
/// invariant 7), and this is an implementation detail of the memory
/// ceiling.
pub const FILE_STREAM_THRESHOLD: usize = 256 * 1024;

/// The size of one chunk of a streamed file body.
///
/// 64 KiB is the same order as a socket buffer and a TLS record
/// batch: one chunk read is one write syscall and about one TCP
/// segment.
pub const FILE_STREAM_CHUNK_SIZE: usize = 64 * 1024;

/// What a response body carries.
///
/// A `file://` backend answers with a file on disk, and a file may
/// be bigger than the memory one request may hold. The body is then
/// a **range of a file**: the transport reads it in bounded chunks
/// and writes it to the socket as it arrives, so a large file never
/// sits in memory in full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponseBody {
    /// The whole body, in memory.
    Bytes(Vec<u8>),
    /// A byte range of a file on disk: the path, the offset of the
    /// first byte, and the number of bytes to send.
    File {
        path: PathBuf,
        offset: u64,
        len: u64,
    },
}

impl ResponseBody {
    /// How many bytes the body carries.
    pub fn len(&self) -> u64 {
        match self {
            ResponseBody::Bytes(bytes) => bytes.len() as u64,
            ResponseBody::File { len, .. } => *len,
        }
    }

    /// Whether the body carries no bytes at all.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes of a buffered body; `None` for a body that lives on
    /// disk.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            ResponseBody::Bytes(bytes) => Some(bytes),
            ResponseBody::File { .. } => None,
        }
    }
}

/// Serve a static file from `doc_root` in response to `request`.
///
/// **Aligned with nginx's `root` + `index` directives:**
///   - Percent-decode the request path, then join it with
///     `doc_root`.
///   - Reject any `..` segment (path traversal guard).
///   - Reject hidden files (basename starting with `.`).
///   - Directory request → try `index.html` then `index.htm`.
///   - 404 on missing (no `try_files` fallback).
///   - 304 on `If-None-Match` (ETag) / `If-Modified-Since` (mtime).
///   - Honours `Range` requests (single-range).
///   - Sets `Content-Type` from extension via `mime_guess`.
///   - Sets `ETag` (mtime+size) and `Last-Modified` headers.
///
/// The response contract is spelled out in
/// `docs/design/reverse-proxy.md` §8 — every rule there has a
/// regression test in `crates/pangolin-core/src/proxy/tests.rs`.
///
/// **No file system call happens on the caller's thread**: the
/// resolution and the read run on the blocking pool, so a slow disk
/// cannot block the worker thread and every request multiplexed on
/// it (issue #332).
///
/// `request.target` is the URI path component (e.g. `/foo/bar.html`),
/// already the request's path (the caller is responsible for
/// stripping any `host_mode`-derived path-prefix logic — that
/// happens in the caller, not here).
pub async fn serve_file_target(request: &HttpRequest, doc_root: &std::path::Path) -> HttpResponse {
    serve_file_target_impl(request, doc_root).await
}

// Internal entry point; kept separate so unit tests can hit it
// without pulling the public re-export.
async fn serve_file_target_impl(request: &HttpRequest, doc_root: &std::path::Path) -> HttpResponse {
    // ── The method ────────────────────────────────────────────
    // Only GET and HEAD are served (nginx's `ngx_http_static_module`
    // does the same). RFC 9110 §15.5.6 requires a 405 to carry the
    // `Allow` header — nginx does not send one, we do.
    if !matches!(request.method.as_str(), "GET" | "HEAD") {
        return method_not_allowed();
    }

    // ── The path ──────────────────────────────────────────────
    // The path is decoded **before** the guards run on it: a guard
    // that ran on the raw path would be bypassed by `%2e%2e%2f`
    // (an encoded `../`) and by `/.%68idden` (an encoded hidden
    // file).
    let decoded = match decode_request_path(&request.target) {
        Ok(path) => path,
        Err(e) => return e.into_response(),
    };

    // Path traversal guard. `..` is refused outright: nginx
    // normalises the path instead, but that would widen the set of
    // reachable files, and the reachable set is a security decision
    // this change does not make.
    if decoded.contains("..") {
        return error_response(400, "Bad Request: path contains '..'");
    }

    // Join with doc_root.
    let rel = decoded.trim_start_matches('/');
    let fs_path = if rel.is_empty() {
        doc_root.to_path_buf()
    } else {
        doc_root.join(rel)
    };

    // ── The resolution ────────────────────────────────────────
    // Every `stat` the request needs happens in one go, on the
    // blocking pool: the worker thread must not wait on the disk
    // (issue #332).
    let resolved = match tokio::task::spawn_blocking({
        let fs_path = fs_path.clone();
        move || resolve_file(&fs_path)
    })
    .await
    {
        Ok(Ok(resolved)) => resolved,
        Ok(Err(e)) => return e.into_response(),
        Err(e) => return error_response(500, &format!("metadata error: {e}")),
    };

    let (path, meta) = match resolved {
        Resolved::File { path, meta } => {
            // The hidden-file guard applies to the requested path,
            // and only when that path **is** a file: the directory
            // branch answered before it (the behaviour the gateway
            // has always had).
            if is_hidden_file(&path) {
                return error_response(403, "Forbidden: hidden file");
            }
            (path, meta)
        }
        Resolved::Index { path, meta } => (path, meta),
    };

    let mime = mime_guess::from_path(&path)
        .first_or_octet_stream()
        .to_string();
    let mtime = meta.modified().ok();
    let total = meta.len();
    let etag = mtime.map(|t| format!("\"{}x{}\"", total, http_date_secs(t)));

    // ── Conditional requests ──────────────────────────────────
    // RFC 9110 §13.1.2 and §13.1.3. `If-None-Match` wins: a
    // request that carries it must not be answered from
    // `If-Modified-Since` (the two validators can disagree, and the
    // entity-tag is the stronger one).
    if is_not_modified(request, etag.as_deref(), mtime) {
        return not_modified(&mime, etag.as_deref(), mtime);
    }

    // ── The range ─────────────────────────────────────────────
    // Only GET has a defined range handling (RFC 9110 §14.2), and
    // the conditional request above already won: RFC 9110 §14.2
    // says the `Range` header is ignored when a conditional GET
    // would have answered 304.
    let is_head = request.method == "HEAD";
    let outcome = if is_head {
        RangeOutcome::Whole
    } else {
        range_outcome(request, total, etag.as_deref(), mtime)
    };

    let (status_line, headers, offset, len) = match outcome {
        RangeOutcome::Unsatisfiable => {
            // RFC 9110 §15.5.17: the 416 tells the client how long
            // the representation is, so it can ask for a range that
            // fits.
            return error_response_with(
                416,
                "Range Not Satisfiable",
                &[("Content-Range", format!("bytes */{total}"))],
            );
        }
        RangeOutcome::Whole => {
            let mut headers = vec![
                ("Content-Type".to_string(), mime),
                ("Content-Length".to_string(), total.to_string()),
                // Match nginx's default for `location` blocks without an
                // explicit `expires` directive — force revalidation per
                // request, don't let downstream caches serve stale copies.
                ("Cache-Control".to_string(), "no-cache".to_string()),
                // RFC 9110 §14.3: the client is told that the
                // representation can be served in pieces.
                ("Accept-Ranges".to_string(), "bytes".to_string()),
            ];
            push_validators(&mut headers, etag.as_deref(), mtime);
            ("200 OK".to_string(), headers, 0, total)
        }
        RangeOutcome::Partial { start, end } => {
            let len = end - start + 1;
            let mut headers = vec![
                ("Content-Type".to_string(), mime),
                (
                    "Content-Range".to_string(),
                    format!("bytes {start}-{end}/{total}"),
                ),
                ("Content-Length".to_string(), len.to_string()),
                ("Cache-Control".to_string(), "no-cache".to_string()),
                ("Accept-Ranges".to_string(), "bytes".to_string()),
            ];
            push_validators(&mut headers, etag.as_deref(), mtime);
            ("206 Partial Content".to_string(), headers, start, len)
        }
    };

    // ── The body ──────────────────────────────────────────────
    // A HEAD carries no body but the headers a GET would carry
    // (RFC 9110 §9.3.2) — and it does not read the file at all.
    if is_head {
        return HttpResponse {
            version: "HTTP/1.1".into(),
            status_line,
            headers,
            body: ResponseBody::Bytes(Vec::new()),
        };
    }

    let body = if len <= FILE_STREAM_THRESHOLD as u64 {
        // Small enough to sit in memory: read exactly the bytes the
        // response sends, from the offset the range names.
        match read_range(&path, offset, len).await {
            Ok(bytes) => ResponseBody::Bytes(bytes),
            Err(e) => return error_response(500, &format!("read error: {e}")),
        }
    } else {
        // Too big to hold: the bytes are read in chunks and written
        // to the socket as they arrive.
        ResponseBody::File { path, offset, len }
    };

    HttpResponse {
        version: "HTTP/1.1".into(),
        status_line,
        headers,
        body,
    }
}

/// The file a request resolves to.
enum Resolved {
    /// The requested path is a file.
    File {
        path: PathBuf,
        meta: std::fs::Metadata,
    },
    /// The requested path is a directory and its index file was
    /// found.
    Index {
        path: PathBuf,
        meta: std::fs::Metadata,
    },
}

/// Why a path did not resolve.
enum ResolveError {
    /// Nothing is there.
    NotFound,
    /// The file system said no.
    Io(std::io::Error),
}

impl ResolveError {
    /// The response that answers the failure.
    fn into_response(self) -> HttpResponse {
        match self {
            ResolveError::NotFound => error_response(404, "Not Found"),
            ResolveError::Io(e) => error_response(500, &format!("metadata error: {e}")),
        }
    }
}

/// Resolve `fs_path` to the file that answers the request.
///
/// Every `stat` the request needs happens here, so the caller can
/// run the whole resolution on the blocking pool in one go.
fn resolve_file(fs_path: &std::path::Path) -> Result<Resolved, ResolveError> {
    match std::fs::metadata(fs_path) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Ok(Resolved::File {
                    path: fs_path.to_path_buf(),
                    meta,
                });
            }
            match index_file(fs_path) {
                Some(resolved) => Ok(resolved),
                None => Err(ResolveError::NotFound),
            }
        }
        // The path is not there: an index file inside it cannot be
        // there either, so there is nothing left to probe.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ResolveError::NotFound),
        Err(e) => Err(ResolveError::Io(e)),
    }
}

/// The index file of `dir`: `index.html`, then `index.htm`.
fn index_file(dir: &std::path::Path) -> Option<Resolved> {
    for name in ["index.html", "index.htm"] {
        let candidate = dir.join(name);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            return Some(Resolved::Index {
                path: candidate,
                meta,
            });
        }
    }
    None
}

/// Whether `path` names a hidden file (a basename starting with a
/// dot).
fn is_hidden_file(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with('.'))
}

/// Why a request path does not decode.
enum PathError {
    /// The path carries a percent-escape that is not a valid escape.
    InvalidEncoding,
    /// The path carries an encoded NUL byte.
    NulByte,
    /// The path carries an encoded slash (`%2F`).
    EncodedSlash,
}

impl PathError {
    /// The response that answers the failure.
    fn into_response(self) -> HttpResponse {
        match self {
            PathError::InvalidEncoding => {
                error_response(400, "Bad Request: invalid percent-encoding in path")
            }
            PathError::NulByte => error_response(400, "Bad Request: NUL byte in path"),
            PathError::EncodedSlash => error_response(400, "Bad Request: encoded slash in path"),
        }
    }
}

/// Percent-decode the path of `target`.
///
/// The query string is cut off **before** the decoding, so an
/// encoded `?` stays part of the file name.
///
/// `+` is **not** a space: it only means a space in a query string
/// (nginx's `plus_in_uri` flag), and this is a path.
///
/// An encoded slash is refused: RFC 3986 §6.2.2.2 says an encoded
/// slash is not equivalent to a slash, and Apache's
/// `AllowEncodedSlashes` defaults to `Off` — a path that decodes
/// into two segments is a different resource than the one that was
/// asked for.
///
/// The decoded path has to be valid UTF-8: the gateway names its
/// files in UTF-8, and a path that decodes into bytes that are not
/// a UTF-8 string names no file the gateway can serve. Such a path
/// is refused like an illegal escape.
fn decode_request_path(target: &str) -> Result<String, PathError> {
    let raw = target_path(target);
    let raw = raw.split_once('?').map(|(path, _)| path).unwrap_or(raw);
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        if i + 2 >= bytes.len() {
            return Err(PathError::InvalidEncoding);
        }
        let hi = hex_value(bytes[i + 1]).ok_or(PathError::InvalidEncoding)?;
        let lo = hex_value(bytes[i + 2]).ok_or(PathError::InvalidEncoding)?;
        match hi * 16 + lo {
            0 => return Err(PathError::NulByte),
            b'/' => return Err(PathError::EncodedSlash),
            byte => out.push(byte),
        }
        i += 3;
    }
    String::from_utf8(out).map_err(|_| PathError::InvalidEncoding)
}

/// The value of one hexadecimal digit.
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// The path component of `target`.
///
/// Targets come in two shapes:
///   - origin form: "/foo/bar.html"
///   - absolute form: "http://host/foo/bar.html"
///
/// For file:// backends the target is always origin form (the
/// HTTP server / yamux client rewrites it before we get here).
fn target_path(target: &str) -> &str {
    target
        .split_once("://")
        .map(|(_, rest)| match rest.find('/') {
            Some(idx) => &rest[idx..],
            None => "/",
        })
        .unwrap_or(target)
}

/// Whether the request's conditional headers ask for the cached
/// representation (RFC 9110 §13.1.2 and §13.1.3).
///
/// `If-None-Match` is compared with the **weak** comparison
/// function: `W/"x"` and `"x"` are the same tag. `If-Modified-Since`
/// is only looked at when the request carries no `If-None-Match`
/// (RFC 9110 §13.1.3 makes the entity-tag win) and only for GET and
/// HEAD (the method `If-Modified-Since` is defined for).
fn is_not_modified(
    request: &HttpRequest,
    etag: Option<&str>,
    mtime: Option<std::time::SystemTime>,
) -> bool {
    if let Some(inm) = header_value(request, "If-None-Match") {
        let inm = inm.trim();
        if inm == "*" {
            // The representation exists — that is all `*` asks.
            return true;
        }
        let current = etag.and_then(parse_entity_tag);
        return inm.split(',').any(|candidate| {
            let candidate = candidate.trim();
            match (parse_entity_tag(candidate), current) {
                // Weak comparison (RFC 9110 §13.1.2): the weak
                // marker is ignored, the opaque tag decides.
                (Some(a), Some(b)) => a.opaque == b.opaque,
                _ => false,
            }
        });
    }

    if !matches!(request.method.as_str(), "GET" | "HEAD") {
        return false;
    }
    let Some(ims) = header_value(request, "If-Modified-Since") else {
        return false;
    };
    let (Ok(ims), Some(mtime)) = (httpdate::parse_http_date(ims.trim()), mtime) else {
        return false;
    };
    // The comparison is against the `Last-Modified` value the
    // response carries — the modification time truncated to the
    // second — so a client that revalidates with the header it was
    // given gets the same answer the header describes.
    http_date_secs(mtime) <= http_date_secs(ims)
}

/// An entity-tag: the weak marker and the opaque tag.
#[derive(Debug, Clone, Copy)]
struct EntityTag<'a> {
    /// Whether the tag carries the `W/` marker.
    weak: bool,
    /// The tag itself, without the quotes.
    opaque: &'a str,
}

/// Parse an entity-tag (`"x"` or `W/"x"`).
fn parse_entity_tag(value: &str) -> Option<EntityTag<'_>> {
    let (weak, rest) = match value.strip_prefix("W/") {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let opaque = rest.strip_prefix('"')?.strip_suffix('"')?;
    Some(EntityTag { weak, opaque })
}

/// What the `Range` header asks for.
enum RangeOutcome {
    /// Send the whole representation.
    Whole,
    /// Send the byte range, inclusive on both ends.
    Partial { start: u64, end: u64 },
    /// The range cannot be satisfied.
    Unsatisfiable,
}

/// What the request's `Range` and `If-Range` headers ask for.
fn range_outcome(
    request: &HttpRequest,
    total: u64,
    etag: Option<&str>,
    mtime: Option<std::time::SystemTime>,
) -> RangeOutcome {
    let Some(value) = header_value(request, "Range") else {
        return RangeOutcome::Whole;
    };
    // `If-Range` decides whether the range applies at all
    // (RFC 9110 §13.1.5): a validator that does not match means the
    // client holds another representation, so the range is ignored
    // and the whole representation is sent.
    if let Some(if_range) = header_value(request, "If-Range")
        && !if_range_matches(if_range, etag, mtime)
    {
        return RangeOutcome::Whole;
    }
    parse_range(value, total)
}

/// Whether the `If-Range` validator matches the current
/// representation (RFC 9110 §13.1.5).
///
/// An entity-tag validator is compared with the **strong**
/// comparison function (RFC 9110 §8.8.3.2): a weak tag never
/// matches. A date validator matches when the representation was not
/// modified after it.
fn if_range_matches(value: &str, etag: Option<&str>, mtime: Option<std::time::SystemTime>) -> bool {
    let value = value.trim();
    if value.starts_with('"') || value.starts_with("W/") {
        let (Some(tag), Some(current)) = (parse_entity_tag(value), etag.and_then(parse_entity_tag))
        else {
            return false;
        };
        return !tag.weak && !current.weak && tag.opaque == current.opaque;
    }
    let (Ok(date), Some(mtime)) = (httpdate::parse_http_date(value), mtime) else {
        return false;
    };
    http_date_secs(mtime) <= http_date_secs(date)
}

/// Parse a `Range` header value against a representation of `total`
/// bytes.
///
/// The rules are RFC 9110 §14.1 and §14.2, and they are the ones
/// nginx applies:
///   - another unit than `bytes` → the header is ignored;
///   - an invalid ranges-specifier → 416;
///   - an empty representation → the header is ignored;
///   - a suffix range (`bytes=-N`) → the last N bytes;
///   - an end beyond the representation → the range is truncated;
///   - a start beyond the representation → 416.
fn parse_range(value: &str, total: u64) -> RangeOutcome {
    let value = value.trim();
    // Only the `bytes` unit is defined for this backend. Another
    // unit is ignored (RFC 9110 §14.2 — nginx does the same).
    let Some(spec) = strip_range_unit(value, "bytes") else {
        return RangeOutcome::Whole;
    };
    // An empty representation has no range to satisfy: the header is
    // ignored (RFC 9110 §14.2 — nginx answers 200 here).
    if total == 0 {
        return RangeOutcome::Whole;
    }
    // Only one range is served. A multi-range request is a valid
    // request (RFC 9110 §14.1) that this backend does not answer
    // with a multipart body, so the header is ignored and the whole
    // representation is sent.
    if spec.contains(',') {
        return RangeOutcome::Whole;
    }
    let Some((first, last)) = spec.split_once('-') else {
        // `bytes=` without a range: an invalid ranges-specifier.
        return RangeOutcome::Unsatisfiable;
    };
    let (first, last) = (first.trim(), last.trim());
    if first.is_empty() {
        // The suffix form: the last N bytes.
        let Ok(count) = last.parse::<u64>() else {
            return RangeOutcome::Unsatisfiable;
        };
        if count == 0 {
            return RangeOutcome::Unsatisfiable;
        }
        return RangeOutcome::Partial {
            start: total.saturating_sub(count),
            end: total - 1,
        };
    }
    let Ok(start) = first.parse::<u64>() else {
        return RangeOutcome::Unsatisfiable;
    };
    if start >= total {
        return RangeOutcome::Unsatisfiable;
    }
    let end = if last.is_empty() {
        total - 1
    } else {
        let Ok(end) = last.parse::<u64>() else {
            return RangeOutcome::Unsatisfiable;
        };
        if end < start {
            // `bytes=5-3`: an invalid ranges-specifier.
            return RangeOutcome::Unsatisfiable;
        }
        // An end beyond the representation is truncated to it
        // (RFC 9110 §14.1.2 — nginx truncates too).
        end.min(total - 1)
    };
    RangeOutcome::Partial { start, end }
}

/// The range-set of `value`, if its unit is `unit`.
fn strip_range_unit<'a>(value: &'a str, unit: &str) -> Option<&'a str> {
    let (name, spec) = value.split_once('=')?;
    if name.trim().eq_ignore_ascii_case(unit) {
        Some(spec.trim())
    } else {
        None
    }
}

/// The value of the first header called `name` (case-insensitive).
fn header_value<'a>(request: &'a HttpRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// The modification time as the `Last-Modified` header carries it:
/// whole seconds since the epoch.
fn http_date_secs(time: std::time::SystemTime) -> u64 {
    time.duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The `ETag` and `Last-Modified` validators of a representation.
fn push_validators(
    headers: &mut Vec<(String, String)>,
    etag: Option<&str>,
    mtime: Option<std::time::SystemTime>,
) {
    if let Some(etag) = etag {
        headers.push(("ETag".to_string(), etag.to_string()));
    }
    if let Some(mtime) = mtime {
        headers.push(("Last-Modified".to_string(), httpdate::fmt_http_date(mtime)));
    }
}

/// The 304 that answers a conditional request.
fn not_modified(
    mime: &str,
    etag: Option<&str>,
    mtime: Option<std::time::SystemTime>,
) -> HttpResponse {
    let mut headers = vec![
        ("Content-Type".to_string(), mime.to_string()),
        // The same freshness rule the 200 carries: the client has
        // to come back (nginx sets it on every response of the
        // location).
        ("Cache-Control".to_string(), "no-cache".to_string()),
    ];
    push_validators(&mut headers, etag, mtime);
    HttpResponse {
        version: "HTTP/1.1".into(),
        status_line: "304 Not Modified".into(),
        headers,
        body: ResponseBody::Bytes(Vec::new()),
    }
}

/// The 405 that answers a method this backend does not serve.
fn method_not_allowed() -> HttpResponse {
    error_response_with(
        405,
        "Method Not Allowed",
        &[("Allow", "GET, HEAD".to_string())],
    )
}

/// A plain-text error response.
///
/// The body is the `reason`, and the status line is
/// `<status> <reason>`.
///
/// It carries **no** `Connection` header: the header is hop-by-hop
/// (RFC 9113 §8.2.2 forbids it in an h2 response) and the lifetime
/// of the connection belongs to the transport, not to the response.
pub fn error_response(status: u16, reason: &str) -> HttpResponse {
    error_response_with(status, reason, &[])
}

/// A plain-text error response with extra headers.
fn error_response_with(status: u16, reason: &str, extra: &[(&str, String)]) -> HttpResponse {
    let body = reason.as_bytes().to_vec();
    let mut headers = vec![
        (
            "Content-Type".to_string(),
            "text/plain; charset=utf-8".into(),
        ),
        ("Content-Length".to_string(), body.len().to_string()),
    ];
    for (name, value) in extra {
        headers.push((name.to_string(), value.clone()));
    }
    HttpResponse {
        version: "HTTP/1.1".into(),
        status_line: format!("{status} {reason}"),
        headers,
        body: ResponseBody::Bytes(body),
    }
}

/// Read `len` bytes of `path`, starting at `offset`.
///
/// The read runs on the blocking pool: the worker thread that runs
/// the request must not wait on the disk (issue #332).
async fn read_range(path: &std::path::Path, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(&path)?;
        if offset > 0 {
            file.seek(SeekFrom::Start(offset))?;
        }
        let mut buf = vec![0u8; len as usize];
        file.read_exact(&mut buf)?;
        Ok(buf)
    })
    .await
    .map_err(|e| std::io::Error::other(format!("read task failed: {e}")))?
}

// ── FileChunkReader ───────────────────────────────────────────

/// Reads a byte range of a file in bounded chunks.
///
/// The reader is the seam between "where the bytes come from" and
/// "how many bytes are read at a time": the gateway drives it with a
/// file, the unit test drives it with a counting source (see
/// `file_backend_streams_large_file_without_full_read`).
pub struct FileChunkReader<R> {
    reader: R,
    remaining: u64,
    chunk_size: usize,
}

impl FileChunkReader<tokio::fs::File> {
    /// Open `path` and seek to `offset`.
    ///
    /// The open and the seek both run on the blocking pool, so the
    /// caller can report a failure **before** it has written the
    /// response header.
    pub async fn open(path: &std::path::Path, offset: u64, len: u64) -> std::io::Result<Self> {
        use std::io::SeekFrom;
        use tokio::io::AsyncSeekExt;
        let file = tokio::fs::File::open(path).await?;
        let mut reader = Self::from_reader(file, len);
        if offset > 0 {
            reader.reader.seek(SeekFrom::Start(offset)).await?;
        }
        Ok(reader)
    }
}

impl<R> FileChunkReader<R> {
    /// Build a reader over an arbitrary source.
    pub fn from_reader(reader: R, len: u64) -> Self {
        Self {
            reader,
            remaining: len,
            chunk_size: FILE_STREAM_CHUNK_SIZE,
        }
    }

    /// How many bytes the body still owes.
    ///
    /// A number that is not zero once the reader is done means the
    /// source ended before the bytes the response promised — the
    /// file was truncated under the gateway.
    pub fn remaining(&self) -> u64 {
        self.remaining
    }
}

impl<R: tokio::io::AsyncRead + Unpin> FileChunkReader<R> {
    /// The next chunk of the body; `None` when the body is done.
    ///
    /// `None` means the reader has nothing left to give: either it
    /// delivered every promised byte, or the source ended before it
    /// did. [`FileChunkReader::remaining`] tells the two apart.
    pub async fn next_chunk(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        use tokio::io::AsyncReadExt;
        if self.remaining == 0 {
            return Ok(None);
        }
        let want = self.chunk_size.min(self.remaining as usize);
        let mut buf = vec![0u8; want];
        let mut filled = 0;
        while filled < want {
            let read = self.reader.read(&mut buf[filled..]).await?;
            if read == 0 {
                // The source ended before the promised bytes: the
                // body is shorter than the response announced.
                break;
            }
            filled += read;
        }
        if filled == 0 {
            return Ok(None);
        }
        buf.truncate(filled);
        self.remaining -= filled as u64;
        Ok(Some(buf))
    }
}

// ── Tests ─────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
