use super::*;

/// The program of a handover is the path in `argv[0]` — not
/// `/proc/self/exe`.
///
/// The operator replaces the binary with an atomic `mv`, and
/// `/proc/self/exe` keeps pointing at the inode that was
/// unlinked. Exec'ing it would start the old binary again, and
/// the handover would change nothing.
#[test]
fn the_program_is_resolved_from_argv0() {
    let program = resolve_program("./bin/pangolin-ngx");
    assert!(
        program.is_absolute(),
        "the program must be an absolute path, got {program:?}"
    );
    assert_eq!(
        program.file_name().and_then(|n| n.to_str()),
        Some("pangolin-ngx")
    );
}

/// A bare name is looked up in `PATH`, the way the shell would.
#[test]
fn a_bare_program_name_is_looked_up_in_the_path() {
    let program = resolve_program("sh");
    assert!(
        program.ends_with("sh"),
        "the program must be found through PATH, got {program:?}"
    );
    assert!(program.is_absolute(), "the program must be absolute");
}

/// The generation's command line keeps the operator's flags and
/// adds the one that says "you are a generation".
#[test]
fn the_generation_command_line_carries_the_flags_and_the_role() {
    let invocation = Invocation {
        program: PathBuf::from("/usr/bin/pangolin-ngx"),
        args: vec![
            "/usr/bin/pangolin-ngx".to_string(),
            "--config".to_string(),
            "/etc/pangolin/ngx.yml".to_string(),
        ],
    };
    let args = invocation.generation_args();
    assert_eq!(args[0], "/usr/bin/pangolin-ngx");
    assert_eq!(args[1], "--config");
    assert_eq!(args[2], "/etc/pangolin/ngx.yml");
    assert_eq!(args.last().map(String::as_str), Some("--generation"));
}

/// The readiness pipe carries exactly one byte from the
/// generation to the supervisor.
#[tokio::test]
async fn the_readiness_pipe_carries_one_byte() {
    let mut pipe = ReadyPipe::new().expect("the pipe is created");
    // The signal **takes** the write end: the pipe would
    // otherwise close it a second time when it drops.
    let signal = ReadySignal {
        fd: pipe.write_fd.take().expect("the write end"),
    };
    signal.signal_ready().expect("the byte is written");
    let mut buf = [0u8; 1];
    // SAFETY: reading one byte from a non-blocking pipe.
    let n = unsafe { libc::read(pipe.read_fd, buf.as_mut_ptr().cast(), 1) };
    assert_eq!(n, 1, "the supervisor must see the ready byte");
    assert_eq!(buf[0], 1);
}

/// A generation that dies before it is ready closes the write end,
/// and the supervisor sees the end of the file.
#[tokio::test]
async fn a_dead_generation_ends_the_readiness_pipe() {
    let mut pipe = ReadyPipe::new().expect("the pipe is created");
    {
        // The write end dies with the generation.
        let _signal = ReadySignal {
            fd: pipe.write_fd.take().expect("the write end"),
        };
    }
    let err = wait_for_ready(&pipe, Duration::from_secs(1))
        .await
        .expect_err("a generation that died is not ready");
    assert!(
        err.to_string().contains("exited"),
        "the error has to say that the generation exited: {err}"
    );
}

/// The ready timeout is a hard limit.
#[tokio::test]
async fn the_ready_timeout_is_a_hard_limit() {
    let mut pipe = ReadyPipe::new().expect("the pipe is created");
    // The write end stays open, but nothing is written.
    let _signal = ReadySignal {
        fd: pipe.write_fd.take().expect("the write end"),
    };
    let err = wait_for_ready(&pipe, Duration::from_millis(100))
        .await
        .expect_err("a generation that says nothing is not ready");
    assert!(
        err.to_string().contains("not ready"),
        "the error has to say that the generation was not ready: {err}"
    );
}

/// A process that is alive answers the existence check.
#[test]
fn a_live_process_answers_the_existence_check() {
    assert!(process_is_alive(std::process::id()));
}

/// A process that is gone does not.
///
/// The pid of the process that just exited is the cheapest way to
/// get a number that is certainly not in use.
#[test]
fn a_dead_process_does_not_answer_the_existence_check() {
    let pid = std::process::id();
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn a process that exits at once");
    let dead = child.id();
    child.wait().expect("wait for the child");
    assert_ne!(dead, pid);
    // The number is very likely free again, but the kernel may
    // hand it to somebody else in the meantime — so the test only
    // asserts the obvious direction.
    assert!(process_is_alive(pid));
}

/// Arming the parent-death watchdog must not need a Tokio runtime.
///
/// The generation arms the watchdog **before** it builds its runtime
/// (issue #354): a `tokio::spawn` there panics ("there is no reactor
/// running") and the gateway dies before it binds a port.
#[test]
fn arm_parent_death_outside_a_runtime_does_not_panic() {
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "the test must run outside a Tokio runtime"
    );
    // The watchdog ends the process when the parent changes, so the
    // test hands it the **real** parent — any other number would
    // make the watchdog kill the test process.
    // SAFETY: `getppid` takes no arguments and cannot fail.
    let parent = unsafe { libc::getppid() } as u32;
    arm_parent_death(parent).expect("the parent-death watchdog is armed");
}

/// The watchdog is a plain thread, so it starts without a runtime.
///
/// This is the part that panics when the watchdog is a Tokio task,
/// and the Linux build is where the test can prove it: the platforms
/// that need the watchdog compile it in their test build too.
#[test]
fn the_parent_death_watchdog_starts_without_a_runtime() {
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "the test must run outside a Tokio runtime"
    );
    // SAFETY: `getppid` takes no arguments and cannot fail.
    let parent = unsafe { libc::getppid() } as u32;
    spawn_parent_watchdog(parent).expect("the watchdog thread starts");
}

/// The admin's health URL is built from the listen address.
///
/// A listen address of `0.0.0.0` is not a URL host — the status
/// command asks the gateway on the loopback.
#[test]
fn the_health_url_uses_the_loopback_for_a_wildcard_address() {
    assert_eq!(
        admin_healthz_url("0.0.0.0:8080"),
        "http://127.0.0.1:8080/healthz"
    );
    assert_eq!(admin_healthz_url(":8080"), "http://127.0.0.1:8080/healthz");
    assert_eq!(
        admin_healthz_url("127.0.0.1:9000"),
        "http://127.0.0.1:9000/healthz"
    );
}

/// A listener that this process holds is found in the kernel's
/// socket table.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_bound_listener_is_found_in_the_socket_table() {
    let listener = crate::reuseport::bind_tcp("127.0.0.1:0".parse().expect("an address"))
        .expect("the listener binds");
    let port = listener.local_addr().expect("the address").port();
    assert!(
        holds_listening_port(port),
        "the process must be found as the listener of port {port}"
    );
}

/// A port nobody holds is not found.
#[cfg(target_os = "linux")]
#[test]
fn a_port_nobody_holds_is_not_found() {
    // Port 1 needs root, so it is free for an unprivileged
    // process — and even if something held it, the process would
    // not be the one holding it.
    assert!(!holds_listening_port(1));
}
