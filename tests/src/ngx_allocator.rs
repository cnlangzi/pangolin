//! Regression tests for the gateway's global allocator (issue #341).
//!
//! The gateway used to run on the system allocator; it now installs
//! **mimalloc** instead (why: docs/development.md). The tests below
//! pin the four things that make that true, because every one of them
//! can regress silently:
//!
//! - a dependency that resolves to a *published* crate (rule 7 of
//!   `AGENTS.md`): a git or path dependency would drag a fork of the
//!   allocator into the tree, and nothing in the compiler would say so;
//! - the dependency is taken from the workspace, so the whole tree
//!   carries one version of it;
//! - the lockfile resolves it from the registry;
//! - the **binary** installs it as the global allocator. The library
//!   must not: the library is linked into the integration test suite,
//!   whose own test binaries install their own allocator
//!   (`crates/ngx/tests/header_rewrite.rs` and
//!   `crates/ngx/tests/allocations.rs`), and a process cannot carry
//!   two global allocators.
//!
//! The tests are deliberately cheap and hermetic — they parse the
//! manifests and the lockfile and read one source file. No network, no
//! binaries — so they run in the day-to-day `cargo test --workspace` /
//! `make lint` cycle, exactly like the dependency tests of issues #146,
//! #159 and #189.
//!
//! Why the allocator is mimalloc and not jemalloc, and why the
//! dependency carries no feature at all, is written down in
//! `docs/development.md`.

use crate::common::{
    dependency_tables, lock_packages, parse_toml, read_repo_file, workspace_dependencies,
    workspace_members,
};

/// The allocator crate the gateway is built on.
const CRATE: &str = "mimalloc";

/// The crate that carries the vendored C library.
///
/// It is a transitive dependency of `mimalloc`, and it is where the
/// features land: `mimalloc`'s `secure` feature is a switch on
/// `libmimalloc-sys/secure`.
const SYS_CRATE: &str = "libmimalloc-sys";

/// The workspace depends on the **published** crate: a version
/// requirement on the registry, and no git/path key of any kind.
///
/// A git dependency here would be a fork of the allocator living in
/// somebody else's repository — the failure mode issue #189 was about,
/// and one that no compiler complains about.
#[test]
fn the_workspace_depends_on_the_published_allocator() {
    let dependencies = workspace_dependencies();
    let declared = dependencies
        .get(CRATE)
        .unwrap_or_else(|| panic!("the workspace must manage the {CRATE} dependency"));

    // A dependency is either the bare version string (`mimalloc =
    // "0.1.52"`) or a table (`mimalloc = { version = "0.1.52", … }`).
    let (version, table) = match declared {
        toml::Value::String(version) => (version.as_str(), None),
        toml::Value::Table(table) => (
            table
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| {
                    panic!("the {CRATE} dependency must carry a version requirement: {table:?}")
                }),
            Some(table),
        ),
        other => panic!("the {CRATE} dependency has an unexpected shape: {other:?}"),
    };

    if let Some(table) = table {
        for key in ["git", "branch", "rev", "path"] {
            assert!(
                !table.contains_key(key),
                "the {CRATE} dependency must not carry a {key:?} key — \
                 it is consumed from crates.io, not from a fork: {table:?}"
            );
        }
    }

    // The requirement has to name a version, not a range: "*" would
    // let a new major release of the allocator change the build
    // without anybody noticing.
    let requirement = semver::VersionReq::parse(version)
        .unwrap_or_else(|e| panic!("the {CRATE} requirement {version:?} is not semver: {e}"));
    let comparator = requirement
        .comparators
        .first()
        .unwrap_or_else(|| panic!("the {CRATE} requirement {version:?} names no version at all"));
    assert!(
        comparator.minor.is_some() && comparator.patch.is_some(),
        "the {CRATE} requirement {version:?} must name a concrete version — \
         a wildcard or a partial requirement lets the allocator change \
         under the build"
    );
}

/// The gateway takes the allocator from the workspace.
///
/// The version lives in one place, so the whole tree carries one copy
/// of the crate — the same rule the other shared dependencies follow.
#[test]
fn the_gateway_takes_the_allocator_from_the_workspace() {
    let manifest = parse_toml("crates/ngx/Cargo.toml");
    let dependencies = manifest
        .get("dependencies")
        .and_then(|d| d.as_table())
        .expect("crates/ngx/Cargo.toml has a [dependencies] table");

    let declared = dependencies
        .get(CRATE)
        .unwrap_or_else(|| panic!("crates/ngx must depend on {CRATE}"));

    let table = declared
        .as_table()
        .unwrap_or_else(|| panic!("the {CRATE} dependency must be a table: {declared:?}"));
    assert_eq!(
        table.get("workspace").and_then(|w| w.as_bool()),
        Some(true),
        "crates/ngx must take {CRATE} from the workspace: {table:?}"
    );
    assert!(
        !table.contains_key("version"),
        "crates/ngx must not pin a version of {CRATE} — the workspace owns it: {table:?}"
    );
}

/// The lockfile resolves the allocator from the registry.
///
/// A path dependency never shows up in the lockfile's `source`, so a
/// manifest that fell back to one would have no entry to check here —
/// which is exactly why the manifest is checked above as well.
#[test]
fn the_lockfile_resolves_the_allocator_from_the_registry() {
    let packages = lock_packages();

    for name in [CRATE, SYS_CRATE] {
        let entries: Vec<&toml::Value> = packages
            .iter()
            .filter(|p| p.get("name").and_then(|n| n.as_str()) == Some(name))
            .collect();
        assert!(!entries.is_empty(), "the lockfile must contain {name}");

        for entry in entries {
            let source = entry
                .get("source")
                .and_then(|s| s.as_str())
                .unwrap_or_else(|| panic!("{name} must come from a registry, not from a path"));
            assert!(
                source.contains("crates.io-index"),
                "{name} must resolve from crates.io, got {source:?}"
            );
        }
    }
}

/// Exactly one copy of the allocator — and of the crate behind it.
///
/// Two copies of one crate drift apart, and the drift is not visible
/// in the compiler: the binary would link one of them and the test
/// suite the other.
#[test]
fn there_is_exactly_one_copy_of_the_allocator() {
    let packages = lock_packages();

    for name in [CRATE, SYS_CRATE] {
        let count = packages
            .iter()
            .filter(|p| p.get("name").and_then(|n| n.as_str()) == Some(name))
            .count();
        assert_eq!(
            count, 1,
            "the lockfile must carry exactly one {name} entry, found {count}"
        );
    }
}

/// The gateway **binary** installs the allocator.
///
/// The declaration belongs in `crates/ngx/src/main.rs` and nowhere
/// else: the library is linked into the integration test suite, and
/// `crates/ngx/tests/header_rewrite.rs` and
/// `crates/ngx/tests/allocations.rs` install a counting allocator of
/// their own — two global allocators cannot share a process.
///
/// The release profile strips the symbols (`strip = "symbols"`), so
/// the check cannot look for a symbol in the binary; it reads the
/// source instead.
#[test]
fn the_gateway_binary_installs_the_allocator() {
    let source = read_repo_file("crates/ngx/src/main.rs");

    assert!(
        source.contains("#[global_allocator]"),
        "crates/ngx/src/main.rs must declare a #[global_allocator] — \
         the gateway runs on the system allocator without it"
    );
    assert!(
        source.contains("MiMalloc"),
        "the global allocator of crates/ngx/src/main.rs must be mimalloc's MiMalloc"
    );

    // The **library** must not declare one: the library is linked
    // into the integration test suite, and
    // `crates/ngx/tests/header_rewrite.rs` and
    // `crates/ngx/tests/allocations.rs` install a counting allocator
    // of their own — a process cannot carry two global allocators, so
    // the test binary would not even link.
    let library = read_repo_file("crates/ngx/src/lib.rs");
    assert!(
        !library.contains("#[global_allocator]"),
        "crates/ngx/src/lib.rs must not declare a #[global_allocator] — \
         the library is linked into the test suite, whose own test \
         binaries install an allocator of their own"
    );
}

/// The dependency declares **no** feature.
///
/// `secure` is the one that matters: it compiles the vendored mimalloc
/// with `MI_SECURE=4`, which protects the *allocator's own metadata*
/// (guard pages around the page metadata, encoded free-list
/// pointers) and costs about 10 % on every `free`. The gateway's
/// secrets — the dashboard token, the ACME account key, the TLS
/// private keys — are allocations that live for the whole life of the
/// process, so they are neither freed nor covered by it.
///
/// The other features are off for the same reason: `override`
/// interposes `malloc` process-wide, which the `#[global_allocator]`
/// of the binary does not need, and `v2` would pin the older vendored
/// mimalloc.
///
/// A feature cannot be added silently: the cost of `secure` does not
/// show up in a diff, so it has to be measured on its own.
#[test]
fn the_allocator_dependency_declares_no_feature() {
    let workspace = workspace_dependencies();
    for name in [CRATE, SYS_CRATE] {
        if let Some(dependency) = workspace.get(name).and_then(|d| d.as_table()) {
            assert!(
                !dependency.contains_key("features"),
                "the workspace's {name} dependency must not declare a feature: {dependency:?}"
            );
        }
    }

    // Every member of the workspace, and every dependency table of
    // it — a feature declared on a `[target.'cfg(…)'.dependencies]`
    // table would enable it just as well.
    for member in workspace_members() {
        let mut tables = Vec::new();
        dependency_tables(&member.manifest, &mut tables);
        for table in tables {
            for name in [CRATE, SYS_CRATE] {
                let Some(declared) = table.get(name) else {
                    continue;
                };
                let Some(table) = declared.as_table() else {
                    continue;
                };
                assert!(
                    !table.contains_key("features"),
                    "{} must not declare a feature on {name} — \
                     the allocator runs with its default features: {table:?}",
                    member.path
                );
            }
        }
    }
}
