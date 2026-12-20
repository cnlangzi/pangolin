use super::*;

#[test]
fn a_fresh_status_is_offline_without_an_error() {
    let status = DashboardStatus::offline();
    assert_eq!(status.state, ChannelState::Offline);
    assert!(status.last_handshake_at.is_none());
    assert!(status.last_error.is_none());
}

/// The three states are what the operator-facing panel shows, and
/// they are three: a bool could not tell "dialing" from "down".
#[test]
fn the_channel_state_has_three_states() {
    assert_eq!(ChannelState::default(), ChannelState::Offline);
    assert_eq!(
        DashboardStatus::offline().state,
        ChannelState::Offline,
        "a channel that never connected is offline"
    );
    assert_eq!(
        DashboardStatus::connecting(None, None).state,
        ChannelState::Connecting,
        "a channel that is dialing is connecting"
    );
    assert_eq!(
        DashboardStatus::online_at("2026-11-25T10:00:00Z").state,
        ChannelState::Online,
        "a channel that holds a verified subscription is online"
    );
}

/// Only the online state counts as online.
#[test]
fn only_the_online_state_is_online() {
    assert!(ChannelState::Online.is_online());
    assert!(!ChannelState::Connecting.is_online());
    assert!(!ChannelState::Offline.is_online());
}

#[test]
fn an_online_status_carries_the_handshake_time() {
    let status = DashboardStatus::online_at("2026-11-25T10:00:00Z");
    assert!(status.state.is_online());
    assert_eq!(
        status.last_handshake_at.as_deref(),
        Some("2026-11-25T10:00:00Z")
    );
    assert!(status.last_error.is_none());
}

/// The state of a channel that is dialing is not "down": the
/// operator who just saved the settings has to see that the channel
/// picked them up.
#[test]
fn a_connecting_status_carries_no_error() {
    let status = DashboardStatus::connecting(None, None);
    assert_eq!(status.state, ChannelState::Connecting);
    assert!(status.last_error.is_none());
    assert!(status.last_handshake_at.is_none());
}

/// A channel that is dialing keeps the last handshake and the last
/// error: the operator wants to know when the channel was last up —
/// and why it is trying again.
#[test]
fn a_connecting_status_keeps_the_last_handshake_and_the_error() {
    let status = DashboardStatus::connecting(
        Some("2026-11-25T10:00:00Z".to_string()),
        Some("the dashboard refused the connection".to_string()),
    );
    assert_eq!(status.state, ChannelState::Connecting);
    assert_eq!(
        status.last_handshake_at.as_deref(),
        Some("2026-11-25T10:00:00Z")
    );
    assert_eq!(
        status.last_error.as_deref(),
        Some("the dashboard refused the connection"),
        "a channel that is dialing again keeps the error it ran into"
    );
}

#[test]
fn a_failed_status_carries_the_error_and_keeps_the_last_handshake() {
    let status = DashboardStatus::failed(
        "the dashboard refused the connection",
        Some("2026-11-25T10:00:00Z".to_string()),
    );
    assert_eq!(status.state, ChannelState::Offline);
    assert_eq!(
        status.last_error.as_deref(),
        Some("the dashboard refused the connection")
    );
    assert_eq!(
        status.last_handshake_at.as_deref(),
        Some("2026-11-25T10:00:00Z")
    );
}
