//! Regression tests for the `download-ui-tools` recipe (issue #312).
//!
//! The recipe fetches the tailwindcss and esbuild CLIs the admin UI's
//! CSS is built with, caches them per host and links them into
//! `./bin/`.  It is one backslash-continued shell block, and a `#`
//! comment inside such a block is not portable: the continued lines
//! reach the shell as one command, and where such a comment ends is
//! the shell's own decision — a shell that ends it at the end of the
//! joined command lets the `#` swallow everything after it.  The
//! recipe then exits 0 with no output, and the build fails much later
//! with "bin/tailwindcss: No such file or directory".
//!
//! The two tests below pin the two halves of that:
//!
//! - the recipe carries no comment inside its continued block — a
//!   static assertion that fails on every make version, so CI catches
//!   the regression even though the CI runner has make 4.x;
//! - the recipe actually downloads both tools and links them — a
//!   behavioural test that drives the repository's own `Makefile`
//!   with a stubbed `curl`, so the block cannot be truncated into a
//!   silent no-op without the test noticing.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

use crate::common::{read_repo_file, repo_root};

/// The tailwindcss version the Makefile pins.
const TAILWIND_VERSION: &str = "3.4.17";

/// The esbuild version the Makefile pins.
const ESBUILD_VERSION: &str = "0.28.0";

/// The platform the stubbed `uname` reports: the recipe maps it to
/// the `linux-x64` release assets.
const STUB_OS: &str = "Linux";
const STUB_ARCH: &str = "x86_64";

/// The tailwindcss CLI the official release publishes for the stubbed
/// platform.
const TAILWIND_PLATFORM: &str = "linux-x64";

/// The esbuild package the official CDN publishes for the stubbed
/// platform — and the platform part of the name the recipe caches it
/// under.
const ESBUILD_PLATFORM: &str = "linux-x64";
const ESBUILD_PACKAGE: &str = "@esbuild/linux-x64";

// ── the static assertion ────────────────────────────────────────────────────

/// The recipe of one Makefile target: the lines that follow the
/// target and start with a tab.
///
/// The line numbers come with them — a Makefile is a file an
/// operator reads, and "the comment in the recipe" is not a place
/// anyone can look up.
fn recipe_of<'a>(makefile: &'a str, target: &str) -> Vec<(usize, &'a str)> {
    let mut recipe = Vec::new();
    let mut in_target = false;

    for (number, line) in makefile.lines().enumerate() {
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
        recipe.push((number + 1, line));
    }

    recipe
}

/// The continued blocks of a recipe: the groups of lines the shell
/// receives as one command.
///
/// A line that ends with a `\` continues the block; the block ends
/// with the first line that does not.
fn continued_blocks<'a>(recipe: &[(usize, &'a str)]) -> Vec<Vec<(usize, &'a str)>> {
    let mut blocks = Vec::new();
    let mut current: Vec<(usize, &str)> = Vec::new();

    for entry in recipe {
        current.push(*entry);
        if !entry.1.trim_end().ends_with('\\') {
            blocks.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }

    blocks
}

/// The comment a recipe line carries, if it is a comment.
///
/// The recipe prefixes come off first: `@# …` is a comment like
/// `# …` is, and the `@` only asks make to keep quiet about it.
fn comment_of(line: &str) -> Option<&str> {
    let body = line.trim_start_matches('\t').trim_start();
    let body = body.trim_start_matches(['@', '-', '+']).trim_start();
    body.strip_prefix('#')
}

/// Every continued block of the whole Makefile.
///
/// A recipe is a run of tab-prefixed lines, and a run that ends in a
/// `\` is continued — the shell receives the whole run as one
/// command.
fn makefile_blocks(makefile: &str) -> Vec<Vec<(usize, &str)>> {
    let mut blocks = Vec::new();
    let mut recipe: Vec<(usize, &str)> = Vec::new();

    for (number, line) in makefile.lines().enumerate() {
        if line.starts_with('\t') {
            recipe.push((number + 1, line));
            continue;
        }
        blocks.extend(continued_blocks(&recipe));
        recipe.clear();
    }
    blocks.extend(continued_blocks(&recipe));

    blocks
}

/// The recipe may not carry a comment inside its continued block.
///
/// A one-line recipe is a shell invocation of its own, so a `#` there
/// comments out that one command and nothing else.  A continued block
/// is a different matter: the lines reach the shell as one command,
/// and the shell decides where the comment ends — a shell that ends
/// it at the end of the joined command lets the `#` swallow the rest
/// of the block, and the download becomes a silent no-op.  A `#` line
/// without a trailing `\` splits the block into separate shell
/// invocations instead, which loses the shell variables the block
/// shares.
///
/// So the comments live before the block, and this assertion is what
/// keeps them there.
#[test]
fn download_ui_tools_recipe_has_no_comment_inside_a_continued_block() {
    let makefile = read_repo_file("Makefile");
    let recipe = recipe_of(&makefile, "download-ui-tools");
    assert!(
        !recipe.is_empty(),
        "the Makefile must carry a `download-ui-tools` recipe"
    );

    for block in continued_blocks(&recipe) {
        if block.len() < 2 {
            continue;
        }
        for (number, line) in &block {
            assert!(
                comment_of(line).is_none(),
                "the `download-ui-tools` recipe must not carry a `#` comment inside a \
                 continued block (Makefile line {number}: {line:?}) — the continued \
                 lines reach the shell as one command, and a shell that ends the \
                 comment at the end of the joined command lets the `#` swallow the \
                 rest of the block, which turns the download into a silent no-op. \
                 Keep the comments before the block."
            );
        }
    }
}

/// The rule holds for every recipe of the Makefile, not only for the
/// one this issue is about.
///
/// The hazard is the same everywhere: a comment inside a continued
/// block makes the block's fate depend on the shell that runs it, and
/// a recipe that silently does nothing is worse than one that fails.
/// So the pin is on the file, not on the recipe — see
/// `docs/development.md#the-ui-tool-cache`.
#[test]
fn makefile_recipes_have_no_comment_inside_a_continued_block() {
    let makefile = read_repo_file("Makefile");

    for block in makefile_blocks(&makefile) {
        if block.len() < 2 {
            continue;
        }
        for (number, line) in &block {
            assert!(
                comment_of(line).is_none(),
                "no recipe of the Makefile may carry a `#` comment inside a continued \
                 block (Makefile line {number}: {line:?}) — the continued lines reach \
                 the shell as one command, and a shell that ends the comment at the \
                 end of the joined command lets the `#` swallow the rest of the \
                 block, which turns the recipe into a silent no-op. Keep the \
                 comments before the block."
            );
        }
    }
}

// ── the behavioural test ───────────────────────────────────────────────────

/// The stub `curl` the test puts on the `PATH`.
///
/// It records the URL it was asked for and writes a fake binary where
/// the recipe wants it — nothing leaves the machine and no release is
/// contacted.
const STUB_CURL: &str = r#"#!/bin/sh
# The stub the test puts on the PATH: it records the URL it was
# asked for and writes the file the recipe asked for.
out=""
url=""
while [ $# -gt 0 ]; do
    case "$1" in
        -o) out="$2"; shift 2 ;;
        -*) shift ;;
        *) url="$1"; shift ;;
    esac
done
printf '%s\n' "$url" >> "$STUB_CURL_LOG"
if [ -n "$out" ]; then
    printf '#!/bin/sh\necho "the stub tailwindcss"\n' > "$out"
fi
exit 0
"#;

/// The stub `uname` the test puts on the `PATH`.
///
/// The recipe asks for the operating system and for the architecture;
/// the answers come from the environment, so the test plays the
/// platform it asserts on.
const STUB_UNAME: &str = r#"#!/bin/sh
case "$1" in
    -s) printf '%s\n' "$STUB_UNAME_OS" ;;
    -m) printf '%s\n' "$STUB_UNAME_ARCH" ;;
    *)  printf '%s\n' "$STUB_UNAME_OS" ;;
esac
"#;

/// The sandbox the recipe runs in: a private cache, a private `bin/`
/// and a `PATH` of its own.
struct Sandbox {
    /// The throwaway directory the recipe runs in.
    dir: TempDir,
    /// The directory the stub `curl` and the stub `uname` live in.
    stub_bin: PathBuf,
    /// The tier-1 UI cache the recipe writes into.
    cache: PathBuf,
    /// The file the stub `curl` records the requested URLs in.
    requests: PathBuf,
}

impl Sandbox {
    /// A sandbox with a stub `curl`, a stub `uname` and a cache that
    /// does not exist yet — a checkout has neither.
    fn new() -> Sandbox {
        let dir = TempDir::new().expect("temp dir");
        let stub_bin = dir.path().join("stubbin");
        fs::create_dir_all(&stub_bin).expect("create the stub directory");

        for (name, body) in [("curl", STUB_CURL), ("uname", STUB_UNAME)] {
            let path = stub_bin.join(name);
            fs::write(&path, body).expect("write the stub");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .expect("make the stub executable");
        }

        // The tools the recipe prefers, shadowed by files that are not
        // executable.  The recipe takes a `tailwindcss` / `esbuild`
        // from the `PATH` over the download, and a developer machine
        // often has one installed — the shadows keep the recipe on the
        // download branch, whatever the host carries.
        for name in ["tailwindcss", "esbuild"] {
            let path = stub_bin.join(name);
            fs::write(&path, "#!/bin/sh\n# not executable: the shadow of a tool\n")
                .expect("write the shadow");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
                .expect("make the shadow non-executable");
        }

        Sandbox {
            cache: dir.path().join("cache"),
            requests: dir.path().join("requests.log"),
            stub_bin,
            dir,
        }
    }

    /// Run the recipe — the repository's own `Makefile`, in a
    /// throwaway directory.
    ///
    /// `None` when the host cannot run `make` at all: the
    /// repository's whole workflow runs through it, but a developer
    /// without it can still run the rest of the suite.
    fn run(&self) -> Option<Output> {
        let make = match find_in_path("make") {
            Some(make) => make,
            None => {
                eprintln!("make is not runnable here — skipping");
                return None;
            }
        };

        let mut cmd = Command::new(make);
        cmd.arg("--no-print-directory")
            .arg("-f")
            .arg(repo_root().join("Makefile"))
            .arg("download-ui-tools")
            .current_dir(self.dir.path())
            .env("PATH", self.path())
            .env("PANGOLIN_UI_CACHE", &self.cache)
            .env("STUB_CURL_LOG", &self.requests)
            .env("STUB_UNAME_OS", STUB_OS)
            .env("STUB_UNAME_ARCH", STUB_ARCH)
            // A `make` that inherits another `make`'s flags can
            // inherit its dry run — the recipe would print itself
            // instead of running.
            .env_remove("MAKEFLAGS")
            .env_remove("MFLAGS")
            .env_remove("MAKELEVEL")
            .env_remove("GNUMAKEFLAGS");
        cmd.output().ok()
    }

    /// The `PATH` the recipe sees: the stubs first, then the host's
    /// own directories.
    fn path(&self) -> String {
        format!("{}:{}", self.stub_bin.display(), path_without_ui_tools())
    }

    /// The URLs the stub `curl` was asked for.
    fn requested_urls(&self) -> Vec<String> {
        fs::read_to_string(&self.requests)
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| line.to_string())
            .collect()
    }

    /// The tool the recipe cached, under the name the Makefile gives
    /// it.
    fn cached(&self, name: &str) -> PathBuf {
        self.cache.join(name)
    }
}

/// The host `PATH` without the directories that carry a `tailwindcss`
/// or an `esbuild` binary.
///
/// The recipe prefers a tool that is already installed on the host
/// (tier 1a) and skips the download — so on a developer machine with
/// `tailwindcss` installed the download the test asserts on would
/// never happen.  The directories that carry one are dropped, and the
/// sandbox shadows the tools as well: `command -v` hands back the
/// first match on the `PATH` whatever its mode, and the recipe only
/// takes a tool it can execute — so the shadow keeps the recipe on
/// the download branch either way.
fn path_without_ui_tools() -> String {
    let host = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let mut kept = Vec::new();

    for dir in host.split(':').filter(|dir| !dir.is_empty()) {
        let dir = Path::new(dir);
        if is_executable(&dir.join("tailwindcss")) || is_executable(&dir.join("esbuild")) {
            continue;
        }
        kept.push(dir.display().to_string());
    }

    kept.join(":")
}

/// The absolute path of `name` on the host `PATH`, if it is there.
///
/// The recipe is run by an absolute path: the test hands the recipe a
/// `PATH` of its own, and the `make` that runs it has to be found
/// before that `PATH` replaces the host's.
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

/// The stdout of a run.
fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The stderr of a run.
fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The recipe downloads both tools and links them into `./bin/`.
///
/// The recipe has to run to its end: a `#` inside its continued block
/// truncates it — a shell that ends the comment at the end of the
/// joined command lets the `#` swallow the rest of the block, and a
/// `#` line without a trailing `\` splits the block into separate
/// shell invocations, which loses the shell variables it shares.
/// Either way the tools are not in the cache and the links are not
/// there, and this test is what notices.
#[test]
fn download_ui_tools_downloads_both_tools_and_links_them() {
    let sandbox = Sandbox::new();
    let Some(output) = sandbox.run() else {
        return;
    };

    assert!(
        output.status.success(),
        "the recipe must succeed:\n{}",
        stderr_of(&output)
    );

    // The official URLs are the ones the release publishes: the
    // tailwindcss CLI of the platform and the esbuild binary of the
    // matching package.
    let asked = sandbox.requested_urls();
    let tailwind_url = format!(
        "https://github.com/tailwindlabs/tailwindcss/releases/download/v{TAILWIND_VERSION}/tailwindcss-{TAILWIND_PLATFORM}"
    );
    let esbuild_url =
        format!("https://cdn.jsdelivr.net/npm/{ESBUILD_PACKAGE}@{ESBUILD_VERSION}/bin/esbuild");
    assert!(
        asked.contains(&tailwind_url),
        "the recipe must download the tailwindcss CLI from {tailwind_url}, it asked for {asked:?}"
    );
    assert!(
        asked.contains(&esbuild_url),
        "the recipe must download the esbuild binary from {esbuild_url}, it asked for {asked:?}"
    );

    // Both tools are in the tier-1 cache, under the name the
    // Makefile gives them.
    let tailwind = sandbox.cached(&format!(
        "tailwindcss-v{TAILWIND_VERSION}-{TAILWIND_PLATFORM}"
    ));
    let esbuild = sandbox.cached(&format!("esbuild-v{ESBUILD_VERSION}-{ESBUILD_PLATFORM}"));
    assert!(
        tailwind.is_file(),
        "the tailwindcss CLI must be cached at {}",
        tailwind.display()
    );
    assert!(
        esbuild.is_file(),
        "the esbuild binary must be cached at {}",
        esbuild.display()
    );

    // And `./bin/` links them — the links are what the CSS build
    // consumes.
    let link = sandbox.dir.path().join("bin/tailwindcss");
    assert_eq!(
        fs::read_link(&link).expect("bin/tailwindcss must be a symlink"),
        tailwind,
        "the link must point at the cached CLI"
    );
    let link = sandbox.dir.path().join("bin/esbuild");
    assert_eq!(
        fs::read_link(&link).expect("bin/esbuild must be a symlink"),
        esbuild,
        "the link must point at the cached binary"
    );

    // The recipe says where the links point, so an operator can see
    // which CLI their build used.
    let stdout = stdout_of(&output);
    assert!(
        stdout.contains(&tailwind.display().to_string()),
        "the recipe must report the target of the tailwindcss link:\n{stdout}"
    );
    assert!(
        stdout.contains(&esbuild.display().to_string()),
        "the recipe must report the target of the esbuild link:\n{stdout}"
    );
}
