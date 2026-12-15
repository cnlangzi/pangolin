//! Regression tests for the release's tailwindcss CLI download (issue #311).
//!
//! The release builds the admin UI's CSS on Linux and on macOS, and
//! rust-embed snapshots the result into the published binary — so the
//! tailwindcss CLI is a build input, not a convenience.  It has to come
//! from the official release and it has to be the file that release's
//! own `sha256sums.txt` vouches for.
//!
//! These tests drive the real `build/download-tailwindcss.sh` against a
//! local HTTP server that impersonates the GitHub release — nothing is
//! mocked inside the script — and assert on the workflow that calls it.
//! No network, no root, no real release: they run in the day-to-day
//! `cargo test --workspace` / `make lint` cycle.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use serde_yaml::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::common::{Handler, Reply, read_repo_file, repo_root, requested_paths, spawn_server};

/// The tailwindcss release the script downloads.
///
/// The script pins it and the Makefile pins it: the two have to agree,
/// or the Linux and the macOS build produce their CSS with two
/// different CLIs.
const TAILWIND_VERSION: &str = "3.4.17";

/// The platforms the official release publishes a CLI for, and the
/// `uname` output that selects each of them.
const PLATFORMS: [(&str, &str, &str); 4] = [
    ("Darwin", "arm64", "macos-arm64"),
    ("Darwin", "x86_64", "macos-x64"),
    ("Linux", "aarch64", "linux-arm64"),
    ("Linux", "x86_64", "linux-x64"),
];

/// The download script, in the repository.
fn script_path() -> PathBuf {
    repo_root().join("build/download-tailwindcss.sh")
}

// ── the fake release ────────────────────────────────────────────────────────

/// The bytes of the fake CLI of one platform.
fn cli_bytes(platform: &str) -> Vec<u8> {
    format!("#!/bin/sh\n# the fake tailwindcss CLI of {platform}\necho tailwindcss\n").into_bytes()
}

/// The digest of a byte string, lowercase hex — the form
/// `sha256sums.txt` records it in.
fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A fake tailwindcss release: the CLI of every platform and the
/// checksum file that covers them.
struct FakeRelease {
    /// Where the release is served from.
    base_url: String,
    /// Every path the release was asked for.
    requests: Arc<Mutex<Vec<String>>>,
}

impl FakeRelease {
    /// A release that publishes every platform's CLI and a checksum
    /// file that matches them.
    fn new() -> FakeRelease {
        FakeRelease::build(Vec::new(), false)
    }

    /// A release whose checksum file records the wrong digest.
    fn with_broken_checksum() -> FakeRelease {
        FakeRelease::build(Vec::new(), true)
    }

    /// A release that does not publish a CLI for `platform` — its
    /// checksum file has no entry for it either.
    fn without_platform(platform: &str) -> FakeRelease {
        FakeRelease::build(vec![platform.to_string()], false)
    }

    /// Build a release and serve it.
    fn build(without_entry: Vec<String>, broken: bool) -> FakeRelease {
        // The checksum file the release publishes: one line per
        // platform, in the format the official release uses — the
        // digest, two spaces and the file name with a `./` prefix.
        let mut sums = String::new();
        for (_, _, platform) in PLATFORMS {
            if without_entry.iter().any(|skipped| skipped == platform) {
                continue;
            }
            let digest = if broken {
                "0".repeat(64)
            } else {
                sha256_hex(&cli_bytes(platform))
            };
            sums.push_str(&format!("{digest}  ./tailwindcss-{platform}\n"));
        }

        let (base_url, requests) = spawn_server({
            let sums = sums.into_bytes();
            Box::new(move |path: &str| {
                let mut segments = path.trim_start_matches('/').split('/');
                let version = segments.next().unwrap_or("");
                let name = segments.next().unwrap_or("");
                if version != format!("v{TAILWIND_VERSION}") {
                    return Reply::NotFound;
                }
                if name == "sha256sums.txt" {
                    return Reply::Body(sums.clone());
                }
                if let Some(platform) = name.strip_prefix("tailwindcss-")
                    && PLATFORMS.iter().any(|(_, _, known)| *known == platform)
                {
                    return Reply::Body(cli_bytes(platform));
                }
                Reply::NotFound
            })
        });

        FakeRelease { base_url, requests }
    }
}

// ── the sandbox ─────────────────────────────────────────────────────────────

/// The fake `uname` the sandbox puts on its private `PATH`.
///
/// The script asks for the operating system and for the architecture;
/// the answers come from the environment, so one sandbox can play every
/// platform the official release publishes a CLI for.
const FAKE_UNAME: &str = r#"#!/bin/sh
case "$1" in
    -s) printf '%s\n' "$FAKE_UNAME_S" ;;
    -m) printf '%s\n' "$FAKE_UNAME_M" ;;
    *)  printf '%s\n' "$FAKE_UNAME_S" ;;
esac
"#;

/// Where one run of the script reads and writes.
struct Layout {
    /// The script to run.
    script: PathBuf,
    /// The working directory of the run — a relative cache path is
    /// resolved against it.
    cwd: PathBuf,
    /// The tier-1 UI cache the script installs into.
    cache: PathBuf,
    /// The directory the `tailwindcss` symlink goes into — `None`
    /// leaves the script's own default in place.
    link_dir: Option<PathBuf>,
}

/// The sandbox the script runs in: a private cache, a private link
/// directory and a fake `uname` on a private `PATH`.
struct Sandbox {
    dir: TempDir,
    /// The private `PATH` the fake `uname` lives in.
    fake_bin: PathBuf,
    /// The tier-1 UI cache the script installs into.
    cache: PathBuf,
    /// The directory the `tailwindcss` symlink goes into.
    link_dir: PathBuf,
}

impl Sandbox {
    /// A sandbox with a fake `uname` and two directories that do not
    /// exist yet — a checkout has neither the cache nor `bin/`.
    fn new() -> Sandbox {
        let dir = TempDir::new().expect("temp dir");
        let fake_bin = dir.path().join("fakebin");
        fs::create_dir_all(&fake_bin).expect("create the private bin directory");
        let uname = fake_bin.join("uname");
        fs::write(&uname, FAKE_UNAME).expect("write the fake uname");
        fs::set_permissions(&uname, fs::Permissions::from_mode(0o755))
            .expect("make the fake uname executable");

        Sandbox {
            cache: dir.path().join("cache"),
            link_dir: dir.path().join("bin"),
            fake_bin,
            dir,
        }
    }

    /// Run the script against `base_url`, as the platform `uname`
    /// reports.
    fn run(&self, base_url: &str, os: &str, arch: &str) -> Output {
        self.run_with(
            base_url,
            os,
            arch,
            Layout {
                script: script_path(),
                cwd: self.dir.path().to_path_buf(),
                cache: self.cache.clone(),
                link_dir: Some(self.link_dir.clone()),
            },
        )
    }

    /// Run the script with the layout `layout` describes.
    fn run_with(&self, base_url: &str, os: &str, arch: &str, layout: Layout) -> Output {
        let mut cmd = Command::new(&layout.script);
        cmd.current_dir(&layout.cwd)
            .env(
                "PATH",
                format!("{}:{}", self.fake_bin.display(), host_path()),
            )
            .env("HOME", self.dir.path())
            .env("PANGOLIN_TAILWIND_BASE_URL", base_url)
            .env("PANGOLIN_UI_CACHE", &layout.cache)
            .env("FAKE_UNAME_S", os)
            .env("FAKE_UNAME_M", arch)
            // The ambient proxy of a developer machine would swallow
            // the requests to the fake release.
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost");
        match &layout.link_dir {
            Some(dir) => {
                cmd.env("PANGOLIN_TAILWIND_LINK_DIR", dir);
            }
            None => {
                cmd.env_remove("PANGOLIN_TAILWIND_LINK_DIR");
            }
        }
        for key in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            cmd.env_remove(key);
        }
        cmd.output().expect("run build/download-tailwindcss.sh")
    }

    /// The CLI the script installed for `platform`, under the name the
    /// Makefile looks for.
    fn installed(&self, platform: &str) -> PathBuf {
        self.cache
            .join(format!("tailwindcss-v{TAILWIND_VERSION}-{platform}"))
    }

    /// The link the script created.
    fn link(&self) -> PathBuf {
        self.link_dir.join("tailwindcss")
    }
}

/// The host's `PATH` — the sandbox prepends its own directory to it,
/// so every tool but `uname` is the real one.
fn host_path() -> String {
    std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string())
}

/// The mode of a file, as `ls -l` would print it.
fn mode_of(path: &Path) -> u32 {
    fs::metadata(path)
        .expect("stat the file")
        .permissions()
        .mode()
        & 0o7777
}

/// The stderr of a run.
fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The names in a directory — empty when the directory does not exist.
fn entries_of(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| entry.expect("read the directory entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// ── the script ──────────────────────────────────────────────────────────────

/// The script has to be a POSIX shell script.
///
/// The release workflow runs it on macOS and on Linux, and a bashism
/// breaks it on one of the two platforms it exists to serve.
#[test]
fn download_tailwindcss_is_posix_sh() {
    let script = script_path();
    let source = read_repo_file("build/download-tailwindcss.sh");

    assert!(
        source.starts_with("#!/bin/sh\n"),
        "the download script must start with `#!/bin/sh`"
    );
    assert!(
        source.contains("\nset -eu\n"),
        "the download script must run under `set -eu`"
    );

    let check = Command::new("sh")
        .arg("-n")
        .arg(&script)
        .output()
        .expect("run sh -n");
    assert!(
        check.status.success(),
        "sh -n must pass on the download script: {}",
        stderr_of(&check)
    );

    for (pattern, what) in [
        ("[[", "the `[[` test"),
        ("]]", "the `]]` test"),
        (",,", "the `${var,,}` expansion"),
        ("$RANDOM", "the `$RANDOM` variable"),
        ("mapfile", "the `mapfile` builtin"),
        ("readarray", "the `readarray` builtin"),
        ("declare -a", "an array declaration"),
        ("local -a", "an array declaration"),
        ("<(", "a process substitution"),
        (">(", "a process substitution"),
        ("source", "the `source` builtin"),
    ] {
        assert!(
            !source.contains(pattern),
            "the download script must not use {what} (`{pattern}`) — it has to run under POSIX sh"
        );
    }

    // The release workflow runs the script directly, so a checkout has
    // to carry the executable bit — and the git index is what a fresh
    // checkout gets.
    let mode = mode_of(&script);
    assert_eq!(
        mode, 0o755,
        "the download script must be committed with mode 100755, got {mode:o}"
    );
    let listed = Command::new("git")
        .arg("-C")
        .arg(repo_root())
        .args(["ls-files", "-s", "build/download-tailwindcss.sh"])
        .output()
        .expect("run git ls-files");
    let listed = String::from_utf8_lossy(&listed.stdout);
    if !listed.trim().is_empty() {
        assert!(
            listed.starts_with("100755 "),
            "the download script must be tracked with mode 100755, git says: {listed}"
        );
    }
}

/// The download has to be the official one, with the official curl
/// flags.
///
/// The checksum file is what makes the download verifiable, so the
/// flags are part of the contract: `-f` turns an HTTP error into a
/// failure instead of an error page written into the cache, and the
/// retries ride out a flaky runner.  A resume (`-C -`) would not: a
/// partial file is not a verified file.
#[test]
fn download_tailwindcss_downloads_with_the_pinned_curl_flags() {
    let script = read_repo_file("build/download-tailwindcss.sh");

    assert!(
        script.contains("curl -fL --retry 3 --retry-connrefused"),
        "the download must use `curl -fL --retry 3 --retry-connrefused`"
    );
    assert!(
        !script.contains("-C -"),
        "the download must not resume — a partial file is not a verified file"
    );
    assert!(
        !script.contains("--progress-bar"),
        "the download must not use a progress bar — the runner logs the step anyway"
    );
}

/// The happy path: the verified CLI lands in the tier-1 cache, the
/// link points at it, and the script asked the official release for
/// exactly the two files it needs.
#[test]
fn download_tailwindcss_installs_the_verified_binary() {
    let release = FakeRelease::new();
    let sandbox = Sandbox::new();

    let output = sandbox.run(&release.base_url, "Linux", "x86_64");
    assert!(
        output.status.success(),
        "the download must succeed: {}",
        stderr_of(&output)
    );

    // The CLI is in the tier-1 cache, under the name the Makefile
    // looks for, and it is the file the release served.
    let installed = sandbox.installed("linux-x64");
    assert!(
        installed.is_file(),
        "the CLI must be installed at {}",
        installed.display()
    );
    assert_eq!(
        mode_of(&installed),
        0o755,
        "the installed CLI must be executable"
    );
    assert_eq!(
        fs::read(&installed).expect("read the installed CLI"),
        cli_bytes("linux-x64"),
        "the installed CLI must be the bytes the release served"
    );

    // `bin/tailwindcss` points at it — and resolves.
    let link = sandbox.link();
    assert_eq!(
        fs::read_link(&link).expect("bin/tailwindcss must be a symlink"),
        installed,
        "the link must point at the cached CLI"
    );
    assert!(
        fs::metadata(&link)
            .expect("the link must resolve")
            .is_file(),
        "the link must resolve to the cached CLI"
    );

    // Exactly the two official URLs were asked for.
    let mut asked = requested_paths(&release.requests);
    asked.sort();
    assert_eq!(
        asked,
        vec![
            format!("/v{TAILWIND_VERSION}/sha256sums.txt"),
            format!("/v{TAILWIND_VERSION}/tailwindcss-linux-x64"),
        ],
        "the script must ask the official release for the CLI and its checksum file"
    );
}

/// A download that does not match the checksum file is not installed.
///
/// Half an installation is harder to diagnose than a failed one, so the
/// script verifies before it writes anything.
#[test]
fn download_tailwindcss_rejects_a_checksum_mismatch() {
    let release = FakeRelease::with_broken_checksum();
    let sandbox = Sandbox::new();

    let output = sandbox.run(&release.base_url, "Linux", "x86_64");
    assert!(
        !output.status.success(),
        "a mismatching checksum must fail the script"
    );
    assert!(
        stderr_of(&output).contains("checksum mismatch"),
        "the failure must say what went wrong: {}",
        stderr_of(&output)
    );

    assert!(
        !sandbox.installed("linux-x64").exists(),
        "the CLI must not be installed"
    );
    assert!(!sandbox.link().exists(), "the link must not be created");
    assert!(
        entries_of(&sandbox.cache).is_empty(),
        "the cache must be left empty — not even a temporary file may survive"
    );
}

/// A release that does not publish this platform's CLI is a failure,
/// not a silent success.
#[test]
fn download_tailwindcss_rejects_a_missing_checksum_entry() {
    let release = FakeRelease::without_platform("linux-x64");
    let sandbox = Sandbox::new();

    let output = sandbox.run(&release.base_url, "Linux", "x86_64");
    assert!(
        !output.status.success(),
        "a missing checksum entry must fail the script"
    );
    assert!(
        stderr_of(&output).contains("no entry"),
        "the failure must say what went wrong: {}",
        stderr_of(&output)
    );

    assert!(
        !sandbox.installed("linux-x64").exists(),
        "the CLI must not be installed"
    );
    assert!(!sandbox.link().exists(), "the link must not be created");
}

/// A platform the release publishes no CLI for fails before anything
/// is downloaded — there is nothing to install either.
#[test]
fn download_tailwindcss_rejects_an_unsupported_platform() {
    let release = FakeRelease::new();
    let sandbox = Sandbox::new();

    let output = sandbox.run(&release.base_url, "FreeBSD", "amd64");
    assert!(
        !output.status.success(),
        "an unsupported OS must fail the script"
    );
    assert!(
        stderr_of(&output).contains("unsupported OS"),
        "the failure must say what went wrong: {}",
        stderr_of(&output)
    );

    assert!(
        requested_paths(&release.requests).is_empty(),
        "an unsupported platform must not download anything"
    );
    assert!(
        !sandbox.cache.exists(),
        "the cache directory must not even be created"
    );
    assert!(
        !sandbox.link_dir.exists(),
        "the link directory must not even be created"
    );
}

/// The script and the Makefile have to pin the same version, and the
/// file the script installs has to carry the name the Makefile looks
/// for.
///
/// That name is what lets the Linux build reuse the file the script
/// verified instead of downloading an unverified one of its own.
#[test]
fn download_tailwindcss_uses_the_makefiles_version_and_cache_name() {
    let makefile = read_repo_file("Makefile");
    let script = read_repo_file("build/download-tailwindcss.sh");

    assert_eq!(
        makefile_version(&makefile),
        TAILWIND_VERSION,
        "the Makefile and the script must pin the same tailwindcss version"
    );
    assert!(
        script.contains(&format!("tailwind_version='{TAILWIND_VERSION}'")),
        "the script must pin the tailwindcss version it downloads"
    );
    assert!(
        makefile.contains("tailwindcss-v$(TAILWIND_VERSION)-"),
        "the Makefile must look the CLI up under the versioned name"
    );
    assert!(
        script.contains("tailwindcss-v$tailwind_version-$platform"),
        "the script must install the CLI under the versioned name"
    );

    // And that is the name the file lands under.
    let release = FakeRelease::new();
    let sandbox = Sandbox::new();
    let output = sandbox.run(&release.base_url, "Linux", "x86_64");
    assert!(
        output.status.success(),
        "the download must succeed: {}",
        stderr_of(&output)
    );
    assert!(
        sandbox.installed("linux-x64").is_file(),
        "the CLI must be installed under the name the Makefile looks for"
    );
}

/// The platform mapping is the Makefile's.
///
/// The official release publishes one CLI per platform, and the name of
/// the asset carries the platform — so a wrong mapping downloads a
/// binary that cannot run on the runner.
#[test]
fn download_tailwindcss_maps_the_platforms_like_the_makefile() {
    for (os, arch, platform) in PLATFORMS {
        let release = FakeRelease::new();
        let sandbox = Sandbox::new();

        let output = sandbox.run(&release.base_url, os, arch);
        assert!(
            output.status.success(),
            "the download must succeed on {os}/{arch}: {}",
            stderr_of(&output)
        );

        let asked = requested_paths(&release.requests);
        assert!(
            asked.contains(&format!("/v{TAILWIND_VERSION}/tailwindcss-{platform}")),
            "the script must ask for the {platform} CLI on {os}/{arch}, it asked for {asked:?}"
        );
        assert!(
            sandbox.installed(platform).is_file(),
            "the {platform} CLI must be installed at {}",
            sandbox.installed(platform).display()
        );
    }

    // The Makefile maps the same four platforms.
    let makefile = read_repo_file("Makefile");
    for (_, _, platform) in PLATFORMS {
        assert!(
            makefile.contains(&format!("TAILWIND_PLATFORM=\"{platform}\"")),
            "the Makefile must select the {platform} CLI"
        );
    }
}

/// The link lands in the repository's `bin/` unless it is told
/// otherwise — and the script creates that directory, because a
/// checkout does not have it.
#[test]
fn download_tailwindcss_links_into_the_repository_bin_by_default() {
    // A copy of the script in a temporary repository: the default link
    // directory is the `bin/` next to the script's parent.
    let dir = TempDir::new().expect("temp dir");
    let build = dir.path().join("build");
    fs::create_dir_all(&build).expect("create the build directory");
    let script = build.join("download-tailwindcss.sh");
    fs::copy(script_path(), &script).expect("copy the script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
        .expect("make the copy executable");

    let release = FakeRelease::new();
    let sandbox = Sandbox::new();
    let output = sandbox.run_with(
        &release.base_url,
        "Linux",
        "x86_64",
        Layout {
            script,
            cwd: dir.path().to_path_buf(),
            cache: sandbox.cache.clone(),
            link_dir: None,
        },
    );
    assert!(
        output.status.success(),
        "the download must succeed: {}",
        stderr_of(&output)
    );

    let link = dir.path().join("bin/tailwindcss");
    assert_eq!(
        fs::read_link(&link).expect("the link must be created"),
        sandbox.installed("linux-x64"),
        "the link must point at the cached CLI"
    );
}

/// A relative cache path still produces a link that resolves.
///
/// The link stores the cache path verbatim, and a relative target is
/// resolved against the *link's* directory, not against the cache. The
/// cache directory is the one path an operator may override, so a
/// relative override has to work.
#[test]
fn download_tailwindcss_links_a_relative_cache_path_correctly() {
    let release = FakeRelease::new();
    let sandbox = Sandbox::new();

    let output = sandbox.run_with(
        &release.base_url,
        "Linux",
        "x86_64",
        Layout {
            script: script_path(),
            cwd: sandbox.dir.path().to_path_buf(),
            cache: PathBuf::from("relative-cache"),
            link_dir: Some(sandbox.link_dir.clone()),
        },
    );
    assert!(
        output.status.success(),
        "the download must succeed: {}",
        stderr_of(&output)
    );

    let link = sandbox.link();
    let target = fs::read_link(&link).expect("the link must be created");
    assert!(
        target.is_absolute(),
        "the link must point at an absolute path, it points at {}",
        target.display()
    );
    assert!(
        fs::metadata(&link)
            .expect("the link must resolve")
            .is_file(),
        "the link must resolve to the cached CLI"
    );
}

// ── the release workflow ────────────────────────────────────────────────────

/// The steps of one job of the release workflow.
fn job_steps(workflow: &Value, job: &str) -> Vec<Value> {
    workflow
        .get("jobs")
        .and_then(|jobs| jobs.get(job))
        .and_then(|job| job.get("steps"))
        .and_then(Value::as_sequence)
        .unwrap_or_else(|| panic!("the release workflow has no `{job}` job"))
        .clone()
}

/// The `run:` of a step, or the empty string.
fn run_of(step: &Value) -> &str {
    step.get("run").and_then(Value::as_str).unwrap_or("")
}

/// The release workflow has to fetch the CLI itself, on both platforms
/// that build the admin UI's CSS.
///
/// The script is a step of its own rather than part of a make
/// invocation: the download is the part of the build that has to come
/// from the official release and be verified, and it has to happen
/// before the CSS is built.
#[test]
fn release_workflow_downloads_the_tailwindcss_cli() {
    let workflow: Value = serde_yaml::from_str(&read_repo_file(".github/workflows/release.yml"))
        .expect("the release workflow is YAML");

    for (job, make_step) in [("build", "make build"), ("build-mac", "make build-css")] {
        let steps = job_steps(&workflow, job);

        let download = steps
            .iter()
            .position(|step| run_of(step).contains("build/download-tailwindcss.sh"))
            .unwrap_or_else(|| panic!("the {job} job must download the tailwindcss CLI"));
        let build = steps
            .iter()
            .position(|step| run_of(step).trim() == make_step)
            .unwrap_or_else(|| panic!("the {job} job must run `{make_step}`"));

        assert!(
            download < build,
            "the {job} job must download the tailwindcss CLI before `{make_step}`"
        );
    }
}

/// The tailwindcss version the Makefile pins.
fn makefile_version(makefile: &str) -> String {
    for line in makefile.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("TAILWIND_VERSION") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(value) = rest.strip_prefix(":=") else {
            continue;
        };
        return value.trim().to_string();
    }
    panic!("the Makefile does not pin a TAILWIND_VERSION")
}
