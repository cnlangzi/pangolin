//! Regression tests for the repository's owner (issue #394).
//!
//! The repository moved from the `cnlangzi` account to the `kynocdn`
//! organization.  Three addresses follow the owner — the repository
//! URL, the Pages host that serves the apt / rpm repository, and the
//! container registry namespace — and all three are published: an
//! operator copies them out of the documentation into a
//! `sources.list`, into a `docker pull` or into a `curl`.
//!
//! Two of them were already broken when the tree was retargeted: the
//! old Pages host answers 404, and the old registry namespace freezes
//! at v0.0.7 while the new one starts empty.  A stale address in a
//! shipped artefact is therefore not cosmetic — it is a dead source
//! URL or a silently stale image.
//!
//! The four *sibling* repositories stay under the previous owner: they
//! answer 404 under the current one, so rewriting them would replace
//! working links with dead ones.  Their names are masked out before
//! the check below, so a reference to one of them is not a stale
//! owner.
//!
//! The tests are hermetic: they read the artefacts out of the
//! repository root and assert on their text.  No network, no binaries
//! — so they run in the day-to-day `cargo test --workspace` / `make
//! lint` cycle.
//!
//! Documentation is deliberately *not* scanned: documents are
//! reviewed, not tested.

use crate::common::read_repo_file;

/// The owner the repository lives under now.
const OWNER: &str = "kynocdn";

/// The owner the repository left.  Nothing in a shipped artefact may
/// name it any more.
const PREVIOUS_OWNER: &str = "cnlangzi";

/// Repositories that still live under the previous owner.  A
/// reference to one of them is not a stale owner.
const SIBLING_REPOS: [&str; 4] = [
    "cnlangzi/knownbots-rust",
    "cnlangzi/knownbots",
    "cnlangzi/pangolin-tun",
    "cnlangzi/pingora",
];

/// The artefacts whose content is a published contract: the
/// manifests, the CI workflows, the installer and the packaging
/// scripts, the packaged configuration templates and the package
/// metadata.
const ARTEFACTS: [&str; 11] = [
    "Cargo.toml",
    "install.sh",
    "ngx.yml",
    "tun.yml",
    "packaging/config/ngx.yml",
    "packaging/config/tun.yml",
    "packaging/nfpm.yaml",
    "packaging/container/runtime.dockerfile",
    "packaging/generate-archive-key.sh",
    "packaging/publish-repo.sh",
    ".github/workflows/release.yml",
];

// ── helpers ─────────────────────────────────────────────────────────────────

/// The text of an artefact with the sibling-repository forms masked
/// out.
///
/// Longest first: `cnlangzi/knownbots-rust` has to be consumed before
/// `cnlangzi/knownbots`, or the shorter form would leave the `-rust`
/// suffix behind and the check would fire on a legitimate reference.
fn masked(artefact: &str) -> String {
    let mut text = read_repo_file(artefact);
    for sibling in SIBLING_REPOS {
        text = text.replace(sibling, "<sibling>");
    }
    text
}

/// The first line of the text that names the previous owner.
///
/// The line travels with the failure message: "the artefact names the
/// previous owner" is only half an answer, the other half is *where*.
fn offending_line(text: &str) -> Option<&str> {
    text.lines().find(|line| line.contains(PREVIOUS_OWNER))
}

/// The value a shell variable is assigned, without its quotes.
fn shell_assignment(text: &str, variable: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix(variable)?;
        let value = rest.strip_prefix('=')?;
        Some(
            value
                .trim()
                .trim_matches('\'')
                .trim_matches('"')
                .to_string(),
        )
    })
}

// ── the tests ───────────────────────────────────────────────────────────────

/// No shipped artefact names the previous owner.
///
/// The mask is what makes the check possible: a reference to a
/// sibling repository is legitimate, and the sibling list is longer
/// than one entry — `cnlangzi/knownbots-rust` starts with
/// `cnlangzi/knownbots`.
#[test]
fn no_shipped_artefact_names_the_previous_owner() {
    for artefact in ARTEFACTS {
        let text = masked(artefact);
        if let Some(line) = offending_line(&text) {
            panic!(
                "{artefact} names the previous owner ({PREVIOUS_OWNER}) — \
                 the repository lives under {OWNER} now: {line}"
            );
        }
    }
}

/// The installer downloads from the current owner.
///
/// The two defaults are what an operator gets when neither
/// `PANGOLIN_BASE_URL` nor `PANGOLIN_LATEST_URL` is set, so they are
/// the addresses the one-line installer in the documentation resolves
/// to.
#[test]
fn the_installer_downloads_from_the_current_owner() {
    let installer = read_repo_file("install.sh");

    for (variable, suffix) in [
        ("base_url_default", "releases/download"),
        ("latest_url_default", "releases/latest"),
    ] {
        let expected = format!("https://github.com/{OWNER}/pangolin/{suffix}");
        let actual = shell_assignment(&installer, variable)
            .unwrap_or_else(|| panic!("install.sh must assign {variable}"));
        assert_eq!(
            actual, expected,
            "install.sh must set {variable} to {expected}"
        );
    }
}
