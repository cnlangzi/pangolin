//! The per-node single-instance lock (issue #290).
//!
//! Two `pangolin-tun` processes that connect to the same gateway
//! under the same `name` on one machine fight over the same tunnel,
//! and the only symptom is on the gateway side — "the same name
//! connected twice". The tun therefore takes an **operating-system
//! lock** on a lock file at startup and holds it for its whole life; a
//! second process for the same node refuses to start and says which
//! process it is fighting with.
//!
//! The lock is per *node*, and a node is the pair `(server, name)`:
//! the same name on two gateways is two different nodes — one in each
//! gateway's `tun` table — and the two must not contend with each
//! other. The key that names the lock file is therefore derived from
//! both halves of the pair; see `GatewayEntry::lock_key` in the
//! configuration module, which is what the caller hands to
//! [`acquire`].
//!
//! The lock is a *file lock*, not a *lock file*: the kernel decides
//! who holds it. A process that crashes — or is killed with
//! `SIGKILL` — releases it immediately, and a lock file that outlives
//! its holder never blocks anybody. The file's *content* is
//! diagnostic only: the holder writes its PID there so that the
//! refused process can name it.
//!
//! The lock is taken with [`std::fs::File::try_lock`], which is
//! `flock(LOCK_EX | LOCK_NB)` on Unix and
//! `LockFileEx(LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY)`
//! on Windows. Both report the two failure modes apart — "somebody
//! else holds it" and "the system said no" — and the tun treats them
//! differently: a contended lock stops the process, a system error
//! only warns. See [`acquire`].

use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The prefix of a lock file's name.
const LOCK_FILE_PREFIX: &str = "pangolin-tun-";

/// The suffix of a lock file's name.
const LOCK_FILE_SUFFIX: &str = ".lock";

/// The width of the pid record in the lock file.
///
/// The record is a fixed width so that a holder always writes the
/// same number of bytes: the lock file keeps exactly one record, and
/// writing it never has to truncate anything.
const PID_RECORD_WIDTH: usize = 10;

/// The longest a lock key may be.
///
/// The key is derived from the node's `(server, name)` pair, so it is
/// longer than a tun name alone: the name, the gateway's address and
/// a hash of the address. 128 characters leave room for a
/// full-length name and a full-length address while keeping the lock
/// file's name well inside the 255 bytes a path component may have.
///
/// The configuration module builds the keys and budgets them against
/// this constant — it is public so that there is one bound and not
/// two that can drift apart. A key that does not fit is refused by
/// [`acquire`], and a refused key takes its gateway out of the run.
pub const MAX_LOCK_KEY: usize = 128;

/// The lock file a tun node uses inside `dir`.
///
/// The key has to be one the configuration loader accepts
/// (`^[a-z0-9_-]+$`, at most [`MAX_LOCK_KEY`] characters) —
/// [`acquire`] refuses anything else. This function only builds a
/// path; it does no I/O.
pub fn lock_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{LOCK_FILE_PREFIX}{key}{LOCK_FILE_SUFFIX}"))
}

/// Whether a lock key may be used as a lock file's name.
///
/// The configuration loader derives the key from the node's
/// `(server, name)` pair and guarantees it matches this rule; the
/// lock repeats it because its entry point is public and a key that
/// escaped the lock directory would put the lock somewhere else
/// entirely.
fn key_is_usable(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_LOCK_KEY
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// The per-node instance lock, held for as long as this value lives.
///
/// The kernel owns the lock, so it is released when the guard is
/// dropped *and* when the process dies however it dies — a crash and
/// a `kill -9` look the same to the next process.
#[derive(Debug)]
pub struct InstanceLock {
    /// The open lock file. The lock lives on this handle, so the
    /// handle has to stay alive as long as the lock does.
    file: File,
    /// The lock file's path — for the messages and for the operator.
    path: PathBuf,
}

impl InstanceLock {
    /// The lock file this lock is held on.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write this process's PID into the lock file.
    ///
    /// The PID is a diagnostic, never a claim: it says *which*
    /// process holds the lock and takes no part in the decision —
    /// the kernel's lock does. A stale PID left behind by a dead
    /// holder is therefore harmless.
    ///
    /// The record is a fixed width, so a holder always writes the
    /// same number of bytes and the lock file keeps exactly one
    /// record: nothing has to be truncated, and a record that is not
    /// ours can only lose the bytes we write.
    ///
    /// The record goes through the *same* handle that holds the
    /// lock. A Windows byte-range lock denies every other handle —
    /// including a second handle of this very process — access to the
    /// locked range, so a second handle could not write the record.
    fn record_holder_pid(&self) -> io::Result<()> {
        let record = format!("{:0width$}\n", std::process::id(), width = PID_RECORD_WIDTH);
        let mut file = &self.file;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(record.as_bytes())?;
        file.flush()
    }
}

/// Why the tun could not take its instance lock.
///
/// The variants are not the same kind of news. `Contended` says
/// another tun for this node is already running on this machine — a
/// local duplicate start — and that node's tunnel must not start.
/// `System` says the operating system refused the lock (an
/// unwritable directory, a missing permission, a full disk); it says
/// nothing at all about other processes, so the tunnel may keep
/// running without the single-instance guarantee.
#[derive(Debug)]
pub enum LockError {
    /// The lock key cannot be used as a lock file's name.
    ///
    /// The configuration loader derives the key and guarantees it
    /// matches the rule; the lock refuses it too, because a key that
    /// escaped the lock directory would put the lock somewhere else.
    ///
    /// The variant keeps its name from the flat configuration, where
    /// the key was the tun's name; renaming it would break the `tun`
    /// library's public API for no gain.
    InvalidName {
        /// The key that was refused.
        key: String,
    },
    /// Another process holds the lock for this tun node.
    Contended {
        /// The lock key the lock belongs to.
        key: String,
        /// The lock file that is held.
        path: PathBuf,
        /// The PID the holder recorded in the lock file, when it could
        /// be read.
        ///
        /// The record is written by the holder *after* it takes the
        /// lock, so it can be out of date: a contender that lost the
        /// race in that window reads the previous holder's record. A
        /// Windows byte-range lock also denies every *other* process
        /// access to the locked range, so the PID is usually missing
        /// there. The message says so instead of guessing.
        holder_pid: Option<u32>,
    },
    /// The system refused the lock for a reason that has nothing to do
    /// with other processes.
    System {
        /// The lock key the lock belongs to.
        key: String,
        /// The lock file that could not be taken.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockError::InvalidName { key } => write!(
                f,
                "'{key}' is not a usable lock key — it must match ^[a-z0-9_-]+$ and be at most {MAX_LOCK_KEY} characters"
            ),
            LockError::Contended {
                key,
                path,
                holder_pid,
            } => {
                write!(
                    f,
                    "another pangolin-tun process already holds the instance lock for the tun node '{key}' (lock file {})",
                    path.display()
                )?;
                match holder_pid {
                    Some(pid) => write!(
                        f,
                        ", held by pid {pid} (the pid recorded in the lock file — it may be out of date)"
                    ),
                    None => write!(f, ", held by a process whose pid could not be read"),
                }
            }
            LockError::System { key, path, source } => write!(
                f,
                "the instance lock for the tun node '{key}' could not be taken (lock file {}): {source}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LockError::System { source, .. } => Some(source),
            LockError::Contended { .. } | LockError::InvalidName { .. } => None,
        }
    }
}

/// Take the instance lock for the tun node `key` inside `dir`.
///
/// The lock is held for as long as the returned guard lives — the
/// caller keeps it alive for the whole run of the process. The
/// directory is created when it does not exist.
///
/// The failure modes are kept apart on purpose:
///
/// * [`LockError::Contended`] — another process holds the lock. The
///   caller must not start *that* tunnel: it is a local duplicate
///   start.
/// * [`LockError::System`] — the system refused the lock. The caller
///   may keep running: the single-instance guarantee is lost, but the
///   tunnel still works.
/// * [`LockError::InvalidName`] — the key cannot be used as a file
///   name. The caller must not start: the configuration is wrong.
pub fn acquire(dir: &Path, key: &str) -> Result<InstanceLock, LockError> {
    if !key_is_usable(key) {
        return Err(LockError::InvalidName {
            key: key.to_string(),
        });
    }
    let path = lock_path(dir, key);

    if let Err(source) = fs::create_dir_all(dir) {
        return Err(LockError::System {
            key: key.to_string(),
            path,
            source,
        });
    }

    // Read-write, because the holder records its PID in the file; the
    // lock itself does not need the write access. The file is never
    // truncated on open — it may carry the previous holder's record.
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    // `O_NOFOLLOW`: the lock directory may be one anybody can write
    // (the `/tmp` fallback is), and a symlink planted under the lock
    // file's name would send the lock — and the pid record — into
    // whatever it points at. Refusing to follow it keeps the lock on
    // the file the tun means to lock. Windows has no equivalent flag,
    // but its default lock directory lives in the user's own profile,
    // which nobody else can write.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(source) => {
            return Err(LockError::System {
                key: key.to_string(),
                path,
                source,
            });
        }
    };

    match file.try_lock() {
        Ok(()) => {
            let lock = InstanceLock { file, path };
            // The PID is a diagnostic: a failure to record it must
            // not cost the operator the lock. It is worth a warning
            // though — a second process will not be able to name the
            // holder it is fighting with.
            if let Err(e) = lock.record_holder_pid() {
                log::warn!(
                    "instance lock {}: the holder's pid could not be recorded: {e} — a process that finds the lock held cannot name its holder",
                    lock.path.display()
                );
            }
            Ok(lock)
        }
        Err(TryLockError::WouldBlock) => Err(LockError::Contended {
            key: key.to_string(),
            path,
            holder_pid: read_holder_pid(&file),
        }),
        Err(TryLockError::Error(source)) => Err(LockError::System {
            key: key.to_string(),
            path,
            source,
        }),
    }
}

/// Read the PID the holder recorded in the lock file.
///
/// Returns `None` when the file carries no readable PID. The record
/// is a diagnostic: a Windows byte-range lock denies other processes
/// access to the locked range, so the file cannot be read there while
/// the lock is held.
fn read_holder_pid(file: &File) -> Option<u32> {
    let mut file = file;
    let mut record = String::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    // The record is a fixed-width number; a few bytes past it are
    // enough, and the bound keeps a file that is not ours from being
    // read to its end.
    file.take((PID_RECORD_WIDTH + 2) as u64)
        .read_to_string(&mut record)
        .ok()?;
    record.lines().next()?.trim().parse().ok()
}

#[cfg(test)]
mod tests;
