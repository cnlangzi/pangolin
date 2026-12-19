//! Regression tests for the reproducible benchmark baseline (issue #324).
//!
//! The real load test stays manual — its numbers depend on the machine
//! and must not gate CI. These tests pin the contracts that make the
//! baseline usable through either entry point: the script is POSIX
//! shell, the Makefile target wires it to `build`, invalid tuning fails
//! before any local process starts, and the run is isolated in a
//! `mktemp -d` directory with trap cleanup.

use std::fs;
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
        "cache-hit-big",
        "cache-revalidate",
        "tls-new-connection",
        "rl-off",
        "rl-on",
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

/// The baseline measures a hit on a big body as well as on a small
/// one.
///
/// The small asset shows what the lock costs; the big one shows what
/// copying the body costs. Both have to be served from the memory
/// tier, so the memory tier's limits are written out instead of being
/// left to the defaults.
#[test]
fn bench_script_caches_a_one_mebibyte_asset_next_to_the_small_one() {
    let text = read_repo_file("scripts/bench.sh");
    assert!(
        text.contains("/asset.css") && text.contains("/asset-big.css"),
        "the backend must serve a small and a big cached asset"
    );
    assert!(
        text.contains("BIG_BODY_SIZE = 1024 * 1024"),
        "the big asset must be 1 MiB"
    );
    assert!(
        text.contains("memory_max_object_size: 2097152"),
        "the bench configuration must write the memory tier's object \
         limit out, so the scenario does not depend on the default"
    );
    assert!(
        text.contains("run_scenario \"cache-hit-big\""),
        "the script must run the cache-hit-big scenario"
    );
    assert!(
        text.contains("run_scenario \"cache-hit\""),
        "the small asset's scenario must stay"
    );
    assert!(
        text.contains("for warm_path in /asset.css /asset-big.css /revalidate.css;"),
        "every cached asset must be warmed up before the scenarios run"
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
    assert!(
        text.contains("NGX_") && text.contains("TUN_") && text.contains("unset \"$env_var\""),
        "inherited NGX_*/TUN_* overrides must be scrubbed before starting the binaries"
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

/// The embedded Python parser from `parse_result` in scripts/bench.sh.
fn parse_result_source() -> String {
    let text = read_repo_file("scripts/bench.sh");
    let marker = "parse_result() {\n    python3 - \"$1\" \"$2\" \"$3\" \"$4\" \"$5\" <<'PY'\n";
    let start = text
        .find(marker)
        .expect("parse_result must embed its Python parser")
        + marker.len();
    let rest = &text[start..];
    let end = rest
        .find("\nPY\n}")
        .expect("parse_result heredoc must terminate");
    rest[..end].to_owned()
}

/// Run the embedded parser over a canned fixture.
fn run_parse_result(parser: &Path, dir: &Path, tool: &str, fixture: &str) -> Output {
    let fixture_path = dir.join(format!("result-{tool}.out"));
    fs::write(&fixture_path, fixture).expect("write parser fixture");
    Command::new("python3")
        .arg(parser)
        .arg(tool)
        .arg(&fixture_path)
        .arg("100.0 10.0")
        .arg("110.0 12.5")
        .arg("direct-http")
        .output()
        .expect("run parse_result")
}

#[test]
fn parse_result_reads_oha_metrics_and_wrk_latency_fixtures() {
    if !has_tool("python3") {
        eprintln!("python3 is not runnable here — skipping");
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let parser = dir.path().join("parse_result.py");
    fs::write(&parser, parse_result_source()).expect("write parser");

    let oha_current = r#"{"summary":{"requestsPerSec":1200.5},"metrics":{"requests_per_sec":1200.5,"latency_ms":{"p50":1.25,"p99":4.5}},"latencyPercentiles":{"p50":0.00125,"p99":0.0045}}"#;
    let output = run_parse_result(&parser, dir.path(), "oha", oha_current);
    assert!(
        output.status.success(),
        "current oha JSON must parse:\n{}",
        stderr_of(&output)
    );
    assert_eq!(
        stdout_of(&output).trim(),
        "direct-http | 1200.50 | 1.25 | 4.50 | 25.00"
    );

    let oha_legacy =
        r#"{"summary":{"requestsPerSec":900.0},"latencyPercentiles":{"p50":0.002,"p99":0.006}}"#;
    let output = run_parse_result(&parser, dir.path(), "oha", oha_legacy);
    assert!(
        output.status.success(),
        "legacy oha JSON must parse:\n{}",
        stderr_of(&output)
    );
    assert_eq!(
        stdout_of(&output).trim(),
        "direct-http | 900.00 | 2.00 | 6.00 | 25.00"
    );

    let wrk_with_latency = "Running 2s test @ http://x\n  Latency Distribution\n     50%  500.00us\n     99%    1.50ms\n  Requests/sec:   2345.67\n";
    let output = run_parse_result(&parser, dir.path(), "wrk", wrk_with_latency);
    assert!(
        output.status.success(),
        "wrk output with a latency distribution must parse:\n{}",
        stderr_of(&output)
    );
    assert_eq!(
        stdout_of(&output).trim(),
        "direct-http | 2345.67 | 0.50 | 1.50 | 25.00"
    );

    let wrk_without_latency = "Running 2s test @ http://x\n  Requests/sec:   2345.67\n";
    let output = run_parse_result(&parser, dir.path(), "wrk", wrk_without_latency);
    assert!(
        !output.status.success(),
        "wrk output without a latency distribution must fail loudly"
    );

    let script = read_repo_file("scripts/bench.sh");
    assert!(
        script.contains(
            "wrk -t 1 -c \"$CONCURRENCY\" -d \"$DURATION\" --latency -H \"Host: $rs_host\""
        ),
        "the wrk invocation must request the latency distribution\n"
    );
}
