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
