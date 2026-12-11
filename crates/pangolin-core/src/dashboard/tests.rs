use super::*;

#[test]
fn a_fresh_status_is_offline_without_an_error() {
    let status = DashboardStatus::offline();
    assert!(!status.online);
    assert!(status.last_handshake_at.is_none());
    assert!(status.last_error.is_none());
}

#[test]
fn an_online_status_carries_the_handshake_time() {
    let status = DashboardStatus::online_at("2026-11-25T10:00:00Z");
    assert!(status.online);
    assert_eq!(
        status.last_handshake_at.as_deref(),
        Some("2026-11-25T10:00:00Z")
    );
    assert!(status.last_error.is_none());
}

#[test]
fn a_failed_status_carries_the_error_and_keeps_the_last_handshake() {
    let status = DashboardStatus::failed(
        "the dashboard refused the connection",
        Some("2026-11-25T10:00:00Z".to_string()),
    );
    assert!(!status.online);
    assert_eq!(
        status.last_error.as_deref(),
        Some("the dashboard refused the connection")
    );
    assert_eq!(
        status.last_handshake_at.as_deref(),
        Some("2026-11-25T10:00:00Z")
    );
}
