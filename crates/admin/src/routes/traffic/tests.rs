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
async fn traffic_page_renders_title() {
    let (_dir, app) = make_test_app();
    let resp = render(&app, "csrf", Lang::En).await.expect("render");
    assert_eq!(resp.status(), 200);
    let snap = (*app.traffic_snapshot()).clone();
    let html = TrafficPageTemplate {
        spark_bars: snap.spark_bars(),
        snap,
        csrf_token: "csrf".into(),
        active_nav: "traffic",
        lang: Lang::En,
    }
    .render()
    .expect("template");
    assert!(html.contains("Traffic"), "page title: {html}");
    assert!(html.contains("/api/traffic/kpis"), "{html}");
    assert!(
        html.contains("In-memory") || html.contains("in-memory"),
        "{html}"
    );
}

#[tokio::test]
async fn reset_redirects() {
    let (_dir, app) = make_test_app();
    let resp = handle_reset(&app).await.expect("reset");
    assert_eq!(resp.status(), 302);
    let loc = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(loc, "/traffic");
}
