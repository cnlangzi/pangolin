//! The deploy switch that keeps a hand-written remote `tun.yml`
//! (issue #294).
//!
//! `make play-tun` re-renders `/usr/local/pangolin/tun.yml` on every
//! tun host from the values in `.env`. An operator who keeps a
//! per-host `tun.yml` on the box needs a deploy that leaves it alone:
//! `PLAY_TUN_CONFIG=skip` is that switch.
//!
//! The Makefile tests drive the repository's own `Makefile` with
//! `make -n` (print the recipe, run nothing) in a throwaway
//! directory — no Ansible, no network, no host is touched. The role's
//! task graph is checked by parsing its YAML.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

use crate::common::{read_repo_file, repo_root};

/// The tun role's tasks, in the order the role runs them.
///
/// The two pre-flight tasks come first on purpose: with the upload
/// skipped, a host without a `tun.yml` has to fail before anything
/// on it is touched.
const TUN_ROLE_TASKS: [&str; 10] = [
    "Check the remote tun.yml exists (PLAY_TUN_CONFIG=skip)",
    "Fail when skipping the upload on a host without tun.yml",
    "Check if pangolin user exists",
    "Create pangolin user (only if absent)",
    "Create workdir",
    "Backup existing tun binary to .bak",
    "Upload tun binary",
    "Upload tun config",
    "Upload tun systemd service",
    "Enable tun service",
];

/// The path the tun client reads its configuration from — the file
/// the switch protects.
const REMOTE_TUN_CONFIG: &str = "/usr/local/pangolin/tun.yml";

/// A host tool on the `PATH`, if the host has it.
fn host_tool(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Run `make -n -f <repo>/Makefile <target>` in `cwd`.
///
/// `-n` prints the recipe instead of running it, so the deploy never
/// reaches Ansible. The switch is the only variable the tests set:
/// the ambient environment of the developer — and of the `make` that
/// runs `cargo test` — must not decide the outcome.
///
/// `None` when the host has no `make`: the repository's whole
/// workflow runs through it, but a developer without it can still run
/// the rest of the suite.
fn make_dry_run(cwd: &Path, target: &str, play_tun_config: Option<&str>) -> Option<Output> {
    if host_tool("make").is_none() {
        eprintln!("make is missing — skipping");
        return None;
    }
    let mut cmd = Command::new("make");
    cmd.arg("-n")
        .arg("-f")
        .arg(repo_root().join("Makefile"))
        .arg(target)
        .current_dir(cwd)
        .env_remove("PLAY_TUN_CONFIG")
        // A `make` that inherits another `make`'s flags prints
        // "Entering directory" and can inherit its dry run.
        .env_remove("MAKEFLAGS")
        .env_remove("MAKELEVEL")
        .env_remove("MFLAGS")
        .env_remove("GNUMAKEFLAGS");
    if let Some(value) = play_tun_config {
        cmd.env("PLAY_TUN_CONFIG", value);
    }
    Some(cmd.output().expect("make must be runnable"))
}

/// The stdout of a `make` run.
fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The stderr of a `make` run.
fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A throwaway directory that stands in for the repository root: the
/// `Makefile` is read from the repository, the recipes run here.
fn deploy_dir() -> TempDir {
    tempfile::tempdir().expect("a throwaway directory")
}

/// The tun role's task list, parsed from its YAML.
fn tun_role_tasks() -> Vec<serde_yaml::Value> {
    let text = read_repo_file("deploy/playbooks/roles/tun/tasks/main.yml");
    serde_yaml::from_str(&text).expect("the tun role's task file must be YAML")
}

/// The task named `name`, or a panic naming the tasks that are there.
fn task_named<'a>(tasks: &'a [serde_yaml::Value], name: &str) -> &'a serde_yaml::Value {
    tasks
        .iter()
        .find(|task| task.get("name").and_then(|n| n.as_str()) == Some(name))
        .unwrap_or_else(|| {
            let names: Vec<&str> = tasks
                .iter()
                .filter_map(|task| task.get("name").and_then(|n| n.as_str()))
                .collect();
            panic!("the tun role has no task named `{name}` — it has: {names:?}")
        })
}

/// The `when` condition of a task, as written.
fn when_of(task: &serde_yaml::Value) -> Option<&str> {
    task.get("when").and_then(|w| w.as_str())
}

// ── the Makefile ────────────────────────────────────────────────────────────

/// Without the switch the deploy re-renders the tun config — the
/// behaviour of every deploy before the switch existed.
#[test]
fn play_tun_uploads_config_by_default() {
    let dir = deploy_dir();
    let Some(output) = make_dry_run(dir.path(), "play-tun", None) else {
        return;
    };

    assert!(
        output.status.success(),
        "the default deploy must succeed:\n{}",
        stderr_of(&output)
    );
    let stdout = stdout_of(&output);
    assert!(
        stdout.contains("-e tun_config_upload=true"),
        "the default deploy must re-render the tun config:\n{stdout}"
    );
}

/// `PLAY_TUN_CONFIG=skip` keeps the remote config and says so.
#[test]
fn play_tun_skips_config_upload_when_play_tun_config_is_skip() {
    let dir = deploy_dir();
    let Some(output) = make_dry_run(dir.path(), "play-tun", Some("skip")) else {
        return;
    };

    assert!(
        output.status.success(),
        "the skip deploy must succeed:\n{}",
        stderr_of(&output)
    );
    let stdout = stdout_of(&output);
    assert!(
        stdout.contains("-e tun_config_upload=false"),
        "`PLAY_TUN_CONFIG=skip` must keep the remote tun config:\n{stdout}"
    );

    // The operator has to be told that the config was not updated —
    // a deploy that looks successful but leaves the config alone is
    // exactly the surprise the switch exists to avoid.
    let notice = stdout
        .lines()
        .find(|line| line.contains("PLAY_TUN_CONFIG=skip"))
        .unwrap_or_else(|| panic!("the skip deploy must announce itself:\n{stdout}"));
    assert!(
        notice.contains("keeping the remote /usr/local/pangolin/tun.yml"),
        "the notice must name the file it keeps:\n{notice}"
    );
    assert!(
        notice.contains(">&2"),
        "the notice belongs on stderr, not in the recipe's output:\n{notice}"
    );
}

/// The switch can also live in `.env` — the file the deploy reads its
/// other values from.
#[test]
fn play_tun_reads_play_tun_config_from_dot_env() {
    let dir = deploy_dir();
    // `.env` allows a quoted value (its rules say the quotes are
    // stripped), so the switch has to read every spelling of one.
    for value in ["skip", "'skip'", "\"skip\""] {
        fs::write(
            dir.path().join(".env"),
            format!("PLAY_TUN_CONFIG={value}\n"),
        )
        .expect("write .env");

        let Some(output) = make_dry_run(dir.path(), "play-tun", None) else {
            return;
        };

        assert!(
            output.status.success(),
            "the deploy must succeed:\n{}",
            stderr_of(&output)
        );
        let stdout = stdout_of(&output);
        assert!(
            stdout.contains("-e tun_config_upload=false"),
            "`.env` must be able to switch the config upload off (`{value}`):\n{stdout}"
        );
    }
}

/// A value the switch does not define aborts the deploy. It must not
/// fall back to `deploy`: a typo would overwrite the very config the
/// operator wanted to keep.
#[test]
fn play_tun_rejects_unknown_play_tun_config_value() {
    let dir = deploy_dir();
    for value in [
        "SKIP",
        "Skip",
        "1",
        "true",
        "yes",
        "deploy now",
        "skip deploy",
    ] {
        let Some(output) = make_dry_run(dir.path(), "play-tun", Some(value)) else {
            return;
        };

        assert!(
            !output.status.success(),
            "`PLAY_TUN_CONFIG={value}` must fail the deploy:\n{}",
            stdout_of(&output)
        );
        let stderr = stderr_of(&output);
        assert!(
            stderr.contains(&format!(
                "PLAY_TUN_CONFIG must be 'deploy' or 'skip' (got '{value}')"
            )),
            "`PLAY_TUN_CONFIG={value}` must say what it got:\n{stderr}"
        );
        assert!(
            !stdout_of(&output).contains("ansible-playbook"),
            "the deploy must not reach ansible-playbook:\n{}",
            stdout_of(&output)
        );
    }
}

// ── the role ────────────────────────────────────────────────────────────────

/// The config upload is the only task the switch turns off, and the
/// playbook's default keeps a plain `ansible-playbook` run uploading.
#[test]
fn tun_role_only_uploads_config_when_tun_config_upload_is_true() {
    let tasks = tun_role_tasks();

    let upload = task_named(&tasks, "Upload tun config");
    assert_eq!(
        when_of(upload),
        Some("tun_config_upload | bool"),
        "the config upload must be gated on the switch"
    );
    assert_eq!(
        upload.get("notify").and_then(|n| n.as_str()),
        Some("restart tun"),
        "the upload keeps its handler — a changed config restarts the tun"
    );

    // Every other task of the role is untouched, in the same order.
    let names: Vec<&str> = tasks
        .iter()
        .filter_map(|task| task.get("name").and_then(|n| n.as_str()))
        .collect();
    assert_eq!(
        names, TUN_ROLE_TASKS,
        "the tun role's task list must not change"
    );

    // A direct `ansible-playbook ./tun.yml -i hosts` (no Makefile)
    // still uploads the config.
    let playbook = read_repo_file("deploy/playbooks/tun.yml");
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&playbook).expect("the playbook must be YAML");
    let vars = parsed
        .get(0)
        .and_then(|play| play.get("vars"))
        .expect("the tun playbook must carry a `vars:` block");
    assert_eq!(
        vars.get("tun_config_upload").and_then(|v| v.as_bool()),
        Some(true),
        "the playbook's default must upload the config"
    );
}

/// With the upload skipped, the role checks that the remote config is
/// there — before it changes anything on the host.
#[test]
fn tun_role_fails_fast_when_skipping_upload_without_remote_config() {
    let tasks = tun_role_tasks();

    let stat_task = task_named(
        &tasks,
        "Check the remote tun.yml exists (PLAY_TUN_CONFIG=skip)",
    );
    assert_eq!(
        stat_task
            .get("ansible.builtin.stat")
            .and_then(|s| s.get("path"))
            .and_then(|p| p.as_str()),
        Some(REMOTE_TUN_CONFIG),
        "the check must look at the config the tun client reads"
    );
    assert_eq!(
        when_of(&stat_task),
        Some("not (tun_config_upload | bool)"),
        "the check only runs when the upload is skipped"
    );

    let fail = task_named(
        &tasks,
        "Fail when skipping the upload on a host without tun.yml",
    );
    assert_eq!(
        when_of(fail),
        Some("not (tun_config_upload | bool)"),
        "the assertion only runs when the upload is skipped"
    );
    let assertion = fail
        .get("ansible.builtin.assert")
        .expect("the failure task must use the assert module");
    assert_eq!(
        assertion.get("that").and_then(|t| t.as_str()),
        Some("tun_remote_config.stat.exists"),
        "the failure must be about the missing config file"
    );

    // The message has to tell the operator which host is broken and
    // how to fix it.
    let fail_msg = assertion
        .get("fail_msg")
        .and_then(|m| m.as_str())
        .expect("the failure must carry a message");
    assert!(
        fail_msg.contains("{{ inventory_hostname }}"),
        "the message must name the host:\n{fail_msg}"
    );
    assert!(
        fail_msg.contains(REMOTE_TUN_CONFIG),
        "the message must name the file:\n{fail_msg}"
    );
    assert!(
        fail_msg.contains("PLAY_TUN_CONFIG=deploy"),
        "the message must say how to fix it:\n{fail_msg}"
    );

    // The check runs before the binary is uploaded: a host that fails
    // it must not have been changed.
    let index_of = |name: &str| {
        tasks
            .iter()
            .position(|task| task.get("name").and_then(|n| n.as_str()) == Some(name))
            .unwrap_or_else(|| panic!("the tun role has no task named `{name}`"))
    };
    let binary = index_of("Upload tun binary");
    assert!(
        index_of("Check the remote tun.yml exists (PLAY_TUN_CONFIG=skip)") < binary,
        "the check must run before the binary is uploaded"
    );
    assert!(
        index_of("Fail when skipping the upload on a host without tun.yml") < binary,
        "the failure must happen before the binary is uploaded"
    );
}

// ── the phony deploy targets ────────────────────────────────────────────────

/// The deploy targets produce no file, so a file or directory of the
/// same name in the repository root must not turn them into a no-op.
#[test]
fn play_targets_run_even_when_a_same_named_file_exists() {
    let dir = deploy_dir();
    for target in ["play", "play-ngx", "play-tun"] {
        fs::write(dir.path().join(target), "").expect("write the shadowing file");
    }

    for target in ["play", "play-ngx", "play-tun"] {
        let Some(output) = make_dry_run(dir.path(), target, None) else {
            return;
        };

        assert!(
            output.status.success(),
            "`make {target}` must succeed:\n{}",
            stderr_of(&output)
        );
        let stdout = stdout_of(&output);
        assert!(
            stdout.contains("ansible-playbook"),
            "`make {target}` must run its recipe:\n{stdout}"
        );
        assert!(
            !stdout.contains("is up to date"),
            "`make {target}` must not be skipped as up to date:\n{stdout}"
        );
    }
}
