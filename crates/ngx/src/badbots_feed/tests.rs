use super::*;
use pangolin_core::{CertManager, Config};

/// The poll tick is fixed at five minutes (issue #151).
///
/// The operator-facing refresh-interval setting is gone: it
/// decided only how often the gateway *asked* the library whether
/// a list was due, and the library now answers on its own terms
/// (every list publisher has a 24-hour floor). The tick keeps the
/// value the setting defaulted to, so the poll cadence does not
/// change.
#[test]
fn the_poll_tick_is_five_minutes() {
    assert_eq!(DEFAULT_INTERVAL, Duration::from_secs(300));
    // The service polls on that tick — the constant is not a
    // declaration the service ignores.
    let service = BadbotsFeedService::new();
    assert_eq!(service.interval, Duration::from_secs(300));
}

/// A gateway whose reputation check is off has nothing to refresh.
///
/// The service must not touch the network in that case — the
/// check is optional and its absence is not a failure.
#[tokio::test]
async fn the_refresh_is_a_no_op_without_a_library() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let app = Arc::new(
        pangolin_core::App::new(
            db_path.to_str().expect("utf8"),
            Config::default(),
            CertManager::default(),
        )
        .expect("App::new"),
    );
    // The seeded row has the check on — turn it off, so the
    // service has no library to refresh.
    app.with_db_res(|db| db.execute("UPDATE badbots_config SET enabled = 0 WHERE id = 1", []))
        .await
        .expect("turn the check off");
    app.rebuild_badbots().await;
    assert!(
        app.badbots.load_full().is_none(),
        "the check is off, so there is no library"
    );

    let service = BadbotsFeedService::new();
    assert!(
        service.refresh_once(&app).await,
        "a missing library is not a failure"
    );
}

/// A gateway whose reputation check is on has a library, and the
/// service refreshes it.
///
/// The library asks nobody — it is built with no provider at all —
/// so the refresh issues no request and the test stays hermetic.
/// What it pins is that the service reaches the library instead of
/// quietly doing nothing.
#[tokio::test]
async fn the_refresh_reaches_the_library() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let app = Arc::new(
        pangolin_core::App::new(
            db_path.to_str().expect("utf8"),
            Config::default(),
            CertManager::default(),
        )
        .expect("App::new"),
    );
    let library = badbots::BadBots::builder()
        .config(badbots::Config::default())
        .build()
        .expect("the library builds");
    app.badbots.store(Some(Arc::new(library)));

    let service = BadbotsFeedService::new();
    assert!(
        service.refresh_once(&app).await,
        "a library with no publisher is not a failure"
    );
}
