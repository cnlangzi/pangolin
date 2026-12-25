//! The log-retention cleanup worker (issue #406).
//!
//! The rules the worker deletes by are pinned here: which files are
//! candidates, how old a file has to be, and what a retention of zero
//! means.

use std::path::Path;

use chrono::NaiveDate;

use super::*;

/// The day the assertions are anchored on.
fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 25).expect("a valid date")
}

/// Write a file into `dir` and answer its path.
fn write_file(dir: &Path, name: &str) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).expect("create the log directory");
    let path = dir.join(name);
    std::fs::write(&path, "{}\n").expect("write the log file");
    path
}

/// The names of the files `expired_files` picked.
fn expired_names(dir: &Path, prefix: &str, retain_days: u32) -> Vec<String> {
    let mut names: Vec<String> = expired_files(dir, prefix, today(), retain_days)
        .into_iter()
        .map(|path| {
            path.file_name()
                .expect("a file name")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// A retention of 7 days keeps today's file and the previous six, and
/// deletes the seventh-oldest one (issue #406, R3).
///
/// The rule is `today - file_date >= retention`, so a retention of
/// 7 days keeps exactly 7 files.
#[test]
fn a_retention_of_seven_days_keeps_today_and_the_previous_six() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let kept = write_file(dir.path(), "access-2026-12-19.jsonl");
    let expired = write_file(dir.path(), "access-2026-12-18.jsonl");
    write_file(dir.path(), "access-2026-12-25.jsonl");

    let expired_list = expired_names(dir.path(), ACCESS_PREFIX, 7);

    assert_eq!(
        expired_list,
        vec!["access-2026-12-18.jsonl".to_string()],
        "the file that is exactly seven days old is expired"
    );
    assert!(kept.exists(), "the file that is six days old is kept");
    assert!(expired.exists(), "the expired file is still on disk");
}

/// A retention of zero means "keep them forever": no file of that
/// stream is a candidate, whatever its age (issue #406, R2).
#[test]
fn a_retention_of_zero_keeps_every_file() {
    let dir = tempfile::tempdir().expect("a temp dir");
    write_file(dir.path(), "access-2026-01-01.jsonl");
    write_file(dir.path(), "access-2026-12-18.jsonl");

    assert!(
        expired_names(dir.path(), ACCESS_PREFIX, 0).is_empty(),
        "a retention of zero keeps the files forever"
    );
}

/// Only the per-day files are candidates: a backup beside them, a
/// note and a subdirectory are not (issue #406, R4).
#[test]
fn only_the_per_day_files_are_candidates() {
    let dir = tempfile::tempdir().expect("a temp dir");
    write_file(dir.path(), "access-2026-12-18.jsonl");
    write_file(dir.path(), "access-2026-12-18.jsonl.bak");
    write_file(dir.path(), "notes.txt");
    write_file(dir.path(), "bot-2026-12-18.jsonl");
    let cache = dir.path().join("cache");
    write_file(&cache, "ips.txt");

    assert_eq!(
        expired_names(dir.path(), ACCESS_PREFIX, 7),
        vec!["access-2026-12-18.jsonl".to_string()],
        "only the access log's own per-day file is a candidate"
    );
    assert!(
        dir.path().join("access-2026-12-18.jsonl.bak").exists(),
        "a backup beside the per-day files survives"
    );
    assert!(dir.path().join("notes.txt").exists(), "a note survives");
    assert!(
        dir.path().join("bot-2026-12-18.jsonl").exists(),
        "another stream's file is not this stream's candidate"
    );
    assert!(
        cache.join("ips.txt").exists(),
        "the knownbots cache is never a candidate"
    );
}

/// A directory that does not exist is an empty list, not an error: a
/// fresh install has written no file yet (issue #406).
#[test]
fn a_missing_directory_is_an_empty_list() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let missing = dir.path().join("never-written");

    assert!(
        expired_files(&missing, ACCESS_PREFIX, today(), 7).is_empty(),
        "a directory that does not exist is not an error"
    );
}

/// The cleanup pass deletes the expired files and keeps the rest.
#[tokio::test]
async fn the_cleanup_pass_deletes_the_expired_files_only() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let expired = write_file(dir.path(), "access-2026-12-18.jsonl");
    let kept = write_file(dir.path(), "access-2026-12-24.jsonl");
    let backup = write_file(dir.path(), "access-2026-12-18.jsonl.bak");

    let stats = cleanup_pass(
        &[RetentionTarget {
            dir: dir.path().to_path_buf(),
            prefix: ACCESS_PREFIX,
            days: 7,
        }],
        today(),
    )
    .await;

    assert_eq!(stats.deleted, 1, "one file was deleted");
    assert_eq!(stats.failed, 0, "nothing failed");
    assert!(!expired.exists(), "the expired file is gone");
    assert!(kept.exists(), "the file inside the window is kept");
    assert!(backup.exists(), "the backup beside it is kept");
}

/// One stream's retention of zero does not stop the other two from
/// being cleaned (issue #406, R2).
#[tokio::test]
async fn a_retention_of_zero_does_not_stop_the_other_streams() {
    let root = tempfile::tempdir().expect("a temp dir");
    let access_dir = root.path().join("access");
    let bot_dir = root.path().join("bots");
    let referer_dir = root.path().join("referers");
    let access_file = write_file(&access_dir, "access-2026-01-01.jsonl");
    let bot_file = write_file(&bot_dir, "bot-2026-01-01.jsonl");
    let referer_file = write_file(&referer_dir, "referer-2026-01-01.jsonl");

    let stats = cleanup_pass(
        &[
            RetentionTarget {
                dir: access_dir.clone(),
                prefix: ACCESS_PREFIX,
                days: 0,
            },
            RetentionTarget {
                dir: bot_dir.clone(),
                prefix: BOT_PREFIX,
                days: 7,
            },
            RetentionTarget {
                dir: referer_dir.clone(),
                prefix: REFERER_PREFIX,
                days: 7,
            },
        ],
        today(),
    )
    .await;

    assert_eq!(stats.deleted, 2, "the two other streams were cleaned");
    assert!(
        access_file.exists(),
        "the stream with a retention of 0 is kept"
    );
    assert!(!bot_file.exists(), "the bot log's expired file is gone");
    assert!(
        !referer_file.exists(),
        "the referer log's expired file is gone"
    );
}

/// A file that is gone by the time it is deleted counts as deleted:
/// two generations overlap briefly during a graceful reload and may
/// pick the same file (issue #406).
#[tokio::test]
async fn a_file_that_is_already_gone_counts_as_deleted() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("access-2026-12-18.jsonl");

    // The file is gone before the delete: the second of two
    // overlapping generations picked the same file.
    assert!(
        delete_one(&path).await.is_ok(),
        "a file that is already gone is not a failure"
    );
}

/// The retention of a stream comes from the configuration row, and the
/// directory from the YAML configuration: the two live in different
/// places and neither is guessed (issue #406).
#[test]
fn the_targets_pair_every_stream_with_its_own_retention() {
    let streams = Streams {
        access_dir: "/var/log/access".into(),
        bot_dir: "/var/log/bots".into(),
        referer_dir: "/var/log/referers".into(),
    };
    let cfg = SystemConfig {
        provider: crate::provider::ProviderKey::Direct,
        pgl_headers_enabled: true,
        client_ip_header: None,
        client_country_header: None,
        client_region_header: None,
        origin_guard_enabled: false,
        log_access_retention_days: 7,
        log_bot_retention_days: 30,
        log_referer_retention_days: 14,
        log_cleanup_interval_secs: 3600,
        revision: 1,
        synced_revision: 0,
        updated_at: chrono::Utc::now(),
    };

    let targets = streams.targets(&cfg);

    assert_eq!(targets.len(), 3, "one target per stream");
    assert_eq!(targets[0].prefix, ACCESS_PREFIX);
    assert_eq!(targets[0].dir, Path::new("/var/log/access"));
    assert_eq!(targets[0].days, 7);
    assert_eq!(targets[1].prefix, BOT_PREFIX);
    assert_eq!(targets[1].days, 30);
    assert_eq!(targets[2].prefix, REFERER_PREFIX);
    assert_eq!(targets[2].days, 14);
}

/// Today's file is never a candidate: its age is zero and the
/// smallest retention is one (issue #406).
#[test]
fn todays_file_is_never_expired() {
    let dir = tempfile::tempdir().expect("a temp dir");
    write_file(dir.path(), "access-2026-12-25.jsonl");

    assert!(
        expired_names(dir.path(), ACCESS_PREFIX, 1).is_empty(),
        "the file of today is never a candidate"
    );
}

/// The date in the name decides, not the mtime: a file that was
/// touched today but carries an old date is still expired (issue
/// #406).
#[test]
fn the_age_comes_from_the_file_name_and_not_from_the_mtime() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = write_file(dir.path(), "access-2026-12-18.jsonl");
    // Touch the file: its mtime is now, its date in the name is not.
    touch(&path);

    assert_eq!(
        expired_names(dir.path(), ACCESS_PREFIX, 7),
        vec!["access-2026-12-18.jsonl".to_string()],
        "the date in the name decides the age"
    );
}

/// Set a file's modification time to now.
///
/// The timestamp is not what the worker reads — the point of the test
/// is only that a *touched* file is still expired, so the newest
/// possible mtime is enough.
fn touch(path: &Path) {
    let file = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open the file");
    file.set_modified(std::time::SystemTime::now())
        .expect("set the mtime");
}

/// The documented defaults are the ones the row carries after the
/// migration (issue #406, R1).
#[test]
fn the_documented_defaults_are_the_ones_the_row_carries() {
    assert_eq!(DEFAULT_LOG_ACCESS_RETENTION_DAYS, 7);
    assert_eq!(DEFAULT_LOG_BOT_RETENTION_DAYS, 30);
    assert_eq!(DEFAULT_LOG_REFERER_RETENTION_DAYS, 30);
    assert_eq!(DEFAULT_LOG_CLEANUP_INTERVAL_SECS, 3600);
}
