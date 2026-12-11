use super::*;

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
