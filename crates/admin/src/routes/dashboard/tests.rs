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

#[tokio::test]
async fn the_dashboard_shows_the_blocked_clients_panel() {
    let (_dir, app) = make_test_app();
    let resp = render(&app, "csrf", Lang::En).await.expect("render");
    assert_eq!(resp.status(), 200);
    let body = resp.into_body();
    let bytes = http_body_util::BodyExt::collect(body)
        .await
        .expect("body")
        .to_bytes();
    let html = String::from_utf8_lossy(&bytes).into_owned();
    assert!(html.contains("Blocked clients"), "{html}");
    assert!(html.contains("/api/ratelimit/blocked"), "{html}");
    assert!(
        html.contains(Lang::En.t("dashboard.blocked.empty").as_ref()),
        "the empty state must be rendered: {html}"
    );
}
