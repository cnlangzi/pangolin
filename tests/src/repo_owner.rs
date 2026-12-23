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
//! working links with dead ones.  Their repository URLs are masked out
//! before the check below, so a link to one of them is not a stale
//! owner — while a *namespace* under the old owner still is.
//!
//! The tests are hermetic: they read the artefacts out of the
//! repository root and assert on their text.  No network, no binaries
//! — so they run in the day-to-day `cargo test --workspace` / `make
//! lint` cycle.
//!
//! Documentation is deliberately *not* scanned: documents are
//! reviewed, not tested.

use crate::common::{OWNER, read_repo_file};

/// The owner the repository left.  Nothing in a shipped artefact may
/// name it any more.
const PREVIOUS_OWNER: &str = "cnlangzi";

/// Repositories that still live under the previous owner.  A
/// reference to one of them is not a stale owner.
///
/// The forms are the **repository URLs**, not the bare `owner/repo`
/// pairs: a bare `cnlangzi/pangolin-tun` also names the container
/// image `ghcr.io/cnlangzi/pangolin-tun`, so masking the bare pair
/// would let a stale registry namespace — one of the two hazards this
/// module exists to catch — hide behind a legitimate sibling.
const SIBLING_REPOS: [&str; 4] = [
    "github.com/cnlangzi/knownbots-rust",
    "github.com/cnlangzi/knownbots",
    "github.com/cnlangzi/pangolin-tun",
    "github.com/cnlangzi/pingora",
];

/// The artefacts whose content is a published contract: the
/// workspace manifest, the release workflow, the installer, the
/// configuration templates (the repository defaults and the packaged
/// ones), the packaging scripts and the package metadata.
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
fn masked(artefact: &str) -> String {
    masked_text(&read_repo_file(artefact))
}

/// The text with the sibling-repository forms masked out.
///
/// Longest first, so `knownbots-rust` is consumed as a whole instead
/// of leaving a `-rust` behind.  The order is computed rather than
/// assumed: an array that is reordered by hand must not change what
/// the mask matches.
fn masked_text(text: &str) -> String {
    let mut siblings = SIBLING_REPOS;
    siblings.sort_by_key(|s| std::cmp::Reverse(s.len()));

    let mut text = text.to_string();
    for sibling in siblings {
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
/// than one entry — `knownbots-rust` starts with `knownbots`.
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

/// The mask lets a sibling repository through and nothing else.
///
/// The bare `cnlangzi/pangolin-tun` is both a sibling repository and
/// the tunnel image, so a mask that covered the bare pair would let a
/// stale registry namespace — the hazard the release body actually
/// carries — hide behind a legitimate sibling.  This test pins that
/// boundary, so widening the mask again fails here rather than
/// silently weakening the guard.
#[test]
fn the_mask_covers_the_sibling_repositories_and_nothing_else() {
    let sibling = masked_text("see github.com/cnlangzi/knownbots-rust for the crate");
    assert!(
        !sibling.contains(PREVIOUS_OWNER),
        "a link to a sibling repository is not a stale owner: {sibling}"
    );

    let image = masked_text("docker pull ghcr.io/cnlangzi/pangolin-tun");
    assert!(
        image.contains(PREVIOUS_OWNER),
        "the old registry namespace must survive the mask: {image}"
    );

    let pages = masked_text("https://cnlangzi.github.io/pangolin");
    assert!(
        pages.contains(PREVIOUS_OWNER),
        "the old Pages host must survive the mask: {pages}"
    );

    let repository = masked_text("https://github.com/cnlangzi/pangolin");
    assert!(
        repository.contains(PREVIOUS_OWNER),
        "the old repository URL must survive the mask: {repository}"
    );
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
