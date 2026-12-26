use super::*;
use pangolin_core::CertManager;
use pangolin_core::config::Config;
use tempfile::TempDir;

fn make_test_app() -> (TempDir, Arc<App>) {
    let dir = TempDir::new().expect("tempdir");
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

/// A gateway without a cache answers with zeros, not with an
/// error: the card has to render either way.
#[tokio::test]
async fn the_card_renders_without_a_cache() {
    let (_dir, app) = make_test_app();
    let resp = api_card(&app, "csrf-token", Lang::En).await.expect("card");
    assert_eq!(resp.status(), 200);
    let body = resp.into_body();
    let bytes = http_body_util::BodyExt::collect(body)
        .await
        .expect("body")
        .to_bytes();
    let html = String::from_utf8_lossy(&bytes).into_owned();
    assert!(html.contains("Edge cache"), "{html}");
    assert!(html.contains("Clear cache"), "{html}");
    assert!(html.contains("data-cache=\"hits\""), "{html}");
}

/// The card's button carries a usable CSRF token.
///
/// The dashboard replaces the card with this fragment every two
/// seconds, so a placeholder left in the fragment would break the
/// "clear the cache" button two seconds after the page was
/// loaded (issue #260).
#[tokio::test]
async fn the_card_substitutes_the_csrf_token() {
    let (_dir, app) = make_test_app();
    let resp = api_card(&app, "abc123", Lang::En).await.expect("card");
    let body = resp.into_body();
    let bytes = http_body_util::BodyExt::collect(body)
        .await
        .expect("body")
        .to_bytes();
    let html = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        !html.contains("__CSRF__"),
        "the placeholder must be substituted: {html}"
    );
    assert!(html.contains("abc123"), "{html}");
}

/// The clear answers with JSON and reports that there was no
/// cache to clear.
#[tokio::test]
async fn clearing_without_a_cache_reports_that_nothing_was_cleared() {
    let (_dir, app) = make_test_app();
    let resp = handle_clear(&app).await.expect("clear");
    assert_eq!(resp.status(), 200);
    let body = resp.into_body();
    let bytes = http_body_util::BodyExt::collect(body)
        .await
        .expect("body")
        .to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("the answer is JSON");
    assert_eq!(json["status"], "ok");
    assert_eq!(json["cleared"], false);
}

/// The catalog page needs a session.
///
/// The cache is an operator's surface: the page lists what the cache
/// holds, and the page's delete actions remove it. An anonymous
/// request is answered with a redirect to the login page (issue #418).
#[tokio::test]
async fn the_cache_page_needs_a_session() {
    let (_dir, app) = make_test_app();
    let sessions = crate::state::SessionStore::default();
    let resp = crate::handle(
        app,
        &sessions,
        "/cache",
        "GET",
        None,
        None,
        Bytes::new(),
        Bytes::new(),
    )
    .await
    .expect("the dispatch answers");
    assert_eq!(
        resp.status(),
        http::StatusCode::FOUND,
        "the page must redirect to the login page"
    );
    let location = resp
        .headers()
        .get(http::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        location.contains("/login"),
        "the redirect must point to the login page: {location}"
    );
}

/// The catalog's table fragment needs a session, too.
#[tokio::test]
async fn the_cache_entries_fragment_needs_a_session() {
    let (_dir, app) = make_test_app();
    let sessions = crate::state::SessionStore::default();
    let resp = crate::handle(
        app,
        &sessions,
        "/api/cache/entries",
        "GET",
        None,
        None,
        Bytes::new(),
        Bytes::new(),
    )
    .await
    .expect("the dispatch answers");
    assert_eq!(
        resp.status(),
        http::StatusCode::FOUND,
        "the fragment must redirect to the login page"
    );
}

/// The purge needs a session, too.
///
/// The deletion is the cache's most powerful action: an anonymous
/// request is answered with a redirect to the login page, and
/// nothing is removed (issue #418).
#[tokio::test]
async fn the_purge_needs_a_session() {
    let (_dir, app) = make_test_app();
    let sessions = crate::state::SessionStore::default();
    let resp = crate::handle(
        app,
        &sessions,
        "/cache/purge",
        "POST",
        None,
        None,
        Bytes::new(),
        Bytes::from_static(b"scope=entry&digest=00"),
    )
    .await
    .expect("the dispatch answers");
    assert_eq!(
        resp.status(),
        http::StatusCode::FOUND,
        "the purge must redirect to the login page"
    );
    let location = resp
        .headers()
        .get(http::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        location.contains("/login"),
        "the redirect must point to the login page: {location}"
    );
}

/// A purge without a valid CSRF token is refused.
///
/// The session is there, the token is not: the request is refused with
/// a `403` and nothing is removed (issue #418).
#[tokio::test]
async fn the_purge_needs_a_csrf_token() {
    let (_dir, app) = make_test_app();
    let sessions = crate::state::SessionStore::default();
    let (token, _csrf) = sessions.create_session("admin").await;
    let cookie = crate::state::make_session_cookie(&token);
    let resp = crate::handle(
        app,
        &sessions,
        "/cache/purge",
        "POST",
        Some(&cookie),
        None,
        Bytes::new(),
        Bytes::from_static(b"scope=entry&digest=00"),
    )
    .await
    .expect("the dispatch answers");
    assert_eq!(
        resp.status(),
        http::StatusCode::FORBIDDEN,
        "a purge without the token must be refused"
    );
}

/// The catalog page renders for a gateway without a cache.
///
/// There is nothing to list, but the page still renders: the operator
/// learns that the cache is off instead of hitting an error
/// (issue #418).
#[tokio::test]
async fn the_page_renders_without_a_cache() {
    let (_dir, app) = make_test_app();
    let resp = render(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("the page");
    assert_eq!(resp.status(), 200);
    let body = resp.into_body();
    let bytes = http_body_util::BodyExt::collect(body)
        .await
        .expect("body")
        .to_bytes();
    let html = String::from_utf8_lossy(&bytes).into_owned();
    assert!(html.contains("Edge cache"), "{html}");
    assert!(html.contains("Clear cache"), "{html}");
}

/// The catalog's table fragment answers with an empty table when the
/// cache is off.
#[tokio::test]
async fn the_entries_fragment_is_empty_without_a_cache() {
    let (_dir, app) = make_test_app();
    let resp = api_entries(&app, "csrf-token", b"", Lang::En)
        .await
        .expect("the fragment");
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get(http::header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store"),
        "the fragment is a snapshot and must not be cached"
    );
    let body = resp.into_body();
    let bytes = http_body_util::BodyExt::collect(body)
        .await
        .expect("body")
        .to_bytes();
    let html = String::from_utf8_lossy(&bytes).into_owned();
    // A gateway without a cache has nothing to list, and the page
    // says so: the fragment does not claim that a filter missed.
    assert!(
        !html.contains("No cached object matches this filter."),
        "{html}"
    );
    assert!(
        html.contains("Objects"),
        "the totals are still there: {html}"
    );
}

/// A purge of a gateway without a cache removes nothing and does not
/// fail.
#[tokio::test]
async fn a_purge_without_a_cache_reports_that_nothing_was_removed() {
    let (_dir, app) = make_test_app();
    let resp = handle_purge(&app, "csrf-token", b"scope=entry&digest=00", Lang::En)
        .await
        .expect("the purge");
    assert_eq!(resp.status(), 200);
}

/// The filters are read from the request's parameters.
#[test]
fn the_filters_are_read_from_the_parameters() {
    let query = query_from(
        b"host=example.com&path=%2Fassets&tier=disk&sort=last_used&page=3",
        "",
    );
    assert_eq!(query.host.as_deref(), Some("example.com"));
    assert_eq!(query.path.as_deref(), Some("/assets"));
    assert_eq!(query.tier, Some(CacheTier::Disk));
    assert_eq!(query.sort, CacheEntrySort::LastUsed);
    assert_eq!(query.page, 3);

    // An empty query lists everything.
    let empty = query_from(b"", "");
    assert!(empty.host.is_none());
    assert!(empty.path.is_none());
    assert!(empty.tier.is_none());
    assert_eq!(empty.sort, CacheEntrySort::Size);
    assert_eq!(empty.page, 0);
}

/// The page carries the CSRF token as a field.
///
/// The token is **not** a placeholder the page substitutes: the table
/// renders the cache's own labels, and a path that carries the
/// literal `__CSRF__` would otherwise have the session's token
/// written into it (issue #418).
#[tokio::test]
async fn the_page_carries_the_csrf_token_as_a_field() {
    let (_dir, app) = make_test_app();
    let resp = render(&app, "abc123", b"", Lang::En)
        .await
        .expect("the page");
    let body = resp.into_body();
    let bytes = http_body_util::BodyExt::collect(body)
        .await
        .expect("body")
        .to_bytes();
    let html = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        html.contains("abc123"),
        "the token must be in the button: {html}"
    );
    assert!(
        !html.contains("__CSRF__"),
        "the page must not carry the placeholder: {html}"
    );
}

/// The pagination reaches every page.
///
/// The window around the current page is bounded, but the first and
/// the last are in it: a page the operator cannot reach is a page
/// that does not exist (issue #418).
#[test]
fn the_pagination_reaches_the_last_page() {
    let query = CacheEntryQuery {
        page: 20,
        ..Default::default()
    };
    let links = page_links(&query, 40, Lang::En);
    let numbers: Vec<usize> = links.iter().map(|link| link.number).collect();
    assert!(
        numbers.contains(&0),
        "the first page must be reachable: {numbers:?}"
    );
    assert!(
        numbers.contains(&39),
        "the last page must be reachable: {numbers:?}"
    );
    assert!(
        numbers.contains(&19),
        "the previous page must be reachable: {numbers:?}"
    );
    assert!(
        numbers.contains(&21),
        "the next page must be reachable: {numbers:?}"
    );
    // The window stays bounded: a thousand pages do not render a
    // thousand links.
    assert!(
        links.len() <= 9,
        "the pagination must stay bounded: {numbers:?}"
    );
}

/// The site's domain literals come from the live routing index.
#[tokio::test]
async fn the_site_domains_come_from_the_index() {
    let (_dir, app) = make_test_app();
    // A site that is not in the index has no domains.
    assert!(
        site_domains(&app, "nothing").is_empty(),
        "a site that is not in the index removes nothing"
    );
}
