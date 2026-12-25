//! Pangolin integration tests.

// Lint exceptions for the test crate.  These tests intentionally
// scaffold helpers (`MockBackend`, `AdminClient.put_form`, etc.)
// that are only exercised by a subset of tests in the same file;
// marking everything `#[allow]` is cheaper than maintaining
// `#[allow(dead_code)]` annotations on every helper, and the
// `unused_imports` warnings here mostly come from feature-gated
// modules whose items are used elsewhere under `#[cfg]`.  Real
// production code (in `crates/*`) keeps the strict `-D warnings`
// treatment.
#![allow(dead_code)]
#![allow(unused_imports)]
#![allow(unused_variables)]
#![allow(unused_mut)]
#![allow(clippy::needless_borrow)]
#![allow(clippy::needless_borrows_for_generic_args)]
#![allow(clippy::bool_assert_comparison)]

#[cfg(feature = "integration")]
mod routing;

// Shared helpers for the hermetic build-system tests below.
#[cfg(test)]
mod common;

// Build-system regression tests (crates.io mirror configuration,
// issue #126).  These need neither the `integration` feature nor a
// real binary: they parse the cargo config files and drive
// build/cargo-mirror.sh against a throwaway CARGO_HOME, so they run in
// the day-to-day `cargo test --workspace` / `make lint` cycle.
//
// `#[cfg(test)]` keeps the module — and its `toml` dependency — out of
// the normal build of this crate.
#[cfg(test)]
mod cargo_mirror;

// Release-pipeline regression tests (the tag is the version, issue
// #130).  Like the mirror tests above, these need neither the
// `integration` feature nor a real binary: they parse the manifest
// and the lockfile, and drive the release workflow's own shell steps
// against a throwaway manifest.
#[cfg(test)]
mod release_version;

// Dependency-swap regression tests (the `knownbots` crate moved out
// of this repository, issue #146).  Like the mirror tests above, these
// need neither the `integration` feature nor a real binary: they parse
// the manifests and the lockfile.
#[cfg(test)]
mod knownbots_dependency;

// The category vocabulary the host publishes (issue #230): which
// bucket a crawler of the registry lands in, and the badge class the
// admin page paints it with.  The labels are the crate's; these two
// are the host's contract on top of them.
#[cfg(test)]
mod bot_category;

// Dependency-swap regression tests (the `pangolin-tun` crate moved out
// of this repository, issue #159).  Like the knownbots tests above,
// these need neither the `integration` feature nor a real binary:
// they parse the manifests and the lockfile.
#[cfg(test)]
mod pangolin_tun_dependency;

// Dependency-swap regression tests (pingora moved from the
// `cnlangzi/pingora` fork to the published crates.io release, issue
// #189).  Like the dependency tests above, these need neither the
// `integration` feature nor a real binary: they parse the manifests
// and the lockfile.
#[cfg(test)]
mod pingora_dependency;

// The repository's owner (the repository moved from `cnlangzi` to
// `kynocdn`, issue #394).  Like the dependency tests above, these need
// neither the `integration` feature nor a real binary: they read the
// manifests, the workflows and the scripts out of the repository root.
#[cfg(test)]
mod repo_owner;

// The gateway's global allocator (issue #341).  Like the dependency
// tests above, these need neither the `integration` feature nor a
// real binary: they parse the manifests and the lockfile, and read
// the binary's crate root.
#[cfg(test)]
mod ngx_allocator;

// Migration regression tests for the badbots / knownbots upgrade
// (issue #151).  Like the dependency tests above, these need neither
// the `integration` feature nor a real binary: they drive refinery
// against a throwaway SQLite file and assert the outcome of the two
// new migrations.
#[cfg(test)]
mod badbots_migrations;

// The database reads run on the blocking pool, not on an async
// worker (issue #254).  Like the mirror tests above, these need
// neither the `integration` feature nor a real binary: they scan the
// sources of the crates that talk to the database.
#[cfg(test)]
mod db_lock_guard;

// One-line installer regression tests (issue #175).  Like the mirror
// tests above, these need neither the `integration` feature nor a
// real binary: they drive the repository's `install.sh` against a
// local HTTP server that impersonates a GitHub Release.
//
// Unix-only: the assertions are about file modes and about a POSIX
// shell script.
#[cfg(all(test, unix))]
mod install_script;

// The tailwindcss CLI the release builds the admin UI's CSS with
// (issue #311).  Like the installer tests above, these drive the
// repository's own `build/download-tailwindcss.sh` against a local
// HTTP server that impersonates the tailwindcss release, and assert
// on the release workflow that calls it.
//
// Unix-only: the assertions are about file modes, symlinks and about a
// POSIX shell script.
#[cfg(all(test, unix))]
mod ui_tools;

// The `download-ui-tools` recipe of the Makefile (issue #312).  Like
// the installer tests above, these drive the repository's own
// `Makefile` — with a stubbed `curl`, so nothing is downloaded — and
// assert that the recipe carries no comment inside its continued
// block: a `#` there is not portable across the shells that run it,
// and it turns the download into a silent no-op.
//
// Unix-only: the assertions are about symlinks and about a POSIX
// shell.
#[cfg(all(test, unix))]
mod download_ui_tools;

// The `build-css` recipe of the Makefile.  Like the installer tests
// above, these drive the repository's own `Makefile` — with a stubbed
// `tailwindcss`, so nothing is downloaded and nothing is built — and
// assert that the recipe keeps the mtime of an unchanged
// `assets/app.css`: cargo compares mtimes, so a rewritten file marks
// the admin crate dirty and every `make start-ngx` recompiles
// `admin` and relinks `ngx` for nothing.
//
// Unix-only: the assertions are about file timestamps and about a
// POSIX shell.
#[cfg(all(test, unix))]
mod build_css;

// Packaging regression tests (the deb/rpm packages and the apt/rpm
// repository, issue #176).  Like the installer tests above, these
// need neither the `integration` feature nor a real binary: they
// parse the packaged configuration templates with the real loaders,
// drive the nfpm renderer, and assert on the release workflow and
// the repository metadata script.
//
// Unix-only: the renderer is a POSIX shell script.
#[cfg(all(test, unix))]
mod packaging;

// Container-image regression tests (the runtime images the release
// publishes to GHCR, issue #275).  Like the packaging tests above,
// these need neither the `integration` feature nor a real binary:
// they read the release workflow and the runtime Dockerfile, and
// drive the staging script with throwaway binaries.
//
// Unix-only: the staging script is a POSIX shell script.
#[cfg(all(test, unix))]
mod container_image;

// The reproducible load-test baseline (issue #324). These tests drive
// the repository's own `scripts/bench.sh` and `Makefile` without running
// a real benchmark: POSIX syntax, target wiring, input validation, and
// temporary-directory/trap conventions.
//
// Unix-only: the assertions are about a POSIX shell script.
#[cfg(all(test, unix))]
mod bench_script;

// The deploy switch that keeps a hand-written remote `tun.yml`
// (issue #294).  Like the build-system tests above, these need
// neither the `integration` feature nor a real binary: they drive
// the repository's own `Makefile` with `make -n` and parse the tun
// role's task file.
#[cfg(test)]
mod play_tun_config;

// The CI job graph and the test tiers it owns (issue #410).  Like the
// build-system tests above, these need neither the `integration`
// feature nor a real binary: they parse the pull-request workflow and
// the Makefile, and they pin that every integration-test target under
// `crates/<crate>/tests/` is claimed by exactly one of the workflow's
// cargo commands.
#[cfg(test)]
mod ci_jobs;

#[cfg(feature = "integration")]
mod backend;

#[cfg(feature = "integration")]
mod proxy_direct;

#[cfg(feature = "integration")]
mod proxy_tunnel;

#[cfg(feature = "integration")]
mod admin_api;

// The dashboard-facing management API (issue #185, reworked by issue
// #262). `management_api` drives the router in process; `api_e2e`
// drives the outbound channel against a mock dashboard.
#[cfg(feature = "integration")]
mod management_api;

#[cfg(feature = "integration")]
mod api_e2e;

// The mock dashboard the outbound channel talks to (issue #262).
#[cfg(feature = "integration")]
mod mock_dashboard;

#[cfg(feature = "integration")]
mod admin_reload;

#[cfg(feature = "integration")]
mod admin_delete;

#[cfg(feature = "integration")]
mod auth;

#[cfg(feature = "integration")]
mod errors;

#[cfg(feature = "integration")]
mod wildcard;

#[cfg(feature = "integration")]
mod path_prefix;

#[cfg(feature = "integration")]
mod e2e;

#[cfg(feature = "integration")]
mod reload_indexes;

#[cfg(feature = "integration")]
mod upstream_host;

// Force the workspace's `ring` provider as the process-level rustls
// CryptoProvider before any test touches TLS. Delegated to
// `pangolin_core::install_crypto_provider` so every binary + test
// harness routes through the same helper.
// ctor 1.0 requires the `unsafe` marker because the constructor runs
// before `main`, outside the runtime's normal setup.
#[cfg(feature = "integration")]
#[ctor::ctor(unsafe)]
fn init_crypto() {
    pangolin_core::install_crypto_provider();
    // The in-process suites (the dashboard channel) log through the
    // `log` crate: without a logger the node's warnings are lost and
    // a failing handshake is invisible.
    let _ = env_logger::builder()
        .is_test(false)
        .filter_level(log::LevelFilter::Info)
        .parse_env("RUST_LOG")
        .try_init();
}

#[cfg(feature = "integration")]
mod ws_relay_e2e;

#[cfg(feature = "integration")]
mod feat_tests;

// Real-binary e2e tests. These spawn `pangolin-ngx` and `pangolin-tun`
// as subprocesses; require the binaries at `target/release/{ngx,tun}`.
// Prerequisite: `make build` (or `cargo build --release -p ngx -p tun`).
#[cfg(feature = "integration")]
mod harness;

#[cfg(feature = "integration")]
mod admin_harness;

#[cfg(feature = "integration")]
mod real_e2e;

// The parsed-certificate cache in front of the SNI callback (issue
// #328): a real handshake that is served from the cache.
#[cfg(feature = "integration")]
mod tls_cert_cache;

// HTTP/3 on the public edge (issue #377): the gateway terminates
// HTTP/3 itself, and the requests have to come out of the same
// forwarding path as the h1 ones.
#[cfg(feature = "integration")]
mod http3_e2e;

#[cfg(feature = "integration")]
mod sse_e2e;

// Transport-specific tunnel end-to-end tests (issue #153): the QUIC
// transport, the WebSocket/TCP fallback and the fallback policy.
#[cfg(feature = "integration")]
mod tunnel_transport;

#[cfg(feature = "integration")]
mod admin_ui_e2e;

// The admin listener's own failure domain (issue #261): the admin UI
// is served by a listener of the gateway's own, so a failure of that
// listener degrades the admin UI and nothing else.
#[cfg(feature = "integration")]
mod admin_listener;

#[cfg(feature = "integration")]
mod admin_dns_e2e;

#[cfg(feature = "integration")]
mod access_log_e2e;

// The log-retention cleanup worker (issue #406): the gateway deletes
// the per-day JSONL files that fell out of the retention window.
#[cfg(feature = "integration")]
mod log_retention_e2e;

#[cfg(feature = "integration")]
mod referer_log_e2e;

// The tun log: what the tunnels carried (issue #293).
#[cfg(feature = "integration")]
mod tun_log_e2e;

// The request path does not write a log line per request (issue #327).
#[cfg(feature = "integration")]
mod request_log_e2e;

#[cfg(feature = "integration")]
mod bot_log_e2e;

#[cfg(feature = "integration")]
mod traffic_e2e;

// The edge cache for static assets (issue #259). The rules live in
// docs/design/cache.md.
#[cfg(feature = "integration")]
mod cache_e2e;

// Hop-by-hop header handling against the real gateway (issue #189).
// pingora 0.9 strips the headers a request's own `Connection` header
// nominates; this pins that, and that the gateway's own headers
// still reach the backend.
#[cfg(feature = "integration")]
mod hop_by_hop_e2e;

#[cfg(feature = "integration")]
mod ratelimit;

#[cfg(feature = "integration")]
mod admin_system_config_e2e;

#[cfg(feature = "integration")]
mod admin_settings_e2e;

#[cfg(feature = "integration")]
mod provider;

// The graceful-reload groundwork (issue #233): `SO_REUSEPORT` on
// every listener, `pangolin-ngx --check` and the PID file.  These
// drive the real binary, so they need the `integration` feature.
#[cfg(feature = "integration")]
mod graceful_reload;
