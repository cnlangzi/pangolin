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

/// A reader that hands out one byte and then ends, and that reports
/// the buffer it was handed **every** time.
struct TwoReadProbe {
    /// The size of the buffer, once per read.
    seen: Vec<usize>,
}

impl AsyncRead for TwoReadProbe {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.seen.push(buf.remaining());
        if self.seen.len() == 1 {
            // One byte, so the copy has to write it and then read
            // again — the second read has to find the buffer empty
            // **and** as big as it was.
            buf.put_slice(b"x");
        }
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

/// The copy buffer is **not zeroed** (issue #347).
///
/// The bridge reads into the *spare capacity* of the buffer, so the
/// buffer has to start out empty: a zeroed buffer would cost 64 KiB
/// of memory traffic per connection per direction, before a single
/// byte is copied.
///
/// The length of zero is also what makes the read fill the whole
/// capacity — a buffer that was already full would leave the reader
/// with the few bytes `BufMut` reserves to grow it.
#[test]
fn the_copy_buffer_is_not_zero_filled() {
    let buffer = copy_buffer();
    assert_eq!(buffer.len(), 0, "the buffer starts empty");
    assert_eq!(
        buffer.capacity(),
        64 * 1024,
        "the capacity is the size of the copy"
    );
}

/// The copy buffer is **reused**, not shrunk (issue #347).
///
/// The bridge reads, writes and reads again: the buffer has to be
/// empty again for the next read, and it has to be as big as it was.
/// A buffer that lost its capacity on the way would leave the reader
/// with the few bytes `BufMut` reserves to grow it — the copy would
/// shrink to 64 bytes per read without anything saying so.
#[tokio::test]
async fn the_copy_buffer_keeps_its_capacity_across_reads() {
    let mut probe = TwoReadProbe { seen: Vec::new() };
    let mut sink: Vec<u8> = Vec::new();
    copy_half(&mut probe, &mut sink).await.unwrap();

    assert_eq!(sink, b"x", "the byte the reader handed over was written");
    assert_eq!(
        probe.seen,
        vec![64 * 1024, 64 * 1024],
        "every read must be handed the whole buffer"
    );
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

/// The socket pair is connected: a byte written to one end
/// arrives at the other.
#[tokio::test]
async fn socket_pair_is_connected() {
    let (mut a, mut b) = mint_socket_pair().unwrap();
    a.write_all(b"hello").await.unwrap();
    let mut buf = [0u8; 5];
    b.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"hello");
}

/// The pair takes no port.
///
/// The regression this pins (issue #348): the pair used to be a
/// loopback TCP pair, so every tunnel connection took an ephemeral
/// port on 127.0.0.1 and left the socket in `TIME_WAIT` for a minute
/// after it closed. A backend that answers with `Connection: close`,
/// or a client that reconnects in a tight loop, burned one port per
/// connection until the loopback ran out of them and every new
/// tunnel connection failed.
#[cfg(unix)]
#[tokio::test]
async fn the_socket_pair_takes_no_port() {
    let (a, b) = mint_socket_pair().unwrap();

    // An `AF_UNIX` socket pair is **unnamed**: neither end is bound
    // to a path, so there is no address to report at all — and no
    // port for the loopback to run out of.
    assert!(
        a.local_addr()
            .expect("the local address is readable")
            .is_unnamed(),
        "the socket must not be bound to anything"
    );
    assert!(
        b.local_addr()
            .expect("the local address is readable")
            .is_unnamed(),
        "the socket must not be bound to anything"
    );
    // The peer of an unnamed socket is unnamed too.
    assert!(
        a.peer_addr()
            .expect("the peer address is readable")
            .is_unnamed(),
        "the socket must have no peer address"
    );
}

/// pingora's connection pool reuses a pooled connection only when
/// the pooled socket's file descriptor still belongs to the peer
/// (`Peer::matches_fd` → `getpeername` on the fd).
///
/// The tunnel peer's address is `0.0.0.0` — a source address, never
/// a destination — and pingora skips the address comparison for it,
/// so the check succeeds as soon as `getpeername` answers at all.
/// For an **unnamed** `AF_UNIX` socket it does: the kernel answers
/// with a `sockaddr_un` whose path is empty.
///
/// The regression this pins (issue #348): the pair changed from a
/// loopback TCP pair to a `socketpair(AF_UNIX)`. A socket whose peer
/// address cannot be decoded would make the check fail, the pool
/// would never hit, and every request would open a fresh tunnel
/// connection — worse than the port exhaustion the change was meant
/// to remove.
#[cfg(unix)]
#[tokio::test]
async fn the_connection_pool_reuses_the_socket_pair() {
    use pingora::prelude::HttpPeer;
    use pingora::protocols::UniqueID;
    use pingora::upstreams::peer::Peer;

    // The peer the gateway builds for a tunnel backend: the numeric
    // `0.0.0.0` address and the backend's port.
    let peer = HttpPeer::new(
        std::net::SocketAddr::from(([0, 0, 0, 0], 8443)),
        false,
        "backend.example".to_string(),
    );
    let (socket, _bridge) = mint_socket_pair().unwrap();
    let stream = Stream::from(socket);

    assert!(
        peer.matches_fd(stream.id()),
        "pingora must accept the socket pair's fd as reusable — \
         otherwise the pool never hits and every request opens its own tunnel connection"
    );
}

/// Two concurrent requests must not be able to take each other's
/// socket.
///
/// The pair is minted per connection, and that is the point: a
/// **shared** endpoint lets the accept order differ from the connect
/// order — `connect` parks the task while it waits — so a request
/// can end up with another request's socket. When they crossed, one
/// request's bytes would travel into another request's tunnel
/// stream: a cross-request (and cross-tenant) data leak.
///
/// The test mints several pairs at once and checks that each pair
/// is connected **to itself**: the marker one end writes has to
/// come back on the other end of the same pair.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_pairs_are_not_crossed() {
    let mut tasks = Vec::new();
    for marker in 0u8..8 {
        tasks.push(tokio::spawn(async move {
            let (mut client, mut server) = mint_socket_pair().unwrap();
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
    let (mut socket, bridge_end) = mint_socket_pair().unwrap();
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

/// The bridge half-closes the socket when the tunnel stream ends.
///
/// The half-close is what tells pingora that the response is over: a
/// **close-delimited** response carries no length, so the end of the
/// socket is the end of the body. A full close would say the same
/// thing, but it would also kill the request direction, which may
/// still have bytes to deliver.
///
/// The regression this pins (issue #348): the socket the bridge
/// writes into changed from a loopback TCP pair to a
/// `socketpair(AF_UNIX)`, and the two have to carry the same signal.
/// `shutdown(SHUT_WR)` on an `AF_UNIX` socket does produce the
/// end-of-file the peer reads — but only because the bridge asks for
/// a half-close; a plain close would end the request direction too.
#[tokio::test]
async fn the_bridge_half_closes_the_socket_when_the_tunnel_ends() {
    let (_dir, app) = test_app().await;
    let (tunnel_side, mut peer_side) = tokio::io::duplex(1024);
    let tunnel: TunnelStream = Box::new(tunnel_side);
    let (mut socket, bridge_end) = mint_socket_pair().unwrap();
    tokio::spawn(bridge_tunnel_to_socket(
        tunnel,
        bridge_end,
        bridge_context(app),
    ));

    // The tun answers and ends its stream.
    peer_side
        .write_all(b"HTTP/1.1 200 OK\r\n\r\n")
        .await
        .unwrap();
    drop(peer_side);

    // pingora must see the end of the response. The timeout is the
    // guard: a socket that is never half-closed would hang here
    // rather than fail.
    let mut response = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        socket.read_to_end(&mut response),
    )
    .await
    .expect("the bridge must half-close the socket when the tunnel ends")
    .unwrap();
    assert_eq!(response, b"HTTP/1.1 200 OK\r\n\r\n");
}

/// The bridge half-closes the tunnel stream when pingora closes its
/// side of the socket.
///
/// The tun reads the end-of-file on its stream and knows the request
/// is over — it can then shut the backend socket's write side down
/// and keep reading, so a response that only arrives after the
/// request is complete still reaches the client.
#[tokio::test]
async fn the_bridge_half_closes_the_tunnel_when_pingora_closes_its_side() {
    let (_dir, app) = test_app().await;
    let (tunnel_side, mut peer_side) = tokio::io::duplex(1024);
    let tunnel: TunnelStream = Box::new(tunnel_side);
    let (mut socket, bridge_end) = mint_socket_pair().unwrap();
    tokio::spawn(bridge_tunnel_to_socket(
        tunnel,
        bridge_end,
        bridge_context(app),
    ));

    // pingora closes its side: the request is over.
    socket.shutdown().await.unwrap();

    // The tun must see the end of the request.
    let mut buf = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        peer_side.read_to_end(&mut buf),
    )
    .await
    .expect("the bridge must half-close the tunnel stream")
    .unwrap();
    assert!(buf.is_empty(), "the tun must not receive any request bytes");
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
    let (socket, bridge_end) = mint_socket_pair().unwrap();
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
    let warn_once = WarnOnce::new();
    let e = match connect_exchange(&Refuses, &warn_once, "office", "evil\r\nCONNECT", 80).await {
        Err(e) => e,
        Ok(_) => panic!("the host must be refused"),
    };
    assert_eq!(e.etype().as_str(), error_kind::UNSUPPORTED_BACKEND);
}

/// A tunnel that cannot open a stream is a `stream_open_failed`.
#[tokio::test]
async fn a_tunnel_that_cannot_open_a_stream_is_a_stream_open_failure() {
    let warn_once = WarnOnce::new();
    let e = match connect_exchange(&NeverOpens, &warn_once, "office", "10.0.0.7", 8080).await {
        Err(e) => e,
        Ok(_) => panic!("the stream cannot be opened"),
    };
    assert_eq!(e.etype().as_str(), error_kind::STREAM_OPEN_FAILED);
}

/// A tunnel that refuses the backend carries the tun's own reason.
#[tokio::test]
async fn a_tunnel_that_refuses_the_backend_is_a_backend_refused() {
    let warn_once = WarnOnce::new();
    let e = match connect_exchange(&Refuses, &warn_once, "office", "10.0.0.7", 8080).await {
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
