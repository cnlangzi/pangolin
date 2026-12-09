//! Tunnel endpoint — receives connections from remote tun nodes.
//!
//! ## Protocol (issue #153 — the tunnel is a splice)
//!
//! The tunnel carries **raw bytes**. The gateway's pingora writes the
//! client's request into a tunnel stream; the tun copies those bytes
//! to the backend socket and copies the backend's bytes back. The
//! tun never speaks HTTP.
//!
//! Two transports implement the same byte-stream interface
//! (`pangolin_tun::TunnelTransport`):
//!
//! * **QUIC** (primary) — one connection per tun, one bidirectional
//!   stream per request. Encrypted by default. The tun authenticates
//!   on a control stream right after the handshake.
//! * **WebSocket over TCP** (fallback) — the pre-#153 transport, kept
//!   for networks where UDP is blocked. The token and the protocol
//!   version ride in the WebSocket upgrade request.
//!
//! Both transports carry the tunnel protocol version, so a tun and a
//! gateway that were not upgraded together fail with a clear message
//! instead of a protocol error mid-request.
//!
//! ## The WebSocket/TCP handshake
//!
//! 1. tun opens a TCP connection to ngx's tunnel listener.
//! 2. tun sends a `GET /tunnel?name=<NAME> HTTP/1.1` upgrade request
//!    with `Authorization: Bearer <token>` (the token's sha256 is
//!    what's stored in the DB; we hash the inbound bearer before
//!    lookup), the protocol version in the
//!    `X-Pangolin-Tunnel-Version` header and its diagnostics — the
//!    process id and the host name — in the
//!    `X-Pangolin-Tunnel-Pid` and `X-Pangolin-Tunnel-Hostname`
//!    headers.
//! 3. ngx validates the bearer via the `tun` table and the protocol
//!    version. On success: the session is registered and the gateway
//!    sends `101 Switching Protocols`. On failure: send a real HTTP
//!    400/401/403/500 and close — the client never sees a success
//!    answer for a session the gateway did not accept.
//! 4. Once the WS is up, a yamux server session is layered on top.
//!    Each request from ngx's proxy path opens one yamux stream
//!    carrying the `CONNECT` instruction and then raw bytes.
//! 5. The session lives in the registry on `App` (issue #291). A node
//!    can hold several sessions; exactly one of them is the **Active**
//!    session and carries the traffic, and it takes over from a
//!    Standby when it dies.

pub mod connector;
pub mod quic;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use fastwebsockets::{Role as WsRole, WebSocket};
use log::{debug, error, info, warn};

use pangolin_core::db::TunAuthState;
use pangolin_core::types::TunErrorKind;
use pangolin_core::{
    SessionCloser, TunLogEntry, TunLogKind, TunSession, log_session_disconnected,
    log_session_failover, log_session_registered, log_session_selected,
};
use pangolin_tun::{
    TUNNEL_HOSTNAME_HEADER, TUNNEL_PID_HEADER, TUNNEL_PROTOCOL_VERSION, TUNNEL_VERSION_HEADER,
    TransportKind, TunnelRole, TunnelTransport, bearer_token, protocol_version_mismatch,
    read_ws_upgrade_request, tunnel_over_websocket, write_http_error, write_ws_accept_response,
};

use crate::App;

// ---- the drain ----

/// How long the drain waits for the in-flight tunnel streams.
///
/// The second stage of the drain (issue #234): the listeners have
/// stopped accepting, and now the tunnel sessions are closed so the
/// tun reconnects — to the incoming generation, which is already
/// serving. The budget is the wait for the streams that are still
/// running: a session closed under a live request would fail it.
///
/// The budget is capped by the configuration's drain timeout: the
/// whole drain has to fit into it.
pub(crate) const TUNNEL_DRAIN_BUDGET: Duration = Duration::from_secs(5);

/// The tunnel streams that are open right now.
///
/// The drain waits for the count to reach zero before it closes the
/// sessions — a session closed under a live request would fail that
/// request, and the handover is supposed to be invisible.
static OPEN_STREAMS: AtomicUsize = AtomicUsize::new(0);

/// The number of tunnel streams that are open right now.
pub(crate) fn open_streams() -> usize {
    OPEN_STREAMS.load(Ordering::SeqCst)
}

/// A guard that counts one open tunnel stream.
///
/// The guard lives as long as the bridge that carries the stream, so
/// the count is the number of requests that are still travelling
/// through the tunnel.
pub(crate) struct StreamGuard;

impl StreamGuard {
    /// Count one more open stream.
    pub(crate) fn new() -> Self {
        OPEN_STREAMS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        OPEN_STREAMS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Close the tunnel sessions — the second stage of the drain.
///
/// The in-flight streams get their budget first: a session closed
/// under a live request would fail that request, and the handover is
/// supposed to be invisible. A stream that is still running when the
/// budget runs out is lost — the alternative is holding the whole
/// drain open for a request that never ends.
///
/// **Every** session of the generation is closed, not one per node: a
/// node can hold several sessions, and a handover that left a Standby
/// open would keep the tun bound to the outgoing generation
/// (issue #291, R12).
///
/// Afterwards the tun reconnects, and the reconnect lands on the
/// incoming generation: the outgoing one has stopped accepting.
pub(crate) async fn close_sessions_for_drain(app: &Arc<App>, budget: Duration) {
    let deadline = Instant::now() + budget;
    while open_streams() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The closers leave the registry **before** they are called: a
    // closer waits for the peer, and the registry must not be parked
    // while it waits (issue #291, R7).
    let closers: Vec<SessionCloser> = app.tun_sessions.take_all_closers();
    let count = closers.len();
    for closer in closers {
        closer();
    }
    // The QUIC endpoint goes with the sessions. It has to stay alive
    // until here — the established sessions live on its UDP socket —
    // but it must not outlive them: a socket that stays in the
    // `SO_REUSEPORT` group keeps completing new handshakes that
    // nobody answers, and a tun that reconnects into it waits for
    // the AUTH reply until its own timeout runs out.
    quic::close_endpoint();
    info!("tunnel: closed {count} tunnel session(s) — the tun reconnects to the new generation");
}

// ---- Auth ----

/// Why the gateway refused a tun's connection (issue #285).
///
/// The status is what the tun is told — it does not change with this
/// issue; the wire protocol is a published contract. The `kind` and
/// `message` are what the **operator** is told, on the `tun` row.
///
/// `kind` is `None` when nothing can be attributed to a row: an unknown
/// name has no row, and a database that cannot be read cannot be
/// written either.
#[derive(Debug)]
pub(crate) struct AuthFailure {
    pub(crate) status: u16,
    pub(crate) kind: Option<TunErrorKind>,
    pub(crate) message: String,
}

impl AuthFailure {
    /// A refusal the gateway cannot record on a row.
    fn unrecorded(status: u16) -> Self {
        Self {
            status,
            kind: None,
            message: String::new(),
        }
    }

    /// A refusal the gateway records on the tun's row.
    fn recorded(status: u16, kind: TunErrorKind, message: &str) -> Self {
        Self {
            status,
            kind: Some(kind),
            message: message.to_string(),
        }
    }
}

/// Validate a tun's (name, token) against the `tun` table.
///
/// V3: the inbound token is hashed and compared against
/// `tun.token_hash`. Issue #285 looks the row up by name first, so the
/// gateway can tell a wrong token from an expired one — the answer the
/// tun receives is unchanged (401 / 403 / 500).
///
/// No message here may carry the presented token or its sha256: the
/// text lands on the row and in the dashboard's view.
pub(crate) async fn validate_token(
    app: &App,
    token: &str,
    tun_name: &str,
) -> Result<(), AuthFailure> {
    // The lookup runs on the blocking pool: it is a synchronous
    // SQLite call, and a worker thread that runs one is a worker
    // thread that is not proxying requests (issue #254).
    let token = token.to_string();
    let tun_name = tun_name.to_string();
    let state = match app
        .with_db(move |conn| pangolin_core::db::tun_auth_state(conn, &tun_name, &token))
        .await
    {
        Ok(Ok(state)) => state,
        // A refused read and a panicked read are the same answer for
        // the client: the gateway could not check the token.
        Ok(Err(_)) | Err(_) => return Err(AuthFailure::unrecorded(500)),
    };
    match state {
        TunAuthState::Authenticated => Ok(()),
        TunAuthState::UnknownName => Err(AuthFailure::unrecorded(401)),
        TunAuthState::TokenMismatch => Err(AuthFailure::recorded(
            401,
            TunErrorKind::TokenMismatch,
            "the tunnel node presented a token that does not match the stored one",
        )),
        TunAuthState::Disabled => Err(AuthFailure::recorded(
            403,
            TunErrorKind::Disabled,
            "the tunnel node is disabled",
        )),
        TunAuthState::Expired => Err(AuthFailure::recorded(
            401,
            TunErrorKind::Expired,
            "the tunnel node's token has expired",
        )),
    }
}

/// Validate a tun's credential **and** record why it was refused.
///
/// Both transports call this, so the row says the same thing whichever
/// one the tun came in on — the answer the tun receives is the
/// [`AuthFailure`]'s status, unchanged by the recording.
pub(crate) async fn authenticate(
    app: &App,
    token: &str,
    tun_name: &str,
    transport: TransportKind,
) -> Result<(), AuthFailure> {
    match validate_token(app, token, tun_name).await {
        Ok(()) => Ok(()),
        Err(failure) => {
            if let Some(kind) = failure.kind {
                record_tun_error(app, tun_name, kind, &failure.message, transport).await;
            }
            Err(failure)
        }
    }
}

/// The smallest gap between two recorded errors for one tun name.
///
/// The tunnel port is usually public: a client that knows a tun's name
/// can retry with a wrong token as fast as it likes, and every attempt
/// would otherwise be a database write. A name that is already failing
/// keeps the error it has.
const ERROR_WRITE_INTERVAL: Duration = Duration::from_secs(10);

/// When the gateway last wrote an error for a tun name — derived data,
/// so it lives in the process and not in the database (issue #285).
static LAST_ERROR_WRITE: LazyLock<Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Record on the tun's row why a connection was refused (issue #285).
///
/// A side channel in every direction: a throttled write, a missing row
/// or a database that refuses the write only ever produces a log line —
/// the handshake and the request path never see it.
///
/// An attempt against a name with no row is **not** recorded: there is
/// nothing to show it on, and the row check is what keeps an unknown
/// name from costing a write (and the throttle map from growing with
/// names nobody configured).
///
/// A **successful** write is mirrored into the tun log (issue #293),
/// so the operator sees "why can't the tun connect?" in the live
/// stream and not only on the row. The mirror inherits the write's
/// throttle: a name that is already failing keeps the error it has,
/// and an attempt against an unknown name produces no row at all —
/// the tunnel port is public, and an unconfigured name must not be
/// able to fill the ring buffer.
pub(crate) async fn record_tun_error(
    app: &App,
    tun_name: &str,
    kind: TunErrorKind,
    message: &str,
    transport: TransportKind,
) {
    {
        let last = LAST_ERROR_WRITE.lock().expect("the error throttle");
        if let Some(at) = last.get(tun_name)
            && at.elapsed() < ERROR_WRITE_INTERVAL
        {
            debug!("tunnel: the error for {tun_name} is throttled");
            return;
        }
    }
    let name = tun_name.to_string();
    let message = message.to_string();
    let transport = transport.as_str();
    // The write consumes the reason; the mirror below needs the very
    // same text, so one copy is kept for it.
    let reason_for_the_log = message.clone();
    let written = app
        .with_db(move |conn| {
            if !pangolin_core::db::tun_exists(conn, &name)? {
                return Ok(false);
            }
            pangolin_core::db::set_tun_last_error(conn, &name, kind, &message, transport)
        })
        .await;
    match written {
        Ok(Ok(true)) => {
            LAST_ERROR_WRITE
                .lock()
                .expect("the error throttle")
                .insert(tun_name.to_string(), Instant::now());
            // The mirror: the same reason, in the live stream. The
            // text is the one that went to the row — the operator
            // reads one story in two places.
            app.push_tun_log(TunLogEntry {
                transport: Some(transport.to_string()),
                error_kind: Some(kind.as_str().to_string()),
                error: Some(reason_for_the_log),
                ..TunLogEntry::new(TunLogKind::Error, tun_name)
            });
        }
        Ok(Ok(false)) => {}
        Ok(Err(e)) => warn!("tunnel: could not record the error for {tun_name}: {e}"),
        Err(e) => warn!("tunnel: the error write for {tun_name} panicked: {e}"),
    }
}

/// Record that a tunnel node came online or went offline (issue #293).
///
/// The lifecycle belongs in the tun log: "the site is 502-ing" and
/// "the tun went offline" are the same question, and the answer has
/// to be on one timeline.
pub(crate) fn record_tun_event(app: &App, tun_name: &str, event: &str, transport: TransportKind) {
    app.push_tun_log(TunLogEntry {
        transport: Some(transport.as_str().to_string()),
        event: Some(event.to_string()),
        ..TunLogEntry::new(TunLogKind::Event, tun_name)
    });
}

/// Forget a tun's recorded error when it comes back.
///
/// The error describes the *current* failure, so a tun that connects
/// again has none — and a successful connection is also the only thing
/// that makes `online` true, so the two travel together (issue #285).
pub(crate) async fn mark_tun_online(app: &App, tun_name: &str) {
    // The write is serialised with the "offline" write of the same
    // node, so the two cannot land in the wrong order (see
    // `mark_tun_offline`).
    let _guard = ONLINE_WRITE.lock().await;
    let tun_name = tun_name.to_string();
    let _ = app
        .with_db(move |conn| {
            pangolin_core::db::clear_tun_last_error(conn, &tun_name)?;
            pangolin_core::db::set_tun_online(conn, &tun_name, true)
        })
        .await;
}

pub(crate) async fn mark_tun_offline(app: &App, tun_name: &str) {
    // A draining generation is handing its sessions to the incoming
    // one, which registers them again — writing "offline" here would
    // overwrite the incoming generation's "online" (issue #285).
    if crate::runtime::is_draining() {
        info!("tunnel: {tun_name} disconnected while draining — not marking it offline");
        return;
    }
    // The write is serialised with the "online" write of the same
    // node: a tun that reconnects while its last session ends would
    // otherwise see the two writes land in the wrong order, and the
    // row would say "offline" while the node carries traffic
    // (issue #291, R13).
    let _guard = ONLINE_WRITE.lock().await;
    // The node may have gained a session while this one was ending —
    // the registry is the truth about whether it is online, and the
    // row has to agree with it.
    if !app.tun_sessions.sessions(tun_name).is_empty() {
        debug!("tunnel: {tun_name} has a live session again — not marking it offline");
        return;
    }
    let tun_name = tun_name.to_string();
    let _ = app
        .with_db(move |conn| pangolin_core::db::set_tun_online(conn, &tun_name, false))
        .await;
}

/// The lock that serialises the `tun.online` writes.
///
/// The flag follows the node's live sessions, and a session that
/// registers while another one ends would otherwise write "online"
/// and "offline" in the wrong order — the row would say "offline"
/// while the node carries traffic (issue #291, R13).
static ONLINE_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Mark every tun offline — the state a generation starts from.
///
/// `tun.online` is only written when a session registers or ends, so a
/// gateway that was killed left its tuns "online" for good. Called
/// before any tunnel listener accepts (issue #285).
pub(crate) async fn mark_every_tun_offline(app: &App) {
    match app.with_db(pangolin_core::db::mark_all_tuns_offline).await {
        Ok(Ok(n)) if n > 0 => info!("tunnel: {n} tun(s) were left online by the previous run"),
        Ok(Ok(_)) => {}
        Ok(Err(e)) => warn!("tunnel: could not reset the tun online flags: {e}"),
        Err(e) => warn!("tunnel: the tun online reset panicked: {e}"),
    }
}

// ---- Main tunnel server ----

pub async fn start_tunnel_server(
    app: Arc<App>,
    addr: &str,
    shutdown: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    let addr: SocketAddr = addr
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid tunnel server address {addr:?}: {e}"))?;

    // The listener asks for `SO_REUSEPORT` (issue #233): the socket
    // is built and bound here rather than by tokio's `bind`, because
    // the option has to be set **before** the bind. See
    // `crate::reuseport`.
    let listener = crate::reuseport::bind_tcp(addr)
        .map_err(|e| anyhow::anyhow!("failed to bind tunnel server on {addr}: {e}"))?;

    info!("tunnel server listening on {}", addr);

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                info!("tunnel: shutdown requested, stopping accept loop");
                return Ok(());
            }
            accept = listener.accept() => {
                match accept {
                    Ok((tcp_stream, client_addr)) => {
                        let app = app.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_client(app, tcp_stream, client_addr).await {
                                warn!("client {} error: {}", client_addr, e);
                            }
                        });
                    }
                    Err(e) => {
                        error!("accept error: {}", e);
                    }
                }
            }
        }
    }
}

pub struct TunnelService {
    addr: String,
}

impl TunnelService {
    pub fn new(addr: impl Into<String>) -> Self {
        Self { addr: addr.into() }
    }
}

#[async_trait::async_trait]
impl crate::runtime::Service for TunnelService {
    fn name(&self) -> &'static str {
        "tunnel"
    }

    async fn run(&self, ctx: crate::runtime::ServiceContext) -> anyhow::Result<()> {
        start_tunnel_server(ctx.app, &self.addr, ctx.shutdown).await
    }
}

/// Handle a single tun client: WebSocket upgrade, auth, then the
/// session joins the registry on `App`.
async fn handle_client(
    app: Arc<App>,
    mut tcp_stream: tokio::net::TcpStream,
    client_addr: SocketAddr,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Read the WS upgrade request and validate it.
    let req = read_ws_upgrade_request(&mut tcp_stream).await?;
    let token = match bearer_token(req.authorization.as_deref()) {
        Some(t) => t,
        None => {
            write_http_error(&mut tcp_stream, 401, "Unauthorized").await?;
            return Ok(());
        }
    };
    info!(
        "tunnel handshake: target={} token.len={}",
        req.target,
        token.len()
    );
    // Pull the tun name from the path. The tun client
    // dials `ws://host/tunnel` (no name in the path any
    // more — name comes from the `Authorization: Bearer
    // …:name=<NAME>` scheme). For backwards compat with
    // the old "?name=" style we'll also accept a query
    // parameter if the path is `/tunnel?name=…`.
    let name_from_query = req
        .target
        .split('?')
        .nth(1)
        .and_then(|q| {
            q.split('&')
                .find_map(|p| p.strip_prefix("name=").map(|s| s.to_string()))
        })
        .unwrap_or_default();
    let tun_name = if !name_from_query.is_empty() {
        name_from_query
    } else {
        // New style: `Authorization: Bearer <token>` was the
        // old way. The new tun-side writes
        // `Authorization: Bearer <token>` only — the name
        // comes from a separate, internal query parameter
        // pre-set in the Authorization header? No, the spec
        // actually says name comes from the path or query
        // string. We added a `?name=` convention for the
        // tun-side write in `build_ws_upgrade_request`. For
        // now, treat any tun that does NOT supply `?name=`
        // as a hard reject (we can't authorise without a
        // name).
        write_http_error(&mut tcp_stream, 400, "Bad Request: missing name").await?;
        return Ok(());
    };

    if !req.target.starts_with("/tunnel") {
        debug!("tunnel: wrong path, closing");
        write_http_error(&mut tcp_stream, 404, "Not Found").await?;
        return Ok(());
    }

    // The protocol version rides in the upgrade request. A tun that
    // omits it predates issue #153 and speaks the frame protocol,
    // which this gateway no longer understands — refuse it here with
    // a message that names both versions instead of failing later
    // inside the protocol.
    let peer_version = req
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(TUNNEL_VERSION_HEADER))
        .and_then(|(_, v)| v.trim().parse::<u32>().ok());
    if let Err(msg) = check_protocol_version(peer_version) {
        warn!("tunnel {}: {}", tun_name, msg);
        record_tun_error(
            &app,
            &tun_name,
            TunErrorKind::ProtocolVersion,
            &msg,
            TransportKind::Tcp,
        )
        .await;
        write_http_error(&mut tcp_stream, 400, &msg).await?;
        return Ok(());
    }

    let sec_key = match req.sec_websocket_key.as_deref() {
        Some(k) => k.to_string(),
        None => {
            write_http_error(
                &mut tcp_stream,
                400,
                "Bad Request: missing Sec-WebSocket-Key",
            )
            .await?;
            return Ok(());
        }
    };

    match authenticate(&app, &token, &tun_name, TransportKind::Tcp).await {
        Ok(()) => {}
        Err(failure) => {
            warn!(
                "tunnel auth failed for {}: status {}",
                tun_name, failure.status
            );
            let reason = match failure.status {
                401 => "Unauthorized",
                403 => "Forbidden",
                _ => "Internal Server Error",
            };
            write_http_error(&mut tcp_stream, failure.status, reason).await?;
            return Ok(());
        }
    }

    // The diagnostics the tun reported. Both are optional, and both
    // are cleaned again on this side: the gateway does not trust what
    // a client says about itself, and the values end up in the
    // operator's page and in the log (issue #291, R9).
    let (client_pid, client_hostname) = client_metadata(
        header_value(&req.headers, TUNNEL_PID_HEADER).and_then(|v| v.trim().parse().ok()),
        header_value(&req.headers, TUNNEL_HOSTNAME_HEADER),
    );

    // The session joins the registry **before** the client is told
    // the upgrade succeeded: the gateway must never answer "you are
    // in" for a session it did not accept (issue #291, R8).
    //
    // The WebSocket/TCP transport can only be built once the upgrade
    // response was written, so the record is published into the
    // session right after (see `attach_tun_session` below).
    let session = TunSession::new(
        &tun_name,
        TransportKind::Tcp,
        client_addr,
        client_pid,
        client_hostname,
    );
    let registration = app.register_tun_session(session, None);

    // Now upgrade the connection to a WebSocket. We can't
    // use fastwebsockets' accept_hdr_async (callback is
    // sync; we already validated the token above so we
    // don't need a second auth step).
    //
    // From here on the session is registered, so every early return
    // has to take it out again: a session without a transport would
    // hold the node's Active slot and blackhole it — every request
    // through that node would fail until the process restarts
    // (issue #291).
    //
    // The write fails when the client is already gone. It is a
    // narrow window — a small write to a socket whose peer vanished
    // usually still succeeds — but the session must not outlive the
    // handshake either way.
    if let Err(e) = write_ws_accept_response(&mut tcp_stream, &sec_key).await {
        forget_session(&app, &tun_name, registration.id).await;
        return Err(e.into());
    }

    // Wrap the TCP stream as a WebSocket and hand it to a
    // YamuxTunnel. The TCP stream is the underlying byte
    // pipe; the WebSocket frames yamux's bytes into
    // permessage-deflate-compressed binary frames.
    let ws = WebSocket::after_handshake(tcp_stream, WsRole::Server);
    let tunnel = tunnel_over_websocket(ws, TunnelRole::Server);

    // The waiter for the bridge's end-of-session notification.
    //
    // It is **enabled** right away, before the first await: the
    // crate's end notification is a `notify_waiters()`, which stores
    // no permit — a signal that arrives before the waiter waits
    // would be lost, and the session would stay registered forever
    // (issue #291).
    let session_end = tunnel.session_end.clone();
    let session_ended = session_end.notified();
    tokio::pin!(session_ended);
    session_ended.as_mut().enable();

    // The closer the drain uses to shut this session down. The
    // bridge task owns the WebSocket, and aborting it drops the
    // socket — the tun sees the end of the connection and
    // reconnects.
    //
    // The abort skips the bridge task's own end notification (it is
    // the last statement of the task), so the closer has to wake the
    // waiter itself. `notify_one` stores a permit when nobody waits
    // yet, so the notification cannot be lost.
    let abort = tunnel.bridge_abort.clone();
    let session_end = tunnel.session_end.clone();
    let closer: SessionCloser = Box::new({
        let abort = abort.clone();
        let session_end = session_end.clone();
        move || {
            abort.abort();
            session_end.notify_one();
        }
    });

    let transport: Arc<dyn TunnelTransport> = Arc::new(tunnel);
    // The transport and the closer exist now: they are published
    // into the session the handshake registered a moment ago.
    //
    // A session that is closing — the drain took its closer out
    // while the handshake was running — gets neither: the drain has
    // already gone, and a closer published now would never be
    // called (issue #291, R12). The transport is closed right away
    // instead, so the tun reconnects to the incoming generation.
    if !app.attach_tun_session(registration.id, Some(transport), Some(closer)) {
        abort.abort();
        session_end.notify_one();
        forget_session(&app, &tun_name, registration.id).await;
        return Ok(());
    }

    mark_tun_online(&app, &tun_name).await;
    log_session_registered(&registration.session, registration.is_active);
    // The transport is named in the log so the operator can tell a
    // QUIC session from a fallback session that silently happened.
    info!(
        "tun {} connected over the WebSocket/TCP transport",
        tun_name
    );
    app.add_event(pangolin_core::EventType::TunConnected {
        name: tun_name.clone(),
    });
    record_tun_event(&app, &tun_name, "connected", TransportKind::Tcp);

    // Block on the bridge's end-of-session notification.
    // This future resolves when the WebSocket EOFs (the
    // tun dropped the connection). Until then, this
    // per-conn task stays alive and the registry entry
    // is reachable from the proxy hot path.
    session_ended.await;

    // The session ends.
    forget_session(&app, &tun_name, registration.id).await;
    Ok(())
}

/// The value of a header of the upgrade request, matched by name.
///
/// The name is matched case-insensitively: HTTP header names are
/// case-insensitive, and the tun writes the canonical spelling.
fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The diagnostics a tun reported about itself.
///
/// Both are optional: a host that cannot name itself still makes a
/// tunnel. The hostname is cleaned **again** here — only
/// `[A-Za-z0-9._-]` survives and the result is cut at 64 characters —
/// because the gateway does not trust what a client says about
/// itself and the value ends up in the operator's page (issue #291,
/// R9).
pub(crate) fn client_metadata(
    pid: Option<u32>,
    hostname: Option<&str>,
) -> (Option<u32>, Option<String>) {
    let hostname = hostname
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .and_then(pangolin_tun::sanitize_hostname);
    (pid, hostname)
}

/// Take a session out of the registry and report what it meant for
/// the node.
///
/// The removal is **by id**: a tun that reconnected (possibly on the
/// other transport) must not be unregistered by the old session's
/// cleanup, and a Standby takes over when the Active session is the
/// one that died (issue #291, R5, R6).
pub(crate) async fn forget_session(
    app: &Arc<App>,
    tun_name: &str,
    id: u64,
) -> Option<pangolin_core::Removal> {
    let removal = app.remove_tun_session(id)?;
    log_session_disconnected(&removal.session);
    if let Some(promoted) = removal.promoted.as_ref() {
        log_session_failover(&removal.session, promoted);
        log_session_selected(promoted);
    }
    if removal.node_offline {
        mark_tun_offline(app, tun_name).await;
        app.add_event(pangolin_core::EventType::TunDisconnected {
            name: tun_name.to_string(),
        });
        // The transport is the one the **session** carried, not the
        // one the caller happens to be on: `forget_session` is called
        // from both the WebSocket/TCP and the QUIC path.
        record_tun_event(app, tun_name, "disconnected", removal.session.transport);
    }
    Some(removal)
}

/// Check the tun's protocol version against the gateway's.
///
/// A tun that reports a different version speaks a different wire
/// format, so the upgrade is refused with a message that names both
/// versions. A tun that reports **no** version predates issue #153
/// and speaks the frame protocol — also refused.
fn check_protocol_version(peer_version: Option<u32>) -> Result<(), String> {
    match peer_version {
        Some(v) if v == TUNNEL_PROTOCOL_VERSION => Ok(()),
        Some(v) => Err(protocol_version_mismatch(TUNNEL_PROTOCOL_VERSION, v)),
        None => Err(format!(
            "{} (the tun sent no {} header)",
            protocol_version_mismatch(TUNNEL_PROTOCOL_VERSION, 0),
            TUNNEL_VERSION_HEADER
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tun that speaks the gateway's protocol version is accepted.
    #[test]
    fn a_matching_protocol_version_is_accepted() {
        assert!(check_protocol_version(Some(TUNNEL_PROTOCOL_VERSION)).is_ok());
    }

    /// A tun that speaks a different version is refused, and the
    /// refusal names **both** versions.
    #[test]
    fn a_mismatched_protocol_version_is_refused_with_both_versions() {
        let err = check_protocol_version(Some(TUNNEL_PROTOCOL_VERSION + 1)).unwrap_err();
        assert!(
            err.contains(&format!("v{}", TUNNEL_PROTOCOL_VERSION)),
            "{err}"
        );
        assert!(
            err.contains(&format!("v{}", TUNNEL_PROTOCOL_VERSION + 1)),
            "{err}"
        );
    }

    /// A tun that sends no version header predates issue #153 and
    /// speaks the frame protocol — it is refused too.
    #[test]
    fn a_missing_protocol_version_is_refused() {
        let err = check_protocol_version(None).unwrap_err();
        assert!(err.contains(TUNNEL_VERSION_HEADER), "{err}");
    }

    // ──────────────────────────────────────────────────────────────────
    // The tun row's last connection error (issue #285).
    //
    // Every test uses a **name of its own**: the throttle that keeps a
    // failing tun from being written on every attempt is process-wide
    // and keyed by name.
    // ──────────────────────────────────────────────────────────────────

    use pangolin_core::CertManager;
    use pangolin_core::config::Config;
    use pangolin_core::types::Tun;
    use pangolin_tun::{SessionOutcome, TransportSelector, TunSettings, TunnelClient};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The lock the tests that read or write the process-global drain
    /// flag take.
    ///
    /// The flag decides whether a tun that goes offline may be written
    /// as "offline" (issue #285), so a test that leaves it set would
    /// decide the outcome of every test that runs after it.
    fn drain_test_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        &LOCK
    }

    /// The QUIC transport registers its sessions the way the
    /// WebSocket/TCP transport does: the first session of a node is
    /// the Active one and a second session under the same name is a
    /// Standby (issue #291, R19).
    #[tokio::test]
    async fn a_second_quic_session_under_the_same_name_becomes_a_standby() {
        let (dir, app) = test_app().await;
        seed_tun(&app, "office-quic-two", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let service =
            quic::QuicService::new(addr.parse().expect("socket addr"), dir.path().join("certs"));
        let ctx = crate::runtime::ServiceContext::new(app.clone(), shutdown.clone());
        tokio::spawn(async move {
            let _ = crate::runtime::Service::run(&service, ctx).await;
        });
        wait_until_udp_bound(&addr).await;

        let first = tun_client(
            dir.path(),
            &addr,
            "office-quic-two",
            "the-right-token",
            false,
        );
        let first = tokio::spawn(async move { first.connect_once().await });
        let ids = wait_for_session_count(&app, "office-quic-two", 1).await;
        let first_id = ids[0];

        let second = tun_client(
            dir.path(),
            &addr,
            "office-quic-two",
            "the-right-token",
            false,
        );
        let second = tokio::spawn(async move { second.connect_once().await });
        let ids = wait_for_session_count(&app, "office-quic-two", 2).await;
        let second_id = ids
            .iter()
            .copied()
            .find(|id| *id != first_id)
            .expect("the second session has its own identity");

        let sessions = app.tun_sessions.sessions("office-quic-two");
        assert_eq!(sessions.len(), 2);
        assert_eq!(
            sessions[0].id, first_id,
            "the first session is the active one"
        );
        assert_eq!(sessions[1].id, second_id);
        assert_eq!(sessions[0].transport, TransportKind::Quic);
        assert_eq!(
            app.tun_sessions
                .active_session("office-quic-two")
                .map(|s| s.id),
            Some(first_id)
        );
        // The second session is not a failure.
        assert_eq!(
            read_tun(&app, "office-quic-two").await.last_error_kind,
            None
        );

        first.abort();
        second.abort();
        shutdown.cancel();
    }

    /// A gateway behind a throwaway database.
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

    /// An enabled tun row that authenticates with `token`.
    async fn seed_tun(app: &App, name: &str, token: &str) {
        let tun = Tun {
            name: name.into(),
            token: Some(token.into()),
            token_hash: None,
            enabled: true,
            online: false,
            registered_at: None,
            last_seen_at: None,
            expires_at: None,
            last_error: None,
            last_error_kind: None,
            last_error_at: None,
            last_error_transport: None,
        };
        app.with_db_res(move |db| pangolin_core::db::upsert_tun(db, &tun))
            .await
            .expect("seed the tun");
    }

    /// The row as the database holds it now.
    async fn read_tun(app: &App, name: &str) -> Tun {
        let key = name.to_string();
        app.with_db(move |db| pangolin_core::db::get_tun(db, &key))
            .await
            .expect("the read did not panic")
            .expect("the read succeeded")
            .expect("the row exists")
    }

    /// A port nothing listens on yet.
    fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("local addr").port()
    }

    /// Wait until `addr` is taken — the tunnel listener bound it.
    ///
    /// A plain bind fails with `AddrInUse` once the listener holds the
    /// port, so this probes readiness without opening a connection the
    /// gateway would then sit waiting on.
    async fn wait_until_tcp_bound(addr: &str) {
        for _ in 0..200 {
            if std::net::TcpListener::bind(addr).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the tunnel listener never bound {addr}");
    }

    /// The same wait for the QUIC endpoint's UDP socket.
    async fn wait_until_udp_bound(addr: &str) {
        for _ in 0..200 {
            if std::net::UdpSocket::bind(addr).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the QUIC endpoint never bound {addr}");
    }

    /// The published tun client, pointed at a local gateway.
    fn tun_client(
        dir: &std::path::Path,
        addr: &str,
        name: &str,
        token: &str,
        tcp: bool,
    ) -> TunnelClient {
        TunnelClient::new(TunSettings {
            server: addr.to_string(),
            token: token.to_string(),
            name: name.to_string(),
            transport: if tcp {
                TransportSelector::Tcp
            } else {
                TransportSelector::Quic
            },
            pin_path: dir.join(format!("{name}.pins")),
            quic_failure_path: dir.join(format!("{name}.quic-fail")),
        })
    }

    /// A tun whose token does not match the row is refused with 401, and
    /// the row says so — over the WebSocket/TCP transport (issue #285, R6).
    #[tokio::test]
    async fn tun_auth_failure_records_the_reason_on_the_row() {
        let (dir, app) = test_app().await;
        seed_tun(&app, "office-tcp", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = app.clone();
        let listen = addr.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _ = start_tunnel_server(server, &listen, stop).await;
        });
        wait_until_tcp_bound(&addr).await;

        let outcome = tun_client(dir.path(), &addr, "office-tcp", "the-wrong-token", true)
            .connect_once()
            .await;
        assert!(
            matches!(
                outcome,
                SessionOutcome::NotConnected {
                    transport: Some(TransportKind::Tcp),
                    ..
                }
            ),
            "{outcome:?}"
        );

        let row = read_tun(&app, "office-tcp").await;
        assert_eq!(row.last_error_kind.as_deref(), Some("token_mismatch"));
        assert_eq!(row.last_error_transport.as_deref(), Some("tcp"));
        assert!(!row.online);
        shutdown.cancel();
    }

    /// The same refusal over QUIC records `quic` — the transport is part
    /// of the clue (issue #285, R6).
    #[tokio::test]
    async fn tun_auth_failure_records_the_reason_on_the_row_over_quic() {
        let (dir, app) = test_app().await;
        seed_tun(&app, "office-quic", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let service =
            quic::QuicService::new(addr.parse().expect("socket addr"), dir.path().join("certs"));
        let ctx = crate::runtime::ServiceContext::new(app.clone(), shutdown.clone());
        tokio::spawn(async move {
            let _ = crate::runtime::Service::run(&service, ctx).await;
        });
        wait_until_udp_bound(&addr).await;

        let outcome = tun_client(dir.path(), &addr, "office-quic", "the-wrong-token", false)
            .connect_once()
            .await;
        assert!(
            matches!(
                outcome,
                SessionOutcome::NotConnected {
                    transport: Some(TransportKind::Quic),
                    ..
                }
            ),
            "{outcome:?}"
        );

        let row = read_tun(&app, "office-quic").await;
        assert_eq!(row.last_error_kind.as_deref(), Some("token_mismatch"));
        assert_eq!(row.last_error_transport.as_deref(), Some("quic"));
        shutdown.cancel();
    }

    /// A tun that speaks another protocol version is refused before the
    /// token is even looked at, and the row says why (issue #285, R4).
    #[tokio::test]
    async fn a_protocol_mismatch_is_recorded_on_the_row() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-version", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = app.clone();
        let listen = addr.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _ = start_tunnel_server(server, &listen, stop).await;
        });
        wait_until_tcp_bound(&addr).await;

        // A raw upgrade request: the published client's version is
        // compiled in, so only a hand-written one can mismatch.
        let mut stream = tokio::net::TcpStream::connect(&addr)
            .await
            .expect("connect");
        let request = format!(
            "GET /tunnel?name=office-version HTTP/1.1\r\nHost: {addr}\r\n\
             Authorization: Bearer the-right-token\r\n\
             {TUNNEL_VERSION_HEADER}: {}\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Connection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
            TUNNEL_PROTOCOL_VERSION + 1
        );
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");

        // The write happens on the connection's task, so wait for it.
        let mut row = read_tun(&app, "office-version").await;
        for _ in 0..200 {
            if row.last_error_kind.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            row = read_tun(&app, "office-version").await;
        }
        assert_eq!(row.last_error_kind.as_deref(), Some("protocol_version"));
        assert_eq!(row.last_error_transport.as_deref(), Some("tcp"));
        shutdown.cancel();
    }

    /// A raw tunnel client that owns its socket.
    ///
    /// The published tun client keeps a background task alive when
    /// the caller drops it, so a test that has to **end** a session
    /// cannot use it: this client owns the socket, and dropping it
    /// closes the connection — which is what the gateway sees when a
    /// tun disconnects.
    struct RawTunnelClient {
        /// The socket. It is never read — it is **held**: dropping
        /// the client is what ends the session.
        #[allow(dead_code)]
        stream: tokio::net::TcpStream,
    }

    impl RawTunnelClient {
        /// Connect and complete the upgrade handshake.
        ///
        /// The client reports the diagnostics the tun reports — its
        /// process id and its host name — so the gateway has
        /// something to record.
        async fn connect(
            addr: &str,
            name: &str,
            token: &str,
            pid: Option<u32>,
            hostname: Option<&str>,
        ) -> Self {
            let mut stream = tokio::net::TcpStream::connect(addr)
                .await
                .expect("connect to the tunnel listener");
            let mut request = format!(
                "GET /tunnel?name={name} HTTP/1.1\r\nHost: {addr}\r\n\
                 Authorization: Bearer {token}\r\n\
                 {TUNNEL_VERSION_HEADER}: {TUNNEL_PROTOCOL_VERSION}\r\n"
            );
            if let Some(pid) = pid {
                request.push_str(&format!("{TUNNEL_PID_HEADER}: {pid}\r\n"));
            }
            if let Some(hostname) = hostname {
                request.push_str(&format!("{TUNNEL_HOSTNAME_HEADER}: {hostname}\r\n"));
            }
            request.push_str(
                "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Connection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
            );
            stream
                .write_all(request.as_bytes())
                .await
                .expect("write the upgrade request");

            // The gateway answers with the 101 and then starts
            // speaking the WebSocket frame protocol; the handshake is
            // over at the end of the response head.
            let mut head = Vec::new();
            loop {
                let mut chunk = [0u8; 512];
                let n = stream.read(&mut chunk).await.expect("read the answer");
                if n == 0 {
                    break;
                }
                head.extend_from_slice(&chunk[..n]);
                if head.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&head);
            assert!(head.starts_with("HTTP/1.1 101"), "{head}");
            Self { stream }
        }
    }

    /// Send an upgrade request and then reset the connection.
    ///
    /// A reset (rather than a close) makes the gateway's write of the
    /// upgrade response fail — the path a client that vanishes
    /// mid-handshake takes.
    async fn reset_after_upgrade_request(addr: &str, name: &str, token: &str) {
        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect to the tunnel listener");
        let request = format!(
            "GET /tunnel?name={name} HTTP/1.1\r\nHost: {addr}\r\n\
             Authorization: Bearer {token}\r\n\
             {TUNNEL_VERSION_HEADER}: {TUNNEL_PROTOCOL_VERSION}\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Connection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write the request");
        // `SO_LINGER` with a zero timeout turns the close into a
        // reset.
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        let rc = unsafe {
            libc::setsockopt(
                std::os::fd::AsRawFd::as_raw_fd(&stream),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&linger as *const libc::linger).cast(),
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "SO_LINGER");
        drop(stream);
    }

    /// Wait until the node holds exactly `count` sessions.
    ///
    /// The registry is process-local and the handshake is
    /// asynchronous, so the test waits for the state it expects
    /// instead of assuming it. The count is **exact**: a test that
    /// waits for one session left has to see the count fall to one,
    /// not merely stay at two.
    async fn wait_for_session_count(app: &App, name: &str, count: usize) -> Vec<u64> {
        for _ in 0..500 {
            let sessions = app.tun_sessions.sessions(name);
            if sessions.len() == count {
                return sessions.into_iter().map(|session| session.id).collect();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "the tunnel node {name} never held {count} session(s) — it holds {}",
            app.tun_sessions.sessions(name).len()
        );
    }

    /// Wait until the row's `online` flag reaches `expected`.
    ///
    /// The registry and the row are written in that order: a session
    /// joins the registry **before** the client is told the upgrade
    /// succeeded (issue #291, R8), and the row follows a moment
    /// later. A test that reads the row as soon as the registry shows
    /// the session would read the older value — and fail on a busy
    /// machine, where the write lands after the read.
    async fn wait_for_tun_online(app: &App, name: &str, expected: bool) {
        for _ in 0..500 {
            if read_tun(app, name).await.online == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "the tunnel node {name} never became {} — the row says online: {}",
            if expected { "online" } else { "offline" },
            read_tun(app, name).await.online
        );
    }

    /// A second session under a name that is already registered is
    /// **not** refused any more: the node holds both, the first one
    /// stays the Active session and the second one is a Standby
    /// (issue #291, R2, R4).
    #[tokio::test]
    async fn a_second_session_under_the_same_name_becomes_a_standby() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-dup", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = app.clone();
        let listen = addr.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _ = start_tunnel_server(server, &listen, stop).await;
        });
        wait_until_tcp_bound(&addr).await;

        let first =
            RawTunnelClient::connect(&addr, "office-dup", "the-right-token", None, None).await;
        let ids = wait_for_session_count(&app, "office-dup", 1).await;
        let first_id = ids[0];

        // The second connection under the same name is a Standby — the
        // gateway does not refuse it any more.
        let second =
            RawTunnelClient::connect(&addr, "office-dup", "the-right-token", None, None).await;
        let ids = wait_for_session_count(&app, "office-dup", 2).await;
        let second_id = ids
            .iter()
            .copied()
            .find(|id| *id != first_id)
            .expect("the second session has its own identity");

        let sessions = app.tun_sessions.sessions("office-dup");
        assert_eq!(sessions.len(), 2);
        // The Active session is the first one: a session that arrives
        // late does not take the traffic away (issue #291, R4).
        assert_eq!(sessions[0].id, first_id);
        assert_eq!(sessions[1].id, second_id);
        assert_eq!(
            app.tun_sessions.active_session("office-dup").map(|s| s.id),
            Some(first_id)
        );

        // The second session is not a failure: the row carries no
        // error and the node is online (issue #291, R2).
        wait_for_tun_online(&app, "office-dup", true).await;
        let row = read_tun(&app, "office-dup").await;
        assert_eq!(row.last_error_kind, None);
        assert!(row.online);
        drop(first);
        drop(second);
        shutdown.cancel();
    }

    /// Closing a WebSocket session takes it out of the registry.
    ///
    /// The closer aborts the tunnel's bridge task, and the abort
    /// skips the end-of-session notification that task would have
    /// fired itself — so the closer has to wake the waiter. Without
    /// that, the session stayed registered forever: the operator's
    /// "disconnect" left a session that could no longer carry
    /// traffic, and the node was blackholed (issue #291).
    #[tokio::test]
    async fn closing_a_websocket_session_takes_it_out_of_the_registry() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-close", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = app.clone();
        let listen = addr.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _ = start_tunnel_server(server, &listen, stop).await;
        });
        wait_until_tcp_bound(&addr).await;

        let client =
            RawTunnelClient::connect(&addr, "office-close", "the-right-token", None, None).await;
        let ids = wait_for_session_count(&app, "office-close", 1).await;
        let id = ids[0];

        // The operator disconnects the session.
        let closer = app
            .tun_sessions
            .take_closer(id)
            .expect("the closer is there");
        closer();

        // The session leaves the registry — the node is free again.
        wait_for_session_count(&app, "office-close", 0).await;
        assert!(app.tun_sessions.active_session("office-close").is_none());

        drop(client);
        shutdown.cancel();
    }

    /// A client that vanishes mid-handshake leaves no session behind
    /// (issue #291).
    ///
    /// The session is registered **before** the upgrade response is
    /// written, so the handshake has to take it out again when it
    /// does not get that far — a session with no transport and no
    /// closer would hold the node's Active slot and blackhole it
    /// until the process restarts.
    #[tokio::test]
    async fn a_client_that_vanishes_mid_handshake_leaves_no_session_behind() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-reset", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = app.clone();
        let listen = addr.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _ = start_tunnel_server(server, &listen, stop).await;
        });
        wait_until_tcp_bound(&addr).await;

        // The client sends the upgrade request and then resets the
        // connection: the gateway's write of the upgrade response
        // fails, which is the path this test needs.
        reset_after_upgrade_request(&addr, "office-reset", "the-right-token").await;

        // No session is left behind.
        wait_for_session_count(&app, "office-reset", 0).await;
        assert!(app.tun_sessions.active_session("office-reset").is_none());

        shutdown.cancel();
    }

    /// The Active session dies: a Standby takes over and the node
    /// stays online (issue #291, R5, R13).
    #[tokio::test]
    async fn the_active_session_fails_over_to_the_standby() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-failover", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = app.clone();
        let listen = addr.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _ = start_tunnel_server(server, &listen, stop).await;
        });
        wait_until_tcp_bound(&addr).await;

        let first =
            RawTunnelClient::connect(&addr, "office-failover", "the-right-token", None, None).await;
        let ids = wait_for_session_count(&app, "office-failover", 1).await;
        let first_id = ids[0];

        let second =
            RawTunnelClient::connect(&addr, "office-failover", "the-right-token", None, None).await;
        let ids = wait_for_session_count(&app, "office-failover", 2).await;
        let second_id = ids
            .iter()
            .copied()
            .find(|id| *id != first_id)
            .expect("the second session has its own identity");

        // The Active session dies: the socket is closed.
        drop(first);
        let ids = wait_for_session_count(&app, "office-failover", 1).await;
        assert_eq!(ids, vec![second_id], "the standby is left");

        // The standby took over, and the node is still online: it
        // holds a live session (issue #291, R5, R13).
        assert_eq!(
            app.tun_sessions
                .active_session("office-failover")
                .map(|s| s.id),
            Some(second_id),
            "the standby took over"
        );
        wait_for_tun_online(&app, "office-failover", true).await;
        assert!(read_tun(&app, "office-failover").await.online);

        // The late cleanup of the dead session must not take the
        // takeover back (issue #291, R6): the node keeps its session
        // and stays online.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(app.tun_sessions.sessions("office-failover").len(), 1);
        assert_eq!(
            app.tun_sessions
                .active_session("office-failover")
                .map(|s| s.id),
            Some(second_id)
        );
        assert!(read_tun(&app, "office-failover").await.online);

        drop(second);
        shutdown.cancel();
    }

    /// The last session of a node ends: the node is offline
    /// (issue #291, R13).
    ///
    /// The drain flag is process-global, so the test takes the lock
    /// the other tests that read it take — and clears the flag, so a
    /// test that ran before it cannot decide the outcome.
    #[tokio::test]
    async fn the_last_session_ending_takes_the_node_offline() {
        let _guard = drain_test_lock().lock().await;
        crate::runtime::set_draining(false);
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-last", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = app.clone();
        let listen = addr.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _ = start_tunnel_server(server, &listen, stop).await;
        });
        wait_until_tcp_bound(&addr).await;

        let only =
            RawTunnelClient::connect(&addr, "office-last", "the-right-token", None, None).await;
        wait_for_session_count(&app, "office-last", 1).await;
        wait_for_tun_online(&app, "office-last", true).await;
        assert!(read_tun(&app, "office-last").await.online);

        drop(only);
        wait_for_tun_online(&app, "office-last", false).await;
        let row = read_tun(&app, "office-last").await;
        assert!(
            !row.online,
            "the node is offline once its last session ended"
        );
        assert!(app.tun_sessions.sessions("office-last").is_empty());
        shutdown.cancel();
    }

    /// The gateway records the diagnostics the tun reported — its
    /// process id and its host name — and the address it saw the
    /// session come from (issue #291, R9, R10).
    #[tokio::test]
    async fn the_session_records_the_diagnostics_the_tun_reported() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-meta", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = app.clone();
        let listen = addr.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _ = start_tunnel_server(server, &listen, stop).await;
        });
        wait_until_tcp_bound(&addr).await;

        let client = RawTunnelClient::connect(
            &addr,
            "office-meta",
            "the-right-token",
            Some(4242),
            Some("office.example.com"),
        )
        .await;
        wait_for_session_count(&app, "office-meta", 1).await;

        let session = app
            .tun_sessions
            .sessions("office-meta")
            .into_iter()
            .next()
            .expect("the session is registered");
        assert_eq!(session.client_pid, Some(4242));
        assert_eq!(
            session.client_hostname.as_deref(),
            Some("office.example.com")
        );
        // The remote address is the one the gateway accepted — the
        // client is on the loopback interface.
        assert!(session.remote.ip().is_loopback(), "{:?}", session.remote);

        drop(client);
        shutdown.cancel();
    }

    /// A host name the tun reported is cleaned by the gateway: only
    /// `[A-Za-z0-9._-]` survives, and the result is cut at 64
    /// characters (issue #291, R9).
    #[tokio::test]
    async fn a_reported_host_name_is_cleaned_by_the_gateway() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-dirty", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = app.clone();
        let listen = addr.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _ = start_tunnel_server(server, &listen, stop).await;
        });
        wait_until_tcp_bound(&addr).await;

        let long = "a".repeat(200);
        let client = RawTunnelClient::connect(
            &addr,
            "office-dirty",
            "the-right-token",
            None,
            Some(&format!("bad/host name {}", long)),
        )
        .await;
        wait_for_session_count(&app, "office-dirty", 1).await;

        let session = app
            .tun_sessions
            .sessions("office-dirty")
            .into_iter()
            .next()
            .expect("the session is registered");
        let hostname = session
            .client_hostname
            .as_deref()
            .expect("the host name survived the cleaning");
        assert!(hostname.len() <= 64, "{hostname}");
        assert!(
            hostname
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
            "{hostname}"
        );
        assert!(hostname.starts_with("badhostname"), "{hostname}");

        drop(client);
        shutdown.cancel();
    }

    /// A connection the gateway refuses never carries a success
    /// answer: the client sees an HTTP error, never the `101` that
    /// says "the tunnel is up" (issue #291, R8).
    #[tokio::test]
    async fn a_refused_connection_never_answers_with_a_success() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-refused", "the-right-token").await;
        let addr = format!("127.0.0.1:{}", free_port());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let server = app.clone();
        let listen = addr.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _ = start_tunnel_server(server, &listen, stop).await;
        });
        wait_until_tcp_bound(&addr).await;

        // The token does not match: the gateway refuses the session.
        let mut stream = tokio::net::TcpStream::connect(&addr)
            .await
            .expect("connect");
        let request = format!(
            "GET /tunnel?name=office-refused HTTP/1.1\r\nHost: {addr}\r\n\
             Authorization: Bearer the-wrong-token\r\n\
             {TUNNEL_VERSION_HEADER}: {TUNNEL_PROTOCOL_VERSION}\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Connection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 401"), "{answer}");
        assert!(
            !answer.contains("101 Switching Protocols"),
            "a refused connection must not carry the success answer: {answer}"
        );
        // And no session was registered for it.
        assert!(app.tun_sessions.sessions("office-refused").is_empty());

        shutdown.cancel();
    }

    /// An expired token is a different operator problem from a wrong
    /// one, and the row says which (issue #285, R4 and R5).
    #[tokio::test]
    async fn an_expired_token_records_expired() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-expired", "the-right-token").await;
        app.with_db_res(|db| {
            db.execute(
                "UPDATE tun SET expires_at = '2000-01-01T00:00:00+00:00' WHERE name = 'office-expired'",
                [],
            )
        })
        .await
        .expect("expire the token");

        let failure = authenticate(
            &app,
            "the-right-token",
            "office-expired",
            TransportKind::Quic,
        )
        .await
        .expect_err("an expired token is refused");
        assert_eq!(
            failure.status, 401,
            "the tun is told what it was told before"
        );

        let row = read_tun(&app, "office-expired").await;
        assert_eq!(row.last_error_kind.as_deref(), Some("expired"));
    }

    /// A disabled tun is refused with 403 and the row says `disabled`
    /// (issue #285, R4 and R5).
    #[tokio::test]
    async fn a_disabled_tun_records_disabled() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-disabled", "the-right-token").await;
        app.with_db_res(|db| {
            db.execute(
                "UPDATE tun SET enabled = 0 WHERE name = 'office-disabled'",
                [],
            )
        })
        .await
        .expect("disable the tun");

        let failure = authenticate(
            &app,
            "the-right-token",
            "office-disabled",
            TransportKind::Tcp,
        )
        .await
        .expect_err("a disabled tun is refused");
        assert_eq!(failure.status, 403);

        let row = read_tun(&app, "office-disabled").await;
        assert_eq!(row.last_error_kind.as_deref(), Some("disabled"));
    }

    /// A name the table does not hold is refused and nothing is written
    /// — no row appears, and no recorded error is touched (issue #285, R6).
    #[tokio::test]
    async fn an_unknown_name_records_nothing() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-known", "the-right-token").await;

        let failure = authenticate(&app, "anything", "ghost", TransportKind::Tcp)
            .await
            .expect_err("an unknown name is refused");
        assert_eq!(failure.status, 401);
        assert!(failure.kind.is_none(), "there is no row to attribute it to");

        let tuns = app
            .with_db(pangolin_core::db::list_tuns)
            .await
            .expect("the read did not panic")
            .expect("the read succeeded");
        assert_eq!(tuns.len(), 1);
        assert_eq!(tuns[0].name, "office-known");
        assert_eq!(tuns[0].last_error, None);
    }

    /// The recorded text never carries the token or its sha256 — neither
    /// on the row nor in the dashboard's view (issue #285, R7).
    #[tokio::test]
    async fn last_error_never_contains_the_token() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-leak", "the-right-token").await;
        let presented = "s3cr3t-presented-token";

        let failure = authenticate(&app, presented, "office-leak", TransportKind::Quic)
            .await
            .expect_err("the token does not match");
        assert_eq!(failure.status, 401);

        let row = read_tun(&app, "office-leak").await;
        let text = row.last_error.clone().expect("the reason is recorded");
        for secret in [
            presented.to_string(),
            pangolin_core::db::sha256_hex(presented),
            pangolin_core::db::sha256_hex("the-right-token"),
        ] {
            assert!(!text.contains(&secret), "{text}");
            let view = serde_json::to_string(&api::dto::views::TunView::of(&row)).expect("json");
            assert!(!view.contains(&secret), "{view}");
        }
    }

    /// A tun that comes back forgets the error it had, and is online
    /// (issue #285, R9).
    #[tokio::test]
    async fn tun_success_clears_the_last_error() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-back", "the-right-token").await;
        record_tun_error(
            &app,
            "office-back",
            TunErrorKind::TokenMismatch,
            "the tunnel node presented a token that does not match the stored one",
            TransportKind::Quic,
        )
        .await;
        assert!(read_tun(&app, "office-back").await.last_error.is_some());

        authenticate(&app, "the-right-token", "office-back", TransportKind::Quic)
            .await
            .expect("the tun authenticates");
        mark_tun_online(&app, "office-back").await;

        let row = read_tun(&app, "office-back").await;
        assert_eq!(row.last_error, None);
        assert_eq!(row.last_error_kind, None);
        assert_eq!(row.last_error_at, None);
        assert_eq!(row.last_error_transport, None);
        assert!(row.online);
    }

    /// A name that fails again within ten seconds keeps the error it has
    /// — the tunnel port is public, and every attempt must not be a
    /// write (issue #285, R8).
    #[tokio::test]
    async fn tun_error_write_is_throttled_per_name() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-throttled", "the-right-token").await;
        seed_tun(&app, "office-other", "the-right-token").await;

        record_tun_error(
            &app,
            "office-throttled",
            TunErrorKind::TokenMismatch,
            "the first reason",
            TransportKind::Tcp,
        )
        .await;
        let first = read_tun(&app, "office-throttled").await;

        record_tun_error(
            &app,
            "office-throttled",
            TunErrorKind::Expired,
            "the second reason",
            TransportKind::Quic,
        )
        .await;
        let second = read_tun(&app, "office-throttled").await;

        assert_eq!(second.last_error, first.last_error);
        assert_eq!(second.last_error_kind, first.last_error_kind);
        assert_eq!(second.last_error_at, first.last_error_at);
        assert_eq!(second.last_error_transport, first.last_error_transport);

        // Another name is not throttled by the first one's failure.
        record_tun_error(
            &app,
            "office-other",
            TunErrorKind::Expired,
            "the second reason",
            TransportKind::Quic,
        )
        .await;
        assert_eq!(
            read_tun(&app, "office-other")
                .await
                .last_error_kind
                .as_deref(),
            Some("expired")
        );
    }

    /// A generation that starts owns no session, so no tun is left
    /// "online" by the run before it (issue #285, R10).
    #[tokio::test]
    async fn generation_start_marks_every_tun_offline() {
        let (_dir, app) = test_app().await;
        for name in ["office-a", "office-b"] {
            seed_tun(&app, name, "the-right-token").await;
            let key = name.to_string();
            app.with_db_res(move |db| pangolin_core::db::set_tun_online(db, &key, true))
                .await
                .expect("mark online");
        }

        mark_every_tun_offline(&app).await;

        for name in ["office-a", "office-b"] {
            assert!(!read_tun(&app, name).await.online, "{name} is still online");
        }
    }

    /// A draining generation hands its sessions to the incoming one, so
    /// it must not write "offline" over the incoming generation's
    /// "online" (issue #285, R11).
    ///
    /// The drain flag is process-global, so the test takes the lock
    /// the other tests that read it take: without it, this test would
    /// decide the outcome of every test that runs after it.
    #[tokio::test]
    async fn draining_generation_does_not_mark_a_tun_offline() {
        let _guard = drain_test_lock().lock().await;
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-draining", "the-right-token").await;
        app.with_db_res(|db| pangolin_core::db::set_tun_online(db, "office-draining", true))
            .await
            .expect("mark online");

        crate::runtime::mark_draining();
        mark_tun_offline(&app, "office-draining").await;

        assert!(read_tun(&app, "office-draining").await.online);
        crate::runtime::set_draining(false);
    }

    // ── The tun log's mirror of the handshake failures (issue #293) ────

    /// A refused handshake that reached the `tun` row is mirrored into
    /// the live stream, with the reason the row carries.
    ///
    /// The mirror is what lets the operator see "why can't the tun
    /// connect?" in the browser and not only on the row.
    #[tokio::test]
    async fn a_recorded_handshake_failure_is_mirrored_into_the_tun_log() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-mirror", "the-right-token").await;

        record_tun_error(
            &app,
            "office-mirror",
            TunErrorKind::TokenMismatch,
            "the tunnel node presented a token that does not match the stored one",
            TransportKind::Quic,
        )
        .await;

        let rows = app.recent_tun_log();
        assert_eq!(rows.len(), 1, "the failure must leave one row");
        let row = &rows[0];
        assert_eq!(row.kind, TunLogKind::Error);
        assert_eq!(row.tun, "office-mirror");
        assert_eq!(row.error_kind.as_deref(), Some("token_mismatch"));
        assert_eq!(row.transport.as_deref(), Some("quic"));
        assert_eq!(
            row.error.as_deref(),
            Some("the tunnel node presented a token that does not match the stored one"),
            "the mirror carries the reason the row carries"
        );
        assert!(
            row.method.is_none() && row.path.is_none() && row.status.is_none(),
            "a handshake failure has no request behind it"
        );
    }

    /// The mirror inherits the write's throttle: a name that is
    /// already failing keeps the error it has, so the second attempt
    /// inside the window leaves no second row.
    #[tokio::test]
    async fn a_throttled_handshake_failure_leaves_no_second_row() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-throttled", "the-right-token").await;

        for _ in 0..2 {
            record_tun_error(
                &app,
                "office-throttled",
                TunErrorKind::Expired,
                "the tunnel node's token has expired",
                TransportKind::Tcp,
            )
            .await;
        }

        let rows = app.recent_tun_log();
        assert_eq!(
            rows.len(),
            1,
            "the second attempt is throttled, so it leaves no row: {rows:?}"
        );
    }

    /// An attempt against a name with **no row** leaves no row in the
    /// tun log either: the tunnel port is public, and an unconfigured
    /// name must not be able to fill the ring buffer.
    #[tokio::test]
    async fn an_unknown_tun_name_leaves_no_tun_log_row() {
        let (_dir, app) = test_app().await;

        record_tun_error(
            &app,
            "ghost",
            TunErrorKind::TokenMismatch,
            "the tunnel node presented a token that does not match the stored one",
            TransportKind::Tcp,
        )
        .await;

        assert!(
            app.recent_tun_log().is_empty(),
            "an unknown name must not produce a row"
        );
    }

    /// The tunnel's lifecycle is on the same timeline as its traffic.
    #[tokio::test]
    async fn a_tun_event_is_recorded_with_its_transport() {
        let (_dir, app) = test_app().await;

        record_tun_event(&app, "office-event", "connected", TransportKind::Quic);

        let rows = app.recent_tun_log();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.kind, TunLogKind::Event);
        assert_eq!(row.tun, "office-event");
        assert_eq!(row.event.as_deref(), Some("connected"));
        assert_eq!(row.transport.as_deref(), Some("quic"));
        assert!(row.method.is_none() && row.error_kind.is_none());
    }
}
