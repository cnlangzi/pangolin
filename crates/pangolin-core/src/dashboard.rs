//! The state of the outbound dashboard channel (issue #262).
//!
//! The node dials **out** to the dashboard, so its connection is
//! something the operator can no longer read off the socket table —
//! the node has to publish it. This is the small, in-memory record the
//! outbound client writes and the settings page reads.
//!
//! The state is deliberately **not** in the database: it describes a
//! moment ("is the subscription up right now?"), not a fact about the
//! node's configuration. A restart empties it, and the channel
//! re-establishes itself within a second.

/// What the node's connection to the dashboard looks like.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashboardStatus {
    /// Where the channel is in its lifecycle.
    ///
    /// Three states and not two (issue #368): "the node is dialing"
    /// has to be sayable. A bool cannot tell "not connected" from
    /// "not connected **yet**" — and the operator who just saved the
    /// settings needs to see that the channel picked them up.
    pub state: ChannelState,
    /// When the last successful handshake happened, RFC-3339 UTC.
    pub last_handshake_at: Option<String>,
    /// The last error the channel ran into, if any.
    ///
    /// The message never carries the token: a credential must not
    /// reach the log.
    pub last_error: Option<String>,
    /// The fingerprint of the dashboard key this build trusts — the
    /// SHA-256 hex digest of the raw public key.
    ///
    /// The key itself lives in the API crate (the admin crate cannot
    /// depend on it — the dependency runs the other way round), so the
    /// node publishes the fingerprint and the settings page shows it:
    /// an operator has to be able to see **which** key the node
    /// trusts.
    pub key_fingerprint: String,
}

/// Where the outbound channel is in its lifecycle (issue #368).
///
/// The channel is a state machine with three states, and the
/// operator-facing panel shows all three — a bool could not tell
/// "dialing" from "down".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ChannelState {
    /// The channel holds no subscription.
    ///
    /// Either it never connected or the last attempt failed.
    #[default]
    Offline,
    /// The node is dialing — the connect request is on its way, or the
    /// handshake is being verified.
    Connecting,
    /// The node holds a **verified** subscription: the handshake
    /// passed the signature, the nonce and the timestamp checks.
    Online,
}

impl ChannelState {
    /// Whether the channel holds a verified subscription.
    pub fn is_online(self) -> bool {
        matches!(self, ChannelState::Online)
    }
}

impl DashboardStatus {
    /// The status of a channel that has not connected yet.
    pub fn offline() -> Self {
        Self::default()
    }

    /// The status of a channel that is dialing.
    ///
    /// The last handshake and the last error are kept: the operator
    /// wants to know when the channel was last up — and why it is
    /// trying again.
    pub fn connecting(last_handshake_at: Option<String>, last_error: Option<String>) -> Self {
        Self {
            state: ChannelState::Connecting,
            last_handshake_at,
            last_error,
            ..Self::default()
        }
    }

    /// The status of a channel that is up.
    pub fn online_at(now: &str) -> Self {
        Self {
            state: ChannelState::Online,
            last_handshake_at: Some(now.to_string()),
            last_error: None,
            ..Self::default()
        }
    }

    /// The status of a channel that failed.
    ///
    /// The last handshake is kept: the operator wants to know when
    /// the channel was last up, not only that it is down now.
    pub fn failed(error: impl Into<String>, last_handshake_at: Option<String>) -> Self {
        Self {
            state: ChannelState::Offline,
            last_handshake_at,
            last_error: Some(error.into()),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests;
