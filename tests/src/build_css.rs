//! Regression tests for the `build-css` recipe.
//!
//! `assets/app.css` is embedded into the binary by `rust-embed` at
//! **compile** time, and cargo tracks the file through the admin
//! crate's dep-info — by mtime.  So the recipe must leave the mtime
//! alone when Tailwind produced the same CSS: rewriting the file
//! with unchanged content marks the admin crate dirty, and every
//! `make start-ngx` recompiles `admin` and relinks `ngx` for nothing.
//! That is minutes of CPU per start, on a box with four cores.
//!
//! The tests drive the repository's own `Makefile` with a stub
//! `tailwindcss`, so they assert on the recipe's behaviour rather
//! than on a re-implementation of it.  The stub writes the CSS the
//! test asks for, which is how the "the CSS changed" case is set up.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use tempfile::TempDir;

use crate::common::repo_root;

/// The stub `tailwindcss` the test puts on the `PATH`.
///
/// It writes the CSS the test names in `STUB_CSS_CONTENT` to the
/// output path the recipe asks for, and ignores everything else.
const STUB_TAILWIND: &str = r#"#!/bin/sh
out=""
while [ $# -gt 0 ]; do
    case "$1" in
        -o) out="$2"; shift 2 ;;
        -*) shift ;;
        *) shift ;;
    esac
done
[ -n "$out" ] || exit 1
printf '%s' "$STUB_CSS_CONTENT" > "$out"
exit 0
"#;

/// The stub `esbuild` the test puts on the `PATH`.
///
/// `build-css` does not run esbuild, but the `download-ui-tools`
/// prerequisite links it into `bin/` — and it only skips the
/// download when an executable `esbuild` is on the `PATH`.  Without
/// the stub the recipe would reach for the network.
const STUB_ESBUILD: &str = r#"#!/bin/sh
exit 0
"#;

/// The sandbox the recipe runs in: its own `assets/` directory, its
/// own `bin/`, its own UI-tool cache and a `PATH` of its own.
struct Sandbox {
    /// The throwaway directory the recipe runs in.
    dir: TempDir,
    /// The directory the stub tools live in.
    stub_bin: PathBuf,
}

impl Sandbox {
    /// A sandbox with the stub tools on the `PATH`.
    fn new() -> Sandbox {
        let dir = TempDir::new().expect("temp dir");
        let stub_bin = dir.path().join("stubbin");
        fs::create_dir_all(&stub_bin).expect("create the stub directory");
        fs::create_dir_all(dir.path().join("assets")).expect("create the assets directory");

        for (name, body) in [("tailwindcss", STUB_TAILWIND), ("esbuild", STUB_ESBUILD)] {
            let path = stub_bin.join(name);
            fs::write(&path, body).expect("write the stub");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .expect("make the stub executable");
        }

        // The Tailwind input the recipe names. The stub does not read
        // it, but the recipe passes the path and a missing input
        // would make the failure of a later assertion hard to read.
        fs::write(
            dir.path().join("assets").join("tailwindcss.css"),
            "@tailwind base;\n",
        )
        .expect("write the tailwind input");

        Sandbox { dir, stub_bin }
    }

    /// The generated CSS.
    fn css(&self) -> PathBuf {
        self.dir.path().join("assets").join("app.css")
    }

    /// Run `make build-css` with the given CSS as the stub's output.
    ///
    /// `None` when the host cannot run `make` at all: the
    /// repository's whole workflow runs through it, but a developer
    /// without it can still run the rest of the suite.
    fn build_css(&self, css: &str) -> Option<Output> {
        let make = find_in_path("make")?;

        let mut cmd = Command::new(make);
        cmd.arg("--no-print-directory")
            .arg("-f")
            .arg(repo_root().join("Makefile"))
            .arg("build-css")
            .current_dir(self.dir.path())
            .env("PATH", self.path())
            .env("PANGOLIN_UI_CACHE", self.dir.path().join("ui-cache"))
            .env("STUB_CSS_CONTENT", css)
            // A `make` that inherits another `make`'s flags can
            // inherit its dry run — the recipe would print itself
            // instead of running.
            .env_remove("MAKEFLAGS")
            .env_remove("MFLAGS")
            .env_remove("MAKELEVEL")
            .env_remove("GNUMAKEFLAGS");
        Some(cmd.output().expect("run make build-css"))
    }

    /// The `PATH` the recipe sees: the stubs first, then the host's
    /// own directories minus the ones that carry a `tailwindcss` or an
    /// `esbuild` binary — a real one would shadow the stub on a
    /// developer machine.
    fn path(&self) -> String {
        let host = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
        let mut kept = vec![self.stub_bin.display().to_string()];

        for dir in host.split(':').filter(|dir| !dir.is_empty()) {
            let dir = Path::new(dir);
            if is_executable(&dir.join("tailwindcss")) || is_executable(&dir.join("esbuild")) {
                continue;
            }
            kept.push(dir.display().to_string());
        }

        kept.join(":")
    }
}

/// The absolute path of `name` on the host `PATH`, if it is there.
fn find_in_path(name: &str) -> Option<PathBuf> {
    let host = std::env::var("PATH").unwrap_or_default();
    for dir in host.split(':').filter(|dir| !dir.is_empty()) {
        let candidate = Path::new(dir).join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Whether a path is an executable file.
fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// The mtime of a file, in whole seconds since the epoch.
///
/// The tests compare timestamps that they set themselves, so the
/// precision of the filesystem does not matter — only that the
/// value survives a round trip.
fn mtime(path: &Path) -> u64 {
    let meta = fs::metadata(path).expect("stat the file");
    let modified = meta.modified().expect("the mtime of the file");
    let since = modified
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("after the epoch");
    since.as_secs()
}

/// Set the mtime of a file to `seconds` after the epoch.
fn set_mtime(path: &Path, seconds: u64) {
    let file = fs::File::options()
        .write(true)
        .open(path)
        .expect("open the file");
    let times =
        fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds));
    file.set_times(times).expect("set the mtime");
}

/// A timestamp an hour in the past, in whole seconds.
fn an_hour_ago() -> u64 {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs();
    now - 3600
}

/// The recipe must leave the mtime of an unchanged CSS alone.
///
/// Before the fix the recipe always wrote the output file, so cargo
/// saw a changed `assets/app.css` in the admin crate's dep-info and
/// recompiled `admin` — and relinked `ngx` — on every `make
/// start-ngx`, even when the CSS was byte-identical.
#[test]
fn build_css_keeps_the_mtime_when_the_css_is_unchanged() {
    let sandbox = Sandbox::new();
    let css = sandbox.css();

    let Some(first) = sandbox.build_css("body{color:red}") else {
        eprintln!("make is not runnable here — skipping");
        return;
    };
    assert!(
        first.status.success(),
        "the first `make build-css` failed:\n{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(css.exists(), "the recipe did not produce the CSS");

    // A timestamp the test controls: the recipe has to leave it
    // alone, so the assertion does not depend on the clock.
    let stamp = an_hour_ago();
    set_mtime(&css, stamp);

    let Some(second) = sandbox.build_css("body{color:red}") else {
        eprintln!("make is not runnable here — skipping");
        return;
    };
    assert!(
        second.status.success(),
        "the second `make build-css` failed:\n{}",
        String::from_utf8_lossy(&second.stderr)
    );

    assert_eq!(
        fs::read_to_string(&css).expect("read the CSS"),
        "body{color:red}",
        "the recipe must not change the content of the CSS"
    );
    assert_eq!(
        mtime(&css),
        stamp,
        "the recipe rewrote an unchanged `assets/app.css` and moved its mtime — cargo \
         compares mtimes, so the admin crate is marked dirty and `make start-ngx` \
         recompiles `admin` and relinks `ngx` for nothing"
    );
}

/// The recipe must still notice a CSS that really changed.
///
/// The counterpart of the test above: a frozen mtime would be a
/// stale UI, which is worse than a slow build.
#[test]
fn build_css_advances_the_mtime_when_the_css_changes() {
    let sandbox = Sandbox::new();
    let css = sandbox.css();

    let Some(first) = sandbox.build_css("body{color:red}") else {
        eprintln!("make is not runnable here — skipping");
        return;
    };
    assert!(
        first.status.success(),
        "the first `make build-css` failed:\n{}",
        String::from_utf8_lossy(&first.stderr)
    );

    let stamp = an_hour_ago();
    set_mtime(&css, stamp);

    let Some(second) = sandbox.build_css("body{color:blue}") else {
        eprintln!("make is not runnable here — skipping");
        return;
    };
    assert!(
        second.status.success(),
        "the second `make build-css` failed:\n{}",
        String::from_utf8_lossy(&second.stderr)
    );

    assert_eq!(
        fs::read_to_string(&css).expect("read the CSS"),
        "body{color:blue}",
        "the recipe must write the new CSS"
    );
    assert_ne!(
        mtime(&css),
        stamp,
        "the recipe kept the mtime of a CSS whose content changed — the binary would \
         embed the old stylesheet"
    );
}
