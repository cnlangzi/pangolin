use super::*;
use socket2::SockRef;

/// The loopback address on `port`.
fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// Two listeners can hold the same port at the same time.
///
/// This is the whole point of `SO_REUSEPORT` (issue #233): the
/// second generation of the gateway binds the port the first one
/// still holds, and the kernel spreads the connections over the
/// two sockets.
///
/// Without the option the second bind fails with `EADDRINUSE`,
/// which is exactly what the handover cannot afford.
///
/// The test runs inside a tokio runtime: handing the socket to
/// tokio needs a reactor.
#[tokio::test]
async fn two_listeners_can_hold_the_same_port() {
    let first = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a probe socket");
    let port = first.local_addr().expect("the probe's address").port();
    drop(first);

    let a = bind_tcp(loopback(port)).expect("the first listener binds");
    let b = bind_tcp(loopback(port)).expect("the second listener binds the same port");

    assert_eq!(a.local_addr().expect("address").port(), port);
    assert_eq!(b.local_addr().expect("address").port(), port);
}

/// The same holds for the UDP socket the QUIC endpoint needs.
///
/// The QUIC endpoint shares its port number with the tunnel's TCP
/// listener, and the endpoint is built on a socket this module
/// binds — so the option has to be on the UDP socket too.
#[tokio::test]
async fn two_udp_sockets_can_hold_the_same_port() {
    let probe = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind a probe socket");
    let port = probe.local_addr().expect("the probe's address").port();
    drop(probe);

    let a = bind_udp(loopback(port)).expect("the first socket binds");
    let b = bind_udp(loopback(port)).expect("the second socket binds the same port");

    assert_eq!(a.local_addr().expect("address").port(), port);
    assert_eq!(b.local_addr().expect("address").port(), port);
}

/// A listener that does **not** ask for `SO_REUSEPORT` takes the
/// port away from the next one.
///
/// This is the failure the option exists to prevent: the second
/// generation of the gateway would fail to bind and exit.
#[tokio::test]
async fn a_listener_without_the_option_keeps_the_port_to_itself() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a probe socket");
    let port = probe.local_addr().expect("the probe's address").port();
    drop(probe);

    let _plain = std::net::TcpListener::bind(loopback(port)).expect("the plain listener binds");
    let second = bind_tcp(loopback(port));
    assert!(
        second.is_err(),
        "the reuseport listener must not be able to join a group that did not ask for it"
    );
}

/// The listener carries `SO_REUSEADDR`, like the one tokio's
/// `bind` used to.
///
/// Without it a port that still holds TIME_WAIT sockets from the
/// previous run refuses the bind with `EADDRINUSE` — a restart
/// right after a kill would fail, and a failed bind of the tunnel
/// listener takes the whole gateway down.
#[tokio::test]
async fn the_listener_carries_so_reuseaddr() {
    let socket = socket(loopback(0), Type::STREAM, Protocol::TCP, true).expect("build the socket");
    assert!(
        socket.reuse_address().expect("read SO_REUSEADDR"),
        "the listener must carry SO_REUSEADDR — the option std::net::TcpListener::bind sets"
    );
}

/// A listener binds a port that still holds a TIME_WAIT socket.
///
/// The regression this pins: without `SO_REUSEADDR` the bind
/// fails, so a gateway that is restarted right after it was
/// killed (with live tun sessions on the port) cannot come back.
#[tokio::test]
async fn the_listener_binds_over_a_time_wait_socket() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a probe socket");
    let port = listener.local_addr().expect("the probe's address").port();

    // A connection that leaves a TIME_WAIT socket on the port:
    // the server side closes first.
    let client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let (server, _) = listener.accept().expect("accept");
    drop(server);
    drop(client);
    drop(listener);
    // The TIME_WAIT socket outlives the listener.
    std::thread::sleep(std::time::Duration::from_millis(200));

    bind_tcp(loopback(port)).expect("the listener binds over the TIME_WAIT socket");
}

/// The admin listener does **not** ask for `SO_REUSEPORT`.
///
/// The regression this pins: an admin listener in a reuseport
/// group cannot fail to bind — the kernel would let it share the
/// port with whoever holds it, and the gateway would serve the
/// admin UI on a port it does not own. Without the option the
/// bind fails with `EADDRINUSE`, and the gateway can say so and
/// keep serving the proxy (issue #261).
#[tokio::test]
async fn the_admin_listener_does_not_use_so_reuseport() {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a probe socket");
    let port = probe.local_addr().expect("the probe's address").port();
    drop(probe);

    // Somebody else holds the port.
    let _holder = std::net::TcpListener::bind(loopback(port)).expect("the port is taken");

    let error = bind_tcp_without_reuseport(loopback(port))
        .expect_err("the admin listener must not join a group it did not ask for");
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::AddrInUse,
        "the bind must fail with EADDRINUSE, got {error}"
    );
}

/// The admin listener binds a port that still holds a TIME_WAIT
/// socket.
///
/// The regression this pins: without `SO_REUSEADDR` — the option
/// `std::net::TcpListener::bind` sets — the bind fails, so an
/// admin UI that is restarted right after it was killed could not
/// come back (issue #261).
#[tokio::test]
async fn the_admin_listener_binds_over_a_time_wait_socket() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a probe socket");
    let port = listener.local_addr().expect("the probe's address").port();

    // A connection that leaves a TIME_WAIT socket on the port:
    // the server side closes first.
    let client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let (server, _) = listener.accept().expect("accept");
    drop(server);
    drop(client);
    drop(listener);
    // The TIME_WAIT socket outlives the listener.
    std::thread::sleep(std::time::Duration::from_millis(200));

    bind_tcp_without_reuseport(loopback(port))
        .expect("the admin listener binds over the TIME_WAIT socket");
}

/// The UDP socket asks for a larger buffer (issue #347).
///
/// The QUIC endpoint is the tunnel's **primary** transport, and the
/// system's default buffer is a few hundred kilobytes — a QUIC
/// connection in flight drops packets on a buffer that small, and a
/// dropped packet is a retransmission the client waits for.
///
/// The system may refuse the size or cap it — Linux truncates the
/// request at `net.core.rmem_max`, which is a few hundred kilobytes
/// on a default host — so the test compares the socket's buffer with
/// what a socket that asks for the **same** size gets. That is the
/// system's answer, and it is the most a gateway can get; a socket
/// that never asked would sit at the default and fail this.
#[tokio::test]
async fn bind_udp_requests_larger_socket_buffers() {
    let socket = bind_udp(loopback(0)).expect("the socket binds");
    let socket = SockRef::from(&socket);

    let granted = socket.recv_buffer_size().expect("read SO_RCVBUF");
    let allowed = granted_buffer_size(UDP_SOCKET_BUFFER);
    assert!(
        granted >= allowed,
        "the socket got {granted} bytes of receive buffer; the system grants \
         {allowed} for the same request"
    );

    let granted = socket.send_buffer_size().expect("read SO_SNDBUF");
    let allowed = granted_send_buffer_size(UDP_SOCKET_BUFFER);
    assert!(
        granted >= allowed,
        "the socket got {granted} bytes of send buffer; the system grants \
         {allowed} for the same request"
    );
}

/// The listener's backlog is 1024 (issue #347).
///
/// A fleet whose gateway restarted reconnects all at once — every tun
/// in the fleet opens its connection in the same second — and the
/// connections that do not fit in the accept queue are dropped and
/// retried. 128 was enough for a handful of tun clients and not for a
/// fleet.
///
/// The kernel caps the backlog at its own `somaxconn`, so the value
/// the gateway asks for is the part it owns; the socket has to be
/// **listening** for it to count at all.
#[tokio::test]
async fn the_listener_backlog_is_1024() {
    assert_eq!(
        BACKLOG, 1024,
        "the gateway's listeners ask for a backlog of 1024"
    );

    // The socket is listening: it accepts a connection. The backlog
    // only counts for a socket that is.
    let listener = bind_tcp(loopback(0)).expect("the listener binds");
    let addr = listener.local_addr().expect("the address");
    let client = std::net::TcpStream::connect(addr).expect("connect");
    let (accepted, _) = listener.accept().await.expect("the listener accepts");
    drop(accepted);
    drop(client);
}

/// What the system grants a socket that asks for `size` bytes of
/// receive buffer.
///
/// A system that refuses the size outright grants `0`: the gateway's
/// socket keeps the default then, and the warning says so.
fn granted_buffer_size(size: usize) -> usize {
    let probe =
        Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).expect("a probe socket");
    if probe.set_recv_buffer_size(size).is_err() {
        return 0;
    }
    probe.recv_buffer_size().unwrap_or(0)
}

/// The same for the send buffer.
fn granted_send_buffer_size(size: usize) -> usize {
    let probe =
        Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).expect("a probe socket");
    if probe.set_send_buffer_size(size).is_err() {
        return 0;
    }
    probe.send_buffer_size().unwrap_or(0)
}
