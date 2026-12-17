//! Regression tests for the reproducible benchmark baseline (issue #324).
//!
//! The real load test stays manual — its numbers depend on the machine
//! and must not gate CI. These tests pin the contracts that make the
//! baseline usable through either entry point: the script is POSIX
//! shell, the Makefile target wires it to `build`, invalid tuning fails
//! before any local process starts, and the run is isolated in a
//! `mktemp -d` directory with trap cleanup.

use std::path::Path;
use std::process::{Command, Output};

use crate::common::{read_repo_file, repo_root};

/// The stdout of a command, for failure messages.
fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The stderr of a command, for failure messages.
fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Whether the host has a command on its PATH.
fn has_tool(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(name).is_file())
}

/// Run the repository script with a clean set of benchmark environment
/// variables plus the caller's overrides.
fn run_script(envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new("sh");
    cmd.arg(repo_root().join("scripts/bench.sh"))
        .current_dir(repo_root())
        .env_remove("CONCURRENCY")
        .env_remove("DURATION")
        .env_remove("BENCH_TUN_TRANSPORT");
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.output().expect("run scripts/bench.sh")
}

/// The recipe of a Makefile target, without the target line itself.
fn recipe_of(makefile: &str, target: &str) -> Vec<String> {
    let mut recipe = Vec::new();
    let mut in_target = false;
    for line in makefile.lines() {
        if !in_target {
            let trimmed = line.trim();
            if trimmed == format!("{target}:")
                || trimmed.starts_with(&format!("{target}:"))
                || trimmed.starts_with(&format!("{target} "))
            {
                in_target = true;
            }
            continue;
        }
        if !line.starts_with('\t') {
            break;
        }
        recipe.push(line.to_string());
    }
    recipe
}

/// The target line of a Makefile target, if it is a plain target
/// declaration (not a `.PHONY` line that merely mentions the name).
fn target_line_of<'a>(makefile: &'a str, target: &str) -> Option<&'a str> {
    makefile.lines().find(|line| {
        let trimmed = line.trim();
        trimmed.starts_with(&format!("{target}:")) && !trimmed.starts_with(&format!("{target}:="))
    })
}

#[test]
fn bench_script_passes_posix_shell_syntax_check() {
    if !has_tool("sh") {
        eprintln!("sh is not runnable here — skipping");
        return;
    }
    let script = repo_root().join("scripts/bench.sh");
    assert!(
        script.is_file(),
        "scripts/bench.sh must exist at {}",
        script.display()
    );
    let status = Command::new("sh")
        .arg("-n")
        .arg(&script)
        .status()
        .expect("run sh -n scripts/bench.sh");
    assert!(status.success(), "sh -n scripts/bench.sh must pass");

    let text = read_repo_file("scripts/bench.sh");
    assert!(
        text.starts_with("#!/bin/sh\n"),
        "the benchmark script must be POSIX sh"
    );
    for scenario in [
        "direct-http",
        "tun-backend",
        "cache-hit",
        "tls-new-connection",
    ] {
        assert!(
            text.contains(scenario),
            "the script must run the {scenario} scenario"
        );
    }
    assert!(
        text.contains("Scenario | RPS | p50(ms) | p99(ms) | Gateway CPU (%%)"),
        "the summary header must match the documented table"
    );
}

#[test]
fn make_bench_target_depends_on_build_and_invokes_the_script() {
    let makefile = read_repo_file("Makefile");
    let line = target_line_of(&makefile, "bench")
        .unwrap_or_else(|| panic!("Makefile has no bench target:\n{makefile}"));
    let prerequisites: Vec<&str> = line
        .split_once(':')
        .map(|(_, rest)| rest.split_whitespace().collect())
        .unwrap_or_default();
    assert!(
        prerequisites.contains(&"build"),
        "the bench target must depend on build:\n{line}"
    );

    let recipe = recipe_of(&makefile, "bench");
    assert!(!recipe.is_empty(), "the bench target must carry a recipe");
    let recipe_text = recipe.join("\n");
    assert!(
        recipe_text.contains("sh scripts/bench.sh"),
        "the bench target must invoke scripts/bench.sh:\n{recipe_text}"
    );

    let phony = makefile
        .lines()
        .find(|line| line.trim_start().starts_with(".PHONY:"))
        .expect("Makefile must declare .PHONY targets");
    assert!(
        phony.split_whitespace().any(|target| target == "bench"),
        "bench must be listed in .PHONY:\n{phony}"
    );
    assert!(
        makefile.contains("make bench"),
        "make help must list the bench target"
    );
}

#[test]
fn bench_script_validates_concurrency_duration_and_transport_before_work() {
    if !has_tool("sh") {
        return;
    }
    let text = read_repo_file("scripts/bench.sh");
    assert!(
        text.contains("CONCURRENCY=${CONCURRENCY-50}"),
        "CONCURRENCY must default to 50"
    );
    assert!(
        text.contains("DURATION=${DURATION-10s}"),
        "DURATION must default to 10s"
    );
    assert!(
        text.contains("BENCH_TUN_TRANSPORT=${BENCH_TUN_TRANSPORT-quic}"),
        "the tun transport must default to quic"
    );

    let cases = [
        (vec![("CONCURRENCY", "0")], "CONCURRENCY"),
        (vec![("CONCURRENCY", "abc")], "CONCURRENCY"),
        (vec![("DURATION", "0s")], "DURATION"),
        (vec![("DURATION", "ten")], "DURATION"),
        (vec![("DURATION", "10")], "DURATION"),
        (vec![("BENCH_TUN_TRANSPORT", "udp")], "BENCH_TUN_TRANSPORT"),
    ];
    for (envs, expected) in cases {
        let output = run_script(&envs);
        assert!(
            !output.status.success(),
            "{envs:?} must be rejected:\nstdout:\n{}\nstderr:\n{}",
            stdout_of(&output),
            stderr_of(&output)
        );
        assert!(
            stderr_of(&output).contains(expected),
            "the rejection of {envs:?} must name {expected}:\n{}",
            stderr_of(&output)
        );
    }
}

#[test]
fn bench_script_isolates_runtime_state_in_a_temp_dir_with_trap_cleanup() {
    let text = read_repo_file("scripts/bench.sh");
    assert!(
        text.contains("mktemp -d"),
        "the script must create its own temporary directory"
    );
    assert!(
        text.contains("trap cleanup EXIT"),
        "the script must clean up through an EXIT trap"
    );
    assert!(
        text.contains("trap 'exit 130' INT") && text.contains("trap 'exit 143' TERM"),
        "Ctrl-C and SIGTERM must exit through cleanup"
    );
    assert!(
        text.contains("rm -rf \"$TMP_DIR\""),
        "cleanup must delete the temporary directory"
    );
    assert!(
        text.contains("cd \"$TMP_DIR\" && exec \"$NGX_BIN\"")
            && text.contains("cd \"$TMP_DIR\" && exec \"$TUN_BIN\""),
        "the gateway and tun must run with their cwd inside the temporary directory"
    );
    assert!(
        text.contains("kill_tree \"$GATEWAY_PID\""),
        "cleanup must stop the gateway supervisor tree"
    );

    // The backend, cache, tun state, and database are all addressed under
    // the temporary directory, and the tun config keeps its state paths
    // out of the checkout.
    for needle in [
        "$TMP_DIR/cache",
        "$TMP_DIR/certs/localhost",
        "$TMP_DIR/pangolin.db",
        "pin_path:",
        "quic_failure_path:",
        "lock_dir:",
        "min_uses: 1",
        "ttl: 3600",
        "badbots_config SET enabled = 0",
        "token_hash",
        "--disable-keepalive",
        "Connection: close",
    ] {
        assert!(
            text.contains(needle),
            "scripts/bench.sh must contain {needle:?}"
        );
    }
    assert!(
        Path::new(&repo_root().join("scripts/bench.sh")).is_file(),
        "scripts/bench.sh must be a tracked script"
    );
}
