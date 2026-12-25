//! The CI job graph and the test tiers it owns (issue #415).
//!
//! The pull-request workflow has one gate and three jobs that
//! consume what it produces: the `lint-build` gate carries the lint
//! phase, the integration-test phase and the release compile in that
//! order, and `packaging`, `smoke-cross` and `e2e` wait for it.
//! Every integration-test target under `crates/<crate>/tests/*.rs`
//! has to be claimed by exactly one of the jobs' cargo commands — a
//! target that no command names would never run, and a target that
//! two of them name would run twice.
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

/// The `uses:` of a step — the empty string when the step has none.
fn uses_of(step: &Value) -> &str {
    step.get("uses").and_then(Value::as_str).unwrap_or("")
}

/// The index of the first step that `matches`.
///
/// The steps are located by what they do rather than by their
/// position, so the assertion that follows is about the order and
/// not about an index that a reordering would shift.
fn step_index(steps: &[Value], what: &str, matches: impl Fn(&Value) -> bool) -> usize {
    steps
        .iter()
        .position(matches)
        .unwrap_or_else(|| panic!("the job has no {what} step"))
}

/// The value of a `with:` entry, as the workflow writes it.
///
/// A YAML number is read back as one — `toolchain: 1.96` is a float
/// and `node-version: 22` an integer — so the entry is rendered
/// instead of compared as a string.
fn with_entry(step: &Value, key: &str) -> Option<String> {
    let value = step.get("with")?.get(key)?;
    Some(match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        other => format!("{other:?}"),
    })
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

/// Every cache key of a job: the `key:` of each `actions/cache`
/// step it has, together with that step's `restore-keys:`.
///
/// A job may hold more than one cache step, so the keys are
/// collected rather than the first one taken.
fn cache_keys_of(job: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    for step in steps_of(job) {
        if !uses_of(&step).starts_with("actions/cache") {
            continue;
        }
        let Some(with) = step.get("with") else {
            continue;
        };
        if let Some(key) = with.get("key").and_then(Value::as_str) {
            keys.push(key.to_string());
        }
        for restore in with
            .get("restore-keys")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .lines()
        {
            let restore = restore.trim();
            if !restore.is_empty() {
                keys.push(restore.to_string());
            }
        }
    }
    keys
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

/// The jobs that name an integration-test target.
fn claims_of<'a>(
    commands: &'a [(String, String, String)],
    package: &str,
    target: &str,
) -> Vec<&'a str> {
    commands
        .iter()
        .filter(|(_, named_package, named_target)| {
            named_package == package && named_target == target
        })
        .map(|(job, _, _)| job.as_str())
        .collect()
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
/// One gate and three jobs that consume what it produces: the gate
/// waits for nothing, the other three wait for the gate.
const EXPECTED_NEEDS: [(&str, &[&str]); 4] = [
    ("lint-build", &[]),
    ("packaging", &["lint-build"]),
    ("smoke-cross", &["lint-build"]),
    ("e2e", &["lint-build"]),
];

/// The job graph is one gate and three consumers.
///
/// A pull request that fails the gate must not spend runner minutes
/// on the expensive phases, so every job but the gate waits for it.
#[test]
fn the_ci_job_graph_has_the_gate_edges() {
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
        "the job graph changed: the `lint-build` gate waits for \
         nothing, and the packaging, smoke-cross and e2e jobs wait \
         for the gate"
    );
}

/// No job may escape the gate.
#[test]
fn every_job_but_the_gate_waits_for_the_gate() {
    let workflow = workflow();
    for (name, job) in jobs(&workflow) {
        if name == "lint-build" {
            continue;
        }
        let needs = needs_of(&job);
        assert!(
            needs.iter().any(|need| need == "lint-build"),
            "the `{name}` job does not wait for the `lint-build` \
             gate: it would start before the gate and burn \
             runner-minutes on a pull request that is already red"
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

/// The Linux jobs share one cargo cache family, so the e2e job
/// restores the tree the gate compiled.
///
/// The family names the runner image: a `target/` tree carries the
/// binaries of the image it was built on, so a tree built on a newer
/// image must not be restored into an older one.
#[test]
fn the_linux_jobs_share_one_cargo_cache_family() {
    let workflow = workflow();
    let jobs = jobs(&workflow);

    for name in ["lint-build", "e2e"] {
        let key = cache_key_of(jobs.get(name).expect("the job"));
        assert!(
            key.starts_with("${{ runner.os }}-ubuntu-22.04-cargo-1.96-"),
            "the `{name}` job's cache key `{key}` is not in the \
             shared family"
        );
    }

    let restore = cache_restore_keys_of(jobs.get("e2e").expect("the e2e job"));
    assert!(
        restore
            .iter()
            .any(|key| key == "${{ runner.os }}-ubuntu-22.04-cargo-1.96-"),
        "the e2e job has to restore the tree the gate compiled, so \
         its restore-keys carry the family's prefix"
    );
}

/// The gate names the integration-test targets — and only them.
///
/// The gate carries the lint phase and the release compile as well,
/// but the two cargo commands below are the ones that own the
/// `crates/<crate>/tests/` targets.
#[test]
fn the_gate_names_the_integration_targets_and_nothing_else() {
    let workflow = workflow();
    let jobs = jobs(&workflow);
    let job = jobs.get("lint-build").expect("the gate job");

    let runs: Vec<String> = steps_of(job)
        .iter()
        .map(|step| run_of(step).trim().to_string())
        .collect();

    assert!(
        runs.iter()
            .any(|run| run == "cargo test -p pangolin-core --test allocations"),
        "the gate has to run the core allocation target"
    );
    assert!(
        runs.iter()
            .any(|run| run == "cargo test -p ngx --test allocations --test cert_link"),
        "the gate has to run the ngx allocation and cert-link targets"
    );
    assert!(
        !runs
            .iter()
            .any(|run| run.contains("cargo test --workspace")),
        "the gate must not run the whole workspace again: the lint \
         phase already does"
    );
    assert!(
        !runs.iter().any(|run| run.contains("--test acme")),
        "the ACME target belongs to the e2e job"
    );

    // Every integration-test target the e2e job does not name is the
    // gate's.  The ACME tier is the exception: it needs the Pebble
    // service the gate does not run, so it stays in the e2e job.
    let commands = cargo_commands(&workflow);
    for (package, target) in integration_targets() {
        let claims = claims_of(&commands, &package, &target);
        if claims.contains(&"e2e") {
            continue;
        }
        assert_eq!(
            claims,
            vec!["lint-build"],
            "the integration-test target `{package}/{target}` has to \
             be claimed by the gate"
        );
    }
}

/// The gate's step order is the gate.
///
/// The lint phase runs first, the integration-test phase second and
/// the release compile last: a failure in either test phase has to
/// stop the release compile, and only the step order can guarantee
/// that.
#[test]
fn the_gate_carries_the_three_phases_in_order() {
    let workflow = workflow();
    let jobs = jobs(&workflow);
    let job = jobs.get("lint-build").expect("the gate job");
    let steps = steps_of(job);

    assert!(
        job.get("needs").is_none(),
        "the gate declares no `needs`: it is the first job of the \
         workflow"
    );

    let checkout = step_index(&steps, "checkout", |step| {
        uses_of(step).starts_with("actions/checkout")
    });
    let dependencies = step_index(&steps, "native-dependency install", |step| {
        run_of(step).contains("apt-get install -y cmake libssl-dev pkg-config")
    });
    let toolchain = step_index(&steps, "toolchain install", |step| {
        uses_of(step).starts_with("dtolnay/rust-toolchain")
    });
    let node = step_index(&steps, "node install", |step| {
        uses_of(step).starts_with("actions/setup-node")
    });
    let cache = step_index(&steps, "cargo cache", |step| {
        uses_of(step).starts_with("actions/cache")
    });
    let lint = step_index(&steps, "lint phase", |step| {
        run_of(step).trim() == "make lint"
    });
    let core_tests = step_index(&steps, "core integration tests", |step| {
        run_of(step).trim() == "cargo test -p pangolin-core --test allocations"
    });
    let ngx_tests = step_index(&steps, "ngx integration tests", |step| {
        run_of(step).trim() == "cargo test -p ngx --test allocations --test cert_link"
    });
    let build = step_index(&steps, "release compile", |step| {
        run_of(step).trim() == "make build"
    });
    let upload = step_index(&steps, "artifact upload", |step| {
        uses_of(step).starts_with("actions/upload-artifact")
    });

    let order = [
        ("the checkout", checkout),
        ("the native build dependencies", dependencies),
        ("the Rust toolchain", toolchain),
        ("node", node),
        ("the cargo cache", cache),
        ("the lint phase", lint),
        ("the core integration tests", core_tests),
        ("the ngx integration tests", ngx_tests),
        ("the release compile", build),
        ("the artifact upload", upload),
    ];

    for pair in order.windows(2) {
        assert!(
            pair[0].1 < pair[1].1,
            "{} comes after {}: the gate's phases have to run in the \
             order the job graph relies on",
            pair[1].0,
            pair[0].0
        );
    }

    assert_eq!(
        steps.len(),
        order.len(),
        "the gate carries exactly the steps of the contract: one \
         checkout, one toolchain install, one cache and the three \
         phases"
    );
}

/// The gate installs what its phases need before the first cargo
/// command.
///
/// The lint phase needs the native dependencies as well:
/// `libz-ng-sys` compiles C through cmake and `openssl-sys` is
/// cgo, so the old lint job relied on the runner image shipping them
/// preinstalled.
#[test]
fn the_gate_installs_its_dependencies_before_the_first_cargo_command() {
    let workflow = workflow();
    let jobs = jobs(&workflow);
    let job = jobs.get("lint-build").expect("the gate job");
    let steps = steps_of(job);

    let dependencies = step_index(&steps, "native-dependency install", |step| {
        run_of(step).contains("apt-get install -y cmake libssl-dev pkg-config")
    });
    let toolchain = step_index(&steps, "toolchain install", |step| {
        uses_of(step).starts_with("dtolnay/rust-toolchain")
    });
    let node = step_index(&steps, "node install", |step| {
        uses_of(step).starts_with("actions/setup-node")
    });
    let lint = step_index(&steps, "lint phase", |step| {
        run_of(step).trim() == "make lint"
    });

    assert!(
        dependencies < toolchain && toolchain < node && node < lint,
        "the three install steps have to precede the first cargo \
         command: the lint phase compiles the workspace"
    );

    let toolchain_step = &steps[toolchain];
    assert_eq!(
        with_entry(toolchain_step, "toolchain").as_deref(),
        Some("1.96"),
        "the gate pins the Rust 1.96 toolchain"
    );
    assert_eq!(
        with_entry(toolchain_step, "components").as_deref(),
        Some("rustfmt, clippy"),
        "the lint phase needs rustfmt and clippy"
    );

    let node_step = &steps[node];
    assert_eq!(
        with_entry(node_step, "node-version").as_deref(),
        Some("22"),
        "the client-side tests run under node 22"
    );
}

/// The gate has one cargo cache step, and its key names the runner
/// image.
///
/// The image label is what keeps the family apart: `runner.os` is
/// `Linux` for every ubuntu image, so a tree built on a newer image
/// would otherwise be restored into the gate.
#[test]
fn the_gate_has_exactly_one_cargo_cache_step() {
    let workflow = workflow();
    let jobs = jobs(&workflow);
    let job = jobs.get("lint-build").expect("the gate job");

    let steps = steps_of(job);
    let caches: Vec<&Value> = steps
        .iter()
        .filter(|step| uses_of(step).starts_with("actions/cache"))
        .collect();

    assert_eq!(
        caches.len(),
        1,
        "the gate has {} cargo cache steps: one job has one cache \
         save, and a second step over the same paths is wasted",
        caches.len()
    );

    let cache = caches[0];
    assert_eq!(
        with_entry(cache, "key").as_deref(),
        Some(
            "${{ runner.os }}-ubuntu-22.04-cargo-1.96-${{ hashFiles('**/Cargo.lock', '**/Cargo.toml', '**/*.rs') }}"
        ),
        "the gate's cache key names the image it was built on"
    );
    assert_eq!(
        cache_restore_keys_of(job),
        vec!["${{ runner.os }}-ubuntu-22.04-cargo-1.96-".to_string()],
        "the gate's restore-keys are the family's prefix"
    );
}

/// The gate uploads the two release binaries, and nothing else.
#[test]
fn the_gate_uploads_the_release_binaries() {
    let workflow = workflow();
    let jobs = jobs(&workflow);
    let job = jobs.get("lint-build").expect("the gate job");

    let steps = steps_of(job);
    let upload = steps
        .iter()
        .find(|step| uses_of(step).starts_with("actions/upload-artifact"))
        .expect("the gate uploads the release binaries");

    assert_eq!(
        with_entry(upload, "name").as_deref(),
        Some("pangolin-linux-amd64"),
        "the artifact keeps its name: the packaging and e2e jobs \
         download it by name"
    );

    let paths: Vec<String> = with_entry(upload, "path")
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(
        paths,
        vec![
            "bin/pangolin-ngx".to_string(),
            "bin/pangolin-tun".to_string()
        ],
        "the artifact holds the two binaries"
    );

    assert_eq!(
        with_entry(upload, "if-no-files-found").as_deref(),
        Some("error"),
        "a release compile that produced no binary has to fail the \
         job rather than upload an empty artifact"
    );
}

/// Every Linux job runs on the same image.
///
/// The release compile records the glibc floor of the image it ran
/// on, and the packages install that binary on older hosts, so the
/// image is not a detail the jobs may differ on.
#[test]
fn every_linux_job_runs_on_the_same_image() {
    let workflow = workflow();
    let jobs = jobs(&workflow);

    for name in ["lint-build", "packaging", "e2e"] {
        assert_eq!(
            jobs.get(name)
                .expect("the job")
                .get("runs-on")
                .and_then(Value::as_str),
            Some("ubuntu-22.04"),
            "the `{name}` job has to run on ubuntu-22.04: every \
             Linux job shares one image and one cargo cache family"
        );
    }

    assert_eq!(
        jobs.get("smoke-cross")
            .expect("the smoke-cross job")
            .get("runs-on")
            .and_then(Value::as_str),
        Some("${{ matrix.runs-on }}"),
        "the smoke-cross job runs on the matrix's image"
    );
}

/// No cache key may name the runner image through an expression.
///
/// `runner.runs-on` is not a property of the runner context — it
/// evaluates to the empty string — so a key that carries it names no
/// image at all, and the isolation between the trees was accidental.
#[test]
fn no_cache_key_names_the_runner_image_expression() {
    let workflow = workflow();

    for (name, job) in jobs(&workflow) {
        for key in cache_keys_of(&job) {
            assert!(
                !key.contains("runner.runs-on"),
                "the `{name}` job's cache key `{key}` names the \
                 runner image through `runner.runs-on`, which is not \
                 a property of the runner context"
            );
        }
    }
}

/// The e2e job tests the binaries the gate compiled.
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
        "the e2e job downloads the gate's artifact"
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
