//! The log-retention cleanup worker (issue #406).
//!
//! The gateway deletes the per-day JSONL files that fell out of the
//! retention window: a file the operator's retention no longer keeps
//! is gone within seconds of the save, and the file of today is still
//! there.
//!
//! Prerequisite: `make build` (or `cargo build --release -p ngx -p tun`).

use std::time::Duration;

use chrono::NaiveDate;

use crate::admin_harness::AdminClient;
use crate::harness::{NgxProcess, init_pangolin_db};

/// The access log's directory of the running gateway.
///
/// The binary runs with its working directory in the test's tempdir,
/// so the default `./logs/access` lands there.
fn access_log_dir(ngx: &NgxProcess) -> std::path::PathBuf {
    ngx.work_dir().join("logs/access")
}

/// Plant a per-day file in the access log's directory.
fn plant(dir: &std::path::Path, date: NaiveDate) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).expect("create the access log directory");
    let path = dir.join(format!("access-{date}.jsonl"));
    std::fs::write(&path, "{}\n").expect("plant the log file");
    path
}

/// Wait until `path` is gone, or the budget runs out.
///
/// The worker is woken by the write of the retention, so the file is
/// gone within seconds — the budget is generous because the binary
/// may be busy.
async fn wait_for_removal(path: &std::path::Path) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if !path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    !path.exists()
}

/// The saved retention applies at once: the expired file is gone and
/// the file of today is still there (issue #406, R7/R8).
///
/// The planted file is three days old: inside the default window of
/// seven days, so the pass that runs at the start-up leaves it alone,
/// and outside the window of one day the operator is about to save.
#[tokio::test]
async fn the_gateway_deletes_an_expired_file_after_the_operator_saves_a_retention() {
    let ngx = NgxProcess::start(init_pangolin_db).await;
    let dir = access_log_dir(&ngx);
    let today = chrono::Utc::now().date_naive();
    let expired = plant(&dir, today - chrono::Duration::days(3));
    let current = plant(&dir, today);
    // Before the save the file is still there: the default retention
    // of seven days keeps a three-day-old file.
    assert!(expired.exists(), "the file is there before the save");

    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();
    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    let resp = client
        .post_form(
            "/settings",
            &[
                ("provider", "direct"),
                ("log_access_retention_days", "1"),
                ("_csrf", &csrf),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        302,
        "the saved retention is accepted"
    );

    assert!(
        wait_for_removal(&expired).await,
        "the file that fell out of the retention window is gone"
    );
    assert!(current.exists(), "the file of today is still there");
}

/// A retention of zero keeps the files forever (issue #406, R2).
///
/// The operator switches the retention off, and the file that is a
/// year old survives the pass the write triggers.
#[tokio::test]
async fn a_retention_of_zero_keeps_the_old_files() {
    let ngx = NgxProcess::start(init_pangolin_db).await;
    let dir = access_log_dir(&ngx);
    let today = chrono::Utc::now().date_naive();
    let old = plant(&dir, today - chrono::Duration::days(365));

    let client = AdminClient::new(&ngx);
    client.login("admin", "admin").await.unwrap();
    let csrf = client
        .csrf_token(&client.get("/settings").await.unwrap().text().await.unwrap())
        .expect("csrf on /settings");

    let resp = client
        .post_form(
            "/settings",
            &[
                ("provider", "direct"),
                ("log_access_retention_days", "0"),
                ("_csrf", &csrf),
            ],
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 302, "the save is accepted");

    // The pass the write triggers runs right away; give it a moment
    // and check that the file is still there.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(old.exists(), "a retention of zero keeps the files forever");
}
