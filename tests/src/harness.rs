//! Real-binary e2e test harness.
//!
//! Each e2e test that needs a running `pangolin-ngx` (and optionally a
//! `pangolin-tun`) gets fresh subprocesses via the wrappers in this
//! module. Unlike the rest of the test suite — which exercises
//! `pangolin-core` as a library with in-process mock backends — these
//! tests drive the **actual binaries** the way production would:
//!   - real port binding
//!   - real signal handling
//!   - real TLS handshake
//!   - real WebSocket upgrade
//!   - real CLI arg parsing
//!
//! The wrappers allocate a free port, generate a per-test TOML, spawn
//! the binary, and poll for readiness before returning. On drop they
//! SIGTERM the child, give it 2s to exit, then SIGKILL.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;

// Global port allocator to prevent race conditions in parallel tests
lazy_static::lazy_static! {
    static ref PORT_ALLOCATOR: Mutex<HashSet<u16>> = Mutex::new(HashSet::new());
}

/// Path to the workspace's `target/release/` directory. Both binaries
/// are expected to be there — the Makefile's `build` target produces
/// them, and the test runner depends on `make build` via `test-e2e`.
fn target_release() -> PathBuf {
    // CARGO_MANIFEST_DIR is the `tests/` crate; the workspace root is
    // its parent.
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    Path::new(manifest_dir)
        .parent()
        .expect("workspace root")
        .join("target")
        .join("release")
}

pub fn ngx_binary() -> PathBuf {
    resolve_binary("pangolin-ngx", "ngx")
}

fn tun_binary() -> PathBuf {
    resolve_binary("pangolin-tun", "tun")
}

/// Find the binary, preferring the Makefile-managed `bin/` copies
/// (used after `make build`) and falling back to `target/release/`
/// (used when developers run `cargo build` directly). Returns the
/// first one that exists; if neither does the caller panics with a
/// helpful message.
fn resolve_binary(makefile_name: &str, cargo_name: &str) -> PathBuf {
    // target_release() = <workspace>/target/release
    // .parent()        = <workspace>/target
    // .parent().unwrap() = <workspace>
    let target = target_release();
    let workspace_root = target.parent().and_then(|p| p.parent()).unwrap();
    let bin = workspace_root.join("bin").join(makefile_name);
    if bin.exists() {
        return bin;
    }
    let direct = target.join(cargo_name);
    if direct.exists() {
        return direct;
    }
    // Return the Makefile path so the caller's panic message names
    // the canonical location.
    bin
}

/// Reserve a free TCP port with global coordination to prevent race conditions.
///
/// **Problem**: The naive approach (bind :0, get port, drop listener) has a
/// TOCTOU race window: between dropping the listener and the test actually
/// binding the port, another parallel test might grab the same port.
///
/// **Solution**: Use a global Mutex<HashSet<u16>> to track allocated ports.
/// Once a port is allocated, it stays reserved until explicitly released.
///
/// **Tradeoff**: There's still a small window between allocating and binding,
/// but it's much smaller than the naive approach. Tests clean up ports via
/// release_port() in Drop implementations.
pub fn free_port() -> u16 {
    let mut allocated = PORT_ALLOCATOR.lock().unwrap();

    // Try up to 100 times to find a free port
    for _ in 0..100 {
        // Bind to :0 to let the OS assign a free port
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0 for free port");
        let port = listener.local_addr().expect("local_addr").port();
        drop(listener); // Release immediately

        // Check if this port is already tracked as allocated
        if allocated.insert(port) {
            // Successfully reserved!
            return port;
        }
        // Port already allocated, try again
    }

    panic!("Failed to allocate a free port after 100 attempts");
}

/// Release a port back to the pool. Called automatically by NgxProcess::drop
/// and TunProcess::drop.
pub fn release_port(port: u16) {
    PORT_ALLOCATOR.lock().unwrap().remove(&port);
}

/// Issue a raw HTTP/1.1 request to `addr` with a caller-chosen
/// `Host` header, returning `(status, body)`. Bypasses reqwest
/// entirely — reqwest 0.12+ ignores user-supplied `Host` headers
/// (it always sets `Host` from the URL authority), which makes it
/// useless for testing virtual-host routing.
///
/// Both the connect and the read are guarded by a 5 s timeout so a
/// hung proxy (panic, deadlock, unreachable upstream) fails the
/// test instead of blocking the whole suite.
pub async fn raw_request(
    addr: &str,
    host: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> (u16, String) {
    raw_request_inner(
        addr,
        host,
        method,
        path,
        body,
        RawRequestOptions {
            send_content_length: true,
            user_agent: DEFAULT_USER_AGENT,
            extra_headers: &[],
        },
    )
    .await
}

/// Issue a raw HTTP/1.1 request with a custom `User-Agent`.
///
/// The bot verifier matches the User-Agent against the knownbots
/// registry, so a test that needs a *verified* bot has to send the
/// bot's own marker (issue #134).
pub async fn raw_request_with_user_agent(
    addr: &str,
    host: &str,
    method: &str,
    path: &str,
    body: &[u8],
    user_agent: &str,
) -> (u16, String) {
    raw_request_inner(
        addr,
        host,
        method,
        path,
        body,
        RawRequestOptions {
            send_content_length: true,
            user_agent,
            extra_headers: &[],
        },
    )
    .await
}

/// The `User-Agent` the raw request helpers send unless the test asks
/// for another one.
///
/// A **browser** user agent on purpose. The gateway's reputation check
/// (issue #141) treats a user agent that declares itself a crawler or
/// an automation tool — and, by the library's definition, any user
/// agent that is not browser-shaped — as a bot, and escalates a
/// throttled client to `403`. A test that wants the soft `429` has to
/// look like a browser; a test that wants the hard `403` sends a bot
/// user agent explicitly (see `real_e2e_rate_limit_escalates_a_bot_
/// user_agent_to_403`).
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// How a raw request head is shaped.
///
/// Bundled into one struct so the shared low-level helper stays
/// under clippy's argument-count limit — the number of knobs a raw
/// request carries has grown over time (content-length framing, a
/// custom user agent, extra headers) and each one used to be its own
/// positional parameter.
struct RawRequestOptions<'a> {
    /// Emit the `Content-Length` framing header.
    send_content_length: bool,
    /// The `User-Agent` to send.
    user_agent: &'a str,
    /// Extra headers. A name that matches a default header replaces
    /// it (case-insensitively).
    extra_headers: &'a [(&'a str, &'a str)],
}

/// Issue a raw HTTP/1.1 request **without** a `Content-Length` header.
///
/// `raw_request` always emits `Content-Length: 0`, which is enough to
/// keep the existing test suite green but **masks a real bug**: a
/// genuine curl GET ships zero body-framing headers, and the proxy
/// must still treat that as "no body". This helper exercises exactly
/// that path, mirroring what `curl -v http://…` puts on the wire.
pub async fn raw_request_no_content_length(
    addr: &str,
    host: &str,
    method: &str,
    path: &str,
) -> (u16, String) {
    raw_request_inner(
        addr,
        host,
        method,
        path,
        b"",
        RawRequestOptions {
            send_content_length: false,
            user_agent: DEFAULT_USER_AGENT,
            extra_headers: &[],
        },
    )
    .await
}

/// Issue a raw HTTP/1.1 request with **arbitrary extra headers**.
///
/// The referer log's detection rule reads `Referer`, `Sec-Fetch-Dest`
/// and `Accept`, so a test that exercises it needs to put those
/// headers on the wire — the fixed-header helpers can't.
///
/// An extra header whose name matches one of the defaults (`Host`,
/// `Connection`, `User-Agent`, `Accept`, `Content-Length`)
/// **replaces** it; the comparison is case-insensitive, as HTTP
/// header names are. That matters for `Accept`: the default is
/// `*/*`, and a test that wants the `text/html` fallback must
/// replace it rather than send a second `Accept` line.
pub async fn raw_request_with_headers(
    addr: &str,
    host: &str,
    method: &str,
    path: &str,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) -> (u16, String) {
    raw_request_inner(
        addr,
        host,
        method,
        path,
        body,
        RawRequestOptions {
            send_content_length: true,
            user_agent: DEFAULT_USER_AGENT,
            extra_headers,
        },
    )
    .await
}

/// Shared low-level path for the `raw_request*` helpers. The only
/// things they vary on are whether the `Content-Length` framing header
/// is emitted, which `User-Agent` is sent, and which extra headers
/// are added; everything else (timeout, response parsing) is the same.
async fn raw_request_inner(
    addr: &str,
    host: &str,
    method: &str,
    path: &str,
    body: &[u8],
    opts: RawRequestOptions<'_>,
) -> (u16, String) {
    let buf = raw_request_bytes(addr, host, method, path, body, opts).await;
    let text = String::from_utf8_lossy(&buf);
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

/// The bytes of the answer to a raw request.
///
/// The head and the body are not separated here: a caller that
/// needs the headers — or the exact bytes of a binary body — reads
/// them off [`RawResponse`].
async fn raw_request_bytes(
    addr: &str,
    host: &str,
    method: &str,
    path: &str,
    body: &[u8],
    opts: RawRequestOptions<'_>,
) -> Vec<u8> {
    let RawRequestOptions {
        send_content_length,
        user_agent,
        extra_headers,
    } = opts;
    let timeout = Duration::from_secs(5);

    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
        .await
        .expect("connect to addr (5s timeout)")
        .expect("connect to addr");

    // Start from the default header set, then let each extra header
    // replace a same-named default (case-insensitively) or be
    // appended. Keeping the list ordered means the request head
    // reads like a real one.
    let mut headers: Vec<(String, String)> = vec![
        ("Host".into(), host.to_string()),
        ("Connection".into(), "close".into()),
        ("User-Agent".into(), user_agent.to_string()),
        ("Accept".into(), "*/*".into()),
    ];
    if send_content_length {
        headers.push(("Content-Length".into(), body.len().to_string()));
    }
    for (name, value) in extra_headers {
        match headers
            .iter_mut()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            Some(slot) => slot.1 = (*value).to_string(),
            None => headers.push(((*name).to_string(), (*value).to_string())),
        }
    }

    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    for (name, value) in &headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write request head");
    if !body.is_empty() {
        stream.write_all(body).await.expect("write body");
    }

    let mut buf = Vec::new();
    tokio::time::timeout(timeout, stream.read_to_end(&mut buf))
        .await
        .expect("read response (5s timeout)")
        .expect("read response");
    buf
}

/// A raw HTTP response, as it came off the wire.
#[derive(Debug, Clone)]
pub struct RawResponse {
    /// The status code.
    pub status: u16,
    /// The response head: the status line and the headers, CRLF
    /// separated.
    pub head: String,
    /// The response body — the bytes, not a lossy string.
    pub body: Vec<u8>,
}

impl RawResponse {
    /// Split a raw response into its head and its body.
    pub fn from_bytes(buf: &[u8]) -> Self {
        let (head, body) = match buf.windows(4).position(|w| w == b"\r\n\r\n") {
            Some(pos) => (
                String::from_utf8_lossy(&buf[..pos]).into_owned(),
                buf[pos + 4..].to_vec(),
            ),
            None => (String::from_utf8_lossy(buf).into_owned(), Vec::new()),
        };
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        Self { status, head, body }
    }

    /// The value of the header called `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    }
}

/// Issue a raw HTTP/1.1 request and return the **whole** response.
///
/// The `raw_request*` helpers return the status and the body as a
/// string: the headers are dropped, and the body is not byte-exact.
/// A test that asserts on a header (`Content-Length`,
/// `Content-Range`, `Allow`) or on binary bytes needs this one.
pub async fn raw_request_raw(
    addr: &str,
    host: &str,
    method: &str,
    path: &str,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) -> RawResponse {
    let buf = raw_request_bytes(
        addr,
        host,
        method,
        path,
        body,
        RawRequestOptions {
            send_content_length: true,
            user_agent: DEFAULT_USER_AGENT,
            extra_headers,
        },
    )
    .await;
    RawResponse::from_bytes(&buf)
}

/// Open a raw TCP connection to `addr`, send a GET for `path` with
/// `Accept: text/event-stream`, and return every `data:` line we
/// read within `within`. The body is split into per-frame JSON
/// strings (the SSE wire format is `data: <json>\n\n`; we slice
/// on that boundary).
///
/// `cookie` is the raw `Cookie:` header value (e.g.
/// `"pangolin_session=abc; pangolin_csrf=def"`). Every admin SSE
/// endpoint requires an authenticated admin session — without it the
/// handshake returns 401 (see `sse.rs::write_sse_unauth`). Pass
/// `None` to exercise the unauthenticated path on purpose.
///
/// Shared by the three log-stream e2e modules (access / bot /
/// referer): one reader, one place to fix the frame parsing.
pub async fn read_sse_data_frames(
    addr: &str,
    path: &str,
    within: Duration,
    cookie: Option<&str>,
) -> anyhow::Result<Vec<String>> {
    let mut stream: TcpStream = timeout(Duration::from_secs(5), TcpStream::connect(addr))
        .await
        .map_err(|e| anyhow::anyhow!("connect timeout: {e}"))?
        .map_err(|e| anyhow::anyhow!("connect: {e}"))?;

    // The `Cookie:` header is appended only when `cookie` is
    // `Some`. Sending an empty `Cookie:` line is technically legal
    // per RFC 6265 §5.4 but a few middleboxes treat it as a parse
    // error, so we omit the line entirely instead.
    let cookie_line = match cookie {
        Some(c) => format!("Cookie: {c}\r\n"),
        None => String::new(),
    };
    let req = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Accept: text/event-stream\r\n\
         Connection: close\r\n\
         User-Agent: pangolin-access-log-e2e\r\n\
         {cookie_line}\r\n"
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    // Read until we have the full header block.
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        match timeout(within, stream.read(&mut tmp)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Ok(Err(e)) => return Err(anyhow::anyhow!("read err: {e}")),
            Err(_) => return Err(anyhow::anyhow!("read header timeout")),
        }
    }
    // Verify status line.
    let head_str = String::from_utf8_lossy(&buf).into_owned();
    let status_line = head_str.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(anyhow::anyhow!(
            "SSE handshake failed: status={status}, head={head_str:?}"
        ));
    }

    // Strip the headers — anything after the first \r\n\r\n is body.
    let body_start = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .unwrap_or(buf.len());
    let mut body = buf.split_off(body_start);

    // Read the rest of the body until EOF or `within` elapses.
    loop {
        match timeout(within, stream.read(&mut tmp)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => body.extend_from_slice(&tmp[..n]),
            Ok(Err(_)) => break,
            Err(_) => break,
        }
    }
    let body_str = String::from_utf8_lossy(&body).into_owned();

    // Split the body on the SSE frame terminator `\n\n` and pull
    // out the JSON after each `data: ` prefix. We deliberately
    // ignore SSE comment lines (`: ...`) and event-id / event
    // lines (the server doesn't emit those).
    let mut frames = Vec::new();
    for raw in body_str.split("\n\n") {
        let mut json: Option<String> = None;
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                let s = rest.trim_start();
                // Multi-line `data:` (per the SSE spec, multiple
                // `data:` lines are concatenated with newlines).
                // Our server emits a single line per frame so
                // we don't need to handle the multi-line case,
                // but be defensive.
                if let Some(prev) = json.as_mut() {
                    prev.push('\n');
                    prev.push_str(s);
                } else {
                    json = Some(s.to_string());
                }
            }
        }
        if let Some(j) = json {
            // Skip empty data lines and the comment-only frames
            // that the server uses for diagnostics
            // (": replay: done" etc.).
            if j.is_empty() || j.starts_with(':') {
                continue;
            }
            frames.push(j);
        }
    }
    Ok(frames)
}

/// Log in to the admin UI as `admin` / `admin` and return the raw
/// `pangolin_session=<token>` cookie value.
///
/// The admin SSE endpoints need the **raw** cookie: the low-level
/// reader ([`read_sse_data_frames`]) opens a bare TCP socket, and
/// `reqwest`'s cookie store is opaque to it. `AdminClient` logs in
/// and keeps the cookie to itself, so this helper fetches the value
/// once and hands it to the raw reader.
pub async fn admin_session_cookie(ngx: &NgxProcess) -> String {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build raw client");
    let resp = client
        .post(ngx.admin_url("/login"))
        .form(&[("username", "admin"), ("password", "admin")])
        .send()
        .await
        .expect("POST /login");
    assert_eq!(
        resp.status().as_u16(),
        302,
        "the admin login must answer 302 (redirect), got {}",
        resp.status()
    );
    resp.headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| {
            // Set-Cookie: pangolin_session=<token>; HttpOnly; ...
            v.split(';').next().and_then(|kv| {
                let kv = kv.trim();
                if kv.starts_with("pangolin_session=") {
                    Some(kv.to_string())
                } else {
                    None
                }
            })
        })
        .expect("login response must Set-Cookie pangolin_session=")
}

/// Async readiness check — keep trying `TcpStream::connect` until
/// either it succeeds or the timeout elapses.
///
/// `log` is the captured stdout+stderr of the child process. When the
/// timeout fires, the captured log is dumped into the panic message
/// so a flaky startup on CI is debuggable from the test failure alone
/// (no need to re-run with --nocapture and hope the timing reproduces).
async fn wait_for_port(port: u16, timeout: Duration, log: &Arc<Mutex<Vec<u8>>>) {
    let deadline = Instant::now() + timeout;
    loop {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return;
        }
        if Instant::now() >= deadline {
            let captured = {
                let buf = log.lock().unwrap();
                String::from_utf8_lossy(&buf).into_owned()
            };
            panic!(
                "pangolin-ngx did not start listening on port {} within {:?}.\n\
                 --- captured stdout+stderr ---\n{}\n--- end ---\n\
                 Common causes: cold-start of a release binary under CI load \
                 (the 30s budget here replaces the original 5s, which flaked \
                 in #56); port already in use (look for 'Address already in use' \
                 in the log above); config file parse error.",
                port, timeout, captured
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Generate a self-signed cert+key pair for the given SANs and write
/// them as a single autocert DirCache blob at `{cert_dir}/{host}`.
/// The blob format is: key PEM first, then cert chain PEM (matches
/// `acme.rs::build_blob` and Go's `autocert.DirCache` byte layout).
pub fn gen_self_signed(sans: &[&str], host: &str, cert_dir: &Path) -> PathBuf {
    let sans: Vec<String> = sans.iter().map(|s| s.to_string()).collect();
    let cert_key = rcgen::generate_simple_self_signed(sans).expect("generate self-signed cert");
    let cert_pem = cert_key.cert.pem();
    let key_pem = cert_key.signing_key.serialize_pem();

    // Autocert DirCache blob: key PEM first, then cert chain.
    let blob = format!("{}\n{}\n", key_pem.trim_end(), cert_pem.trim_end());
    let blob_path = cert_dir.join(host);
    std::fs::write(&blob_path, blob).expect("write autocert blob");
    blob_path
}

/// Create a fresh `pangolin.db` at `path` with the standard schema
/// applied via refinery migrations. The test then opens the same path
/// with rusqlite to insert sites/domains/tokens before the binary starts.
pub fn init_pangolin_db(path: &Path) {
    if path.exists() {
        std::fs::remove_file(path).expect("remove existing pangolin.db");
    }
    let mut conn = pangolin_core::db::open(path).expect("open pangolin.db");
    pangolin_core::db::migrate(&mut conn).expect("run migrations");
    // The reputation check is on by default (issue #141), and a
    // gateway that has it on fetches the publishers' lists over the
    // network on every start. The e2e suite spawns a gateway per test,
    // so the check is off by default here — the tests that want the
    // soft `429` of a plain browser client need it off, and the one
    // test that exercises the escalation turns it on with
    // `enable_badbots`.
    conn.execute("UPDATE badbots_config SET enabled = 0 WHERE id = 1", [])
        .expect("disable the reputation check");
}

/// Turn the IP reputation check on for a seeded database (issue
/// #141).
///
/// The counterpart of the `UPDATE` in [`init_pangolin_db`]: a test
/// that exercises the escalation — a throttled client whose user
/// agent declares itself a bot is answered `403` instead of `429` —
/// turns the check on and pays for exactly one set of list fetches.
pub fn enable_badbots(path: &Path) {
    let conn = pangolin_core::db::open(path).expect("open pangolin.db");
    conn.execute("UPDATE badbots_config SET enabled = 1 WHERE id = 1", [])
        .expect("enable the reputation check");
}

/// Override the `googlebot` registry entry so an e2e can present a
/// verified bot from the loopback address.
///
/// The override **replaces** the embedded entry, so it carries no
/// `urls`: the bot is never refreshed from the vendor, and its
/// `custom` CIDR is always in force. The registry is read from
/// `<cache root>/conf.d/` — the cache root defaults to
/// `./logs/bots/cache` relative to the process's working directory,
/// which is the tempdir the harness spawns the binary in.
///
/// Shared by the rate-limit e2e (which needs the bot to be
/// *counted*) and the bot-log e2e (which needs a bot *entry* to
/// show up on `/api/logs/bots/stream`).
pub fn seed_googlebot_registry(cache_root: &Path) {
    let conf_d = cache_root.join("conf.d");
    std::fs::create_dir_all(&conf_d).expect("mkdir conf.d");
    std::fs::write(
        conf_d.join("googlebot.yaml"),
        "kind: SearchEngine\ncategory: search_engine\nname: googlebot\nvendor: \"Google\"\nua: \"Googlebot\"\ncustom:\n  - \"127.0.0.1/32\"\n",
    )
    .expect("write googlebot.yaml");
}

/// Shared, lock-protected log buffer (stdout+stderr) captured from
/// a running child process. The `Arc<Mutex<Vec<u8>>>` is shared
/// between the reader tasks and the test thread that wants to
/// dump it on failure.
pub type CapturedLog = Arc<Mutex<Vec<u8>>>;

/// Capture child stdout+stderr into a shared `Vec<u8>` so failing tests
/// can dump the binary's log output. Returns the `JoinHandle`s of the
/// reader tasks so `NgxProcess::drop` can `abort()` them — otherwise
/// they keep the tokio runtime alive after the test process tries to
/// exit, and `cargo test` hangs indefinitely.
pub fn spawn_with_log_capture(mut cmd: Command) -> (Child, CapturedLog, Vec<JoinHandle<()>>) {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn child process");
    let log = Arc::new(Mutex::new(Vec::<u8>::new()));
    let mut handles = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let log = log.clone();
        handles.push(tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => log.lock().unwrap().extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
        }));
    }
    if let Some(stderr) = child.stderr.take() {
        let log = log.clone();
        handles.push(tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => log.lock().unwrap().extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
        }));
    }
    (child, log, handles)
}

/// RAII handle for a running `pangolin-ngx` subprocess. On drop, the
/// child is sent SIGTERM, polled for 2s, then SIGKILL'd if still alive.
pub struct NgxProcess {
    pub child: Option<Child>,
    pub http_port: u16,
    pub tls_port: u16,
    pub tunnel_port: u16,
    pub admin_port: u16,
    /// Held so the occupied UDP port stays occupied for the lifetime
    /// of the process (see [`NgxProcess::start_with_quic_blocked`]).
    _udp_blocker: Option<std::net::UdpSocket>,
    /// Held so the occupied HTTP/3 UDP port stays occupied for the
    /// lifetime of the process (see
    /// [`NgxProcess::start_with_h3_blocked`]).
    _h3_udp_blocker: Option<std::net::UdpSocket>,
    /// Held so the occupied admin port stays occupied for the
    /// lifetime of the process (see
    /// [`NgxProcess::start_with_admin_port_blocked`]).
    _admin_blocker: Option<std::net::TcpListener>,
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub cert_dir: PathBuf,
    pub log: Arc<Mutex<Vec<u8>>>,
    // tokio tasks draining the child's stdout/stderr into `log`. We
    // hold the JoinHandles so Drop can `abort()` them — otherwise they
    // outlive the test process and keep the tokio runtime (and thus
    // `cargo test`) alive forever.
    log_tasks: Vec<JoinHandle<()>>,
    // Hold the tempdir so it isn't dropped (and deleted) before the
    // child finishes using it.
    _tmpdir: TempDir,
}

impl NgxProcess {
    /// Spawn `pangolin-ngx` with a per-test config, wait for the HTTP
    /// port to accept connections, return a ready-to-use handle.
    ///
    /// `seed_db` is invoked with the path of the not-yet-created
    /// `pangolin.db` so the test can pre-populate sites/domains/tokens
    /// **before** the binary boots. The binary reads the DB and builds
    /// in-memory indexes on startup, so this is the only point at
    /// which seed data is visible without an explicit
    /// `reload_indexes` admin call.
    pub async fn start<F: FnOnce(&Path)>(seed_db: F) -> Self {
        Self::start_inner(seed_db, false, false, "", "", false).await
    }

    /// Spawn `pangolin-ngx` with extra top-level YAML merged into its
    /// configuration.
    ///
    /// `extra_config` is a YAML block that lands at the top level of
    /// `ngx.yml`, the way an operator would write it — a `[cache]`
    /// section, say (issue #259). The block is written as it is: it
    /// is a top-level section, so indenting it would nest it under
    /// the section above it, where the loader ignores it.
    pub async fn start_with_config<F: FnOnce(&Path)>(seed_db: F, extra_config: &str) -> Self {
        Self::start_inner(seed_db, false, false, "", extra_config, false).await
    }

    /// Spawn `pangolin-ngx` with extra keys merged into its `[log]`
    /// section.
    ///
    /// `extra_log` is YAML that lands inside the `log:` block, so a
    /// test can configure a side-channel the way an operator would —
    /// a retired key, a directory. The block is indented here rather
    /// than by the caller: a caller that forgot the two spaces would
    /// put the keys at the top level, where the loader ignores them,
    /// and the test would silently stop exercising what it was
    /// written for.
    pub async fn start_with_log_config<F: FnOnce(&Path)>(seed_db: F, extra_log: &str) -> Self {
        let indented: String = extra_log
            .lines()
            .map(|line| {
                if line.trim().is_empty() {
                    line.to_string()
                } else {
                    format!("  {line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        Self::start_inner(seed_db, false, false, &indented, "", false).await
    }

    /// Start ngx with the tunnel's **UDP** port already occupied by a
    /// socket that never answers.
    ///
    /// The gateway's QUIC listener cannot bind then, so it logs a
    /// warning and serves the WebSocket/TCP fallback only — and a tun
    /// that prefers QUIC sees its handshake time out and falls back.
    /// That is the "the network blocks UDP" case, exercised without
    /// touching the host's firewall.
    pub async fn start_with_quic_blocked<F: FnOnce(&Path)>(seed_db: F) -> Self {
        Self::start_inner(seed_db, true, false, "", "", false).await
    }

    /// Start ngx with the **HTTP/3** UDP port already occupied by a
    /// socket that never answers.
    ///
    /// The gateway's HTTP/3 endpoint cannot bind then, so it logs a
    /// warning and serves HTTP/1.1 and HTTP/2 only — and the
    /// generation of a handover may not degrade at all (issue #377,
    /// R13).
    pub async fn start_with_h3_blocked<F: FnOnce(&Path)>(seed_db: F) -> Self {
        Self::start_inner(seed_db, false, false, "", "", true).await
    }

    /// Start ngx with its **admin port** already occupied by another
    /// socket.
    ///
    /// The admin listener of the gateway cannot bind then, so it
    /// logs the failure and retries — and the gateway keeps serving
    /// the proxy. That is the "the admin UI is unavailable" case
    /// (issue #261), exercised without touching the host's firewall.
    ///
    /// The harness does **not** wait for the admin port to answer:
    /// it never will.
    pub async fn start_with_admin_port_blocked<F: FnOnce(&Path)>(seed_db: F) -> Self {
        Self::start_inner(seed_db, false, true, "", "", false).await
    }

    async fn start_inner<F: FnOnce(&Path)>(
        seed_db: F,
        occupy_udp: bool,
        occupy_admin: bool,
        extra_log: &str,
        extra_config: &str,
        occupy_h3_udp: bool,
    ) -> Self {
        let tmpdir = tempfile::Builder::new()
            .prefix("pangolin-e2e-ngx-")
            .tempdir()
            .expect("create tempdir for ngx e2e");
        let data_dir = tmpdir.path().join("data");
        std::fs::create_dir_all(&data_dir).expect("mkdir data");
        let cert_dir = tmpdir.path().join("certs");
        std::fs::create_dir_all(&cert_dir).expect("mkdir certs");
        // No `default` blob: v2 has no `default` SNI fallback
        // (see `pangolin_core::app::resolve_cert_fails_without_default_fallback`).
        // Generating one here would be auto-imported into the
        // `certs` table on every test boot, polluting cert counts
        // in unrelated tests.

        let http_port = free_port();
        let tls_port = free_port();
        let tunnel_port = free_port();
        let admin_port = free_port();
        // Issue #185: the management API's own listener.

        // Occupy the tunnel's UDP port before the gateway starts. TCP
        // and UDP have separate port spaces, so the TCP listener still
        // binds — only QUIC is blocked.
        let _udp_blocker = if occupy_udp {
            Some(
                std::net::UdpSocket::bind(("127.0.0.1", tunnel_port))
                    .expect("bind the udp port to block quic"),
            )
        } else {
            None
        };

        // The HTTP/3 port is occupied before the gateway starts: the
        // gateway's QUIC endpoint cannot bind it, so it serves
        // HTTP/1.1 and HTTP/2 only (issue #377).
        let _h3_udp_blocker = if occupy_h3_udp {
            Some(
                std::net::UdpSocket::bind(("127.0.0.1", tls_port))
                    .expect("bind the udp port to block http/3"),
            )
        } else {
            None
        };

        // The admin port is occupied before the gateway starts, so the
        // gateway's admin listener cannot bind it.
        let _admin_blocker = if occupy_admin {
            Some(
                std::net::TcpListener::bind(("127.0.0.1", admin_port))
                    .expect("bind the admin port to block it"),
            )
        } else {
            None
        };

        let config = format!(
            r#"
addr:
  http: "127.0.0.1:{http}"
  https: "127.0.0.1:{tls}"
host: default

tunnel:
  addr: "127.0.0.1:{tunnel_port}"
  ws_path: /tunnel

log:
  level: info
{extra_log}

admin:
  addr: 127.0.0.1:{admin}

# The budgets of a handover (issue #234). The suite pins the drain
# short: it matches the 5s pingora used to get unconditionally, so
# the timings the rest of the suite is calibrated against do not
# move. The ready budget has to cover the incoming generation's
# **whole** startup (the database, the certificates, the listeners),
# so it is the generous one.
reload:
  ready_timeout_secs: 20
  drain_timeout_secs: 5

acme:
  cert_dir: "{cert_dir}"
  email: ""
  # v2: no global autorenew — per-domain auto_issue lives in the DB
{extra_config}"#,
            http = http_port,
            tls = tls_port,
            tunnel_port = tunnel_port,
            admin = admin_port,
            cert_dir = cert_dir.display().to_string().replace('\\', "\\\\"),
            extra_log = extra_log,
            extra_config = extra_config,
        );
        let config_path = tmpdir.path().join("ngx.yml");
        std::fs::write(&config_path, config).expect("write ngx.yml");

        // The binary creates pangolin.db at runtime in CWD. We want
        // it in our tempdir so the test owns the DB lifecycle.
        let db_path = tmpdir.path().join("pangolin.db");
        seed_db(&db_path);

        // Sanity check: the binary must exist. The Makefile's `test-e2e`
        // depends on `build`, but if a developer runs `cargo test`
        // directly without building first, fail loudly with a helpful
        // message rather than a confusing "no such file".
        let bin = ngx_binary();
        if !bin.exists() {
            panic!(
                "pangolin-ngx binary not found at {}. Run `make build` (or `cargo build --release -p ngx -p tun`) first.",
                bin.display()
            );
        }

        let mut cmd = Command::new(&bin);
        cmd.arg("--config").arg(&config_path);
        // Spawn with CWD = tempdir so `pangolin.db` (which the binary
        // builds from the hardcoded relative path `pangolin.db`) lands
        // in the tempdir alongside the seeded data.
        cmd.current_dir(tmpdir.path());
        // env_logger in the binary reads RUST_LOG, not the
        // [log] section of pangolin.toml. Pass it explicitly so test
        // failures surface useful proxy/lookup debug logs.
        cmd.env("RUST_LOG", "debug");
        cmd.kill_on_drop(true);
        // Strip HTTP_PROXY/HTTPS_PROXY/all_proxy/NO_PROXY: ngx uses
        // reqwest for ACME HTTP-01 validation; a shell-configured
        // SOCKS/HTTP proxy would otherwise route those checks
        // through the user's proxy and fail with ECONNREFUSED
        // against 127.0.0.1:1087-style local proxies. The proxy is
        // supposed to make DIRECT outbound connections; the test
        // matches that. (TunProcess does the same strip — see the
        // comment there for the full rationale.)
        cmd.env_remove("HTTP_PROXY");
        cmd.env_remove("HTTPS_PROXY");
        cmd.env_remove("http_proxy");
        cmd.env_remove("https_proxy");
        cmd.env_remove("ALL_PROXY");
        cmd.env_remove("all_proxy");
        cmd.env_remove("NO_PROXY");
        cmd.env_remove("no_proxy");
        let (child, log, log_tasks) = spawn_with_log_capture(cmd);

        // Wait for all four listeners to bind before returning. The
        // HTTP port is the most reliable readiness signal — pingora
        // logs "Server starting" then binds listeners shortly after.
        // We must also wait for `admin_port` (and the others) because
        // tests that exercise the admin API call `ngx.admin_url(...)`
        // immediately after `start_ngx()`, and hitting a port that the
        // binary hasn't `bind()`'d yet surfaces as a flaky
        // "Connection reset by peer" error.
        //
        // Budget: 30s per port. The previous 5s flaked on CI when
        // cargo test ran many tests in parallel and the OS scheduler
        // starved the cold-starting binaries (see PR #56). Local
        // warm-cache runs finish in <1s, so the extra budget is free.
        // If the binary still fails to boot, the captured log is
        // dumped into the panic message — no more guessing why
        // startup timed out.
        for &port in &[http_port, tls_port, tunnel_port] {
            wait_for_port(port, Duration::from_secs(30), &log).await;
        }
        if !occupy_admin {
            wait_for_port(admin_port, Duration::from_secs(30), &log).await;
        }

        Self {
            child: Some(child),
            log_tasks,
            _udp_blocker,
            _h3_udp_blocker,
            _admin_blocker,
            http_port,
            tls_port,
            tunnel_port,
            admin_port,
            data_dir,
            config_path,
            cert_dir,
            log,
            _tmpdir: tmpdir,
        }
    }

    /// Admin API URL. Always `127.0.0.1:port` (no host override
    /// needed; admin routes by config's `[admin] addr`, not by the
    /// `Host` header).
    pub fn admin_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.admin_port, path)
    }

    /// Cert directory used by the running `pangolin-ngx`. SNI
    /// callback loads blobs from here. Use [`gen_self_signed`] to
    /// install a per-host cert before connecting with TLS+SNI.
    pub fn cert_dir(&self) -> PathBuf {
        self.cert_dir.clone()
    }

    /// The binary's working directory — the per-test tempdir. The
    /// child process is spawned with `current_dir(tmpdir)`, so every
    /// *relative* path the binary uses (the default
    /// `./logs/referers`, the `pangolin.db` file) lands here.
    ///
    /// A test that needs to inspect a file the binary wrote reads it
    /// under this directory.
    pub fn work_dir(&self) -> PathBuf {
        self._tmpdir.path().to_path_buf()
    }

    /// Path to the SQLite database backing this `pangolin-ngx`. Lives
    /// in the per-test tempdir (NOT `data_dir`; the binary writes
    /// `pangolin.db` directly to its CWD, which the harness sets to
    /// `tmpdir`, see `start()` above). Each test gets its own DB and
    /// can poke rows directly via rusqlite without interfering with
    /// the running process (the process opens the same file with WAL).
    pub fn db_path(&self) -> PathBuf {
        // data_dir is `tmpdir/data`; pangolin.db is `tmpdir/pangolin.db`.
        // Walk up one level to land on tmpdir.
        self.data_dir
            .parent()
            .expect("data_dir under tmpdir")
            .join("pangolin.db")
    }

    /// Drain the captured log into a String for diagnostic asserts.
    pub fn log_string(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().unwrap()).into_owned()
    }
}

/// Wait until a captured log contains `needle`.
///
/// The log is captured **asynchronously** — a detached task drains
/// the process's pipes — so a line the process has just written may
/// not have been read yet when the response arrives. Asserting on
/// the log directly is therefore a race: on a loaded CI the capture
/// task can lose to the test task and the assertion sees a log that
/// is missing the line the process has already written.
///
/// Poll for the line instead. Returns whether it showed up within
/// `timeout`.
pub async fn wait_for_log(log: &Arc<Mutex<Vec<u8>>>, needle: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if String::from_utf8_lossy(&log.lock().unwrap()).contains(needle) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

impl Drop for NgxProcess {
    fn drop(&mut self) {
        // Release allocated ports back to the pool so other tests can use them
        release_port(self.http_port);
        release_port(self.tls_port);
        release_port(self.tunnel_port);
        release_port(self.admin_port);

        terminate_child(&mut self.child, &mut self.log_tasks);
    }
}

/// Stop a child process and its log readers.
///
/// The sequence every child in this suite gets: SIGTERM, poll for up
/// to 2s, then SIGKILL. It lives here so the two shutdown paths
/// (the harness' own process and the peer gateway of the
/// graceful-reload tests) cannot drift apart.
pub fn terminate_child(child: &mut Option<Child>, log_tasks: &mut Vec<JoinHandle<()>>) {
    // Abort the log-reader tasks first. They hold references to
    // the child's stdout/stderr pipes, so if we let the runtime
    // shut down with them still alive the test process hangs
    // forever. The child is already being killed below, so
    // aborting them is safe — any data not yet drained is lost,
    // and a 1h CI hang is much worse than a missing log line.
    for h in log_tasks.drain(..) {
        h.abort();
    }

    let Some(mut child) = child.take() else {
        return;
    };
    // Best-effort graceful shutdown: SIGTERM, wait up to 2s, then
    // SIGKILL. We shell out to `kill` for SIGTERM because
    // `Child::kill` (and `start_kill`) only do SIGKILL.
    if let Some(pid) = child.id() {
        let _ = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status();
    }
    for _ in 0..40 {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // Drop runs on a sync stack — `child.kill().await` is not
    // available here. `start_kill()` issues SIGKILL synchronously;
    // the kernel reaps the child via the `try_wait` poll above on
    // any future iteration, but on Drop we are at end-of-life so
    // a brief unreaped zombie is acceptable.
    let _ = child.start_kill();
}

/// One gateway a tunnel node connects to.
///
/// The tun's configuration is a list of these: one entry per gateway,
/// one tunnel session per entry.
#[derive(Debug, Clone)]
pub struct Gateway {
    /// The gateway's tunnel address — `host:port`, the port the
    /// gateway's `tunnel.addr` listens on.
    pub server: String,
    /// The tun name on that gateway. The same name on two gateways
    /// is legal: a node's identity is the `(server, name)` pair.
    pub name: String,
    /// The bearer token for that gateway.
    pub token: String,
}

impl Gateway {
    /// A gateway on `ngx`, with the given tun name and token.
    pub fn of(ngx: &NgxProcess, name: &str, token: &str) -> Self {
        Self {
            server: format!("127.0.0.1:{}", ngx.tunnel_port),
            name: name.to_string(),
            token: token.to_string(),
        }
    }
}

/// RAII handle for a running `pangolin-tun` subprocess. On drop the
/// child is SIGTERM'd then SIGKILL'd, same lifecycle as `NgxProcess`.
pub struct TunProcess {
    pub child: Option<Child>,
    pub name: String,
    pub log: Arc<Mutex<Vec<u8>>>,
    log_tasks: Vec<JoinHandle<()>>,
    // Hold the tempdir so it isn't dropped (and deleted) before the
    // child finishes reading the config it points at.
    _config_tmpdir: TempDir,
}

impl TunProcess {
    /// Spawn `pangolin-tun` pointing at the given ngx instance.
    /// Waits for the transport session to come up before returning
    /// (the tun logs "tun X connected to ngx ... over <transport>" on
    /// success; if the auth fails the log captures the rejection).
    ///
    /// The tun uses its default transport selector (`auto`): it tries
    /// QUIC first and falls back to the WebSocket/TCP transport.
    pub async fn start(ngx: &NgxProcess, name: &str, token: &str) -> Self {
        Self::start_with_transport(ngx, name, token, "auto").await
    }

    /// Spawn `pangolin-tun` pinned to one transport.
    ///
    /// `transport` is `auto`, `quic` or `tcp`. A test that cannot pin
    /// the transport cannot tell a QUIC session from a fallback
    /// session that silently happened — so the QUIC tests pin `quic`
    /// and the fallback tests pin `tcp`.
    pub async fn start_with_transport(
        ngx: &NgxProcess,
        name: &str,
        token: &str,
        transport: &str,
    ) -> Self {
        // The **tunnel** port (where ngx's WS tunnel server listens),
        // not the admin port.
        let server = format!("127.0.0.1:{}", ngx.tunnel_port);
        Self::start_with_transport_at(&server, name, token, transport).await
    }

    /// Spawn `pangolin-tun` pinned to one transport, pointed at an
    /// explicit server address.
    ///
    /// `server` is the `host:port` the tun dials — the gateway's
    /// tunnel port, or a proxy in front of it.  The address is a
    /// parameter so a test can put a proxy between the tun and the
    /// gateway and cut the tunnel's connection there while the tun
    /// process stays alive.
    pub async fn start_with_transport_at(
        server: &str,
        name: &str,
        token: &str,
        transport: &str,
    ) -> Self {
        Self::start_with_gateways_at(
            vec![Gateway {
                server: server.to_string(),
                name: name.to_string(),
                token: token.to_string(),
            }],
            transport,
        )
        .await
    }

    /// Spawn `pangolin-tun` with one entry per gateway.
    ///
    /// The tun opens one tunnel session per entry, so this is how a
    /// test gets several gateways into one process. It waits until
    /// every entry has a live session before returning.
    pub async fn start_with_gateways(gateways: Vec<Gateway>, transport: &str) -> Self {
        Self::start_with_gateways_at(gateways, transport).await
    }

    /// Spawn `pangolin-tun` with one entry per gateway, pointed at
    /// explicit server addresses.
    pub async fn start_with_gateways_at(gateways: Vec<Gateway>, transport: &str) -> Self {
        let bin = tun_binary();
        if !bin.exists() {
            panic!(
                "pangolin-tun binary not found at {}. Run `make build` first.",
                bin.display()
            );
        }
        // tun now reads its config from `tun.yml` (the old
        // `--server` / `--name` / `--token` CLI args were removed
        // when the configs were split). The `server:` key takes the
        // gateway's tunnel port — or a proxy in front of it — never
        // the admin port.
        let tmpdir = tempfile::tempdir().expect("tempdir for tun config");
        // The tun takes an operating-system lock per node — the
        // `(server, name)` pair — and refuses to start when another
        // process holds it (issue #290).  The suite runs its tests in
        // parallel and several of them start a tun with the same
        // name, each against its own gateway — they are separate
        // deployments, not a duplicate start, so each tun gets its
        // own lock directory.  The directory goes through the
        // environment rather than the file: a path in a YAML scalar
        // is a quoting question, and the loader's `TUN_*` override is
        // the same knob.
        let lock_dir = tmpdir.path().join("lock");
        // One `gateways:` entry per gateway: the tun opens one tunnel
        // session for each of them.
        let entries: String = gateways
            .iter()
            .map(|gateway| {
                format!(
                    "  - server: {server}\n    name: {name}\n    token: {token}\n    transport: {transport}\n",
                    server = gateway.server,
                    name = gateway.name,
                    token = gateway.token,
                    transport = transport,
                )
            })
            .collect();
        let tun_config = format!(
            r#"
gateways:
{entries}log:
  level: debug
"#,
            entries = entries,
        );
        let config_path = tmpdir.path().join("tun.yml");
        std::fs::write(&config_path, &tun_config).expect("write tun.yml");
        // tmpdir is moved into Self below so it lives as long as the
        // child process (and is dropped after the child is killed in
        // `Drop`).

        let mut cmd = Command::new(&bin);
        cmd.arg("--config").arg(&config_path);
        cmd.kill_on_drop(true);
        // Strip HTTP_PROXY/HTTPS_PROXY/all_proxy/NO_PROXY: the tun's
        // reqwest client honors them by default, and a user with a
        // SOCKS/HTTP proxy configured in their shell would otherwise
        // see tunneled backend requests routed through the proxy
        // (e.g. `127.0.0.1:1087`), making the test fail with
        // ECONNREFUSED in environments that look fine on the surface.
        // The tun is supposed to make DIRECT outbound connections
        // to the configured backend, exactly as production expects.
        cmd.env_remove("HTTP_PROXY");
        cmd.env_remove("HTTPS_PROXY");
        cmd.env_remove("http_proxy");
        cmd.env_remove("https_proxy");
        cmd.env_remove("ALL_PROXY");
        cmd.env_remove("all_proxy");
        cmd.env_remove("NO_PROXY");
        cmd.env_remove("no_proxy");
        // The tun's own instance lock (issue #290) — see the comment
        // on the lock directory above.
        cmd.env("TUN_LOCK_DIR", &lock_dir);
        let (child, log, log_tasks) = spawn_with_log_capture(cmd);

        // The tun's own "connected to ngx ... over <transport>" log is
        // the cleanest readiness signal — it fires AFTER the
        // transport session is up (the WebSocket upgrade succeeded, or
        // the QUIC handshake and the AUTH control line both went
        // through). Earlier we waited for "connected to ngx", which
        // fires after the TCP/WS handshake but before the yamux
        // open-stream exchange — on cold CI runners that gap is
        // enough for the test's first request to race ahead and hit
        // "Tun <name> not online" (503).
        //
        // It is *not* the moment the gateway starts honouring
        // `app.tun_sessions[name]`: the gateway answers the tun's
        // AUTH/upgrade **before** it registers the session, so a
        // request that lands in that (short) window still sees the
        // tun as offline. A test that depends on the *registered*
        // state — the transport the ALPN callback reads — must wait
        // for the gateway's own "connected over <transport>" line
        // instead (see `real_e2e_tunnel_quic_negotiates_h2`).
        //
        // 5s → 15s deadline: cold-cache CI runners routinely take 6-8s
        // to reach this state (DNS + cert verify + dynamic loader +
        // page cache warm-up for both binaries). 15s is well under the
        // e2e job's 15-minute overall budget and well above the
        // observed warm-cache local finish of <1s.
        let deadline = Instant::now() + Duration::from_secs(15);
        // One session per entry: the tun is ready when every entry
        // has logged its own "connected to ngx".
        let wanted = gateways.len();
        loop {
            let log_s = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
            if log_s.matches("connected to ngx").count() >= wanted {
                break;
            }
            // Legacy fallback for older tun builds that don't log the
            // "connected to ngx" marker. Keep this so a freshly-built
            // test crate running against an old `bin/pangolin-tun` still
            // finds the tun ready.
            if log_s.contains("yamux session live") {
                break;
            }
            // Detect early failure (e.g. auth rejection) by looking
            // for the "disconnected" / "error" markers.
            if log_s.contains("disconnected") || log_s.contains("error") {
                // Give the tun a brief moment to flush, then break so
                // the test can read the log and assert on it.
                tokio::time::sleep(Duration::from_millis(100)).await;
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        Self {
            child: Some(child),
            name: gateways
                .first()
                .map(|gateway| gateway.name.clone())
                .unwrap_or_default(),
            log,
            log_tasks,
            _config_tmpdir: tmpdir,
        }
    }

    pub fn log_string(&self) -> String {
        String::from_utf8_lossy(&self.log.lock().unwrap()).into_owned()
    }
}

impl Drop for TunProcess {
    fn drop(&mut self) {
        // Same rationale as NgxProcess::drop: abort the detached
        // log-reader tasks so they don't keep the runtime alive after
        // we kill the child.
        for h in self.log_tasks.drain(..) {
            h.abort();
        }

        let Some(mut child) = self.child.take() else {
            return;
        };
        if let Some(pid) = child.id() {
            let _ = std::process::Command::new("kill")
                .arg("-TERM")
                .arg(pid.to_string())
                .status();
        }
        for _ in 0..40 {
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Drop runs on a sync stack — `child.kill().await` is not
        // available here. `start_kill()` issues SIGKILL synchronously;
        // the kernel reaps the child via the `try_wait` poll above on
        // any future iteration, but on Drop we are at end-of-life so
        // a brief unreaped zombie is acceptable.
        let _ = child.start_kill();
    }
}

// ---------------------------------------------------------------------------
// Shared mock backend: parses the request it received and records it.
// ---------------------------------------------------------------------------

/// One request a mock backend received, parsed.
///
/// The header names keep the case the client sent them in: HTTP
/// header names are case-insensitive, so the lookups go through
/// [`RecordedRequest::header`] rather than a direct index.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RecordedRequest {
    /// The value of the first header called `name`, case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Whether a header called `name` was received at all.
    pub fn has_header(&self, name: &str) -> bool {
        self.header(name).is_some()
    }
}

/// A mock backend that parses the request it received and answers
/// with a fixed response.
///
/// Shared by every e2e module that needs to assert on what the
/// **backend** saw — one implementation, so a change to the parsing
/// cannot leave one module stale.
pub struct InspectingBackend {
    addr: String,
    requests: Arc<tokio::sync::Mutex<Vec<RecordedRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl InspectingBackend {
    /// Start a backend that answers `200 OK` with an empty JSON body.
    pub async fn start() -> Self {
        Self::start_with(200, "application/json", b"{}").await
    }

    /// Clear the recorded requests. Useful when reusing one
    /// `InspectingBackend` across multiple assertions in a
    /// single test (the `real_e2e_tunnel_path_invariant_*`
    /// suite does this to amortise backend startup cost).
    pub async fn reset(&self) {
        self.requests.lock().await.clear();
    }

    /// Start a backend that answers with a fixed status, content type
    /// and body.
    pub async fn start_with(default_status: u16, default_ct: &str, default_body: &[u8]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let reqs_for_task = requests.clone();
        let default_ct = default_ct.to_string();
        let default_body = default_body.to_vec();
        let handle = tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(s) => s,
                    Err(_) => return,
                };
                let reqs = reqs_for_task.clone();
                let default_ct = default_ct.clone();
                let default_body = default_body.clone();
                tokio::spawn(async move {
                    use tokio::io::AsyncReadExt;
                    // Read until we've seen the end-of-headers marker,
                    // then up to Content-Length more bytes for the body.
                    let mut accumulated = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 1024];
                    let header_end = loop {
                        match stream.read(&mut tmp).await {
                            Ok(0) => return,
                            Ok(n) => {
                                accumulated.extend_from_slice(&tmp[..n]);
                                if let Some(pos) = find_double_crlf(&accumulated) {
                                    break pos;
                                }
                                if accumulated.len() > 64 * 1024 {
                                    return;
                                }
                            }
                            Err(_) => return,
                        }
                    };
                    let head_str = String::from_utf8_lossy(&accumulated[..header_end]).into_owned();
                    let mut lines = head_str.split("\r\n");
                    let request_line = lines.next().unwrap_or("");
                    let mut req_parts = request_line.split_whitespace();
                    let method = req_parts.next().unwrap_or("").to_string();
                    let full_path = req_parts.next().unwrap_or("").to_string();
                    let (path, query) = match full_path.find('?') {
                        Some(i) => (full_path[..i].to_string(), full_path[i + 1..].to_string()),
                        None => (full_path.clone(), String::new()),
                    };
                    let mut headers: Vec<(String, String)> = Vec::new();
                    let mut content_length: usize = 0;
                    for line in lines {
                        if line.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            let k = k.trim().to_string();
                            let v = v.trim().to_string();
                            if k.eq_ignore_ascii_case("content-length") {
                                content_length = v.parse().unwrap_or(0);
                            }
                            headers.push((k, v));
                        }
                    }
                    // Now read the body.
                    let already_have = accumulated.len() - (header_end + 4);
                    let mut body = accumulated.split_off(header_end + 4);
                    while body.len() < content_length {
                        let need = content_length - body.len();
                        match stream.read(&mut tmp).await {
                            Ok(0) => break,
                            Ok(n) => body.extend_from_slice(&tmp[..n.min(need)]),
                            Err(_) => break,
                        }
                    }
                    reqs.lock().await.push(RecordedRequest {
                        method: method.clone(),
                        path: path.clone(),
                        query: query.clone(),
                        headers: headers.clone(),
                        body: body.clone(),
                    });
                    // Response — just an echo JSON for the default case.
                    let reason = match default_status {
                        200 => "OK",
                        201 => "Created",
                        204 => "No Content",
                        301 => "Moved Permanently",
                        302 => "Found",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        502 => "Bad Gateway",
                        _ => "Status",
                    };
                    let status_line = format!("HTTP/1.1 {} {}\r\n", default_status, reason);
                    let headers_out = format!(
                        "Content-Type: {ct}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n",
                        ct = default_ct,
                        len = default_body.len()
                    );
                    let _ = stream.write_all(status_line.as_bytes()).await;
                    let _ = stream.write_all(headers_out.as_bytes()).await;
                    let _ = stream.write_all(&default_body).await;
                });
            }
        });
        Self {
            addr,
            requests,
            handle,
        }
    }

    /// The `host:port` the backend listens on.
    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// Every request the backend has received so far.
    pub async fn seen(&self) -> Vec<RecordedRequest> {
        self.requests.lock().await.clone()
    }
}

/// A backend that **keeps its connections alive** and counts them.
///
/// [`InspectingBackend`] answers with `Connection: close`, so every
/// request gets a fresh connection — which hides whether the gateway
/// **reuses** its upstream connection. This one serves request after
/// request on the same connection and counts the connections it
/// accepted, so a test can tell "the second request rode the pooled
/// connection" from "the second request opened a new one".
///
/// It answers bodiless requests only, with a fixed JSON body — the
/// point is the connection, not the body.
pub struct KeepAliveBackend {
    addr: String,
    connections: Arc<AtomicUsize>,
    requests: Arc<tokio::sync::Mutex<Vec<RecordedRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl KeepAliveBackend {
    /// Start a backend that answers `200 OK` with `{}` and keeps the
    /// connection open for the next request.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let conns = connections.clone();
        let reqs = requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(s) => s,
                    Err(_) => return,
                };
                conns.fetch_add(1, Ordering::SeqCst);
                let reqs = reqs.clone();
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut tmp = [0u8; 1024];
                    loop {
                        // The head may already be complete — the
                        // previous read may have carried the next
                        // request's head along with it.
                        let head_end = loop {
                            if let Some(pos) = find_double_crlf(&buf) {
                                break pos;
                            }
                            match stream.read(&mut tmp).await {
                                Ok(0) => return,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                Err(_) => return,
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                        let mut lines = head.split("\r\n");
                        let request_line = lines.next().unwrap_or("");
                        let mut parts = request_line.split_whitespace();
                        let method = parts.next().unwrap_or("").to_string();
                        let full_path = parts.next().unwrap_or("").to_string();
                        let (path, query) = match full_path.find('?') {
                            Some(i) => (full_path[..i].to_string(), full_path[i + 1..].to_string()),
                            None => (full_path.clone(), String::new()),
                        };
                        let mut headers: Vec<(String, String)> = Vec::new();
                        for line in lines {
                            if line.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                headers.push((k.trim().to_string(), v.trim().to_string()));
                            }
                        }
                        // Drop the head; whatever follows belongs to
                        // the next request.
                        buf.drain(..head_end + 4);
                        reqs.lock().await.push(RecordedRequest {
                            method,
                            path,
                            query,
                            headers,
                            body: Vec::new(),
                        });
                        let body = b"{}";
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                            body.len()
                        );
                        if stream.write_all(head.as_bytes()).await.is_err()
                            || stream.write_all(body).await.is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        Self {
            addr,
            connections,
            requests,
            handle,
        }
    }

    /// The `host:port` the backend listens on.
    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// How many connections the backend has accepted so far.
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Every request the backend has received so far.
    pub async fn seen(&self) -> Vec<RecordedRequest> {
        self.requests.lock().await.clone()
    }
}

/// The offset of the end of the request head in `buf`.
pub fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

impl Drop for InspectingBackend {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl Drop for KeepAliveBackend {
    fn drop(&mut self) {
        self.handle.abort();
    }
}
