//! HTTP/3 on the public edge (issue #377).
//!
//! ## Why the gateway terminates HTTP/3 itself
//!
//! pingora 0.9.1 — the published release the tree depends on, and
//! which the tree does not fork (AGENTS.md rule 7) — has no HTTP/3:
//! `pingora-proxy` ships `proxy_h1.rs` and `proxy_h2.rs` and nothing
//! else. What pingora *does* offer is a public seam for a downstream
//! that is neither h1 nor h2:
//!
//! - `pingora_core::protocols::http::ServerSession::new_custom()`,
//! - `pingora_core::apps::HttpServerApp::process_new_http()`,
//! - `pingora_core::protocols::http::custom::server::Session` — the
//!   trait a custom downstream session implements.
//!
//! So the gateway terminates HTTP/3 itself and hands the request back
//! to pingora through that seam. The h3 request then travels the
//! **same** `AppProxy`, the same upstream client and the same
//! forwarding path as an h1 or an h2 request (invariant 1 and
//! invariant 2): this module is a transport, not a second proxy.
//!
//! ## What the module owns
//!
//! | File | What it holds |
//! |---|---|
//! | [`quic`] | the QUIC endpoint, its rustls configuration and the SNI → certificate resolver |
//! | [`session`] | `H3Session` — the pingora custom downstream session |
//! | [`accept`] | the accept loop: connection → h3 request → `process_new_http` |
//!
//! ## What it deliberately does not do
//!
//! - **No HTTP/3 upstream.** pingora's client speaks h1 and h2, and
//!   almost no origin speaks h3, so the upstream stays HTTP/1.1 and
//!   the tunnel carries HTTP/1.1 bytes (invariant 2).
//! - **No WebSocket over HTTP/3** (RFC 9220). The `h3` crate does not
//!   implement it; an upgrade request on h3 is refused with a `400`
//!   and a body that says why (issue #377, R9).
//! - **No 0-RTT.** A proxy's `POST` is not safe to replay, and the
//!   early data is granted per stream, not per method. rustls'
//!   `max_early_data_size` defaults to 0, so the early data is
//!   refused (issue #377, R11).
//! - **No DNS records.** The gateway publishes no HTTPS/SVCB record;
//!   the operator's DNS says where the gateway is.
//!
//! ## The provider gate
//!
//! A site behind a front CDN or load balancer never sees HTTP/3: the
//! CDN terminates the client's connection itself and talks h1/h2 to
//! the origin. Offering h3 to such a site would be a false offer —
//! the client would try, fail, and fall back. So the QUIC handshake
//! resolves the SNI to the site's **effective** provider and refuses
//! the handshake unless that provider is `direct`. See [`quic`].
//!
//! ## The port
//!
//! The endpoint binds the **same port number** as `addr.https`, over
//! UDP — a separate port space, so the two coexist and no new
//! configuration key is needed. The socket asks for `SO_REUSEPORT`
//! before the bind, like every other listener of the gateway, so two
//! generations can hold the port at the same time during a handover
//! (issue #233, issue #377 R2).
//!
//! The UDP port does **not** go into `reload::listener_ports`: that
//! table reads the TCP listening sockets out of `/proc`, and a UDP
//! socket is not in it. The handover relies on the **strict bind**
//! instead: the incoming generation fails if it cannot take the
//! port, exactly like the tunnel's QUIC endpoint (issue #377, R13).

pub(crate) mod accept;
pub(crate) mod quic;
pub(crate) mod session;

#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, Ordering};

/// Whether the HTTP/3 endpoint is bound and serving.
///
/// The `Alt-Svc` header may only be advertised for an endpoint that
/// **exists**: the operator's port and the configuration's switch
/// say nothing about whether the socket could be bound. A gateway
/// that advertises an endpoint it does not have sends every client
/// to a dead UDP port before it falls back to TCP — for the whole
/// `ma` window (issue #377, R6).
static ENDPOINT_BOUND: AtomicBool = AtomicBool::new(false);

/// Record whether the HTTP/3 endpoint is bound.
pub(crate) fn set_endpoint_bound(bound: bool) {
    ENDPOINT_BOUND.store(bound, Ordering::Release);
}

/// Whether the HTTP/3 endpoint is bound and serving.
pub(crate) fn endpoint_bound() -> bool {
    ENDPOINT_BOUND.load(Ordering::Acquire)
}

/// The UDP address the HTTP/3 endpoint binds.
///
/// It mirrors the HTTPS listener's address: the same host, the same
/// port number — over UDP, which is a separate port space, so the
/// two coexist.
///
/// `None` when the HTTPS address carries no port to mirror: an empty
/// address, `":0"`, or a string without a port. The endpoint does not
/// start then (issue #377, R5).
pub(crate) fn h3_addr(https: &str) -> Option<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;

    let https = https.trim();
    // An address without a port is refused by `rsplit_once`, and a
    // port of zero means "the listener is off" — both mean the
    // endpoint does not start.
    let (host, port) = https.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    if port == 0 {
        return None;
    }
    // An empty host means "every interface" — the same reading
    // pingora's own listener gives ":443".
    let host = if host.is_empty() { "0.0.0.0" } else { host };
    let mut addrs = format!("{host}:{port}").to_socket_addrs().ok()?;
    let addr = addrs.next()?;
    Some(std::net::SocketAddr::new(addr.ip(), port))
}
