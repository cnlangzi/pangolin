//! Tunnels route — list / new / edit / delete.
//!
//! Split per xun-style resource layout:
//! - `pages.rs`  — GET full pages (`/tun`, `/tun/new`, `/tun/edit`)
//! - `views.rs`  — GET HTMX partials (the live sessions, issue #291)
//! - `mutate.rs` — POST / PUT / DELETE handlers

pub mod helpers;
pub mod mutate;
pub mod pages;
pub mod views;

// Re-exports for the dispatch table.
pub use mutate::{
    api_activate_session, api_disconnect_session, api_handle_delete, handle_create, handle_delete,
    handle_update,
};
pub use pages::{render, render_create_page, render_edit_page};
pub use views::api_sessions;

/// What the operator asked the gateway to do to a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAction {
    /// Make the session the node's **Active** session.
    Activate,
    /// Close the session.
    Disconnect,
}

/// Parse `/api/tun/{name}/sessions/{id}/{action}`.
///
/// The name, the id and the action are the operator's input, so all
/// three are checked: a name that is empty, an id that is not a
/// number and an action nobody knows are not a route
/// (issue #291, R15).
pub fn parse_session_route(rest: &str) -> Option<(String, u64, SessionAction)> {
    let (name, tail) = rest.split_once("/sessions/")?;
    if name.is_empty() {
        return None;
    }
    let (id, action) = tail.split_once('/')?;
    let id = id.parse::<u64>().ok()?;
    let action = match action {
        "activate" => SessionAction::Activate,
        "disconnect" => SessionAction::Disconnect,
        _ => return None,
    };
    Some((name.to_string(), id, action))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The operator's action is parsed out of the path
    /// (issue #291, R15).
    #[test]
    fn the_session_route_is_parsed() {
        let (name, id, action) =
            parse_session_route("office/sessions/7/activate").expect("the route parses");
        assert_eq!(name, "office");
        assert_eq!(id, 7);
        assert_eq!(action, SessionAction::Activate);

        let (_, _, action) =
            parse_session_route("office/sessions/7/disconnect").expect("the route parses");
        assert_eq!(action, SessionAction::Disconnect);
    }

    /// A path nobody serves is not a route: an empty name, an id that
    /// is not a number, an action nobody knows (issue #291, R15).
    #[test]
    fn a_path_nobody_serves_is_not_a_route() {
        assert!(parse_session_route("/sessions/7/activate").is_none());
        assert!(parse_session_route("office/sessions/x/activate").is_none());
        assert!(parse_session_route("office/sessions/7/drop").is_none());
        assert!(parse_session_route("office/sessions/7").is_none());
        assert!(parse_session_route("office").is_none());
    }
}
