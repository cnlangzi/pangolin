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
//! ## Why a loopback socket
//!
//! The L4 seam hands the connector's return value to the rest of
//! pingora, which identifies a connection by its **file descriptor**
//! (`Stream::id()` → `getpeername`). A tunnel stream has no file
//! descriptor — it is a yamux stream inside a WebSocket, or a QUIC
//! bidirectional stream. So the tunnel stream is bridged onto a
//! loopback socket pair and pingora gets the socket end.
//!
//! That buys the whole socket machinery: the fd check, the keep-alive
//! handling and the connection pool all behave exactly as they do for
//! a TCP backend, and a pooled tunnel stream can be reused for the
//! next request to the same backend. It is also why the peer carries
//! a `group_key` — see [`tunnel_group_key`].

use std::sync::Arc;

use async_trait::async_trait;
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
use tokio::net::{TcpListener, TcpStream};

use pangolin_core::tun_log::error_kind;
use pangolin_core::{TunLogEntry, TunLogKind};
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
    pub fn new(app: Arc<App>, tun_name: &str, host: &str, port: u16) -> Self {
        Self {
            app,
            tun_name: tun_name.to_string(),
            host: host.to_string(),
            port,
        }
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
            connect_exchange(transport.as_ref(), &self.host, self.port),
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
        let (socket, bridge_end) = mint_loopback_pair().await.map_err(|e| {
            tun_error(
                error_kind::STREAM_OPEN_FAILED,
                format!("tun {}: loopback socket: {e}", self.tun_name),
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
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The size of the buffer the tunnel bridge copies the bytes with.
///
/// The bridge is a **userspace** copy: the tunnel's bytes are read
/// out of the tunnel stream and written into the loopback socket
/// pingora talks to. The buffer is how much of that copy is in
/// flight, so a bigger buffer means fewer read/write pairs per
/// kilobyte (issue #253).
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
async fn connect_exchange(
    transport: &dyn TunnelTransport,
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
            warn!("tunnel: the backend refused the connection: {reason}");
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
// The loopback socket
// ---------------------------------------------------------------------------

/// Mint a connected pair of loopback sockets.
///
/// The two ends are interchangeable: one goes to pingora, the other
/// carries the tunnel stream.
///
/// **Each pair gets its own listener.** The obvious implementation —
/// one shared listener, then `connect` and `accept` as two independent
/// awaits — is a cross-request data leak: `connect` parks the task
/// while it waits, so with two concurrent requests the accept order
/// need not match the connect order and a request can end up with
/// *another* request's accepted socket. One request's bytes would
/// then travel into another request's tunnel stream.
///
/// A fresh listener has room for exactly one pending connection, so
/// the accept is guaranteed to be the one we just made. The listener
/// is dropped as soon as the pair is minted.
async fn mint_loopback_pair() -> std::io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let client = TcpStream::connect(addr).await?;
    let (server, _) = listener.accept().await?;
    drop(listener);
    Ok((client, server))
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

/// Bridge the tunnel stream onto the loopback socket pingora writes
/// into.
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
async fn bridge_tunnel_to_socket(tunnel: TunnelStream, socket: TcpStream, ctx: BridgeContext) {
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
            warn!("tunnel: the tunnel stream failed: {e}");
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
    let mut buf = vec![0u8; COPY_BUFFER_LEN];
    let outcome = loop {
        match reader.read(&mut buf).await {
            Ok(0) => break Ok(()),
            Ok(n) => {
                if writer.write_all(&buf[..n]).await.is_err() {
                    break Ok(());
                }
            }
            Err(e) => break Err(e),
        }
    };
    let _ = writer.shutdown().await;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::App;
    use pangolin_core::CertManager;
    use pangolin_core::config::Config;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::ReadBuf;

    /// A reader that reports the buffer it was handed and then ends.
    struct BufferProbe {
        seen: usize,
    }

    impl AsyncRead for BufferProbe {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            self.seen = buf.remaining();
            Poll::Ready(Ok(()))
        }
    }

    /// A stream whose reads always fail — the tunnel died under the
    /// request.
    struct BrokenStream;

    impl AsyncRead for BrokenStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the session died",
            )))
        }
    }

    impl AsyncWrite for BrokenStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the session died",
            )))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// A gateway with an empty database, for the tun log assertions.
    async fn test_app() -> (tempfile::TempDir, Arc<App>) {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let db_path = dir.path().join("test.db");
        let app = Arc::new(
            App::new(
                db_path.to_str().expect("utf8"),
                Config::default(),
                CertManager::default(),
            )
            .expect("App::new"),
        );
        (dir, app)
    }

    /// A bridge context for a gateway that is only there to collect
    /// the rows.
    fn bridge_context(app: Arc<App>) -> BridgeContext {
        BridgeContext {
            app,
            tun_name: "office".into(),
            target: "10.0.0.7:8080".into(),
            transport: "quic".into(),
        }
    }

    /// The tunnel bridge copies the bytes with a 64 KiB buffer
    /// (issue #253).
    ///
    /// The bridge is a userspace copy, so the buffer size is how
    /// much of it is in flight: a bigger buffer means fewer
    /// read/write pairs per kilobyte. The reader sees the buffer it
    /// was given, so the size is observable — not just a constant in
    /// the source.
    #[tokio::test]
    async fn the_bridge_copies_with_a_64_kib_buffer() {
        let mut probe = BufferProbe { seen: 0 };
        let mut sink: Vec<u8> = Vec::new();
        copy_half(&mut probe, &mut sink).await.unwrap();
        assert_eq!(probe.seen, 64 * 1024);
    }

    /// Two backends that differ only by host must not share a pooled
    /// connection — that is the whole point of the group key.
    #[test]
    fn group_key_separates_backends_that_differ_only_by_host() {
        let a = tunnel_group_key("office", "10.0.0.1", 9000, false);
        let b = tunnel_group_key("office", "10.0.0.2", 9000, false);
        assert_ne!(a, b, "two hosts on the same port must not share a pool");
    }

    /// The same backend must map to the same key, or every request
    /// would open a new connection.
    #[test]
    fn group_key_is_stable_for_the_same_backend() {
        let a = tunnel_group_key("office", "10.0.0.1", 9000, false);
        let b = tunnel_group_key("office", "10.0.0.1", 9000, false);
        assert_eq!(a, b);
    }

    /// The tun and the scheme are part of the identity too.
    #[test]
    fn group_key_separates_tuns_and_schemes() {
        let base = tunnel_group_key("office", "10.0.0.1", 9000, false);
        assert_ne!(base, tunnel_group_key("home", "10.0.0.1", 9000, false));
        assert_ne!(base, tunnel_group_key("office", "10.0.0.1", 9000, true));
        assert_ne!(base, tunnel_group_key("office", "10.0.0.1", 9001, false));
    }

    /// The loopback pair is connected: a byte written to one end
    /// arrives at the other.
    #[tokio::test]
    async fn loopback_pair_is_connected() {
        let (mut a, mut b) = mint_loopback_pair().await.unwrap();
        a.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        b.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
    }

    /// Two concurrent requests must not be able to take each other's
    /// accepted socket.
    ///
    /// The connect and the accept are two independent awaits against
    /// one shared listener, and `connect` parks the task while it
    /// waits — so the accept order need not match the connect order.
    /// When they crossed, one request's bytes would travel into
    /// another request's tunnel stream: a cross-request (and
    /// cross-tenant) data leak.
    ///
    /// The test mints several pairs at once and checks that each pair
    /// is connected **to itself**: the marker one end writes has to
    /// come back on the other end of the same pair.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_pairs_are_not_crossed() {
        let mut tasks = Vec::new();
        for marker in 0u8..8 {
            tasks.push(tokio::spawn(async move {
                let (mut client, mut server) = mint_loopback_pair().await.unwrap();
                client.write_all(&[marker]).await.unwrap();
                let mut buf = [0u8; 1];
                server.read_exact(&mut buf).await.unwrap();
                assert_eq!(
                    buf[0], marker,
                    "the pair was crossed: another request's socket was accepted"
                );
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
    }

    /// The bridge carries the request bytes to the tunnel side and the
    /// response bytes back — the splice itself.
    #[tokio::test]
    async fn bridge_carries_bytes_in_both_directions() {
        let (_dir, app) = test_app().await;
        let (tunnel_side, mut peer_side) = tokio::io::duplex(1024);
        let tunnel: TunnelStream = Box::new(tunnel_side);
        let (mut socket, bridge_end) = mint_loopback_pair().await.unwrap();
        tokio::spawn(bridge_tunnel_to_socket(
            tunnel,
            bridge_end,
            bridge_context(app),
        ));

        // pingora → tun
        let request = b"GET / HTTP/1.1\r\n\r\n";
        socket.write_all(request).await.unwrap();
        let mut buf = vec![0u8; 64];
        let n = peer_side.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], request);

        // tun → pingora
        peer_side
            .write_all(b"HTTP/1.1 200 OK\r\n\r\n")
            .await
            .unwrap();
        let mut got = Vec::new();
        let mut chunk = [0u8; 64];
        while got.len() < 19 {
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0, "the bridge must not close early");
            got.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(&got[..19], b"HTTP/1.1 200 OK\r\n\r\n");
    }

    /// A tunnel stream that dies under the request leaves a trace in
    /// the tun log — a **tun-level** row, with no request fields
    /// (issue #293).
    ///
    /// The row carries no request fields because pingora pools the
    /// tunnel stream per `(tun, host, port, scheme)`: one stream can
    /// serve several requests, and attributing the break to one of
    /// them would be a guess.
    #[tokio::test]
    async fn a_broken_tunnel_stream_leaves_a_tun_level_row() {
        let (_dir, app) = test_app().await;
        let tunnel: TunnelStream = Box::new(BrokenStream);
        let (socket, bridge_end) = mint_loopback_pair().await.unwrap();
        // The peer end is closed, so the request direction ends at
        // once — the response direction is the one that fails.
        drop(socket);
        bridge_tunnel_to_socket(tunnel, bridge_end, bridge_context(app.clone())).await;

        let rows = app.recent_tun_log();
        assert_eq!(rows.len(), 1, "the break must leave exactly one row");
        let row = &rows[0];
        assert_eq!(row.kind, pangolin_core::TunLogKind::Error);
        assert_eq!(row.tun, "office");
        assert_eq!(row.target.as_deref(), Some("10.0.0.7:8080"));
        assert_eq!(row.transport.as_deref(), Some("quic"));
        assert_eq!(
            row.error_kind.as_deref(),
            Some(error_kind::STREAM_BROKEN),
            "the row must name the failure"
        );
        assert!(row.error.is_some(), "the row must carry the reason");
        assert!(
            row.method.is_none() && row.path.is_none() && row.status.is_none(),
            "a tun-level row carries no request fields"
        );
    }

    /// Every tunnel failure carries its own classification, and the
    /// classification is the error type's own name (issue #293).
    #[test]
    fn a_tunnel_failure_carries_its_classification() {
        let e = tun_error(
            error_kind::NOT_ONLINE,
            "tun office is not online".to_string(),
        );
        assert_eq!(e.etype().as_str(), error_kind::NOT_ONLINE);
        assert_eq!(
            e.context.as_ref().map(|c| c.as_str()),
            Some("tun office is not online"),
            "the reason travels in the error's context"
        );
    }

    /// The classification reaches the `logging` hook unchanged, and an
    /// error the gateway cannot classify is an `upstream_error`.
    #[test]
    fn the_classification_survives_the_trip_to_the_logging_hook() {
        assert_eq!(
            tun_error_kind(error_kind::BACKEND_REFUSED),
            error_kind::BACKEND_REFUSED
        );
        assert_eq!(
            tun_error_kind(error_kind::CONNECT_TIMEOUT),
            error_kind::CONNECT_TIMEOUT
        );
        assert_eq!(
            tun_error_kind(error_kind::STREAM_OPEN_FAILED),
            error_kind::STREAM_OPEN_FAILED
        );
        assert_eq!(
            tun_error_kind(error_kind::STREAM_BROKEN),
            error_kind::STREAM_BROKEN
        );
        assert_eq!(
            tun_error_kind(error_kind::UNSUPPORTED_BACKEND),
            error_kind::UNSUPPORTED_BACKEND
        );
        assert_eq!(
            tun_error_kind("ConnectError"),
            error_kind::UPSTREAM_ERROR,
            "an error the gateway cannot classify is an upstream error"
        );
    }

    /// A backend the tunnel cannot carry is refused before anything is
    /// dialled, and the refusal says so (issue #293).
    ///
    /// The transport has to be able to open a stream: the host is
    /// checked **after** the stream is opened, so a transport that
    /// cannot open one fails with `stream_open_failed` first.
    #[tokio::test]
    async fn a_host_with_an_illegal_character_is_an_unsupported_backend() {
        let e = match connect_exchange(&Refuses, "evil\r\nCONNECT", 80).await {
            Err(e) => e,
            Ok(_) => panic!("the host must be refused"),
        };
        assert_eq!(e.etype().as_str(), error_kind::UNSUPPORTED_BACKEND);
    }

    /// A tunnel that cannot open a stream is a `stream_open_failed`.
    #[tokio::test]
    async fn a_tunnel_that_cannot_open_a_stream_is_a_stream_open_failure() {
        let e = match connect_exchange(&NeverOpens, "10.0.0.7", 8080).await {
            Err(e) => e,
            Ok(_) => panic!("the stream cannot be opened"),
        };
        assert_eq!(e.etype().as_str(), error_kind::STREAM_OPEN_FAILED);
    }

    /// A tunnel that refuses the backend carries the tun's own reason.
    #[tokio::test]
    async fn a_tunnel_that_refuses_the_backend_is_a_backend_refused() {
        let e = match connect_exchange(&Refuses, "10.0.0.7", 8080).await {
            Err(e) => e,
            Ok(_) => panic!("the backend must be refused"),
        };
        assert_eq!(e.etype().as_str(), error_kind::BACKEND_REFUSED);
        assert!(
            e.context
                .as_ref()
                .map(|c| c.as_str())
                .unwrap_or_default()
                .contains("connection refused"),
            "the reason the tun gave must survive: {:?}",
            e.context
        );
    }

    /// A transport whose streams never open.
    struct NeverOpens;

    #[async_trait]
    impl TunnelTransport for NeverOpens {
        async fn open_stream(&self) -> pangolin_tun::Result<TunnelStream> {
            Err(pangolin_tun::Error::Invalid("the session is gone".into()))
        }

        async fn accept_stream(&self) -> Option<pangolin_tun::Result<TunnelStream>> {
            None
        }

        fn kind(&self) -> pangolin_tun::TransportKind {
            pangolin_tun::TransportKind::Quic
        }
    }

    /// A transport that opens a stream and then refuses the backend.
    struct Refuses;

    #[async_trait]
    impl TunnelTransport for Refuses {
        async fn open_stream(&self) -> pangolin_tun::Result<TunnelStream> {
            let (ours, mut theirs) = tokio::io::duplex(1024);
            // The tun answers `ERR <reason>` before the gateway reads
            // it — the peer half stays alive so the read succeeds.
            tokio::spawn(async move {
                let _ = theirs.write_all(b"ERR connection refused\r\n").await;
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            });
            Ok(Box::new(ours))
        }

        async fn accept_stream(&self) -> Option<pangolin_tun::Result<TunnelStream>> {
            None
        }

        fn kind(&self) -> pangolin_tun::TransportKind {
            pangolin_tun::TransportKind::Tcp
        }
    }
}
