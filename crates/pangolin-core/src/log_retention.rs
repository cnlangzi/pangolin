//! The log-retention cleanup worker (issue #406).
//!
//! The gateway writes three per-day JSONL side channels to disk: the
//! access log, the bot log and the referer log. The retention was
//! handed to logrotate / systemd-tmpfiles outside the gateway, so the
//! three directories grew without bound and the product had no knob
//! for it.
//!
//! This module is the gateway's own answer. The retention lives on
//! the `system_config` singleton row — the row the dashboard already
//! pushes, so one push carries it fleet-wide — and a background task
//! sweeps the three directories and deletes the files that fell out of
//! the window.
//!
//! Two rules shape the selection:
//!
//! * **the age comes from the file name**, not from the mtime: the
//!   file *is* that UTC day, while the mtime moves whenever a file
//!   is appended to or copied;
//! * **only `<prefix>-YYYY-MM-DD.jsonl` is a candidate**: every
//!   other file and every subdirectory of the log directories is left
//!   alone — the knownbots cache (`log.bot.cache_dir`) included.
//!
//! The worker never takes part in a request's decision: it is its own
//! task, and a failure inside it is a log line (AGENTS.md invariant
//! #5 and #6).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::{NaiveDate, Utc};
use tokio::sync::Notify;

use crate::types::SystemConfig;

/// The default retention of the access log, in days.
///
/// A week of access history: enough to answer "who was hitting the
/// gateway last Tuesday", short enough that the directory stays small
/// on a busy node.
pub const DEFAULT_LOG_ACCESS_RETENTION_DAYS: u32 = 7;

/// The default retention of the bot log, in days.
///
/// A month: the bot traffic is sparse, and its rows carry the
/// `Referer` header verbatim — the material wants the same care as a
/// credential store.
pub const DEFAULT_LOG_BOT_RETENTION_DAYS: u32 = 30;

/// The default retention of the referer log, in days.
///
/// A month, like the bot log: the referer rows are the sanitised
/// counterpart of the bot rows.
pub const DEFAULT_LOG_REFERER_RETENTION_DAYS: u32 = 30;

/// The default interval between two cleanup passes, in seconds.
///
/// An hour: an expired file is gone well inside the window an
/// operator expects, and the sweep itself is a handful of stat calls.
pub const DEFAULT_LOG_CLEANUP_INTERVAL_SECS: u64 = 3600;

/// The file-name prefix of the access log's per-day file.
pub const ACCESS_PREFIX: &str = "access";

/// The file-name prefix of the bot log's per-day file.
pub const BOT_PREFIX: &str = "bot";

/// The file-name prefix of the referer log's per-day file.
pub const REFERER_PREFIX: &str = "referer";

/// One stream's directory, its file-name prefix and its retention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionTarget {
    /// The directory the per-day files live in.
    pub dir: PathBuf,
    /// The file-name prefix of the stream (`access`, `bot` or
    /// `referer`).
    pub prefix: &'static str,
    /// How many days of files are kept. `0` means "keep them
    /// forever".
    pub days: u32,
}

/// The three log directories the cleanup worker sweeps.
///
/// The directories come from the YAML configuration and never change
/// at runtime; the retentions come from the `system_config` row and
/// do, so they are read once per pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Streams {
    /// The access log's directory (`log.access_log_dir`).
    pub access_dir: PathBuf,
    /// The bot log's directory (`log.bot.dir`).
    pub bot_dir: PathBuf,
    /// The referer log's directory (`log.referer.dir`).
    pub referer_dir: PathBuf,
}

impl Streams {
    /// The retention targets for the retention values of `cfg`.
    ///
    /// The mapping is one line per stream, so a fourth stream would
    /// be one more line here and nowhere else.
    pub fn targets(&self, cfg: &SystemConfig) -> Vec<RetentionTarget> {
        vec![
            RetentionTarget {
                dir: self.access_dir.clone(),
                prefix: ACCESS_PREFIX,
                days: cfg.log_access_retention_days,
            },
            RetentionTarget {
                dir: self.bot_dir.clone(),
                prefix: BOT_PREFIX,
                days: cfg.log_bot_retention_days,
            },
            RetentionTarget {
                dir: self.referer_dir.clone(),
                prefix: REFERER_PREFIX,
                days: cfg.log_referer_retention_days,
            },
        ]
    }
}

/// What one cleanup pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CleanupStats {
    /// How many files the pass deleted.
    pub deleted: usize,
    /// How many files the pass could not delete. They are retried on
    /// the next pass.
    pub failed: usize,
}

/// The per-day files in `dir` that are past the retention.
///
/// Only the files named `<prefix>-YYYY-MM-DD.jsonl` are candidates:
/// every other file and every subdirectory of the log directories is
/// left alone, the knownbots cache (`log.bot.cache_dir`) included.
/// A file is expired when `today_utc - file_date >= retain_days`, so
/// a retention of 7 days keeps today's file and the previous six.
///
/// A retention of `0` means "keep them forever": the list is empty
/// whatever the age of the files is. A directory that does not exist
/// (a fresh install that has written no file yet) is an empty list
/// too; a directory that cannot be read is a warning and an empty
/// list — the pass continues with the other two streams.
pub fn expired_files(dir: &Path, prefix: &str, today: NaiveDate, retain_days: u32) -> Vec<PathBuf> {
    if retain_days == 0 {
        // "Keep forever" — this stream is not swept at all.
        return Vec::new();
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // No directory yet: nothing was ever written there.
            return Vec::new();
        }
        Err(e) => {
            log::warn!(
                "log_retention: reading {} failed: {e} — the pass continues with the other streams",
                dir.display()
            );
            return Vec::new();
        }
    };
    let mut expired = Vec::new();
    for entry in entries.flatten() {
        // A directory is not a candidate — not even one that happens
        // to be named like a per-day file.
        match entry.file_type() {
            Ok(file_type) if file_type.is_file() => {}
            _ => continue,
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(date) = date_of(name.as_ref(), prefix) else {
            continue;
        };
        // The age is measured in whole days: the file *is* the UTC
        // day its name carries.
        let age = (today - date).num_days();
        if age >= i64::from(retain_days) {
            expired.push(entry.path());
        }
    }
    expired
}

/// The UTC date a per-day file name carries, or `None` when the name
/// is not one of the stream's files.
///
/// The name is `<prefix>-YYYY-MM-DD.jsonl`: the prefix, the date and
/// the suffix have to match exactly, so `access-2026-12-18.jsonl.bak`
/// and `notes.txt` are not candidates.
fn date_of(name: &str, prefix: &str) -> Option<NaiveDate> {
    let date_str = name
        .strip_prefix(prefix)?
        .strip_prefix('-')?
        .strip_suffix(".jsonl")?;
    NaiveDate::parse_from_str(date_str, "%Y-%m-%d").ok()
}

/// Delete the expired files of every target.
///
/// A file that is gone by the time it is deleted counts as deleted:
/// two generations overlap briefly during a graceful reload and may
/// pick the same file, and the second delete finds nothing. Every
/// other error is a failure — it is logged and retried on the next
/// pass, and it never reaches the forwarding path.
pub async fn cleanup_pass(targets: &[RetentionTarget], today: NaiveDate) -> CleanupStats {
    let mut stats = CleanupStats::default();
    for target in targets {
        // The scan is a blocking directory listing, so it runs on the
        // blocking pool: a directory with a long backlog does not
        // park a runtime worker thread — the one the proxy services
        // share — while it is read.
        let dir = target.dir.clone();
        let prefix = target.prefix;
        let days = target.days;
        let candidates =
            tokio::task::spawn_blocking(move || expired_files(&dir, prefix, today, days))
                .await
                .unwrap_or_default();
        for path in candidates {
            match delete_one(&path).await {
                Ok(()) => {
                    stats.deleted += 1;
                    // One line per file would be a flood on the
                    // first sweep over a long backlog — the pass
                    // summary below is the operator-facing record.
                    log::debug!("log_retention: deleted {}", path.display());
                }
                Err(e) => {
                    stats.failed += 1;
                    log::warn!(
                        "log_retention: deleting {} failed: {e} — the next pass retries it",
                        path.display()
                    );
                }
            }
        }
    }
    stats
}

/// Delete one file and say what happened.
///
/// A file that is already gone counts as deleted: two generations
/// overlap briefly during a graceful reload and may pick the same
/// file, and the second delete finds nothing. Every other error is a
/// failure — the next pass retries it.
async fn delete_one(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The periodic loop: a pass every `log_cleanup_interval_secs`, plus
/// a pass whenever the retention values are written.
///
/// The retention is read from the in-memory configuration — the
/// `ArcSwap<SystemConfig>` the app republishes — so the worker
/// never reads the row from SQLite and a dashboard push reaches it
/// like an admin save.
///
/// A cleanup interval of `0` turns the periodic sweep off: the files
/// are then only cleaned when the retention values are written.
pub async fn run(
    system_config: Arc<ArcSwap<SystemConfig>>,
    streams: Streams,
    signal: Arc<Notify>,
    shutdown: Arc<Notify>,
) {
    // The first pass runs right away: a gateway that was down for a
    // week comes back and finds the files that fell out of the
    // window already gone.
    pass(&system_config, &streams).await;
    loop {
        let cfg = system_config.load_full();
        let interval = Duration::from_secs(cfg.log_cleanup_interval_secs);
        if interval.is_zero() {
            // The periodic sweep is off — only a write of the
            // retention values wakes the worker.
            tokio::select! {
                _ = shutdown.notified() => break,
                _ = signal.notified() => {}
            }
        } else {
            tokio::select! {
                _ = shutdown.notified() => break,
                _ = signal.notified() => {}
                _ = tokio::time::sleep(interval) => {}
            }
        }
        pass(&system_config, &streams).await;
    }
}

/// One cleanup pass over the three streams.
async fn pass(system_config: &Arc<ArcSwap<SystemConfig>>, streams: &Streams) {
    let cfg = system_config.load_full();
    let targets = streams.targets(&cfg);
    let stats = cleanup_pass(&targets, Utc::now().date_naive()).await;
    if stats.deleted > 0 || stats.failed > 0 {
        log::info!(
            "log_retention: cleanup pass deleted {} file(s), {} failed",
            stats.deleted,
            stats.failed
        );
    }
}

#[cfg(test)]
mod tests;
