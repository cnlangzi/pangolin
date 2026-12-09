//! Internal helpers for the `tun` resource.

use std::sync::Arc;

use rand::Rng;

use crate::App;
use crate::templates::tun::{TunNodeView, TunSessionView};

/// Generate a random 32-byte hex token (64 hex characters).
pub fn generate_token() -> Result<String, String> {
    let mut buf = [0u8; 32];
    rand::rngs::OsRng.fill(&mut buf);
    Ok(buf.iter().map(|b| format!("{:02x}", b)).collect())
}

/// Parse a `datetime-local` input value (YYYY-MM-DDTHH:MM) into an Option<DateTime<Utc>>.
pub(super) fn parse_datetime(s: Option<&str>) -> Option<chrono::DateTime<chrono::Utc>> {
    let s = s?;
    let (date_part, time_part) = s.split_once('T')?;
    let naive = chrono::NaiveDate::parse_from_str(date_part, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(
            time_part.split(':').next()?.parse().ok()?,
            time_part.split(':').nth(1)?.parse().ok()?,
            0,
        )?;
    Some(chrono::DateTime::from_naive_utc_and_offset(
        naive,
        chrono::Utc,
    ))
}

/// The live tunnel sessions, grouped by node (issue #291).
///
/// The sessions live in the gateway's registry, not in the database:
/// a session is a runtime fact. The nodes come out of the registry
/// too, so a node that holds no session is not listed here at all —
/// the tunnel table above says which nodes exist and which are
/// offline.
pub(super) fn session_nodes(app: &Arc<App>) -> Vec<TunNodeView> {
    let registry = &app.tun_sessions;
    registry
        .node_names()
        .into_iter()
        .filter_map(|name| {
            // One read: the sessions and the Active one come from the
            // same snapshot, so a failover between two reads cannot
            // make the list and the "Active" mark disagree
            // (issue #291, R14).
            let snapshot = registry.node_snapshot(&name)?;
            let sessions = snapshot
                .sessions
                .into_iter()
                .map(|session| TunSessionView {
                    id: session.id,
                    remote: session.remote.to_string(),
                    client_pid: session.client_pid,
                    client_hostname: session.client_hostname,
                    transport: session.transport.as_str().to_string(),
                    connected_at: session.connected_at,
                    is_active: snapshot.active == Some(session.id),
                })
                .collect();
            Some(TunNodeView {
                name: snapshot.name,
                sessions,
            })
        })
        .collect()
}
