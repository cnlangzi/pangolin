//! The listeners the gateway binds outside pingora.
//!
//! pingora's own listeners take a `TcpSocketOptions`, but the tunnel
//! listener, the QUIC endpoint and the admin listener are plain
//! sockets this crate binds itself. The first two set `SO_REUSEPORT`
//! **before** the bind; the admin listener deliberately does not
//! (issue #261).
//!
//! ## Why
//!
//! Two generations of the gateway have to be able to hold the same
//! port at the same time (issue #233 lays the groundwork for the
//! handover). The kernel spreads the incoming connections over the
//! sockets of a reuseport group by the hash of the connection's
//! 4-tuple, so the outgoing generation can drain while the incoming
//! one already serves — with no window in which nobody holds the
//! port.
//!
//! The option is a property of the *socket*, and the kernel only
//! lets the second socket of the group bind when **both** asked for
//! it. A listener that binds without it takes the port away from the
//! next process that tries: the second generation would fail with
//! `EADDRINUSE` and the handover would not happen at all.
//!
//! The admin listener is the exception: the handover's value is in
//! the **proxy's** port, and a socket in a reuseport group cannot
//! fail to bind — it would silently share the port with whoever
//! holds it. An admin listener that fails loudly lets the gateway
//! say "the admin UI is unavailable" and keep serving the proxy
//! (issue #261).
//!
//! ## What else the socket carries
//!
//! The socket also carries `SO_REUSEADDR` and a backlog of 1024.
//! `SO_REUSEADDR` is one of the two things
//! `std::net::TcpListener::bind` (and therefore tokio's `bind`) sets,
//! and it is not decoration: a listener that drops it refuses to bind
//! a port that still holds TIME_WAIT sockets, so a restart right
//! after a kill would fail with `EADDRINUSE` — and a failed bind of
//! the tunnel listener cancels the shared shutdown token, which takes
//! the whole gateway down. pingora's own listeners set the option for
//! the same reason ("this is to preserve the current
//! `TcpListener::bind()` behavior",
//! `pingora-core/src/listeners/l4.rs`). The backlog is the other
//! thing `bind` sets, raised to 1024 (issue #347) — see [`BACKLOG`].
//!
//! The UDP socket asks for a large receive and send buffer (issue
//! #347): the QUIC endpoint is the tunnel's primary transport, and a
//! socket with the system's default buffer drops packets under
//! load. A system that refuses or caps the size leaves the socket with
//! what it grants — the bind still succeeds, and the warning says how
//! much it got.
//!
//! The management API's listener lives in the `api` crate and sets
//! the options itself — the API is deliberately independent of the
//! gateway's internals (its own port, its own authentication), so it
//! does not share this module. The two copies have to stay in step;
//! see `crates/api/src/http.rs`.

use std::net::SocketAddr;

use log::warn;
use socket2::{Domain, Protocol, Socket, Type};

/// The backlog the gateway's own listeners use.
///
/// 1024 (issue #347). The number `mio::net::TcpListener::bind` uses
/// was 128 — the value these listeners had before their socket moved
/// into this module. A fleet whose gateway restarted reconnects all at
/// once — every tun in the fleet opens its connection in the same
/// second — and the ones that do not fit in the accept queue are
/// dropped and retried.
const BACKLOG: i32 = 1024;

/// The size the gateway asks for on its UDP socket's receive and send
/// buffers (issue #347).
///
/// The QUIC endpoint is the tunnel's **primary** transport, and a
/// QUIC connection in flight drops packets on a socket whose buffer is
/// the system's default — a few hundred kilobytes. The tunnel is the
/// path a request's bytes take, and a dropped packet is a
/// retransmission the client waits for.
///
/// The system may refuse the size, or cap it: Linux truncates the
/// request at `net.core.rmem_max`, which is a few hundred kilobytes
/// on a default host. That is **not** a failure — the socket keeps
/// what the system grants, and the gateway says how much it got.
const UDP_SOCKET_BUFFER: usize = 4 * 1024 * 1024;

/// Bind a TCP listener to `addr` with `SO_REUSEPORT` set.
///
/// The socket comes back **non-blocking** and listening, ready to be
/// handed to tokio.
pub fn bind_tcp(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    bind_tcp_with(addr, true)
}

/// Bind a TCP listener to `addr` **without** `SO_REUSEPORT`.
///
/// This is the admin UI's listener (issue #261). It keeps
/// `SO_REUSEADDR` — the option `std::net::TcpListener::bind` sets, so
/// a port that still holds TIME_WAIT sockets from the previous run
/// does not refuse the bind — but it does not join a reuseport group:
///
/// * a bind that fails with `EADDRINUSE` is a **fact** the gateway
///   can report. In a reuseport group the bind would have succeeded
///   and the admin port would have been shared with a stranger,
///   with neither side knowing.
/// * the handover's value is in the proxy's port. The admin port may
///   be unavailable for the length of the switch window, and the
///   gateway keeps serving the traffic the whole time.
///
/// The socket comes back **non-blocking** and listening, ready to be
/// handed to tokio.
pub fn bind_tcp_without_reuseport(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    bind_tcp_with(addr, false)
}

/// Bind a TCP listener, with or without `SO_REUSEPORT`.
///
/// The socket comes back **non-blocking** and listening, ready to be
/// handed to tokio.
fn bind_tcp_with(addr: SocketAddr, reuseport: bool) -> std::io::Result<tokio::net::TcpListener> {
    let socket = socket(addr, Type::STREAM, Protocol::TCP, reuseport)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(BACKLOG)?;
    tokio::net::TcpListener::from_std(socket.into())
}

/// Bind a UDP socket to `addr` with `SO_REUSEPORT` set.
///
/// The socket stays **blocking**: quinn takes the raw socket over
/// and configures it itself (`pangolin_tun::bind_endpoint_with_socket`).
///
/// The socket asks for a large receive and send buffer (issue #347) —
/// see [`UDP_SOCKET_BUFFER`]. A system that refuses the size, or caps
/// it, leaves the socket with what it grants: the bind still succeeds
/// and the warning says how much.
///
/// The **cap** is the case that needs the read-back: a kernel that
/// truncates the request at `net.core.rmem_max` reports success, so
/// the operator would never learn that the socket kept the default.
pub fn bind_udp(addr: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    let socket = socket(addr, Type::DGRAM, Protocol::UDP, true)?;
    if let Err(e) = socket.set_recv_buffer_size(UDP_SOCKET_BUFFER) {
        warn!(
            "the UDP socket on {addr} keeps the system's receive buffer ({e}) \
             — the QUIC endpoint may drop packets under load"
        );
    } else if let Ok(granted) = socket.recv_buffer_size()
        && granted < UDP_SOCKET_BUFFER
    {
        warn!(
            "the UDP socket on {addr} got a {granted}-byte receive buffer \
             (asked for {UDP_SOCKET_BUFFER}) — the system caps it, and the \
             QUIC endpoint may drop packets under load"
        );
    }
    if let Err(e) = socket.set_send_buffer_size(UDP_SOCKET_BUFFER) {
        warn!(
            "the UDP socket on {addr} keeps the system's send buffer ({e}) \
             — the QUIC endpoint may drop packets under load"
        );
    } else if let Ok(granted) = socket.send_buffer_size()
        && granted < UDP_SOCKET_BUFFER
    {
        warn!(
            "the UDP socket on {addr} got a {granted}-byte send buffer \
             (asked for {UDP_SOCKET_BUFFER}) — the system caps it, and the \
             QUIC endpoint may drop packets under load"
        );
    }
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

/// A fresh socket of `ty` with the options every listener of the
/// gateway shares.
///
/// `reuseport` decides whether the socket asks for `SO_REUSEPORT` —
/// see [`bind_tcp_without_reuseport`] for the one listener that does
/// not.
fn socket(
    addr: SocketAddr,
    ty: Type,
    protocol: Protocol,
    reuseport: bool,
) -> std::io::Result<Socket> {
    let socket = Socket::new(Domain::for_address(addr), ty, Some(protocol))?;
    // `SO_REUSEADDR` — what `std::net::TcpListener::bind` sets, and
    // what the listeners had before their socket moved into this
    // module. Unix only: Windows' `SO_REUSEADDR` means something
    // else (it lets a second socket take over a bound address), and
    // the standard library does not set it there.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    // `SO_REUSEPORT` has to be set **before** the bind — see the
    // module doc.
    //
    // It is a Unix option, and the `socket2` crate exposes it on the
    // Unix platforms that have it (everything except Solaris and
    // illumos). Windows has no equivalent that spreads the
    // connections over the sockets of the group — its
    // `SO_REUSEADDR` lets a second socket bind the address, but the
    // kernel hands every connection to one of them. The handover
    // this option is for is a Linux feature, so on the other
    // platforms the listener stays a plain one.
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
    if reuseport {
        socket.set_reuse_port(true)?;
    }
    // The flag only says something on the platforms that have the
    // option; elsewhere it is simply unused.
    #[cfg(not(all(unix, not(any(target_os = "solaris", target_os = "illumos")))))]
    let _ = reuseport;
    Ok(socket)
}

// The tests below are about the options themselves, and `SO_REUSEPORT`
// is a Unix option — see `socket` above.
#[cfg(all(test, unix))]
mod tests;
