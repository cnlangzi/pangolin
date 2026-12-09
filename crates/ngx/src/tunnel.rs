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
//!    lookup) and the protocol version in the
//!    `X-Pangolin-Tunnel-Version` header.
//! 3. ngx validates the bearer via the `tun` table and the protocol
//!    version. On success: send `101 Switching Protocols`. On failure:
//!    send a real HTTP 400/401/403/500 and close.
//! 4. Once the WS is up, a yamux server session is layered on top.
//!    Each request from ngx's proxy path opens one yamux stream
//!    carrying the `CONNECT` instruction and then raw bytes.
//! 5. The session is registered in `App::tun_sessions` keyed by
//!    `tun_name`. When a tun disconnects, the entry is removed.

pub mod connector;
pub mod quic;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use fastwebsockets::{Role as WsRole, WebSocket};
use log::{debug, error, info, warn};

use pangolin_core::db::TunAuthState;
use pangolin_core::types::TunErrorKind;
use pangolin_core::{TunLogEntry, TunLogKind};
use pangolin_tun::{
    TUNNEL_PROTOCOL_VERSION, TUNNEL_VERSION_HEADER, TransportKind, TunnelRole, TunnelTransport,
    bearer_token, protocol_version_mismatch, read_ws_upgrade_request, tunnel_over_websocket,
    write_http_error, write_ws_accept_response,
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

/// How a live tunnel session is closed when the generation drains.
///
/// The transport trait has no `close`, and the two transports close
/// differently: a QUIC session needs a CONNECTION_CLOSE frame, a
/// WebSocket session needs its bridge task aborted. The gateway
/// therefore registers a closer per session and calls it when the
/// generation drains.
pub(crate) type SessionCloser = Box<dyn Fn() + Send + Sync>;

/// The live tunnel sessions, with the closer that shuts one down.
///
/// The key is the tun's name and the value carries the session's
/// identity: a tun that reconnects registers a **new** closer under
/// the same name, and the old session's cleanup must not take the
/// new one away with it.
static SESSIONS: LazyLock<Mutex<HashMap<String, (SessionId, SessionCloser)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The identity of a registered tunnel session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SessionId(u64);

/// The next session identity.
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// The tunnel streams that are open right now.
///
/// The drain waits for the count to reach zero before it closes the
/// sessions — a session closed under a live request would fail that
/// request, and the handover is supposed to be invisible.
static OPEN_STREAMS: AtomicUsize = AtomicUsize::new(0);

/// Register a session's closer and return its identity.
pub(crate) fn register_session(name: &str, closer: SessionCloser) -> SessionId {
    let id = SessionId(NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst));
    SESSIONS
        .lock()
        .expect("the session registry")
        .insert(name.to_string(), (id, closer));
    id
}

/// Forget a session that ended on its own.
///
/// The identity is checked: when a tun reconnects, the **new**
/// session's closer is under the same name, and the old session's
/// cleanup must not take it away — the drain would then leave that
/// live session open, and the tun would stay bound to the outgoing
/// generation.
pub(crate) fn unregister_session(name: &str, id: SessionId) {
    let mut sessions = SESSIONS.lock().expect("the session registry");
    if let Some((current, _)) = sessions.get(name)
        && *current == id
    {
        sessions.remove(name);
    }
}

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
/// Afterwards the tun reconnects, and the reconnect lands on the
/// incoming generation: the outgoing one has stopped accepting.
pub(crate) async fn close_sessions_for_drain(budget: Duration) {
    let deadline = Instant::now() + budget;
    while open_streams() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let closers: Vec<SessionCloser> = {
        let mut sessions = SESSIONS.lock().expect("the session registry");
        sessions.drain().map(|(_, (_, closer))| closer).collect()
    };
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
    let tun_name = tun_name.to_string();
    let _ = app
        .with_db(move |conn| pangolin_core::db::set_tun_online(conn, &tun_name, false))
        .await;
}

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

/// Handle a single tun client: WebSocket upgrade, auth,
/// then register the yamux session in `App::tun_sessions`.
async fn handle_client(
    app: Arc<App>,
    mut tcp_stream: tokio::net::TcpStream,
    _client_addr: SocketAddr,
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

    // Now upgrade the connection to a WebSocket. We can't
    // use fastwebsockets' accept_hdr_async (callback is
    // sync; we already validated the token above so we
    // don't need a second auth step).
    write_ws_accept_response(&mut tcp_stream, &sec_key).await?;

    // Wrap the TCP stream as a WebSocket and hand it to a
    // YamuxTunnel. The TCP stream is the underlying byte
    // pipe; the WebSocket frames yamux's bytes into
    // permessage-deflate-compressed binary frames.
    let ws = WebSocket::after_handshake(tcp_stream, WsRole::Server);
    let tunnel = tunnel_over_websocket(ws, TunnelRole::Server);

    // The closer the drain uses to shut this session down. The
    // bridge task owns the WebSocket, and aborting it drops the
    // socket — the tun sees the end of the connection and
    // reconnects.
    let closer: SessionCloser = Box::new({
        let abort = tunnel.bridge_abort.clone();
        move || abort.abort()
    });

    // Register the session keyed by tun_name. Reject
    // duplicates to avoid two tuns fighting for the same
    // routing slot.
    let session_end = tunnel.session_end.clone();
    let transport: Arc<dyn TunnelTransport> = Arc::new(tunnel);
    if !app.register_tun(tun_name.clone(), transport.clone()).await {
        warn!("tunnel: duplicate tun_name '{}' rejected", tun_name);
        record_tun_error(
            &app,
            &tun_name,
            TunErrorKind::DuplicateName,
            "another session for this tunnel node is already registered",
            TransportKind::Tcp,
        )
        .await;
        return Ok(());
    }

    mark_tun_online(&app, &tun_name).await;
    let session_id = register_session(&tun_name, closer);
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
    session_end.notified().await;

    // Cleanup on disconnect — but only if this session is still the
    // registered one. A tun that reconnected (possibly on the other
    // transport) must not be unregistered by the old session's
    // cleanup.
    unregister_session(&tun_name, session_id);
    if app.unregister_tun_if(&tun_name, &transport).await {
        mark_tun_offline(&app, &tun_name).await;
        info!("tun {} disconnected", tun_name);
        app.add_event(pangolin_core::EventType::TunDisconnected {
            name: tun_name.clone(),
        });
        record_tun_event(&app, &tun_name, "disconnected", TransportKind::Tcp);
    }
    Ok(())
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

    /// A second session under a name that is already registered is
    /// refused, the row says so, and the live session stays online
    /// (issue #285, R4).
    #[tokio::test]
    async fn a_duplicate_name_is_recorded_and_the_live_session_stays_online() {
        let (dir, app) = test_app().await;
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

        let first = tun_client(dir.path(), &addr, "office-dup", "the-right-token", true);
        let first = tokio::spawn(async move { first.connect_once().await });
        let mut online = false;
        for _ in 0..300 {
            if read_tun(&app, "office-dup").await.online {
                online = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(online, "the first session never registered");

        // The published client authenticates and is then dropped by the
        // gateway, so it reports a session that ended — what matters is
        // that it does end, and what the row says about it.
        tokio::time::timeout(
            Duration::from_secs(10),
            tun_client(dir.path(), &addr, "office-dup", "the-right-token", true).connect_once(),
        )
        .await
        .expect("the duplicate session ends");

        let row = read_tun(&app, "office-dup").await;
        assert_eq!(row.last_error_kind.as_deref(), Some("duplicate_name"));
        assert!(row.online, "the registered session is still the live one");
        first.abort();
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
    #[tokio::test]
    async fn draining_generation_does_not_mark_a_tun_offline() {
        let (_dir, app) = test_app().await;
        seed_tun(&app, "office-draining", "the-right-token").await;
        app.with_db_res(|db| pangolin_core::db::set_tun_online(db, "office-draining", true))
            .await
            .expect("mark online");

        crate::runtime::mark_draining();
        mark_tun_offline(&app, "office-draining").await;

        assert!(read_tun(&app, "office-draining").await.online);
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
