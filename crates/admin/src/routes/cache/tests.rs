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
