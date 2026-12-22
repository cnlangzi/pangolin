//! The accept loop: a QUIC connection → h3 requests → pingora.
//!
//! The loop is the gateway's own service, like the tunnel's QUIC
//! endpoint (`crate::tunnel::quic::QuicService`), and it runs on the
//! **data-plane runtime** — the same runtime the tunnel's services
//! run on. No new thread is created for it (issue #377, R12).
//!
//! ## What a request goes through
//!
//! ```text
//! QUIC connection → h3 request → ServerSession::new_custom()
//!                → proxy.process_new_http(session, &shutdown)
//! ```
//!
//! `process_new_http` is pingora's own entry point for a request that
//! is not h1 and not h2, so the request travels the **same** path as
//! an h1 or an h2 request: the same `AppProxy`, the same upstream
//! client, the same forwarding decision (invariant 1 and invariant 2).
//!
//! ## The handover
//!
//! The endpoint binds the port number of `addr.https` over UDP, with
//! `SO_REUSEPORT` — so the two generations of a handover can hold the
//! port at the same time. The incoming generation may **not** come up
//! without it: a silent downgrade would push every h3 client onto TCP
//! for good, and the handover would look like it worked. The first
//! generation of a fresh start only warns (issue #377, R13).
//!
//! The UDP port is not in `reload::listener_ports` — that table reads
//! the TCP listening sockets out of `/proc` — so the strict bind is
//! what keeps the handover honest.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use log::{debug, info, warn};
use pingora::proxy::HttpProxy;
use pingora_core::apps::HttpServerApp;
use pingora_core::protocols::http::ServerSession;
use pingora_core::server::ShutdownWatch;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use crate::cert_cache::ParsedCertCache;
use crate::http3::quic::{SniResolver, bind_endpoint};
use crate::http3::session::{H3Session, request_header};
use crate::proxy::AppProxy;
use crate::runtime::{Service, ServiceContext};

/// The channel the shared proxy arrives on.
///
/// The proxy is built on the pingora thread, which owns the
/// `ServerConf` it needs; the channel hands it over to this service.
type ProxyReceiver = oneshot::Receiver<Arc<HttpProxy<AppProxy, ()>>>;

/// The gateway's HTTP/3 service.
pub struct H3Service {
    /// The UDP address to bind — the same port number as
    /// `addr.https`.
    addr: SocketAddr,
    /// Where the certificate blobs live.
    cert_dir: PathBuf,
    /// The parsed certificates, keyed by cert primary domain.
    parsed_certs: Arc<ParsedCertCache>,
    /// The proxy the requests go through.
    ///
    /// The proxy is built by the pingora thread, which owns the
    /// `ServerConf` it needs; the channel hands it over to this
    /// service. One proxy means one `AppProxy`, one upstream client
    /// and one keepalive pool — the h3 path and the TCP path share
    /// them (issue #377, R8).
    ///
    /// The receiver sits in a slot because [`Service::run`] takes
    /// `&self` and the receiver cannot be awaited twice.
    proxy: std::sync::Mutex<Option<ProxyReceiver>>,
    /// Whether a bind failure takes the process down.
    ///
    /// The first generation of a fresh start degrades: it logs a
    /// warning and serves HTTP/1.1 and HTTP/2 only, because a
    /// network that blocks UDP must not stop the gateway. The
    /// **incoming** generation of a handover may not: a silent
    /// downgrade would push every h3 client onto TCP for good.
    fatal_on_bind_failure: bool,
}

impl H3Service {
    /// Build the service.
    pub fn new(
        addr: SocketAddr,
        cert_dir: PathBuf,
        parsed_certs: Arc<ParsedCertCache>,
        proxy: ProxyReceiver,
    ) -> Self {
        Self {
            addr,
            cert_dir,
            parsed_certs,
            proxy: std::sync::Mutex::new(Some(proxy)),
            fatal_on_bind_failure: false,
        }
    }

    /// Build the service for a generation that has to report itself
    /// as ready.
    ///
    /// A bind failure is fatal for such a generation: the handover
    /// would otherwise replace a working gateway with one that has
    /// silently lost its HTTP/3 endpoint.
    pub fn new_strict(
        addr: SocketAddr,
        cert_dir: PathBuf,
        parsed_certs: Arc<ParsedCertCache>,
        proxy: ProxyReceiver,
    ) -> Self {
        Self {
            addr,
            cert_dir,
            parsed_certs,
            proxy: std::sync::Mutex::new(Some(proxy)),
            fatal_on_bind_failure: true,
        }
    }
}

#[async_trait::async_trait]
impl Service for H3Service {
    fn name(&self) -> &'static str {
        "pangolin-http3"
    }

    async fn run(&self, ctx: ServiceContext) -> anyhow::Result<()> {
        // The endpoint is bound **before** the proxy is awaited: the
        // handover's readiness handshake must not report "ready"
        // while the h3 endpoint is still missing. The proxy is only
        // needed to hand the requests to, so the order of the two
        // does not matter otherwise.
        let resolver = Arc::new(SniResolver::new(
            ctx.app.clone(),
            self.parsed_certs.clone(),
            self.cert_dir.clone(),
        ));
        let endpoint = match bind_endpoint(self.addr, resolver) {
            Ok(endpoint) => endpoint,
            Err(e) => {
                if self.fatal_on_bind_failure {
                    anyhow::bail!(
                        "h3: could not bind the HTTP/3 listener on udp {} ({}); \
                         refusing to hand over to a generation without its HTTP/3 endpoint",
                        self.addr,
                        e
                    );
                }
                warn!(
                    "h3: could not bind the HTTP/3 listener on udp {} ({}); \
                     serving HTTP/1.1 and HTTP/2 only",
                    self.addr, e
                );
                return Ok(());
            }
        };
        info!("h3: HTTP/3 listener on udp {}", self.addr);
        // The endpoint is up: the `Alt-Svc` header may be advertised
        // (issue #377, R6).
        crate::http3::set_endpoint_bound(true);

        // The proxy is built on the pingora thread, which owns the
        // `ServerConf`. The channel closes when that thread gives
        // up — there is no proxy to hand the requests to, and the
        // service cannot serve anything.
        let receiver = self
            .proxy
            .lock()
            .expect("the proxy slot")
            .take()
            .ok_or_else(|| anyhow::anyhow!("h3: the HTTP/3 service cannot run twice"))?;
        let proxy = match receiver.await {
            Ok(proxy) => proxy,
            Err(_) => {
                anyhow::bail!("h3: the HTTP/3 service has no proxy to hand the requests to");
            }
        };

        // The shutdown watch pingora's executor consults. It is
        // flipped when the generation starts to drain.
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        // The connections this generation is serving. The set is
        // drained at the end: the in-flight requests have to finish
        // before the endpoint closes.
        let mut connections: JoinSet<()> = JoinSet::new();

        loop {
            tokio::select! {
                biased;
                _ = ctx.shutdown.cancelled() => {
                    info!("h3: shutdown requested, stopping the HTTP/3 accept loop");
                    // The executor's shutdown watch flips here, so a
                    // request that is still running learns that the
                    // generation is going away.
                    let _ = shutdown_tx.send(true);
                    break;
                }
                Some(result) = connections.join_next(), if !connections.is_empty() => {
                    if let Err(e) = result {
                        debug!("h3: a connection task failed: {e}");
                    }
                }
                incoming = endpoint.accept() => {
                    let Some(incoming) = incoming else {
                        // The endpoint is gone — nothing left to accept.
                        break;
                    };
                    let proxy = proxy.clone();
                    let shutdown = shutdown_rx.clone();
                    let local = endpoint.local_addr().ok();
                    connections.spawn(async move {
                        match incoming.await {
                            Ok(connection) => {
                                if let Err(e) = serve_connection(proxy, shutdown, connection, local).await {
                                    debug!("h3: the connection ended: {e}");
                                }
                            }
                            Err(e) => {
                                // The handshake failed: no certificate
                                // for the SNI, or a site behind a front
                                // CDN. The client falls back to TCP.
                                debug!("h3: the handshake failed: {e}");
                            }
                        }
                    });
                }
            }
        }

        // The accept loop has stopped, but the socket is still in the
        // `SO_REUSEPORT` group: the kernel keeps hashing new
        // connections to it. quinn would answer their handshakes and
        // queue them for an accept that never comes, and the client
        // would hang until its own timeout. Dropping the server
        // configuration makes quinn answer with a stateless reset
        // instead — the client fails at once and retries against the
        // incoming generation.
        endpoint.set_server_config(None);

        // The requests that are still running get to finish. The
        // drain's own deadline bounds the wait: a service that does
        // not come back in time is abandoned, and the runtime goes
        // with it.
        while connections.join_next().await.is_some() {}

        // The endpoint is closed **explicitly**: the UDP socket
        // leaves the `SO_REUSEPORT` group, so no QUIC handshake is
        // left pointing at a socket nobody answers (issue #377, R2).
        endpoint.close(0u32.into(), b"the gateway is handing over");
        crate::http3::set_endpoint_bound(false);
        Ok(())
    }
}

/// Serve one QUIC connection: accept its h3 requests until the client
/// goes away.
async fn serve_connection(
    proxy: Arc<HttpProxy<AppProxy, ()>>,
    mut shutdown: ShutdownWatch,
    connection: quinn::Connection,
    server: Option<SocketAddr>,
) -> anyhow::Result<()> {
    let client = connection.remote_address();

    let mut h3_conn = h3::server::builder()
        .build(h3_quinn::Connection::new(connection))
        .await
        .map_err(|e| anyhow::anyhow!("the h3 connection could not be built: {e}"))?;

    // The requests of this connection. They are awaited before the
    // connection task returns, so a request is never cut short by
    // the client's disconnect.
    let mut requests: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            biased;
            // The generation is draining: no new request on this
            // connection. Without this the connection would live as
            // long as the client keeps it open — and the transport's
            // keep-alive keeps it open for ever, so the drain would
            // burn its whole budget on an idle browser tab.
            _ = shutdown.changed() => {
                debug!("h3: the generation is draining, the connection stops accepting requests");
                break;
            }
            // Reap the finished requests: a browser keeps one
            // connection for a whole session, and the set would
            // otherwise grow with every request it served.
            Some(result) = requests.join_next(), if !requests.is_empty() => {
                if let Err(e) = result {
                    debug!("h3: a request task failed: {e}");
                }
            }
            resolver = h3_conn.accept() => {
                match resolver {
                    Ok(Some(resolver)) => {
                        let proxy = proxy.clone();
                        let shutdown = shutdown.clone();
                        requests.spawn(async move {
                            if let Err(e) = serve_request(proxy, shutdown, resolver, client, server).await {
                                debug!("h3: the request failed: {e}");
                            }
                        });
                    }
                    Ok(None) => break,
                    Err(e) => {
                        debug!("h3: the connection ended: {e}");
                        break;
                    }
                }
            }
        }
    }

    // The requests that are still running get to finish.
    while requests.join_next().await.is_some() {}
    Ok(())
}

/// Serve one h3 request.
async fn serve_request(
    proxy: Arc<HttpProxy<AppProxy, ()>>,
    shutdown: ShutdownWatch,
    resolver: h3::server::RequestResolver<h3_quinn::Connection, Bytes>,
    client: SocketAddr,
    server: Option<SocketAddr>,
) -> anyhow::Result<()> {
    let (request, mut stream) = resolver
        .resolve_request()
        .await
        .map_err(|e| anyhow::anyhow!("the h3 request could not be read: {e}"))?;

    // A WebSocket upgrade over HTTP/3 (RFC 9220) is out of scope:
    // the `h3` crate does not implement it. The request is refused
    // with a body that says why, rather than being forwarded to an
    // upstream that would answer with an HTTP/1.1 upgrade the client
    // cannot speak (issue #377, R9).
    if is_websocket_upgrade(&request) {
        refuse_websocket(&mut stream).await?;
        return Ok(());
    }

    let header = request_header(&request)?;
    let session = ServerSession::new_custom(Box::new(H3Session::new(
        header,
        stream,
        Some(client),
        server,
    )));

    // pingora's own executor: the same one the TCP path uses.
    proxy.process_new_http(session, &shutdown).await;
    Ok(())
}

/// Does the request ask for a WebSocket upgrade?
///
/// Two spellings reach the gateway:
///
/// * the HTTP/1.1-style `Upgrade: websocket` header — which RFC 9114
///   §4.1 forbids on an HTTP/3 request, so a client that sends one
///   is either confused or speaking a protocol the gateway does not
///   implement;
/// * RFC 9220's **extended CONNECT**: a `CONNECT` request whose
///   `:protocol` pseudo-header says `websocket`. The `h3` crate
///   hands that pseudo-header over in the request's extensions.
///
/// Either way the answer is the same: a `400` that says why.
fn is_websocket_upgrade(request: &http::Request<()>) -> bool {
    if request
        .headers()
        .get(http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
    {
        return true;
    }
    request
        .extensions()
        .get::<h3::ext::Protocol>()
        .is_some_and(|protocol| *protocol == h3::ext::Protocol::WEBSOCKET)
}

/// The answer to a WebSocket upgrade on HTTP/3.
const WEBSOCKET_REFUSAL: &str = "WebSocket over HTTP/3 (RFC 9220) is not supported by this gateway.\n\
     Use HTTP/1.1 or HTTP/2 for the WebSocket upgrade.\n";

/// Refuse a WebSocket upgrade with a `400` and a body that says why.
async fn refuse_websocket(stream: &mut crate::http3::session::H3Stream) -> anyhow::Result<()> {
    let response = http::Response::builder()
        .status(http::StatusCode::BAD_REQUEST)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(())
        .map_err(|e| anyhow::anyhow!("the websocket refusal could not be built: {e}"))?;
    stream
        .send_response(response)
        .await
        .map_err(|e| anyhow::anyhow!("the websocket refusal could not be sent: {e}"))?;
    stream
        .send_data(Bytes::from_static(WEBSOCKET_REFUSAL.as_bytes()))
        .await
        .map_err(|e| anyhow::anyhow!("the websocket refusal could not be sent: {e}"))?;
    stream
        .finish()
        .await
        .map_err(|e| anyhow::anyhow!("the websocket refusal could not be finished: {e}"))?;
    Ok(())
}
