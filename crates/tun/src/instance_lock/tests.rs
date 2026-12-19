use super::*;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::tempdir;

/// The lock directory this process takes its lock in.
///
/// The lock file lives in a temporary directory, and the environment
/// decides where those directories are created — so two tests, or a
/// test and an unrelated process, can end up with the **same** lock
/// file and fight over it (issue #338's CI run). The process id in
/// the path settles it: the id of a live process is unique, so no
/// other process can hold the lock this one takes.
fn process_lock_dir(dir: &Path) -> PathBuf {
    dir.join(format!("lock-{}", std::process::id()))
}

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
    let first =
        acquire(&process_lock_dir(dir.path()), "office").expect("the first acquisition wins");
    match acquire(&process_lock_dir(dir.path()), "office") {
        Err(LockError::Contended { key, path, .. }) => {
            assert_eq!(key, "office");
            assert_eq!(path, lock_path(&process_lock_dir(dir.path()), "office"));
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
    let _first =
        acquire(&process_lock_dir(dir.path()), "office").expect("the first acquisition wins");
    let err = acquire(&process_lock_dir(dir.path()), "office")
        .expect_err("the second acquisition is refused");
    let message = err.to_string();
    assert!(
        message.contains("office"),
        "the message must name the tun: {message}"
    );
    assert!(
        message.contains(
            &lock_path(&process_lock_dir(dir.path()), "office")
                .display()
                .to_string()
        ),
        "the message must name the lock file: {message}"
    );
}

/// Two different tun names are two different locks.
#[test]
fn different_names_do_not_contend() {
    let dir = tempdir().expect("a temporary directory");
    let _office =
        acquire(&process_lock_dir(dir.path()), "office").expect("the first acquisition wins");
    let _warehouse = acquire(&process_lock_dir(dir.path()), "warehouse")
        .expect("a different name is a different lock");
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
    let _holder =
        acquire(&process_lock_dir(dir.path()), "office").expect("the first acquisition wins");
    let err = acquire(&process_lock_dir(dir.path()), "office")
        .expect_err("the second acquisition is refused");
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
    drop(acquire(&process_lock_dir(dir.path()), "office").expect("the first acquisition wins"));
    acquire(&process_lock_dir(dir.path()), "office").expect("the lock is free again");
}

/// A key that would escape the lock directory is refused: the
/// lock's entry point is public, so it cannot rely on the
/// configuration loader's validation alone.
#[test]
fn a_key_that_would_escape_the_lock_directory_is_refused() {
    let dir = tempdir().expect("a temporary directory");
    for key in ["../escape", "office/../escape", "", "Office", "a key"] {
        match acquire(&process_lock_dir(dir.path()), key) {
            Err(LockError::InvalidName { key: refused }) => assert_eq!(refused, key),
            other => panic!("the key {key:?} must be refused, got {other:?}"),
        }
    }
}

/// A key that is longer than the lock accepts is refused: the
/// lock file's name has to stay inside the 255 bytes a path
/// component may have.
#[test]
fn an_over_long_key_is_refused() {
    let dir = tempdir().expect("a temporary directory");
    let key = "a".repeat(MAX_LOCK_KEY + 1);
    match acquire(&process_lock_dir(dir.path()), &key) {
        Err(LockError::InvalidName { key: refused }) => assert_eq!(refused, key),
        other => panic!("an over-long key must be refused, got {other:?}"),
    }
}

/// A derived key — the tun's name, the gateway's address and a
/// hash of it — is longer than a tun name and still names a lock
/// file that stays inside the lock directory.
#[test]
fn a_derived_composite_key_is_usable() {
    let dir = tempdir().expect("a temporary directory");
    let key = "office-gw1-example-com-9001-1a2b3c4d";
    let lock = acquire(&process_lock_dir(dir.path()), key).expect("a derived key is usable");
    assert_eq!(
        lock.path(),
        lock_path(&process_lock_dir(dir.path()), key).as_path(),
        "the lock file must live in the lock directory"
    );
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
    let lock_dir = process_lock_dir(dir.path());
    fs::create_dir_all(&lock_dir).expect("the lock directory is created");
    let path = lock_path(&lock_dir, "office");
    std::os::unix::fs::symlink(&victim, &path).expect("the symlink is planted");

    match acquire(&process_lock_dir(dir.path()), "office") {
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
    let lock = acquire(&process_lock_dir(dir.path()), "office").expect("the acquisition wins");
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
    let lock_dir = process_lock_dir(dir.path());
    fs::create_dir_all(&lock_dir).expect("the lock directory is created");
    let path = lock_path(&lock_dir, "office");
    fs::write(&path, "999999\n").expect("the stale record is written");
    let lock =
        acquire(&process_lock_dir(dir.path()), "office").expect("a stale record is not a lock");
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
    let lock_dir = process_lock_dir(dir.path());
    fs::create_dir_all(&lock_dir).expect("the lock directory is created");
    let path = lock_path(&lock_dir, "office");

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
        key: "office".to_string(),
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
        Err(LockError::System { key, path, .. }) => {
            assert_eq!(key, "office");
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
    match acquire(&process_lock_dir(dir.path()), "killed") {
        Err(LockError::Contended { .. }) => {}
        other => panic!("the running holder must keep the lock, got {other:?}"),
    }

    // SIGKILL on Unix, TerminateProcess on Windows: neither gives
    // the process a chance to clean up, and both release the
    // lock.
    child.process_mut().kill().expect("the helper is killed");
    child.process_mut().wait().expect("the helper is reaped");

    acquire(&process_lock_dir(dir.path()), "killed")
        .expect("the lock is free after the holder died");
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
            .env("PANGOLIN_TUN_LOCK_DIR", process_lock_dir(dir))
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
    let marker = std::env::var("PANGOLIN_TUN_LOCK_MARKER").expect("the parent names the marker");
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
