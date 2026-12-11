use super::*;

/// The write → read → remove round trip.
///
/// The file has to hold the number of the process that wrote it,
/// and the removal has to take it away — those are the two ends
/// the operator commands depend on.
#[test]
fn the_pid_file_round_trips() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("ngx.pid");

    write(&path).expect("the pid file is written");
    assert_eq!(
        read(&path).expect("the pid file reads back"),
        std::process::id()
    );

    remove(&path).expect("the pid file is removed");
    assert!(!path.exists(), "the file is gone after the removal");
}

/// The file holds exactly one line: the number and a newline.
///
/// A tool that reads the file with `read pid` expects the number
/// on the first line and nothing else.
#[test]
fn the_pid_file_holds_one_number_and_a_newline() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("ngx.pid");

    write(&path).expect("the pid file is written");
    let raw = std::fs::read_to_string(&path).expect("read the raw file");
    assert_eq!(raw, format!("{}\n", std::process::id()));
    assert_eq!(raw.lines().count(), 1);
}

/// A file left behind by a `SIGKILL`ed process is overwritten,
/// not appended to.
///
/// The stale number would otherwise sit in front of the new one
/// and every reader would read the wrong process.
#[test]
fn a_stale_pid_file_is_truncated_on_write() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("ngx.pid");

    std::fs::write(&path, "999999\n").expect("write a stale pid file");
    write(&path).expect("the pid file is written");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read the file"),
        format!("{}\n", std::process::id())
    );
}

/// The removal leaves a file that carries somebody else's number
/// alone.
///
/// This is the handover case: the outgoing generation exits while
/// the incoming one already owns the path. Deleting the file
/// would leave the operator without a PID to address.
#[test]
fn the_removal_leaves_another_process_s_pid_file_alone() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("ngx.pid");

    std::fs::write(&path, "999999\n").expect("write another process's pid file");
    remove(&path).expect("the removal succeeds");
    assert!(
        path.exists(),
        "the file of another process must survive the removal"
    );
}

/// Removing a file that is already gone is not an error.
///
/// The exit path runs the removal whether or not the write
/// succeeded — the write can fail on a read-only directory.
#[test]
fn removing_a_missing_pid_file_is_not_an_error() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("ngx.pid");
    remove(&path).expect("removing a missing file succeeds");
}

/// The guard removes the file when it is dropped.
#[test]
fn the_guard_removes_the_file_on_drop() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("ngx.pid");

    {
        let _guard = PidFileGuard::new(path.clone());
        write(&path).expect("the pid file is written");
        assert!(path.exists());
    }
    assert!(!path.exists(), "the guard removed the file");
}
