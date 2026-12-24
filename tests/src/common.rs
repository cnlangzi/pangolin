//! Shared helpers for the hermetic build-system tests.
//!
//! `cargo_mirror` (issue #126), `release_version` (issue #130) and
//! the dependency-swap tests (issues #146, #159, #189) all read
//! files out of the repository root and parse TOML.  The helpers
//! live here so a change to the panic formatting or to an error
//! message cannot leave one module silently stale — and so a member
//! list is derived from the manifest instead of written out by hand
//! in three places.
//!
//! The fake release server below is shared the same way: the installer
//! (issue #175) and the tailwindcss CLI download (issue #311) both
//! drive a repository script against a local HTTP server that
//! impersonates a GitHub Release, and the two must not drift apart.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

/// The owner the repository lives under.
///
/// The registry namespace, the Pages host and the download addresses
/// all follow it, so it lives here: a move changes one constant, not
/// one per module that mentions an owner.
pub const OWNER: &str = "kynocdn";

/// The repository root — the parent of the `tests/` crate.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("tests/ lives directly under the repo root")
        .to_path_buf()
}

/// A file of the repository, as text.
pub fn read_repo_file(relative: &str) -> String {
    let path = repo_root().join(relative);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// A file of the repository, parsed as TOML.
pub fn parse_toml(relative: &str) -> toml::Value {
    let path = repo_root().join(relative);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    toml::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

/// The workspace's `[workspace.dependencies]` table.
///
/// Derived, not hardcoded: every module that checks how a dependency
/// is declared reads the table from here, so a change to the manifest's
/// shape cannot leave one module silently stale.
pub fn workspace_dependencies() -> toml::value::Table {
    parse_toml("Cargo.toml")
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(|d| d.as_table())
        .expect("Cargo.toml has a [workspace.dependencies] table")
        .clone()
}

/// The `[[package]]` array of the lockfile.
pub fn lock_packages() -> Vec<toml::Value> {
    parse_toml("Cargo.lock")
        .get("package")
        .and_then(|p| p.as_array())
        .expect("Cargo.lock has a [[package]] array")
        .clone()
}

/// The `[[package]]` entry of the lockfile for `name`.
pub fn lock_entry<'a>(packages: &'a [toml::Value], name: &str) -> &'a toml::Value {
    packages
        .iter()
        .find(|p| p.get("name").and_then(|n| n.as_str()) == Some(name))
        .unwrap_or_else(|| panic!("Cargo.lock has no entry for {name}"))
}

/// One workspace member: its package name, its path in the tree and
/// its parsed manifest.
pub struct Member {
    pub name: String,
    pub path: String,
    pub manifest: toml::Value,
}

/// Every workspace member, read from the root manifest.
///
/// Derived, not hardcoded: a member that pins its own version, or one
/// that is added to the workspace later, has to be caught by the
/// checks below — a list written out by hand would let both slip
/// through.
pub fn workspace_members() -> Vec<Member> {
    let manifest = parse_toml("Cargo.toml");
    let members = manifest
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())
        .expect("[workspace] members");

    members
        .iter()
        .map(|path| {
            let path = path.as_str().expect("a member path");
            let member = parse_toml(&format!("{path}/Cargo.toml"));
            let name = member
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or_else(|| panic!("{path} declares no package name"))
                .to_string();
            Member {
                name,
                path: path.to_string(),
                manifest: member,
            }
        })
        .collect()
}

/// Every dependency table of a manifest, at any depth.
///
/// A `[target.'cfg(unix)'.dependencies]` section is a dependency table
/// too, and a pinned version in one breaks the release exactly like a
/// pinned version in `[dependencies]` does.
pub fn dependency_tables<'a>(value: &'a toml::Value, out: &mut Vec<&'a toml::Value>) {
    let Some(table) = value.as_table() else {
        return;
    };
    for (key, child) in table {
        if matches!(
            key.as_str(),
            "dependencies" | "dev-dependencies" | "build-dependencies"
        ) {
            out.push(child);
        }
        dependency_tables(child, out);
    }
}

// ── the fake release server ─────────────────────────────────────────────────

/// What the fake server answers with.
pub enum Reply {
    Body(Vec<u8>),
    Redirect(String),
    NotFound,
}

/// The answer for one request path.
pub type Handler = Box<dyn Fn(&str) -> Reply + Send + Sync>;

/// A one-thread HTTP server that answers with `handler` and records
/// every path it was asked for.
///
/// The paths are the interesting part: the installer asks for exactly
/// one archive, one checksum file and two units, and the *names* of
/// those requests are what the platform and the version tests assert
/// on.
pub fn spawn_server(handler: Handler) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fake release");
    let addr = listener.local_addr().expect("the fake release's address");
    let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);

    thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else { continue };
            let Ok(clone) = stream.try_clone() else {
                continue;
            };
            let mut reader = BufReader::new(clone);

            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            // Drain the headers — the answer does not depend on them,
            // but the client waits for the request to be complete.
            loop {
                let mut header = String::new();
                match reader.read_line(&mut header) {
                    Ok(0) => break,
                    Ok(_) => {
                        if header.trim().is_empty() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }

            let path = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            recorded.lock().expect("the request log").push(path.clone());

            let head_and_body = match handler(&path) {
                Reply::Body(body) => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let mut out = head.into_bytes();
                    out.extend_from_slice(&body);
                    out
                }
                Reply::Redirect(location) => format!(
                    "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    location
                )
                .into_bytes(),
                Reply::NotFound => {
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_vec()
                }
            };
            let _ = stream.write_all(&head_and_body);
            let _ = stream.flush();
        }
    });

    (format!("http://{addr}"), requests)
}

/// The paths the fake release was asked for.
pub fn requested_paths(requests: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    requests.lock().expect("the request log").clone()
}
