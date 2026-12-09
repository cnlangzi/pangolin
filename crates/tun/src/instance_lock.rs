//! The per-name single-instance lock (issue #290).
//!
//! Two `pangolin-tun` processes that share a `name` on one machine
//! fight over the same tunnel, and the only symptom is on the gateway
//! side — "the same name connected twice". The tun therefore takes an
//! **operating-system lock** on a per-name lock file at startup and
//! holds it for its whole life; a second process for the same name
//! refuses to start and says which process it is fighting with.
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

/// The lock file a tun `name` uses inside `dir`.
///
/// The name has to be one the configuration loader accepts
/// (`^[a-z0-9_-]+$`, at most 32 characters) — [`acquire`] refuses
/// anything else. This function only builds a path; it does no I/O.
pub fn lock_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{LOCK_FILE_PREFIX}{name}{LOCK_FILE_SUFFIX}"))
}

/// Whether a tun `name` may be used as a lock file's name.
///
/// The configuration loader enforces the same rule before the tun
/// starts; the lock repeats it because its entry point is public and
/// a name that escaped the lock directory would put the lock
/// somewhere else entirely.
fn name_is_usable(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// The per-name instance lock, held for as long as this value lives.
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
/// another tun for this name is already running on this machine — a
/// local duplicate start — and the process must not start. `System`
/// says the operating system refused the lock (an unwritable
/// directory, a missing permission, a full disk); it says nothing at
/// all about other processes, so the tunnel may keep running without
/// the single-instance guarantee.
#[derive(Debug)]
pub enum LockError {
    /// The tun name cannot be used as a lock file's name.
    ///
    /// The configuration loader refuses such a name before the tun
    /// starts; the lock refuses it too, because a name that escaped
    /// the lock directory would put the lock somewhere else.
    InvalidName {
        /// The name that was refused.
        name: String,
    },
    /// Another process holds the lock for this tun name.
    Contended {
        /// The tun name the lock belongs to.
        name: String,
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
        /// The tun name the lock belongs to.
        name: String,
        /// The lock file that could not be taken.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockError::InvalidName { name } => write!(
                f,
                "'{name}' is not a usable tun name — it must match ^[a-z0-9_-]+$ and be at most 32 characters"
            ),
            LockError::Contended {
                name,
                path,
                holder_pid,
            } => {
                write!(
                    f,
                    "another pangolin-tun process already holds the instance lock for tun name '{name}' (lock file {})",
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
            LockError::System { name, path, source } => write!(
                f,
                "the instance lock for tun name '{name}' could not be taken (lock file {}): {source}",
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

/// Take the instance lock for the tun `name` inside `dir`.
///
/// The lock is held for as long as the returned guard lives — the
/// caller keeps it alive for the whole run of the process. The
/// directory is created when it does not exist.
///
/// The failure modes are kept apart on purpose:
///
/// * [`LockError::Contended`] — another process holds the lock. The
///   caller must not start the tunnel: that is a local duplicate
///   start.
/// * [`LockError::System`] — the system refused the lock. The caller
///   may keep running: the single-instance guarantee is lost, but the
///   tunnel still works.
/// * [`LockError::InvalidName`] — the name cannot be used as a file
///   name. The caller must not start: the configuration is wrong.
pub fn acquire(dir: &Path, name: &str) -> Result<InstanceLock, LockError> {
    if !name_is_usable(name) {
        return Err(LockError::InvalidName {
            name: name.to_string(),
        });
    }
    let path = lock_path(dir, name);

    if let Err(source) = fs::create_dir_all(dir) {
        return Err(LockError::System {
            name: name.to_string(),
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
                name: name.to_string(),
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
            name: name.to_string(),
            path,
            holder_pid: read_holder_pid(&file),
        }),
        Err(TryLockError::Error(source)) => Err(LockError::System {
            name: name.to_string(),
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
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    /// The lock file is named after the tun, so an operator can tell
    /// the locks apart in a directory that holds several of them.
    #[test]
    fn the_lock_file_is_named_after_the_tun() {
        assert_eq!(
            lock_path(Path::new("/run/user/1000"), "office"),
            PathBuf::from("/run/user/1000/pangolin-tun-office.lock")
        );
    }

    /// Two processes with the same name must not both run: the second
    /// one is refused.
    #[test]
    fn the_same_name_can_only_be_locked_once() {
        let dir = tempdir().expect("a temporary directory");
        let first = acquire(dir.path(), "office").expect("the first acquisition wins");
        match acquire(dir.path(), "office") {
            Err(LockError::Contended { name, path, .. }) => {
                assert_eq!(name, "office");
                assert_eq!(path, lock_path(dir.path(), "office"));
            }
            other => panic!("the second acquisition must be refused, got {other:?}"),
        }
        drop(first);
    }

    /// The refusal names the tun and the lock file, so the operator
    /// sees *what* is duplicated and *where* the lock lives.
    #[test]
    fn the_refusal_names_the_tun_and_the_lock_file() {
        let dir = tempdir().expect("a temporary directory");
        let _first = acquire(dir.path(), "office").expect("the first acquisition wins");
        let err = acquire(dir.path(), "office").expect_err("the second acquisition is refused");
        let message = err.to_string();
        assert!(
            message.contains("office"),
            "the message must name the tun: {message}"
        );
        assert!(
            message.contains(&lock_path(dir.path(), "office").display().to_string()),
            "the message must name the lock file: {message}"
        );
    }

    /// Two different tun names are two different locks.
    #[test]
    fn different_names_do_not_contend() {
        let dir = tempdir().expect("a temporary directory");
        let _office = acquire(dir.path(), "office").expect("the first acquisition wins");
        let _warehouse =
            acquire(dir.path(), "warehouse").expect("a different name is a different lock");
    }

    /// The refusal names the process that holds the lock, so the
    /// operator can go and look at it.
    ///
    /// Unix only: `flock` is advisory, so the contender may read the
    /// lock file. A Windows byte-range lock denies every *other*
    /// process access to the locked range, so the PID is not
    /// available there and the message says so instead.
    #[test]
    #[cfg(unix)]
    fn the_refusal_names_the_holder_pid() {
        let dir = tempdir().expect("a temporary directory");
        let _holder = acquire(dir.path(), "office").expect("the first acquisition wins");
        let err = acquire(dir.path(), "office").expect_err("the second acquisition is refused");
        let message = err.to_string();
        assert!(
            message.contains(&std::process::id().to_string()),
            "the message must name the holder's pid: {message}"
        );
    }

    /// The lock is released when the guard goes away — that is what
    /// lets a restart take the lock again.
    #[test]
    fn the_lock_is_released_when_the_guard_is_dropped() {
        let dir = tempdir().expect("a temporary directory");
        drop(acquire(dir.path(), "office").expect("the first acquisition wins"));
        acquire(dir.path(), "office").expect("the lock is free again");
    }

    /// A name that would escape the lock directory is refused: the
    /// lock's entry point is public, so it cannot rely on the
    /// configuration loader's validation alone.
    #[test]
    fn a_name_that_would_escape_the_lock_directory_is_refused() {
        let dir = tempdir().expect("a temporary directory");
        for name in ["../escape", "office/../escape", "", "Office", "a name"] {
            match acquire(dir.path(), name) {
                Err(LockError::InvalidName { name: refused }) => assert_eq!(refused, name),
                other => panic!("the name {name:?} must be refused, got {other:?}"),
            }
        }
    }

    /// A symlink under the lock file's name is not followed: the lock
    /// has to land on the file the tun means to lock, and the pid
    /// record has to land in the lock file — not in whatever the link
    /// points at.
    #[test]
    #[cfg(unix)]
    fn a_symlink_under_the_lock_file_name_is_not_followed() {
        let dir = tempdir().expect("a temporary directory");
        let victim = dir.path().join("victim");
        fs::write(&victim, b"not the lock file").expect("the victim is written");
        let path = lock_path(dir.path(), "office");
        std::os::unix::fs::symlink(&victim, &path).expect("the symlink is planted");

        match acquire(dir.path(), "office") {
            Err(LockError::System { .. }) => {}
            other => panic!("a symlink must not be locked, got {other:?}"),
        }
        assert_eq!(
            fs::read(&victim).expect("the victim is readable"),
            b"not the lock file",
            "the file the symlink points at must not be touched"
        );
    }

    /// The holder records its PID in the lock file, so a refused
    /// process can say who it is fighting with.
    ///
    /// The record is read through the *locking* handle: a Windows
    /// byte-range lock denies every other handle access to the locked
    /// range.
    #[test]
    fn the_holder_records_its_pid_in_the_lock_file() {
        let dir = tempdir().expect("a temporary directory");
        let lock = acquire(dir.path(), "office").expect("the acquisition wins");
        let mut file = &lock.file;
        file.seek(SeekFrom::Start(0))
            .expect("the record is at the start");
        let mut record = String::new();
        file.read_to_string(&mut record)
            .expect("the record is readable");
        assert_eq!(
            record
                .lines()
                .next()
                .map(str::trim)
                .unwrap_or_default()
                .parse::<u32>()
                .ok(),
            Some(std::process::id()),
            "the lock file must carry the holder's pid: {record:?}"
        );
    }

    /// A lock file left behind by a dead holder does not block the
    /// next process: the lock lives in the kernel, not in the file.
    #[test]
    fn a_stale_lock_file_does_not_block_the_lock() {
        let dir = tempdir().expect("a temporary directory");
        let path = lock_path(dir.path(), "office");
        fs::write(&path, "999999\n").expect("the stale record is written");
        let lock = acquire(dir.path(), "office").expect("a stale record is not a lock");
        let mut file = &lock.file;
        file.seek(SeekFrom::Start(0))
            .expect("the record is at the start");
        let mut record = String::new();
        file.read_to_string(&mut record)
            .expect("the record is readable");
        assert_eq!(
            record
                .lines()
                .next()
                .map(str::trim)
                .unwrap_or_default()
                .parse::<u32>()
                .ok(),
            Some(std::process::id()),
            "the stale record must be replaced by ours: {record:?}"
        );
    }

    /// The PID in the lock file is read as a plain number, and a file
    /// that carries none yields no PID: the record is a diagnostic,
    /// not a claim.
    #[test]
    fn the_holder_pid_is_read_from_the_first_line_of_the_lock_file() {
        let dir = tempdir().expect("a temporary directory");
        let path = lock_path(dir.path(), "office");

        fs::write(&path, "4242\n").expect("the record is written");
        let file = File::open(&path).expect("the file opens");
        assert_eq!(read_holder_pid(&file), Some(4242));

        fs::write(&path, "not a pid\n").expect("the record is written");
        let file = File::open(&path).expect("the file opens");
        assert_eq!(read_holder_pid(&file), None);
    }

    /// A refusal does not depend on the PID being readable: the lock
    /// is held whoever holds it, and the message says that the holder
    /// could not be named.
    #[test]
    fn a_refusal_without_a_readable_pid_still_names_the_tun_and_the_lock_file() {
        let err = LockError::Contended {
            name: "office".to_string(),
            path: lock_path(Path::new("/run/user/1000"), "office"),
            holder_pid: None,
        };
        let message = err.to_string();
        assert!(
            message.contains("office"),
            "the message must name the tun: {message}"
        );
        assert!(
            message.contains("pangolin-tun-office.lock"),
            "the message must name the lock file: {message}"
        );
        assert!(
            message.contains("could not be read"),
            "the message must say that the holder could not be named: {message}"
        );
    }

    /// The lock directory is created when it does not exist: the
    /// operator does not have to prepare it.
    #[test]
    fn a_missing_lock_directory_is_created() {
        let dir = tempdir().expect("a temporary directory");
        let lock_dir = dir.path().join("locks");
        let lock = acquire(&lock_dir, "office").expect("the acquisition wins");
        assert_eq!(
            lock.path(),
            lock_path(&lock_dir, "office").as_path(),
            "the lock file must live in the lock directory"
        );
        assert!(lock.path().exists(), "the lock file must exist");
    }

    /// A lock directory that cannot be used is a *system* failure, not
    /// a duplicate start: the two mean different things to the
    /// operator, and only the second one may stop the tunnel.
    #[test]
    fn an_unusable_lock_directory_is_a_system_error() {
        let dir = tempdir().expect("a temporary directory");
        // A regular file cannot be a directory, so creating the lock
        // directory below it fails — whoever we are.
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, b"not a directory").expect("the blocker is written");
        let lock_dir = blocker.join("locks");
        match acquire(&lock_dir, "office") {
            Err(LockError::System { name, path, .. }) => {
                assert_eq!(name, "office");
                assert_eq!(path, lock_path(&lock_dir, "office"));
            }
            other => panic!("an unusable lock directory is a system error, got {other:?}"),
        }
    }

    /// The kernel releases the lock when the holder dies — a crash or
    /// a `kill -9` must not leave the name locked for good.
    ///
    /// The holder is a *child process*: this test binary re-executes
    /// itself, takes the lock and waits to be killed. A thread cannot
    /// be killed, so only a real process proves the point.
    #[test]
    fn the_lock_is_released_when_the_holder_is_killed() {
        let dir = tempdir().expect("a temporary directory");
        let marker = dir.path().join("held");
        let mut child = HolderChild::spawn(dir.path(), &marker);

        wait_for_the_holder(&marker, child.process_mut());
        match acquire(dir.path(), "killed") {
            Err(LockError::Contended { .. }) => {}
            other => panic!("the running holder must keep the lock, got {other:?}"),
        }

        // SIGKILL on Unix, TerminateProcess on Windows: neither gives
        // the process a chance to clean up, and both release the
        // lock.
        child.process_mut().kill().expect("the helper is killed");
        child.process_mut().wait().expect("the helper is reaped");

        acquire(dir.path(), "killed").expect("the lock is free after the holder died");
    }

    /// The helper process of
    /// [`the_lock_is_released_when_the_holder_is_killed`].
    ///
    /// `std::process::Child` does not kill on drop, so a test that
    /// panics would leave the helper running — holding the lock in a
    /// directory that is about to be deleted. The guard kills it
    /// instead.
    struct HolderChild(std::process::Child);

    impl HolderChild {
        fn spawn(dir: &Path, marker: &Path) -> Self {
            let child = Command::new(std::env::current_exe().expect("the test binary"))
                .args(["--exact", "instance_lock::tests::lock_holder_child"])
                .env("PANGOLIN_TUN_LOCK_DIR", dir)
                .env("PANGOLIN_TUN_LOCK_NAME", "killed")
                .env("PANGOLIN_TUN_LOCK_MARKER", marker)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("the helper starts");
            Self(child)
        }

        fn process_mut(&mut self) -> &mut std::process::Child {
            &mut self.0
        }
    }

    impl Drop for HolderChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The child process of
    /// [`the_lock_is_released_when_the_holder_is_killed`].
    ///
    /// It is an ordinary test that does nothing unless the parent sets
    /// the environment variables — then it takes the lock, tells the
    /// parent that it holds it and waits to be killed.
    #[test]
    fn lock_holder_child() {
        let Ok(dir) = std::env::var("PANGOLIN_TUN_LOCK_DIR") else {
            return;
        };
        let name = std::env::var("PANGOLIN_TUN_LOCK_NAME").expect("the parent names the tun");
        let marker =
            std::env::var("PANGOLIN_TUN_LOCK_MARKER").expect("the parent names the marker");
        let _lock = acquire(Path::new(&dir), &name).expect("the helper takes the lock");
        fs::write(&marker, "held").expect("the helper tells the parent that it holds the lock");
        // The lock is held until the process dies.
        loop {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until the helper has taken the lock.
    fn wait_for_the_holder(marker: &Path, child: &mut std::process::Child) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if marker.exists() {
                return;
            }
            if let Some(status) = child.try_wait().expect("the helper is still running") {
                panic!("the helper exited before it held the lock: {status}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the helper did not take the lock in time");
    }
}
