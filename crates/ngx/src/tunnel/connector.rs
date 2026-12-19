//! The gateway's tunnel delivery: a pingora L4 connector that hands
//! pingora a tunnel **byte stream**.
//!
//! ## Why a connector and not an executor
//!
//! Before issue #153 the gateway encoded the request into a
//! `TunnelHttpFrame`, wrote it to a yamux stream and waited for a
//! fully buffered `HttpResponse` to come back. A buffered response
//! cannot represent an endless stream, so SSE and WebSocket upgrades
//! each got their own hand-written byte-relay path on the tunnel side.
//!
//! Now the tunnel is a **splice**: pingora writes the client's request
//! bytes into a tunnel stream and reads the backend's bytes out of
//! it. The gateway's own HTTP stack therefore serves every backend —
//! direct or tunnelled — through one path, and the tun stops speaking
//! HTTP entirely.
//!
//! ## The connection instruction
//!
//! Every stream starts with a single line the gateway writes and the
//! tun answers:
//!
//! ```text
//! gateway → tun:  CONNECT <host>:<port>\r\n
//! tun → gateway:  OK\r\n          (or)   ERR <reason>\r\n
//! ```
//!
//! The host travels as a **name**, so the tun resolves it in the
//! operator's own network: a backend that is only reachable from the
//! tun's side is reachable through the tunnel.
//!
//! ## Why a socket pair
//!
//! The L4 seam hands the connector's return value to the rest of
//! pingora, which identifies a connection by its **file descriptor**
//! (`Stream::id()` → `getpeername`). A tunnel stream has no file
//! descriptor — it is a yamux stream inside a WebSocket, or a QUIC
//! bidirectional stream. So the tunnel stream is bridged onto a
//! socket pair and pingora gets the socket end.
//!
//! That buys the whole socket machinery: the fd check, the keep-alive
//! handling and the connection pool all behave exactly as they do for
//! a TCP backend, and a pooled tunnel stream can be reused for the
//! next request to the same backend. It is also why the peer carries
//! a `group_key` — see [`tunnel_group_key`].
//!
//! The pair is a `socketpair(AF_UNIX)` (issue #348): no port, no TCP
//! state machine and no `TIME_WAIT`, so a tunnel connection cannot
//! exhaust the loopback's ephemeral ports. See [`mint_socket_pair`].

use std::sync::Arc;

use async_trait::async_trait;
use bytes::BytesMut;
use dashmap::DashMap;
use log::{debug, warn};
// The `pingora` crate re-exports `pingora-core` (`pub use
// pingora_core::*`), so `pingora::…` and `pingora_core::…` name the
// same crate and the same types. The L4 seam is named through
// `pingora::` because that is the crate the gateway depends on
// directly — the L4 types it needs (`L4Connect`, `Stream`) are
// re-exported from there.
use pingora::connectors::L4Connect;
use pingora::prelude::*;
use pingora::protocols::l4::stream::Stream;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

use pangolin_core::tun_log::error_kind;
use pangolin_core::{TunLogEntry, TunLogKind, WarnOnce};
use pangolin_tun::{
    TunnelStream, TunnelTransport, decode_connect_reply, encode_connect, read_crlf_line,
};

use crate::App;

/// A pingora L4 connector that opens a tunnel byte stream.
///
/// It is installed on the tunnel peer's `PeerOptions::custom_l4`, so
/// pingora's own HTTP client writes the request into the stream and
/// reads the response out of it. The gateway never re-creates the
/// request — the bytes the client sent are the bytes the backend
/// receives (modulo the gateway's own proxy policy).
#[derive(Clone)]
pub struct TunnelConnector {
    app: Arc<App>,
    tun_name: String,
    host: String,
    port: u16,
}

impl std::fmt::Debug for TunnelConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunnelConnector")
            .field("tun", &self.tun_name)
            .field("target", &format!("{}:{}", self.host, self.port))
            .finish()
    }
}

impl TunnelConnector {
    /// Build a connector for one (tun, backend) pair.
    ///
    /// **Private on purpose**: a connector is built by
    /// [`TunnelConnectorCache`] and nowhere else — a caller that made
    /// one per request would reintroduce the allocation the cache
    /// removes.
    fn new(app: Arc<App>, tun_name: &str, host: &str, port: u16) -> Self {
        Self {
            app,
            tun_name: tun_name.to_string(),
            host: host.to_string(),
            port,
        }
    }
}

/// The cache of tunnel connectors, keyed by the backend's identity
/// (issue #347).
///
/// The connector of a tun backend never changes — it holds the tun's
/// **name**, not a session, and the active session is looked up when
/// the connector **connects**. So one connector per
/// `(tun, host, port, scheme)` serves every request for that backend,
/// and the cache needs **no** invalidation logic: a tun that goes
/// offline and comes back is picked up by the next connect, because
/// the connect is where the session is looked up.
///
/// The cache is **not** keyed by the session, and that is deliberate:
/// an active session can be replaced by something outside the
/// gateway's tunnel code — an operator sets a node to *Active* in the
/// admin UI — so a cache that invalidated on a session change would
/// have to reconcile with the registry on every request to notice it,
/// and would still have a window in which the reconciliation is late.
/// The cache holds the four fields of the backend's identity and an
/// immutable connector: nothing the database owns, and no session
/// handle.
///
/// The cache belongs to the proxy (`AppProxy`) and dies with the
/// generation, so a backend that is re-pointed gets a fresh connector
/// with the next generation.
///
/// Its **size** is bounded by the operator's configuration, not by
/// the traffic: the four fields come from the site's backend in the
/// routing index, never from the request's `Host`, so a client cannot
/// make the cache grow. Within a generation an entry is never
/// evicted, so re-pointing a site leaves the old one behind — a
/// handful of strings each, which is why no invalidation logic earns
/// its keep.
#[derive(Default)]
pub struct TunnelConnectorCache {
    /// The connectors, bucketed by the peer group key.
    ///
    /// The bucket is the group key the peer computes anyway — see
    /// [`tunnel_group_key`] — and the bucket is compared entry by
    /// entry against the four-tuple, so a hash collision cannot hand a
    /// request another backend's connector.
    buckets: DashMap<u64, Vec<CachedConnector>>,
}

/// One cached connector and the backend it belongs to.
struct CachedConnector {
    tun_name: String,
    host: String,
    port: u16,
    tls: bool,
    connector: Arc<dyn L4Connect + Send + Sync>,
}

impl CachedConnector {
    /// Whether this entry is the connector for the given backend.
    ///
    /// The comparison is the **whole** four-tuple: the bucket is
    /// found by a hash, and a hash collision must not hand a request
    /// another backend's connector.
    fn is(&self, tun_name: &str, host: &str, port: u16, tls: bool) -> bool {
        self.tun_name == tun_name && self.host == host && self.port == port && self.tls == tls
    }
}

impl TunnelConnectorCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// The connector for one backend — the cached one if the cache
    /// holds it, a fresh one otherwise.
    ///
    /// `key` is the backend's group key (see [`tunnel_group_key`]):
    /// the caller computes it for the peer anyway, so the lookup
    /// costs no extra hashing.
    ///
    /// The lookup allocates nothing: the bucket is found by the key
    /// and compared against the four-tuple, and the cached connector
    /// is an `Arc` clone.
    pub fn connector(
        &self,
        app: &Arc<App>,
        tun_name: &str,
        host: &str,
        port: u16,
        tls: bool,
        key: u64,
    ) -> Arc<dyn L4Connect + Send + Sync> {
        // The fast path: the bucket is already there.
        if let Some(bucket) = self.buckets.get(&key)
            && let Some(cached) = bucket
                .iter()
                .find(|entry| entry.is(tun_name, host, port, tls))
        {
            return cached.connector.clone();
        }
        // The slow path: the backend is new to the cache. The bucket
        // is taken for writing, so two requests that miss at the same
        // moment cannot both fill it — the second one finds the
        // first one's connector and uses that.
        let mut bucket = self.buckets.entry(key).or_default();
        if let Some(cached) = bucket
            .iter()
            .find(|entry| entry.is(tun_name, host, port, tls))
        {
            return cached.connector.clone();
        }
        let connector: Arc<dyn L4Connect + Send + Sync> =
            Arc::new(TunnelConnector::new(app.clone(), tun_name, host, port));
        bucket.push(CachedConnector {
            tun_name: tun_name.to_string(),
            host: host.to_string(),
            port,
            tls,
            connector: connector.clone(),
        });
        connector
    }
}

#[async_trait]
impl L4Connect for TunnelConnector {
    async fn connect(&self, _addr: &pingora::protocols::l4::socket::SocketAddr) -> Result<Stream> {
        // The session is looked up per request, not per peer: a tun
        // may come and go while the gateway is running, and a stale
        // handle must not be reused.
        //
        // The **Active** session carries the traffic — a node may
        // hold several sessions, and only one of them is the one the
        // requests go through (issue #291, R11).
        let transport = self.app.tun_sessions.active_transport(&self.tun_name);
        let Some(transport) = transport else {
            return Err(tun_error(
                error_kind::NOT_ONLINE,
                format!("tun {} is not online", self.tun_name),
            ));
        };

        // The whole exchange is bounded. The pre-#153 executor
        // bounded the response read at 60 s and answered 504; without
        // a bound here, a wedged tun (or a tun whose DNS lookup
        // hangs) would hold a pingora worker for as long as it liked.
        let exchange = tokio::time::timeout(
            CONNECT_TIMEOUT,
            connect_exchange(
                transport.as_ref(),
                &self.app.warn_once,
                &self.tun_name,
                &self.host,
                self.port,
            ),
        )
        .await;

        let stream = match exchange {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                return Err(tun_error(
                    error_kind::CONNECT_TIMEOUT,
                    format!(
                        "tun {}: the CONNECT exchange with {}:{} did not finish within {}s",
                        self.tun_name,
                        self.host,
                        self.port,
                        CONNECT_TIMEOUT.as_secs()
                    ),
                ));
            }
        };

        debug!(
            "tunnel {}: connected to {}:{} over {}",
            self.tun_name,
            self.host,
            self.port,
            transport.kind()
        );

        // Hand pingora a socket it can identify by its file
        // descriptor, and bridge the tunnel stream onto it.
        let (socket, bridge_end) = mint_socket_pair().map_err(|e| {
            tun_error(
                error_kind::STREAM_OPEN_FAILED,
                format!("tun {}: socket pair: {e}", self.tun_name),
            )
        })?;
        // Hand the bridge what it needs to write a tun-level row when
        // the stream breaks (issue #293) — the values are copied out
        // of `self` because the spawned task outlives the call.
        let bridge_ctx = BridgeContext {
            app: self.app.clone(),
            tun_name: self.tun_name.clone(),
            target: format!("{}:{}", self.host, self.port),
            transport: transport.kind().as_str().to_string(),
        };
        tokio::spawn(async move {
            // The guard counts the stream as open for as long as it
            // carries bytes: the drain waits for the count to reach
            // zero before it closes the tunnel sessions.
            let _guard = crate::tunnel::StreamGuard::new();
            bridge_tunnel_to_socket(stream, bridge_end, bridge_ctx).await;
        });
        Ok(Stream::from(socket))
    }
}

/// Build a tunnel error that carries its machine-readable
/// classification (issue #293).
///
/// The classification rides in the error **type**: `new_code` takes a
/// `&'static str`, so it costs no allocation, and the `logging` hook
/// reads it back with `e.etype().as_str()`. The reason text rides in
/// the error's **context**, which `pingora_error::Error` exposes as a
/// public field — so the operator's reason is the text the connector
/// wrote, not a line parsed back out of a message.
///
/// The client's status code does not change: `CustomCode` is not
/// `HTTPStatus`, so pingora's `fail_to_proxy` falls through to the
/// error's source — and a connection failure is an upstream error, so
/// the client still sees the 502 it saw before (issue #293).
fn tun_error(kind: &'static str, reason: String) -> pingora::BError {
    Error::explain(ErrorType::new_code(kind, 0), reason)
}

/// The tunnel classification of a pingora error type.
///
/// The connector builds its errors with [`tun_error`], so the
/// classification is the error type's own name. Every other error
/// that ends a tun request is an `upstream_error`: the gateway could
/// not classify it any further, and saying so is better than
/// inventing a category.
pub fn tun_error_kind(etype: &str) -> &'static str {
    match etype {
        error_kind::NOT_ONLINE => error_kind::NOT_ONLINE,
        error_kind::CONNECT_TIMEOUT => error_kind::CONNECT_TIMEOUT,
        error_kind::STREAM_OPEN_FAILED => error_kind::STREAM_OPEN_FAILED,
        error_kind::BACKEND_REFUSED => error_kind::BACKEND_REFUSED,
        error_kind::STREAM_BROKEN => error_kind::STREAM_BROKEN,
        error_kind::UNSUPPORTED_BACKEND => error_kind::UNSUPPORTED_BACKEND,
        _ => error_kind::UPSTREAM_ERROR,
    }
}

/// How long the CONNECT exchange may take before the request is
/// failed.
///
/// The exchange is: open a stream, write the `CONNECT` instruction,
/// read the tun's `OK` / `ERR` answer. The tun only answers after it
/// has resolved and dialled the backend, so this bounds the DNS
/// lookup and the connect too.
///
/// It is also the budget the **gateway** has to respect: the peer's
/// `total_connection_timeout` wraps this exchange, so it has to sit
/// above this one — otherwise pingora's generic timeout would fire
/// first and the tun log would lose this error's classification
/// (issue #293). See `TUNNEL_TOTAL_CONNECTION_TIMEOUT` in
/// `crates/ngx/src/proxy.rs`.
pub(crate) const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The size of the buffer the tunnel bridge copies the bytes with.
///
/// The bridge is a **userspace** copy: the tunnel's bytes are read
/// out of the tunnel stream and written into the socket pingora
/// talks to. The buffer is how much of that copy is in flight, so a
/// bigger buffer means fewer read/write pairs per kilobyte
/// (issue #253).
///
/// It is a constant rather than a configuration key on purpose: the
/// configuration keys are a published contract, and a buffer size is
/// not an operator's decision.
const COPY_BUFFER_LEN: usize = 64 * 1024;

/// Open a tunnel stream and run the `CONNECT` exchange on it.
///
/// The tun answers `OK` or `ERR <reason>` before any request byte
/// travels; `ERR` becomes a 502 for the client.
///
/// Every failure carries its classification with it — see
/// [`tun_error`].
///
/// The `warn_once` registry throttles the warning about a refused
/// backend: a backend that refuses the connection keeps refusing it
/// until it comes back, so the line is written **once per routing
/// revision** (issue #327). The tun log's `backend_refused` row is
/// the side channel that keeps the per-request trace.
async fn connect_exchange(
    transport: &dyn TunnelTransport,
    warn_once: &WarnOnce,
    tun_name: &str,
    host: &str,
    port: u16,
) -> Result<pangolin_tun::TunnelStream> {
    let mut stream = transport
        .open_stream()
        .await
        .map_err(|e| tun_error(error_kind::STREAM_OPEN_FAILED, format!("open stream: {e}")))?;

    // The connection instruction: the target by **name**, so the tun
    // resolves it in its own network.
    //
    // The instruction is a **line**, so a host carrying CR, LF or NUL
    // would split it and leave a forged line in the tun's stream. The
    // backend URL is admin-controlled, so this is a defence in depth
    // — but a clear error beats a malformed instruction.
    if host.contains(['\r', '\n', '\0']) {
        return Err(tun_error(
            error_kind::UNSUPPORTED_BACKEND,
            "the backend host contains an illegal character".to_string(),
        ));
    }
    stream
        .write_all(&encode_connect(host, port))
        .await
        .map_err(|e| tun_error(error_kind::STREAM_BROKEN, format!("write CONNECT: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| tun_error(error_kind::STREAM_BROKEN, format!("flush CONNECT: {e}")))?;

    // The crate bounds the line length itself (4096 bytes), so a peer
    // that never sends a newline cannot make us allocate without
    // limit.
    let reply = read_crlf_line(&mut stream).await.map_err(|e| {
        tun_error(
            error_kind::STREAM_BROKEN,
            format!("read CONNECT reply: {e}"),
        )
    })?;
    match decode_connect_reply(reply.as_bytes())
        .map_err(|e| tun_error(error_kind::STREAM_BROKEN, format!("bad CONNECT reply: {e}")))?
    {
        Ok(()) => Ok(stream),
        Err(reason) => {
            // The line names the tun and the target: with several
            // tunnels in a fleet, "the backend refused the connection"
            // alone does not say which one refused which target
            // (issue #327).
            //
            // The target is assembled here because the identity of
            // the warning is (tun, target) — but it is assembled
            // **once**, and the same string serves the log line, so
            // the failure path pays for one allocation rather than
            // two.
            let target = format!("{host}:{port}");
            if warn_once.should_warn_for(tun_name, "backend-refused", &target) {
                warn!(
                    "tunnel {tun_name}: the backend refused the connection to {target}: {reason}"
                );
            }
            // The reason the **tun** gave is the reason the operator
            // needs — it is the tun's own words about the backend it
            // could not reach.
            Err(tun_error(
                error_kind::BACKEND_REFUSED,
                format!("the backend refused the connection: {reason}"),
            ))
        }
    }
}

/// Derive the peer group key for a tunnel backend.
///
/// pingora pools upstream connections per peer, and `HttpPeer::hash`
/// includes `group_key`. Two backends that differ only by host must
/// therefore never share a pooled connection — a stream opened for one
/// backend would otherwise be handed to a request for another. The
/// key is derived from everything that identifies the backend: the
/// tun, the host, the port and the scheme.
///
/// This is the **explicit** separator. The SNI also lands in
/// pingora's peer hash, but the SNI is a TLS concept; relying on it
/// for a plain-HTTP backend would be an accident rather than a
/// contract.
pub fn tunnel_group_key(tun_name: &str, host: &str, port: u16, tls: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    tun_name.hash(&mut hasher);
    host.hash(&mut hasher);
    port.hash(&mut hasher);
    tls.hash(&mut hasher);
    hasher.finish()
}

// ---------------------------------------------------------------------------
// The socket pair
// ---------------------------------------------------------------------------

/// Mint a connected pair of sockets.
///
/// The two ends are interchangeable: one goes to pingora, the other
/// carries the tunnel stream.
///
/// **Each connection gets its own pair.** A shared endpoint is a
/// cross-request data leak: one shared listener with a `connect` and
/// an `accept` as two independent awaits lets the accept order
/// differ from the connect order — `connect` parks the task while it
/// waits — so a request can end up with *another* request's socket,
/// and one request's bytes would travel into another request's tunnel
/// stream. A `socketpair` cannot be shared that way: its two ends
/// belong to each other and to nothing else.
///
/// The pair is a `socketpair(AF_UNIX)` (issue #348): no port is
/// taken, no TCP state machine runs, and nothing is left in
/// `TIME_WAIT` when the connection closes. The loopback's ephemeral
/// ports are a finite resource — a backend that answers with
/// `Connection: close`, or a client that reconnects in a tight loop,
/// used to burn one per tunnel connection until `connect` failed with
/// `Cannot assign requested address` and the tunnel stopped working
/// altogether.
///
/// **Nagle has nothing to disable here** (issue #347). The loopback
/// pair needed `TCP_NODELAY` on both ends: the gateway writes a
/// request's header and its body as two separate writes, and with
/// Nagle on the second one waits for the first one's acknowledgement.
/// An `AF_UNIX` socket has neither the Nagle algorithm nor the
/// delayed acknowledgement, so the writes go out as they are made.
///
/// The gateway is Unix-only (see `docs/release.md`), so there is no
/// second implementation to keep in step.
fn mint_socket_pair() -> std::io::Result<(UnixStream, UnixStream)> {
    UnixStream::pair()
}

/// What the bridge needs to write a tun-level row when the stream
/// breaks (issue #293).
///
/// The bridge knows the tun, the backend it was dialled for and the
/// transport the session came in on — and **not** the request: pingora
/// pools the tunnel stream per `(tun, host, port, scheme)`, so one
/// stream can serve several requests. Attributing the break to a
/// request would be a guess, so the row carries no request fields.
#[derive(Clone)]
struct BridgeContext {
    app: Arc<App>,
    tun_name: String,
    target: String,
    transport: String,
}

/// Bridge the tunnel stream onto the socket pingora writes into.
///
/// The two directions are independent: the request bytes flow from
/// pingora to the tun, the response bytes flow back. Both run
/// concurrently — the request direction does **not** end when pingora
/// has sent everything (pingora keeps the socket open for the
/// response), so pumping them one after the other would deadlock.
///
/// When pingora closes its side of the socket, the tunnel stream is
/// finished with: dropping it resets the yamux/QUIC stream, which
/// makes the tun close its backend connection.
async fn bridge_tunnel_to_socket(tunnel: TunnelStream, socket: UnixStream, ctx: BridgeContext) {
    let (tunnel_read, tunnel_write) = tokio::io::split(tunnel);
    let (socket_read, socket_write) = tokio::io::split(socket);

    // The two directions are polled by **one** task, not two.
    //
    // The reason is the row (issue #293): the response direction's
    // failure is the operator's only trace of a stream that died under
    // a request, and it has to be written by the task that *observes*
    // the failure. A separate task could be cancelled between the
    // failed read and the row — the cancellation lands at the task's
    // next await, and the read that failed is exactly such an await —
    // and the row would be lost.
    let mut response = Box::pin(copy_half(tunnel_read, socket_write));
    let mut request = Box::pin(copy_half(socket_read, tunnel_write));

    // `biased`: the response direction is polled first, so a stream
    // that is already broken is reported even when the request
    // direction is ready at the same moment.
    let response_outcome = tokio::select! {
        biased;
        outcome = &mut response => Some(outcome),
        _ = &mut request => None,
    };

    match response_outcome {
        Some(Err(e)) => {
            // The tunnel died under the request.  A clean end-of-file
            // would say "the tun finished sending", and the response
            // would be relayed as if it were whole; the crate reports
            // the death of a session as an error instead, so the
            // failure is visible here (issue #211).
            //
            // The bytes on the wire are the same either way — the
            // half-close below still reaches pingora as a clean end
            // of the response — so what the error buys is the
            // *report*: a session that died under a request is an
            // event the operator has to see, and one that reads as
            // "the tun finished sending" is not one.
            //
            // The warning is written **once per routing revision**
            // (issue #327); the tun log's `stream_broken` row below
            // is the side channel that keeps the per-request trace —
            // and it names the tun and the target, which this line
            // does not.
            //
            // The target is the one the bridge context already owns,
            // so the lookup allocates nothing.
            if ctx
                .app
                .warn_once
                .should_warn_for(&ctx.tun_name, "stream-failed", &ctx.target)
            {
                warn!("tunnel: the tunnel stream failed: {e}");
            }
            ctx.app.push_tun_log(TunLogEntry {
                target: Some(ctx.target),
                transport: Some(ctx.transport),
                error_kind: Some(error_kind::STREAM_BROKEN.to_string()),
                error: Some(e.to_string()),
                ..TunLogEntry::new(TunLogKind::Error, ctx.tun_name)
            });
            // The tun finished sending. The request direction may
            // still have bytes to deliver — a backend that answers
            // before the body is fully sent — so it keeps running
            // until pingora closes its side.
            let _ = request.await;
        }
        Some(Ok(())) => {
            // The tun finished sending cleanly. Same as above: the
            // request direction may still have bytes to deliver.
            let _ = request.await;
        }
        None => {
            // pingora closed its side — the tunnel stream is done
            // with. Dropping the response direction releases the
            // tunnel stream, which resets the yamux/QUIC stream and
            // makes the tun close its backend connection.
        }
    }
}

/// The buffer the bridge copies the bytes with.
///
/// The buffer is **not zeroed** (issue #347): it is a [`BytesMut`] with
/// a length of zero and a capacity of [`COPY_BUFFER_LEN`], so the
/// bridge reads into the spare capacity of an allocation nobody ever
/// wrote. A zeroed buffer costs 64 KiB of memory traffic per
/// connection per direction, before a single byte is copied.
///
/// The length of zero is also what makes the read fill the whole
/// capacity: a buffer that was already full would leave the reader
/// with the few bytes `BufMut` reserves to grow it.
fn copy_buffer() -> BytesMut {
    BytesMut::with_capacity(COPY_BUFFER_LEN)
}

/// Copy one direction until end-of-file, then half-close the writer.
///
/// A half-close (not a full close) matters: the tun shuts the backend
/// socket's **write** side down when the request side ends and keeps
/// reading, so a response that only arrives after the request is
/// complete still reaches the client.
///
/// A **failed read** is a different ending, and it is returned: the
/// bytes that were still to come will never come.  A failed *write*
/// is not — the peer is gone, and the half-close that follows says
/// as much.
async fn copy_half<R, W>(mut reader: R, mut writer: W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = copy_buffer();
    let outcome = loop {
        match reader.read_buf(&mut buf).await {
            Ok(0) => break Ok(()),
            Ok(n) => {
                if writer.write_all(&buf[..n]).await.is_err() {
                    break Ok(());
                }
                // The next read starts at the beginning of the buffer
                // again — `read_buf` advanced it by the bytes it read.
                buf.clear();
            }
            Err(e) => break Err(e),
        }
    };
    let _ = writer.shutdown().await;
    outcome
}

#[cfg(test)]
mod tests;
