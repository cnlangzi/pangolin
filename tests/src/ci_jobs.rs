//! The CI job graph and the test tiers it owns (issue #410).
//!
//! The pull-request workflow runs the workspace's test tiers in
//! stages: the lint gate first, the Linux phase second, the
//! cross-platform phase third.  Every integration-test target under
//! `crates/<crate>/tests/*.rs` has to be claimed by exactly one of
//! the jobs' cargo commands — a target that no command names would
//! never run, and a target that two of them name would run twice.
//!
//! These tests need neither the `integration` feature nor a real
//! binary: they parse the workflow and the Makefile, so they run in
//! the day-to-day `cargo test --workspace` / `make lint` cycle.

use std::collections::BTreeMap;
use std::fs;

use serde_yaml::Value;

use crate::common::{read_repo_file, repo_root, workspace_members};

/// The CI workflow, parsed.
fn workflow() -> Value {
    serde_yaml::from_str(&read_repo_file(".github/workflows/ci.yml"))
        .expect("the CI workflow is YAML")
}

/// The jobs of the workflow, by name.
fn jobs(workflow: &Value) -> BTreeMap<String, Value> {
    workflow
        .get("jobs")
        .and_then(Value::as_mapping)
        .expect("the CI workflow has a jobs mapping")
        .iter()
        .map(|(name, job)| (name.as_str().expect("a job name").to_string(), job.clone()))
        .collect()
}

/// The `needs:` of a job — the empty list when it declares none.
fn needs_of(job: &Value) -> Vec<String> {
    match job.get("needs") {
        None => Vec::new(),
        Some(Value::String(one)) => vec![one.clone()],
        Some(Value::Sequence(many)) => many
            .iter()
            .map(|name| name.as_str().expect("a job name in `needs`").to_string())
            .collect(),
        Some(other) => panic!("`needs` is neither a job name nor a list: {other:?}"),
    }
}

/// The steps of a job.
fn steps_of(job: &Value) -> Vec<Value> {
    job.get("steps")
        .and_then(Value::as_sequence)
        .cloned()
        .unwrap_or_default()
}

/// The `run:` of a step — the empty string when the step has none.
fn run_of(step: &Value) -> &str {
    step.get("run").and_then(Value::as_str).unwrap_or("")
}

/// The `key:` of a job's cargo cache step.
fn cache_key_of(job: &Value) -> String {
    job.get("steps")
        .and_then(Value::as_sequence)
        .expect("the job has steps")
        .iter()
        .find_map(|step| {
            let uses = step.get("uses").and_then(Value::as_str).unwrap_or("");
            if !uses.starts_with("actions/cache") {
                return None;
            }
            step.get("with")
                .and_then(|with| with.get("key"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| panic!("the job has no cargo cache step"))
}

/// The `restore-keys:` of a job's cargo cache step.
fn cache_restore_keys_of(job: &Value) -> Vec<String> {
    let step = job
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("the job has steps")
        .iter()
        .find(|step| {
            let uses = step.get("uses").and_then(Value::as_str).unwrap_or("");
            uses.starts_with("actions/cache")
        })
        .expect("the job has no cargo cache step");

    step.get("with")
        .and_then(|with| with.get("restore-keys"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

/// The `make` targets the steps of a job invoke.
///
/// The target is the second word of the line, so `make build-css` is
/// the `build-css` target and not the `build` one.
fn make_targets(job: &Value) -> Vec<String> {
    let mut targets = Vec::new();
    for step in steps_of(job) {
        for line in run_of(&step).lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            if words.first() == Some(&"make")
                && let Some(target) = words.get(1)
            {
                targets.push((*target).to_string());
            }
        }
    }
    targets
}

/// The `cargo test` commands of the workflow: the job that runs them
/// and the `-p <package>` / `--test <name>` pairs they name.
fn cargo_commands(workflow: &Value) -> Vec<(String, String, String)> {
    let mut commands = Vec::new();
    for (job, definition) in jobs(workflow) {
        for step in steps_of(&definition) {
            for line in run_of(&step).lines() {
                let words: Vec<&str> = line.split_whitespace().collect();
                if words.len() < 2 || words[0] != "cargo" || words[1] != "test" {
                    continue;
                }

                let mut packages = Vec::new();
                let mut targets = Vec::new();
                let mut index = 2;
                while index < words.len() {
                    match words[index] {
                        "-p" => {
                            packages.push(words[index + 1].to_string());
                            index += 2;
                        }
                        "--test" => {
                            targets.push(words[index + 1].to_string());
                            index += 2;
                        }
                        _ => index += 1,
                    }
                }

                for package in &packages {
                    for target in &targets {
                        commands.push((job.clone(), package.clone(), target.clone()));
                    }
                }
            }
        }
    }
    commands
}

/// The integration-test targets of the workspace: every
/// `crates/<crate>/tests/<name>.rs`, with the package it belongs to.
fn integration_targets() -> Vec<(String, String)> {
    let mut targets = Vec::new();
    for member in workspace_members() {
        if !member.path.starts_with("crates/") {
            continue;
        }
        let directory = repo_root().join(&member.path).join("tests");
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            targets.push((member.name.clone(), name.to_string()));
        }
    }
    targets.sort();
    targets
}

/// The recipe of one Makefile target.
fn recipe_of(makefile: &str, target: &str) -> String {
    let mut recipe = String::new();
    let mut in_target = false;

    for line in makefile.lines() {
        if !in_target {
            let trimmed = line.trim();
            if trimmed == format!("{target}:") || trimmed.starts_with(&format!("{target} ")) {
                in_target = true;
            }
            continue;
        }
        if !line.starts_with('\t') {
            break;
        }
        recipe.push_str(line.trim());
        recipe.push('\n');
    }

    recipe
}

/// The job graph the workflow has to carry.
///
/// The lint gate comes first, the Linux phase waits for it, and the
/// cross-platform phase waits for the Linux phase.  The packaging job
/// waits for the artifact it packages and nothing else.
const EXPECTED_NEEDS: [(&str, &[&str]); 6] = [
    ("lint", &[]),
    ("build", &["lint"]),
    ("tests", &["lint"]),
    ("packaging", &["build"]),
    ("smoke-cross", &["build", "tests"]),
    ("e2e", &["build", "tests"]),
];

/// The job graph is the stages the workflow runs in.
///
/// A pull request that fails the lint gate must not spend runner
/// minutes on the expensive phases, so every job but the gate waits
/// for something.
#[test]
fn the_ci_job_graph_has_the_staged_edges() {
    let workflow = workflow();
    let actual: BTreeMap<String, Vec<String>> = jobs(&workflow)
        .iter()
        .map(|(name, job)| (name.clone(), needs_of(job)))
        .collect();

    let expected: BTreeMap<String, Vec<String>> = EXPECTED_NEEDS
        .iter()
        .map(|(name, needs)| {
            (
                (*name).to_string(),
                needs.iter().map(|need| (*need).to_string()).collect(),
            )
        })
        .collect();

    assert_eq!(
        actual, expected,
        "the job graph changed: the lint gate comes first, the Linux \
         phase waits for it, the cross-platform phase waits for the \
         Linux phase, and the packaging job waits for its artifact"
    );
}

/// No job may escape the lint gate.
#[test]
fn every_job_but_the_lint_gate_waits_for_something() {
    let workflow = workflow();
    for (name, job) in jobs(&workflow) {
        if name == "lint" {
            continue;
        }
        assert!(
            job.get("needs").is_some(),
            "the `{name}` job declares no `needs`: it would start \
             before the lint gate and burn runner-minutes on a pull \
             request that is already red"
        );
    }
}

/// The tun's Windows unit tests live in the smoke-cross matrix.
///
/// The `test-windows` job was a runner of its own for one command;
/// the matrix entry compiles the same crate anyway.
#[test]
fn the_windows_unit_tests_run_in_the_smoke_cross_matrix() {
    let workflow = workflow();
    let jobs = jobs(&workflow);

    assert!(
        !jobs.contains_key("test-windows"),
        "the `test-windows` job is gone: its command joins the \
         `smoke-cross` matrix"
    );

    let matrix = jobs
        .get("smoke-cross")
        .and_then(|job| job.get("strategy"))
        .and_then(|strategy| strategy.get("matrix"))
        .and_then(|matrix| matrix.get("include"))
        .and_then(Value::as_sequence)
        .expect("the smoke-cross job has a matrix");

    let entry = matrix
        .iter()
        .find(|entry| entry.get("slug").and_then(Value::as_str) == Some("windows-amd64"))
        .expect("the matrix has a windows-amd64 entry");

    assert_eq!(
        entry.get("run-unit-tests").and_then(Value::as_bool),
        Some(true),
        "the windows-amd64 entry has to run the tun's unit tests"
    );

    let steps = steps_of(jobs.get("smoke-cross").expect("the smoke-cross job"));
    let step = steps
        .iter()
        .find(|step| run_of(step).trim() == "cargo test -p tun")
        .expect("the smoke-cross job runs `cargo test -p tun`");

    assert_eq!(
        step.get("if").and_then(Value::as_str),
        Some("matrix.run-unit-tests == true"),
        "the unit-test step has to be conditioned on the matrix flag"
    );
}

/// The matrix keeps its four entries, and the build step stays
/// unconditional — the smoke job's contract is that the cross targets
/// compile.
#[test]
fn the_smoke_cross_matrix_keeps_its_four_entries() {
    let workflow = workflow();
    let jobs = jobs(&workflow);
    let job = jobs.get("smoke-cross").expect("the smoke-cross job");

    let matrix = job
        .get("strategy")
        .and_then(|strategy| strategy.get("matrix"))
        .and_then(|matrix| matrix.get("include"))
        .and_then(Value::as_sequence)
        .expect("the smoke-cross job has a matrix");

    let slugs: Vec<&str> = matrix
        .iter()
        .filter_map(|entry| entry.get("slug").and_then(Value::as_str))
        .collect();
    assert_eq!(
        slugs,
        vec!["macos-arm64", "macos-x64", "windows-amd64", "windows-arm64"],
        "the matrix has to keep its four entries"
    );

    let steps = steps_of(job);
    let build = steps
        .iter()
        .find(|step| run_of(step).contains("cargo build"))
        .expect("the smoke-cross job builds its targets");
    assert!(
        build.get("if").is_none(),
        "the build step has to stay unconditional: the smoke job's \
         contract is that the cross targets compile"
    );
}

/// The three Ubuntu jobs share one cargo cache family, so the tests
/// job restores the tree the lint job compiled.
#[test]
fn the_ubuntu_jobs_share_one_cargo_cache_family() {
    let workflow = workflow();
    let jobs = jobs(&workflow);

    for name in ["lint", "tests", "e2e"] {
        let key = cache_key_of(jobs.get(name).expect("the job"));
        assert!(
            key.starts_with("${{ runner.os }}-cargo-1.96-"),
            "the `{name}` job's cache key `{key}` is not in the \
             shared family"
        );
    }

    let restore = cache_restore_keys_of(jobs.get("tests").expect("the tests job"));
    assert!(
        restore
            .iter()
            .any(|key| key == "${{ runner.os }}-cargo-1.96-"),
        "the tests job has to restore the tree the lint job compiled, \
         so its restore-keys carry the lint job's family prefix"
    );
}

/// The tests job runs the integration-test targets — and only them.
#[test]
fn the_tests_job_runs_the_integration_targets_and_nothing_else() {
    let workflow = workflow();
    let jobs = jobs(&workflow);
    let job = jobs.get("tests").expect("the tests job");

    assert_eq!(
        job.get("name").and_then(Value::as_str),
        Some("Integration tests"),
        "the job that runs the integration-test targets is renamed"
    );

    let runs: Vec<String> = steps_of(job)
        .iter()
        .map(|step| run_of(step).trim().to_string())
        .collect();

    assert!(
        runs.iter()
            .any(|run| run == "cargo test -p pangolin-core --test allocations"),
        "the tests job has to run the core allocation target"
    );
    assert!(
        runs.iter()
            .any(|run| run == "cargo test -p ngx --test allocations --test cert_link"),
        "the tests job has to run the ngx allocation and cert-link targets"
    );
    assert!(
        !runs
            .iter()
            .any(|run| run.contains("cargo test --workspace")),
        "the tests job must not run the whole workspace again"
    );
    assert!(
        !runs.iter().any(|run| run.contains("--test acme")),
        "the ACME target belongs to the e2e job"
    );
}

/// The e2e job tests the binaries the build job compiled.
#[test]
fn the_e2e_job_downloads_the_binaries_it_tests() {
    let workflow = workflow();
    let jobs = jobs(&workflow);
    let job = jobs.get("e2e").expect("the e2e job");

    let steps = steps_of(job);
    let download_at = steps
        .iter()
        .position(|step| {
            step.get("uses")
                .and_then(Value::as_str)
                .map(|uses| uses.starts_with("actions/download-artifact"))
                .unwrap_or(false)
        })
        .expect("the e2e job downloads the artifact");
    let download = &steps[download_at];

    assert_eq!(
        download
            .get("with")
            .and_then(|with| with.get("name"))
            .and_then(Value::as_str),
        Some("pangolin-linux-amd64"),
        "the e2e job downloads the build job's artifact"
    );
    assert_eq!(
        download
            .get("with")
            .and_then(|with| with.get("path"))
            .and_then(Value::as_str),
        Some("bin"),
        "the artifact lands in the directory the harness looks in"
    );

    // The artifact is a zip, and zipping drops the mode bits: the
    // extracted binaries carry 644 and the harness spawns them
    // directly, so every `real_e2e_*` test would die with "Permission
    // denied".  The job has to make them executable again.
    let chmod = steps
        .iter()
        .position(|step| {
            let run = run_of(step);
            run.contains("chmod") && run.contains("pangolin-ngx") && run.contains("pangolin-tun")
        })
        .expect("the e2e job makes the downloaded binaries executable");
    assert!(
        download_at < chmod,
        "the binaries have to be made executable after they are downloaded"
    );

    let targets = make_targets(job);
    assert!(
        !targets
            .iter()
            .any(|target| target == "build" || target == "test-e2e"),
        "the e2e job must not compile the release binaries a second \
         time, it has to use the artifact"
    );
}

/// The e2e job runs the e2e tier and the ACME tier, and keeps the
/// Pebble service they need.
#[test]
fn the_e2e_job_runs_the_e2e_tier_and_the_acme_tier() {
    let workflow = workflow();
    let jobs = jobs(&workflow);
    let job = jobs.get("e2e").expect("the e2e job");

    let runs: Vec<String> = steps_of(job)
        .iter()
        .map(|step| run_of(step).trim().to_string())
        .collect();

    assert!(
        runs.iter().any(|run| {
            run == "cargo test -p pangolin-integration-tests --features integration --lib"
        }),
        "the e2e job has to run the e2e tier"
    );
    assert!(
        runs.iter()
            .any(|run| run == "cargo test -p ngx --features integration --test acme"),
        "the e2e job has to run the ACME tier"
    );

    assert!(
        job.get("services")
            .and_then(|services| services.get("pebble"))
            .is_some(),
        "the e2e job keeps the Pebble service"
    );
    assert!(
        runs.iter().any(|run| run.contains("localhost.test")),
        "the e2e job keeps the /etc/hosts entry"
    );
}

/// The admin crate embeds the generated stylesheet, so the CSS has to
/// be built before anything compiles.
#[test]
fn the_e2e_job_builds_the_admin_css_before_it_compiles() {
    let workflow = workflow();
    let jobs = jobs(&workflow);
    let steps = steps_of(jobs.get("e2e").expect("the e2e job"));

    let css = steps
        .iter()
        .position(|step| run_of(step).trim() == "make build-css")
        .expect("the e2e job builds the admin CSS");
    let first_test = steps
        .iter()
        .position(|step| run_of(step).contains("cargo test"))
        .expect("the e2e job runs tests");

    assert!(
        css < first_test,
        "the CSS has to be built before the test targets compile"
    );
}

/// Every integration-test target is claimed by exactly one job.
///
/// A target that no command names would never run, and a target that
/// two commands name would run twice.
#[test]
fn every_integration_test_target_is_claimed_by_exactly_one_job() {
    let workflow = workflow();
    let targets = integration_targets();
    assert!(
        !targets.is_empty(),
        "the workspace carries no integration-test target"
    );

    let commands = cargo_commands(&workflow);
    for (package, target) in &targets {
        let claims: Vec<&str> = commands
            .iter()
            .filter(|(_, named_package, named_target)| {
                named_package == package && named_target == target
            })
            .map(|(job, _, _)| job.as_str())
            .collect();

        assert_eq!(
            claims.len(),
            1,
            "the integration-test target `{package}/{target}` is \
             claimed by {claims:?}: a CI command has to name it exactly \
             once"
        );
    }
}

/// A command that names a target that does not exist fails the job at
/// runtime, so the contract catches it here.
#[test]
fn every_target_the_workflow_names_exists() {
    let workflow = workflow();
    let targets = integration_targets();

    for (job, package, target) in cargo_commands(&workflow) {
        assert!(
            targets.contains(&(package.clone(), target.clone())),
            "the `{job}` job names the test target `{package}/{target}`, \
             which does not exist"
        );
    }
}

/// The local gate claims no integration-test target, so the CI job
/// owns them.
#[test]
fn the_local_gate_does_not_claim_an_integration_test_target() {
    let makefile = read_repo_file("Makefile");
    let recipe = recipe_of(&makefile, "test");

    assert!(
        recipe.contains("--lib --bins"),
        "the Makefile's `test:` recipe has to carry `--lib --bins`: \
         without them the local gate would claim the integration-test \
         targets the CI job owns"
    );
}
