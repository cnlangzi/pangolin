use super::*;

/// The query's error keeps its text (issue #254).
///
/// The message reaches the operator — and the dashboard, which
/// renders it in the error body — so the wrapper must not add a
/// prefix to the database's own message.
#[test]
fn a_query_error_keeps_its_text() {
    let wrapped = DbError::from(rusqlite::Error::InvalidQuery);
    assert_eq!(
        wrapped.to_string(),
        rusqlite::Error::InvalidQuery.to_string(),
        "the wrapper must not change the database's message"
    );
}
