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
    // Nagle is off on the gateway's end of the tunnel's own connection
    // too (issue #347): the tun writes the upgrade request and the
    // tunnel's bytes afterwards, and the second write would otherwise
    // wait for the first one's acknowledgement.
    //
    // The tun's end still has Nagle on: the `tun` crate turns the
    // option off on the tun's connection to the **backend**, not on
    // the tunnel connection to the gateway. So this only covers the
    // gateway's half of the connection.
    if let Err(e) = tcp_stream.set_nodelay(true) {
        warn!("tunnel: could not turn Nagle off on {client_addr}: {e}");
    }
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

    // Now upgrade the connection to a WebSocket. The 101 response is
    // written by hand: the token was validated above, so there is no
    // second authentication step, and the crate takes the socket that
    // is already past the handshake rather than the request.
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

    // Hand the TCP stream to the crate: it builds the WebSocket and
    // the yamux session on top of it (issue #339). The gateway owns
    // the handshake and the authentication; the crate owns the
    // transport above them.
    let tunnel = tunnel_over_websocket(tcp_stream, TunnelRole::Server);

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
mod tests;
