//! The tunnel session registry (issue #291).
//!
//! ## Why a registry and not a map
//!
//! The gateway used to keep **one transport per tun name**: a second
//! connection under the same name was refused, because two sessions
//! would have fought for the same routing slot. A tun that restarts,
//! whose network blips, or whose cleanup is slow therefore produced a
//! window in which the *working* connection was the one that got
//! refused — and the refused one was a perfectly normal connection.
//!
//! The registry separates the two:
//!
//! - a **node** is the logical tunnel (the `tun` row);
//! - a **session** is one live connection to that node.
//!
//! A node holds several sessions at once. Exactly one of them is the
//! **Active** session and carries the traffic; the others are
//! **Standby**. When the Active session dies, one of the Standbys
//! takes over.
//!
//! ## Where the state lives
//!
//! The registry is on [`App`](crate::App), not in the gateway crate:
//! the admin UI and the gateway are the same process and share one
//! `Arc<App>`, and the `/tun` page has to show the sessions. The
//! state is in memory only — a session is a runtime fact, not a
//! configuration, so nothing here is a database migration
//! (issue #291, R20).
//!
//! ## The lock
//!
//! A **sync** `parking_lot::RwLock`: the TLS ALPN callback reads the
//! Active session's transport inside the OpenSSL handshake, in a sync
//! C context, and cannot await. Every accessor copies what it needs
//! out and drops the guard before it returns, so no guard is ever
//! held across an `.await`.
//!
//! ## What the client reports is a diagnostic
//!
//! A session records the tun's process id and host name, but the tun
//! *reports* them: they are shown on the `/tun` page so an operator
//! can tell two sessions of the same node apart. They are never an
//! identity, never a credential and never a key — the gateway's own
//! session id is the only identity (issue #291, R9).

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::RwLock;

use pangolin_tun::TunnelTransport;

// The transport kind is part of a session's record, so a consumer that
// only knows this crate can name it.
pub use pangolin_tun::TransportKind;

/// The closer that shuts one tunnel session down.
///
/// The transport trait has no `close`, and the two transports close
/// differently: a QUIC session needs a CONNECTION_CLOSE frame, a
/// WebSocket session needs its bridge task aborted. The gateway
/// therefore registers a closer per session and calls it when the
/// session is disconnected or the generation drains.
pub type SessionCloser = Box<dyn Fn() + Send + Sync>;

/// One live tunnel session.
///
/// The record is what the operator sees: the node it belongs to, the
/// address the gateway saw it come from, the diagnostics the tun
/// reported and the transport it runs on.
#[derive(Clone)]
pub struct TunSession {
    /// The gateway's identity for this session — unique for the life
    /// of the process and monotonically increasing.
    pub id: u64,
    /// The tun node the session belongs to.
    pub name: String,
    /// The transport the session carries its streams on.
    pub transport: TransportKind,
    /// The address the **gateway** saw the session come from.
    ///
    /// The gateway observes it itself; the tun never reports it.
    pub remote: SocketAddr,
    /// The tun's process id — **reported by the client**, so it is a
    /// diagnostic and not an identity.
    pub client_pid: Option<u32>,
    /// The host the tun runs on — **reported by the client**, so it
    /// is a diagnostic and not an identity.
    pub client_hostname: Option<String>,
    /// When the session registered.
    pub connected_at: DateTime<Utc>,
    /// The transport the session's streams run on.
    ///
    /// `None` until the handshake published it: the WebSocket/TCP
    /// transport can only be built once the upgrade response was
    /// written, and the session is registered **before** that
    /// response goes out (issue #291, R8).
    transport_handle: Option<Arc<dyn TunnelTransport>>,
}

impl std::fmt::Debug for TunSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunSession")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("remote", &self.remote)
            .field("client_pid", &self.client_pid)
            .field("client_hostname", &self.client_hostname)
            .field("connected_at", &self.connected_at)
            .finish()
    }
}

impl TunSession {
    /// Build a session record.
    ///
    /// The gateway assigns the session's identity when it registers
    /// the session ([`SessionRegistry::register`]), so the record
    /// starts without one.
    pub fn new(
        name: impl Into<String>,
        transport: TransportKind,
        remote: SocketAddr,
        client_pid: Option<u32>,
        client_hostname: Option<String>,
    ) -> Self {
        Self {
            id: 0,
            name: name.into(),
            transport,
            remote,
            client_pid,
            client_hostname,
            connected_at: Utc::now(),
            transport_handle: None,
        }
    }

    /// Set the transport the session's streams run on.
    ///
    /// The QUIC transport exists as soon as the handshake completed,
    /// so the record carries it from the start. The WebSocket/TCP
    /// transport does not — see [`SessionRegistry::attach`].
    pub fn with_transport(mut self, transport: Arc<dyn TunnelTransport>) -> Self {
        self.transport_handle = Some(transport);
        self
    }

    /// Set the moment the session connected.
    ///
    /// The record stamps itself with the moment it was built; a
    /// caller that knows the session connected earlier (a test, or a
    /// handshake that took a while) can correct it.
    pub fn with_connected_at(mut self, at: DateTime<Utc>) -> Self {
        self.connected_at = at;
        self
    }

    /// The transport the session's streams run on.
    pub fn transport_handle(&self) -> Option<Arc<dyn TunnelTransport>> {
        self.transport_handle.clone()
    }

    /// The session's fields, as one log-friendly string.
    ///
    /// The same fields in every log line, so an operator can read a
    /// session's story out of the log: the node it belongs to, its
    /// identity, the address it came from, the diagnostics the tun
    /// reported and the transport it runs on. The token is **not**
    /// among them — a log line is not a place for a credential.
    pub fn describe(&self) -> String {
        let pid = self
            .client_pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "-".to_string());
        let hostname = self
            .client_hostname
            .clone()
            .unwrap_or_else(|| "-".to_string());
        format!(
            "tun={} session={} remote={} transport={} pid={} hostname={}",
            self.name,
            self.id,
            self.remote,
            self.transport.as_str(),
            pid,
            hostname
        )
    }
}

/// What a registration did.
#[derive(Debug, Clone)]
pub struct Registration {
    /// The gateway's identity for the new session.
    pub id: u64,
    /// Whether the new session became the node's Active one.
    pub is_active: bool,
    /// The session as it was registered — with its identity filled in.
    pub session: TunSession,
}

/// What a removal did.
#[derive(Debug)]
pub struct Removal {
    /// The session that was removed.
    pub session: TunSession,
    /// The session that took over — `Some` when the removed session
    /// was the Active one and a Standby could take its place.
    pub promoted: Option<TunSession>,
    /// Whether the node has no session left: it is offline now.
    pub node_offline: bool,
}

/// Why the registry refused an operator's request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    /// The node has no session at all — it is offline, or the name is
    /// not a tunnel node.
    #[error("the tunnel node '{0}' has no live session")]
    UnknownNode(String),
    /// The node has sessions, but not that one: it has ended in the
    /// meantime.
    #[error("the tunnel node '{name}' has no session {id}")]
    UnknownSession { name: String, id: u64 },
    /// The session is on its way out and cannot carry the traffic.
    #[error("the session {id} of the tunnel node '{name}' is closing")]
    SessionClosing { name: String, id: u64 },
    /// The session has no transport yet — the handshake has not
    /// finished publishing it.
    #[error("the session {id} of the tunnel node '{name}' has no transport yet")]
    SessionNotReady { name: String, id: u64 },
}

/// A node's sessions and the id of its Active one.
#[derive(Debug, Clone)]
pub struct NodeSnapshot {
    /// The node's name.
    pub name: String,
    /// The id of the node's Active session.
    pub active: Option<u64>,
    /// The node's live sessions.
    pub sessions: Vec<TunSession>,
}

/// The registry's private record of one session.
struct SessionEntry {
    /// What the operator sees.
    session: TunSession,
    /// The closer that shuts the session down.
    ///
    /// `None` until the handshake publishes it — the WebSocket/TCP
    /// transport can only be built once the upgrade response was
    /// written — and `None` again once it was taken out. The two are
    /// told apart by [`SessionEntry::closing`].
    closer: Option<SessionCloser>,
    /// The session is on its way out: it must not be picked as the
    /// Active one and its closer must not be handed out again.
    closing: bool,
}

/// The sessions of one node.
#[derive(Default)]
struct NodeSessions {
    /// The live sessions, keyed by their id.
    sessions: BTreeMap<u64, SessionEntry>,
    /// The session that carries the traffic.
    active: Option<u64>,
}

/// The registry's state.
struct RegistryState {
    /// The next session identity.
    next_id: u64,
    /// The nodes that have at least one session.
    nodes: HashMap<String, NodeSessions>,
}

/// The live tunnel sessions of every node.
///
/// See the module's documentation for why a node can hold several
/// sessions and why exactly one of them is the Active one.
pub struct SessionRegistry {
    state: RwLock<RegistryState>,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionRegistry {
    /// Build an empty registry.
    pub fn new() -> Self {
        Self {
            state: RwLock::new(RegistryState {
                next_id: 1,
                nodes: HashMap::new(),
            }),
        }
    }

    /// Register a session for a node.
    ///
    /// The **first** session of a node becomes its Active one; every
    /// later one is a Standby — a session that arrives late never
    /// takes the traffic away from the session that already carries
    /// it (issue #291, R4).
    ///
    /// The closer is optional: the WebSocket/TCP transport can only
    /// be built once the upgrade response was written, and the
    /// session is registered **before** that response goes out. The
    /// closer is published afterwards — see [`SessionRegistry::attach`].
    pub fn register(&self, mut session: TunSession, closer: Option<SessionCloser>) -> Registration {
        let mut state = self.state.write();
        let id = state.next_id;
        state.next_id += 1;
        session.id = id;
        let name = session.name.clone();
        let node = state.nodes.entry(name).or_default();
        // A node whose Active session is gone — or is closing — has
        // nobody to carry the traffic: the new session takes over.
        let has_active = node
            .active
            .and_then(|active| node.sessions.get(&active))
            .is_some_and(|entry| !entry.closing);
        let is_active = !has_active;
        if is_active {
            node.active = Some(id);
        }
        node.sessions.insert(
            id,
            SessionEntry {
                session: session.clone(),
                closer,
                closing: false,
            },
        );
        Registration {
            id,
            is_active,
            session,
        }
    }

    /// Publish the parts of a session that the handshake produced
    /// after the registration.
    ///
    /// The WebSocket/TCP transport can only be built once the upgrade
    /// response was written, and the session is registered **before**
    /// that response goes out: the client must not be told the tunnel
    /// is up when the gateway has not accepted the session
    /// (issue #291, R8). The transport and the closer are published
    /// here, right after they exist.
    ///
    /// Returns whether the session was still registered — a session
    /// that ended in the meantime is gone, and there is nothing to
    /// publish into.
    pub fn attach(
        &self,
        id: u64,
        transport: Option<Arc<dyn TunnelTransport>>,
        closer: Option<SessionCloser>,
    ) -> bool {
        let mut state = self.state.write();
        for node in state.nodes.values_mut() {
            if let Some(entry) = node.sessions.get_mut(&id) {
                // A session that is **closing** gets nothing: the
                // drain (or the operator) already took its closer
                // out, and a closer published now would never be
                // called — the session would stay bound to a
                // generation that is going away (issue #291, R12).
                if entry.closing {
                    return false;
                }
                if entry.session.transport_handle.is_none()
                    && let Some(transport) = transport
                {
                    entry.session.transport_handle = Some(transport);
                }
                if entry.closer.is_none()
                    && let Some(closer) = closer
                {
                    entry.closer = Some(closer);
                }
                return true;
            }
        }
        false
    }

    /// Remove exactly the session with this id.
    ///
    /// The removal is **by id**: a session that ends late must not
    /// take a newer session with it, and must not undo a takeover
    /// that already happened (issue #291, R6).
    ///
    /// When the removed session was the Active one, a Standby takes
    /// over — see [`pick_active`]. When the node has no session left,
    /// it is offline.
    pub fn remove(&self, id: u64) -> Option<Removal> {
        let mut state = self.state.write();
        let name = state
            .nodes
            .iter()
            .find(|(_, node)| node.sessions.contains_key(&id))
            .map(|(name, _)| name.clone())?;
        let (session, promoted, node_offline) = {
            let node = state.nodes.get_mut(&name)?;
            let entry = node.sessions.remove(&id)?;
            let was_active = node.active == Some(id);
            let mut promoted = None;
            if was_active {
                node.active = None;
                promoted = pick_active(node);
                node.active = promoted.as_ref().map(|session| session.id);
            }
            (entry.session, promoted, node.sessions.is_empty())
        };
        if node_offline {
            state.nodes.remove(&name);
        }
        Some(Removal {
            session,
            promoted,
            node_offline,
        })
    }

    /// Make a session the node's Active one.
    ///
    /// The switch is atomic: a node never has two Active sessions and
    /// never has none while a usable session is registered. Streams
    /// that are already open keep the session they were opened on —
    /// only the streams opened afterwards follow the new Active
    /// session (issue #291, R11).
    pub fn set_active(&self, name: &str, id: u64) -> Result<(), SessionError> {
        let mut state = self.state.write();
        let node = state
            .nodes
            .get_mut(name)
            .ok_or_else(|| SessionError::UnknownNode(name.to_string()))?;
        let entry = node
            .sessions
            .get(&id)
            .ok_or_else(|| SessionError::UnknownSession {
                name: name.to_string(),
                id,
            })?;
        if entry.closing {
            return Err(SessionError::SessionClosing {
                name: name.to_string(),
                id,
            });
        }
        // A session without a transport cannot carry the traffic, and
        // making it the Active one would blackhole the node until
        // the handshake publishes the transport (issue #291, R15).
        if entry.session.transport_handle.is_none() {
            return Err(SessionError::SessionNotReady {
                name: name.to_string(),
                id,
            });
        }
        node.active = Some(id);
        Ok(())
    }

    /// Take the closer of a session out of the registry.
    ///
    /// The session stays registered — it is **closing**, not gone: its
    /// own end still runs the removal that hands the traffic over to
    /// a Standby. Taking the closer out is what makes the session
    /// ineligible as the Active one in the meantime.
    ///
    /// The closer is handed to the caller so it can be called
    /// **outside** the registry's lock: closing a transport waits for
    /// the peer, and a lock held across that wait would park every
    /// other session of the node (issue #291, R7).
    pub fn take_closer(&self, id: u64) -> Option<SessionCloser> {
        let mut state = self.state.write();
        for node in state.nodes.values_mut() {
            if let Some(entry) = node.sessions.get_mut(&id) {
                // The session is closing from now on, whether or not
                // it had a closer yet: a session whose closer is not
                // published must not be picked as the Active one
                // either (issue #291, R15).
                entry.closing = true;
                return entry.closer.take();
            }
        }
        None
    }

    /// Whether the session is closing — `None` when there is no such
    /// session.
    ///
    /// The operator's two actions need the difference: a session that
    /// is **gone** and a session that is **closing** are two
    /// different answers (issue #291, R15).
    pub fn is_closing(&self, id: u64) -> Option<bool> {
        let state = self.state.read();
        for node in state.nodes.values() {
            if let Some(entry) = node.sessions.get(&id) {
                return Some(entry.closing);
            }
        }
        None
    }

    /// Take every closer out of the registry.
    ///
    /// The drain closes **every** session of the generation, not one
    /// per node: a node can hold several sessions, and a handover
    /// that left a Standby open would keep the tun bound to the
    /// outgoing generation (issue #291, R12).
    pub fn take_all_closers(&self) -> Vec<SessionCloser> {
        let mut state = self.state.write();
        let mut closers = Vec::new();
        for node in state.nodes.values_mut() {
            for entry in node.sessions.values_mut() {
                entry.closing = true;
                if let Some(closer) = entry.closer.take() {
                    closers.push(closer);
                }
            }
        }
        closers
    }

    /// The node's Active session.
    pub fn active_session(&self, name: &str) -> Option<TunSession> {
        let state = self.state.read();
        let node = state.nodes.get(name)?;
        let entry = active_entry(node)?;
        Some(entry.session.clone())
    }

    /// The transport the node's Active session carries.
    ///
    /// `None` when the node has no Active session, or when the
    /// handshake has not published the transport yet.
    pub fn active_transport(&self, name: &str) -> Option<Arc<dyn TunnelTransport>> {
        let state = self.state.read();
        let node = state.nodes.get(name)?;
        let entry = active_entry(node)?;
        entry.session.transport_handle.clone()
    }

    /// The transport the node's Active session runs on.
    ///
    /// `None` when the tun has no session — it is offline, or it never
    /// connected. The ALPN callback treats that as "unknown transport"
    /// and keeps the vhost on HTTP/1.1 (issue #210).
    pub fn active_kind(&self, name: &str) -> Option<TransportKind> {
        let state = self.state.read();
        let node = state.nodes.get(name)?;
        let entry = active_entry(node)?;
        Some(entry.session.transport)
    }

    /// A node's sessions and the id of its Active one — in **one**
    /// read.
    ///
    /// The admin page reads the two together: taking them separately
    /// could show a list and an "Active" mark that disagree with
    /// each other after a failover (issue #291, R14).
    pub fn node_snapshot(&self, name: &str) -> Option<NodeSnapshot> {
        let state = self.state.read();
        let node = state.nodes.get(name)?;
        let sessions: Vec<TunSession> = node
            .sessions
            .values()
            .map(|entry| entry.session.clone())
            .collect();
        Some(NodeSnapshot {
            name: name.to_string(),
            active: node.active,
            sessions,
        })
    }

    /// Every session of a node, the Active one first.
    pub fn sessions(&self, name: &str) -> Vec<TunSession> {
        let state = self.state.read();
        let Some(node) = state.nodes.get(name) else {
            return Vec::new();
        };
        let mut sessions: Vec<TunSession> = node
            .sessions
            .values()
            .map(|entry| entry.session.clone())
            .collect();
        // The Active one first, then the rest by id.
        let active = node.active.unwrap_or(u64::MAX);
        sessions.sort_by_key(|session| (session.id != active, session.id));
        sessions
    }

    /// Every session of every node.
    pub fn all_sessions(&self) -> Vec<TunSession> {
        let state = self.state.read();
        let mut sessions = Vec::new();
        for node in state.nodes.values() {
            for entry in node.sessions.values() {
                sessions.push(entry.session.clone());
            }
        }
        sessions
    }

    /// The names of the nodes that have at least one session.
    pub fn node_names(&self) -> Vec<String> {
        let state = self.state.read();
        let mut names: Vec<String> = state.nodes.keys().cloned().collect();
        names.sort();
        names
    }
}

/// The node's Active entry — `None` when it has none, or when the
/// Active session is closing and cannot carry the traffic.
fn active_entry(node: &NodeSessions) -> Option<&SessionEntry> {
    let entry = node.sessions.get(&node.active?)?;
    if entry.closing {
        return None;
    }
    Some(entry)
}

// ---------------------------------------------------------------------------
// The four events a session's life is told in
// ---------------------------------------------------------------------------

/// The wording of the "session registered" event.
pub fn session_registered_message(session: &TunSession, is_active: bool) -> String {
    let mut message = format!("tunnel: session registered: {}", session.describe());
    if is_active {
        message.push_str(" (the active session)");
    }
    message
}

/// The wording of the "session selected as active" event.
pub fn session_selected_message(session: &TunSession) -> String {
    format!("tunnel: session selected as active: {}", session.describe())
}

/// The wording of the "session disconnected" event.
pub fn session_disconnected_message(session: &TunSession) -> String {
    format!("tunnel: session disconnected: {}", session.describe())
}

/// The wording of the "active session failover" event.
pub fn session_failover_message(from: &TunSession, to: &TunSession) -> String {
    format!(
        "tunnel: active session failover: {} -> {}",
        from.describe(),
        to.describe()
    )
}

/// Log a session that joined the registry.
///
/// The line is written from the places that cause the events — the
/// tunnel path, the failover and the admin page — and they have to
/// look the same wherever they are written. The wording lives here so
/// the two crates cannot drift (issue #291, R17).
///
/// No line carries the tun's token: a log line is not a place for a
/// credential.
pub fn log_session_registered(session: &TunSession, is_active: bool) {
    log::info!("{}", session_registered_message(session, is_active));
    if is_active {
        log_session_selected(session);
    }
}

/// Log a session that became the node's Active one.
pub fn log_session_selected(session: &TunSession) {
    log::info!("{}", session_selected_message(session));
}

/// Log a session that ended.
pub fn log_session_disconnected(session: &TunSession) {
    log::info!("{}", session_disconnected_message(session));
}

/// Log a takeover: the Active session died and a Standby took over.
pub fn log_session_failover(from: &TunSession, to: &TunSession) {
    log::info!("{}", session_failover_message(from, to));
}

/// The Standby that takes over when the Active session dies.
///
/// The **most recently established** session wins: a tun that
/// reconnected is the one most likely to be the one the operator
/// wants to carry the traffic. Ties — two sessions registered within
/// the same clock tick — are broken by the **highest session id**,
/// which is the later registration. The choice is deterministic, so
/// two readers of the same state pick the same session
/// (issue #291, R5).
///
/// A session that is **closing** (its closer was taken out) is never
/// picked: it is on its way out and cannot carry a stream.
fn pick_active(node: &NodeSessions) -> Option<TunSession> {
    node.sessions
        .values()
        .filter(|entry| !entry.closing)
        .max_by(|a, b| {
            a.session
                .connected_at
                .cmp(&b.session.connected_at)
                .then_with(|| a.session.id.cmp(&b.session.id))
        })
        .map(|entry| entry.session.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    use async_trait::async_trait;

    /// A transport that carries no bytes — the tests only need its
    /// `kind`.
    struct FakeTransport(TransportKind);

    #[async_trait]
    impl TunnelTransport for FakeTransport {
        async fn open_stream(&self) -> pangolin_tun::Result<pangolin_tun::TunnelStream> {
            Err(pangolin_tun::Error::Invalid(
                "the fake transport opens no stream".into(),
            ))
        }
        async fn accept_stream(&self) -> Option<pangolin_tun::Result<pangolin_tun::TunnelStream>> {
            None
        }
        fn kind(&self) -> TransportKind {
            self.0
        }
    }

    /// A closer that counts how often it ran.
    fn counting_closer(counter: Arc<std::sync::atomic::AtomicUsize>) -> SessionCloser {
        Box::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
    }

    /// A session record for `name`, with a transport that carries no
    /// bytes.
    fn session(name: &str, transport: TransportKind) -> TunSession {
        TunSession::new(
            name,
            transport,
            "127.0.0.1:4000".parse().expect("socket addr"),
            Some(4242),
            Some("office.example.com".to_string()),
        )
        .with_transport(Arc::new(FakeTransport(transport)))
    }

    /// The first session of a node is its Active one (issue #291, R4).
    #[test]
    fn the_first_session_becomes_the_active_one() {
        let registry = SessionRegistry::new();
        let registration = registry.register(session("office", TransportKind::Quic), None);
        assert!(registration.is_active);
        assert_eq!(registry.active_kind("office"), Some(TransportKind::Quic));
    }

    /// A session that arrives later does **not** take the traffic
    /// away from the one that already carries it (issue #291, R4).
    #[test]
    fn a_later_session_is_a_standby() {
        let registry = SessionRegistry::new();
        registry.register(session("office", TransportKind::Quic), None);
        let second = registry.register(session("office", TransportKind::Tcp), None);
        assert!(!second.is_active);
        assert_eq!(
            registry.active_kind("office"),
            Some(TransportKind::Quic),
            "the first session keeps the traffic"
        );
        assert_eq!(registry.sessions("office").len(), 2);
    }

    /// The Active session's transport is what the forwarding path
    /// uses (issue #291, R11).
    #[test]
    fn the_forwarding_path_follows_the_active_session() {
        let registry = SessionRegistry::new();
        let first = registry.register(session("office", TransportKind::Quic), None);
        let second = registry.register(session("office", TransportKind::Tcp), None);

        assert!(registry.active_transport("office").is_some());
        registry
            .set_active("office", second.id)
            .expect("the standby can be selected");
        assert_eq!(registry.active_kind("office"), Some(TransportKind::Tcp));

        // And back again.
        registry
            .set_active("office", first.id)
            .expect("the first session can be selected again");
        assert_eq!(registry.active_kind("office"), Some(TransportKind::Quic));
    }

    /// The Active session dies: the most recently established Standby
    /// takes over (issue #291, R5).
    #[test]
    fn the_active_session_fails_over_to_the_newest_standby() {
        let registry = SessionRegistry::new();
        let first = registry.register(session("office", TransportKind::Quic), None);
        let second = registry.register(session("office", TransportKind::Tcp), None);
        let third = registry.register(session("office", TransportKind::Quic), None);

        let removal = registry.remove(first.id).expect("the session is removed");
        assert_eq!(
            removal.promoted.as_ref().map(|s| s.id),
            Some(third.id),
            "the newest standby takes over"
        );
        assert!(!removal.node_offline);
        assert_eq!(registry.active_kind("office"), Some(TransportKind::Quic));
        let _ = second;
    }

    /// Two Standbys that registered within the same clock tick are
    /// ordered by their session id — the later registration wins
    /// (issue #291, R5).
    #[test]
    fn equal_timestamps_are_broken_by_the_session_id() {
        let registry = SessionRegistry::new();
        let at = Utc::now();
        let first = registry.register(
            session("office", TransportKind::Quic).with_connected_at(at),
            None,
        );
        let second = registry.register(
            session("office", TransportKind::Tcp).with_connected_at(at),
            None,
        );
        let third = registry.register(
            session("office", TransportKind::Quic).with_connected_at(at),
            None,
        );

        let removal = registry.remove(first.id).expect("the session is removed");
        assert_eq!(
            removal.promoted.as_ref().map(|s| s.id),
            Some(third.id),
            "the highest session id wins the tie"
        );
        let _ = second;
    }

    /// A Standby that ends does not touch the Active one, and the node
    /// stays online (issue #291, R5, R13).
    #[test]
    fn a_standby_ending_leaves_the_active_one_alone() {
        let registry = SessionRegistry::new();
        let first = registry.register(session("office", TransportKind::Quic), None);
        let second = registry.register(session("office", TransportKind::Tcp), None);

        let removal = registry.remove(second.id).expect("the session is removed");
        assert!(removal.promoted.is_none());
        assert!(!removal.node_offline);
        assert_eq!(registry.active_kind("office"), Some(TransportKind::Quic));
        let _ = first;
    }

    /// The last session of a node ends: the node is offline
    /// (issue #291, R13).
    #[test]
    fn the_last_session_ending_takes_the_node_offline() {
        let registry = SessionRegistry::new();
        let only = registry.register(session("office", TransportKind::Quic), None);
        let removal = registry.remove(only.id).expect("the session is removed");
        assert!(removal.node_offline);
        assert!(removal.promoted.is_none());
        assert_eq!(registry.active_kind("office"), None);
        assert!(registry.sessions("office").is_empty());
    }

    /// A late cleanup must not take the session that took over with
    /// it, and must not undo the takeover (issue #291, R6).
    #[test]
    fn a_late_cleanup_removes_only_its_own_session() {
        let registry = SessionRegistry::new();
        let first = registry.register(session("office", TransportKind::Quic), None);
        let second = registry.register(session("office", TransportKind::Tcp), None);

        // The first session dies and the second takes over.
        registry
            .remove(first.id)
            .expect("the first session is removed");
        assert_eq!(registry.active_kind("office"), Some(TransportKind::Tcp));

        // The first session's cleanup arrives a second time — it must
        // not remove the session that took over.
        assert!(
            registry.remove(first.id).is_none(),
            "the second removal finds nothing"
        );
        assert_eq!(registry.active_kind("office"), Some(TransportKind::Tcp));
        assert_eq!(registry.sessions("office").len(), 1);
        let _ = second;
    }

    /// A session that is closing is never picked as the Active one
    /// (issue #291, R5).
    #[test]
    fn a_closing_session_is_never_picked() {
        let registry = SessionRegistry::new();
        let first = registry.register(
            session("office", TransportKind::Quic),
            Some(Box::new(|| {})),
        );
        let second =
            registry.register(session("office", TransportKind::Tcp), Some(Box::new(|| {})));

        // The operator disconnects the Active session: the closer is
        // taken out, so the session is closing and must not be picked
        // as the Active one any more.
        assert!(registry.take_closer(first.id).is_some());
        assert_eq!(registry.active_kind("office"), None);

        let removal = registry.remove(first.id).expect("the session is removed");
        assert_eq!(
            removal.promoted.as_ref().map(|s| s.id),
            Some(second.id),
            "the standby takes over"
        );
    }

    /// A closing session cannot be selected as the Active one, and a
    /// session that has ended cannot be selected at all
    /// (issue #291, R15).
    #[test]
    fn selecting_a_session_that_is_gone_or_closing_fails() {
        let registry = SessionRegistry::new();
        let only = registry.register(
            session("office", TransportKind::Quic),
            Some(Box::new(|| {})),
        );

        assert_eq!(
            registry.set_active("office", only.id + 100),
            Err(SessionError::UnknownSession {
                name: "office".to_string(),
                id: only.id + 100,
            })
        );
        assert_eq!(
            registry.set_active("nowhere", only.id),
            Err(SessionError::UnknownNode("nowhere".to_string()))
        );

        registry
            .take_closer(only.id)
            .expect("the closer is taken out")();
        assert_eq!(
            registry.set_active("office", only.id),
            Err(SessionError::SessionClosing {
                name: "office".to_string(),
                id: only.id,
            })
        );
    }

    /// The closer is handed out and called **outside** the registry's
    /// lock — closing a transport must not park the registry
    /// (issue #291, R7).
    #[test]
    fn the_closer_is_taken_out_before_it_is_called() {
        let registry = SessionRegistry::new();
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let id = registry
            .register(
                session("office", TransportKind::Quic),
                Some(counting_closer(counter.clone())),
            )
            .id;

        let closer = registry.take_closer(id).expect("the closer is there");
        // The registry is free while the closer runs: another session
        // registers without waiting for the transport to close.
        let other = registry.register(session("office", TransportKind::Tcp), None);
        assert!(other.is_active, "the closing session's slot is taken over");
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the closer has not run yet — the caller runs it"
        );
        closer();
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The drain takes **every** closer out, not one per node
    /// (issue #291, R12).
    #[test]
    fn the_drain_takes_every_closer_out() {
        let registry = SessionRegistry::new();
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        registry.register(
            session("office", TransportKind::Quic),
            Some(counting_closer(counter.clone())),
        );
        registry.register(
            session("office", TransportKind::Tcp),
            Some(counting_closer(counter.clone())),
        );
        registry.register(
            session("home", TransportKind::Quic),
            Some(counting_closer(counter.clone())),
        );

        let closers = registry.take_all_closers();
        assert_eq!(closers.len(), 3, "every session of every node");
        for closer in closers {
            closer();
        }
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// A session whose transport the handshake publishes **after** the
    /// registration carries it from that moment on (issue #291, R8).
    #[test]
    fn a_transport_published_after_the_registration_is_picked_up() {
        let registry = SessionRegistry::new();
        let id = registry
            .register(
                TunSession::new(
                    "office",
                    TransportKind::Tcp,
                    "127.0.0.1:4000".parse().unwrap(),
                    None,
                    None,
                ),
                None,
            )
            .id;

        // The session is registered, but the transport does not exist
        // yet — the WebSocket/TCP transport can only be built after
        // the upgrade response was written.
        assert!(registry.active_transport("office").is_none());
        assert_eq!(registry.active_kind("office"), Some(TransportKind::Tcp));

        let attached = registry.attach(
            id,
            Some(Arc::new(FakeTransport(TransportKind::Tcp))),
            Some(Box::new(|| {})),
        );
        assert!(attached, "the session is still registered");
        assert!(registry.active_transport("office").is_some());
    }

    /// Publishing into a session that has ended in the meantime does
    /// nothing (issue #291, R6).
    #[test]
    fn publishing_into_a_session_that_ended_does_nothing() {
        let registry = SessionRegistry::new();
        let id = registry
            .register(
                TunSession::new(
                    "office",
                    TransportKind::Tcp,
                    "127.0.0.1:4000".parse().unwrap(),
                    None,
                    None,
                ),
                None,
            )
            .id;
        registry.remove(id).expect("the session is removed");
        assert!(!registry.attach(id, Some(Arc::new(FakeTransport(TransportKind::Tcp))), None));
    }

    /// The session's record holds what the handshake produced
    /// (issue #291, R3).
    #[test]
    fn the_session_record_holds_the_handshakes_facts() {
        let registry = SessionRegistry::new();
        let registration = registry.register(session("office", TransportKind::Quic), None);
        let sessions = registry.sessions("office");
        assert_eq!(sessions.len(), 1);
        let recorded = &sessions[0];
        assert_eq!(recorded.id, registration.id);
        assert_eq!(recorded.name, "office");
        assert_eq!(recorded.transport, TransportKind::Quic);
        assert_eq!(recorded.remote.to_string(), "127.0.0.1:4000");
        assert_eq!(recorded.client_pid, Some(4242));
        assert_eq!(
            recorded.client_hostname.as_deref(),
            Some("office.example.com")
        );
    }

    /// The log line names the session, its address and the
    /// diagnostics — and never the token (issue #291, R17).
    #[test]
    fn the_log_line_names_the_session_and_no_credential() {
        let recorded = session("office", TransportKind::Quic);
        let line = recorded.describe();
        assert!(line.contains("tun=office"), "{line}");
        assert!(line.contains("remote=127.0.0.1:4000"), "{line}");
        assert!(line.contains("transport=quic"), "{line}");
        assert!(line.contains("pid=4242"), "{line}");
        assert!(line.contains("hostname=office.example.com"), "{line}");
        assert!(!line.contains("token"), "{line}");
    }

    /// The four events of a session's life are told in four
    /// different lines, and every one of them names the session, its
    /// address and the diagnostics — and none of them carries a token
    /// (issue #291, R17).
    #[test]
    fn the_four_lifecycle_events_are_told_in_four_lines() {
        let registry = SessionRegistry::new();
        let first = registry
            .register(
                session("office", TransportKind::Quic),
                Some(Box::new(|| {})),
            )
            .id;
        let second = registry
            .register(session("office", TransportKind::Tcp), Some(Box::new(|| {})))
            .id;

        let registered = registry
            .sessions("office")
            .into_iter()
            .find(|s| s.id == first)
            .expect("the first session");
        let standby = registry
            .sessions("office")
            .into_iter()
            .find(|s| s.id == second)
            .expect("the second session");

        let lines = [
            session_registered_message(&registered, true),
            session_selected_message(&registered),
            session_disconnected_message(&registered),
            session_failover_message(&registered, &standby),
        ];

        // Four different lines.
        let unique: std::collections::BTreeSet<&String> = lines.iter().collect();
        assert_eq!(unique.len(), 4, "{lines:?}");

        // Every line names the session it is about.
        for line in &lines {
            assert!(line.contains("tun=office"), "{line}");
            assert!(line.contains("remote=127.0.0.1:4000"), "{line}");
            assert!(line.contains("pid=4242"), "{line}");
            assert!(line.contains("hostname=office.example.com"), "{line}");
            assert!(!line.contains("token"), "{line}");
        }
        // The transport is named too.
        assert!(lines[0].contains("transport=quic"), "{:?}", lines[0]);
        assert!(lines[3].contains("transport=tcp"), "{:?}", lines[3]);
        // The failover names both sessions.
        assert!(
            lines[3].contains(&format!("session={first}")),
            "{:?}",
            lines[3]
        );
        assert!(
            lines[3].contains(&format!("session={second}")),
            "{:?}",
            lines[3]
        );
    }
}
