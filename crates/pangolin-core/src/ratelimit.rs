//! Per-site rate limiting and IP rules (issue #117).
//!
//! Every site may carry its own policy: a request-count limit per
//! client IP per counting window, a distinct-page limit per client IP
//! per counting window, and a set of IP rules (allow / block) that
//! apply globally or to that site alone.
//!
//! Both dimensions count **content** requests: a static asset is
//! counted by neither of them (see [`crate::static_asset`]).
//!
//! The module has **no pingora dependency** so it can be unit-tested
//! on its own; the proxy hot path lives in `ngx`.
//!
//! ## Layout
//!
//! * [`RateLimitPolicy`] — the persisted, per-site configuration.
//! * [`IpRules`] / [`SiteLimitConfig`] — the IP rules and the
//!   effective configuration for one site.
//! * [`RateLimiter`] — the owner of the in-memory runtime state
//!   (rings, penalty box, counters) plus the snapshot publisher.
//! * [`ClientGeo`] — the client's geo, borrowed from the values the
//!   gateway already resolved for the `P-Client-Country` /
//!   `P-Client-Region` headers.
//!
//! ## Runtime state
//!
//! Three fixed-size, direct-mapped tables per site:
//!
//! | Table        | Entries                | Holds                                  |
//! | ------------ | ---------------------- | -------------------------------------- |
//! | request ring | `ip_capacity`          | per-IP request counter for the window   |
//! | page ring    | `ip_capacity`          | per-IP distinct-page sketch            |
//! | penalty box  | `throttle_capacity`    | throttled client IPs and their expiry  |
//!
//! A slot is owned by at most one client IP at a time. A slot written
//! in an older counting window ("epoch") is free for reuse. A slot
//! held by a *different* client in the current epoch is never
//! evicted — the newcomer is left untracked and therefore unlimited
//! (fail open).
//!
//! Beside those three tables every site keeps the **clients it
//! rejected** — at most 1024 addresses, with their counters and the
//! evidence the operator sees on the rate-limit page. The list is a
//! live view, not an audit log: an entry that has not been refreshed
//! for ten minutes is dropped by the publisher thread.
//!
//! The state is split by **access pattern** (issue #330): the three
//! tables sit behind the site's hot lock, the list of rejected
//! clients behind a cold one, and the counters are atomics outside
//! every lock. A request that never reaches the tables — a
//! whitelisted client, a verified bot, a site whose limits are off —
//! takes no lock at all, and the publisher thread never takes the hot
//! one.
//!
//! The counters are **not persisted**: they live in this process only
//! and reset on restart. The configuration lives in SQLite and
//! survives restarts.
//!
//! See `docs/design/rate-limit.md`.

use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, RwLock};
use serde::Serialize;

use bytes::{Bytes, BytesMut};

/// Number of registers in the per-client distinct-page sketch.
///
/// 64 registers ≈ 13 % relative error at large cardinalities. The
/// sketch is backed by an exact prefix (see [`PageSketch`]) so small
/// cardinalities — the common case for a per-site page limit — are
/// counted exactly.
const HLL_REGISTERS: usize = 64;

/// Number of distinct page hashes kept exactly before the sketch
/// falls back to the HyperLogLog estimate.
///
/// Eight entries is 64 bytes per slot and makes every page limit of
/// 8 or less exact. Beyond that the estimate carries its ~13 % error,
/// which is why the limits are documented as advisory at large
/// cardinalities.
const EXACT_PREFIX: usize = 8;

/// Upper bound on the number of rejected clients the published
/// snapshot carries. The list is sorted by "last seen", so the most
/// recent rejections always survive the cut.
const MAX_BLOCKED_CLIENTS: usize = 200;

/// Upper bound on the number of distinct client IPs the "blocked
/// clients" list remembers per site.
///
/// The list is a live view of what the limiter rejected, not an
/// audit log — once the cap is reached the *new* addresses are not
/// remembered (the ones already listed keep their counters).
const MAX_BLOCKED_IPS: usize = 1024;

/// How long a rejected client is remembered per site.
///
/// The list is a live view of the rejections, not an audit log: an
/// entry that has not been refreshed for this long is dropped, so a
/// site that was attacked once does not stay saturated for the life
/// of the process.
///
/// The window matches the default `throttle_secs` of 600 seconds, so
/// the operator's list reads as "the rejections of the last ten
/// minutes". It is deliberately **not** derived from the site's own
/// `throttle_secs`: a site configured with a longer penalty window
/// would then remember a client for that whole window, and a site
/// configured with `throttle_secs = 0` would remember nothing at all
/// (issue #329).
const BLOCKED_IP_TTL: Duration = Duration::from_secs(600);

/// Upper bound on the length of a recorded user agent, in bytes.
///
/// The header is client-controlled and the limiter remembers up to
/// [`MAX_BLOCKED_IPS`] clients per site, so an unbounded copy of it
/// would have no upper memory bound. 512 bytes covers every real
/// user agent.
const MAX_USER_AGENT_BYTES: usize = 512;

/// How many identical rejection events are logged per client IP:
/// the first one, then every 1000th.
const LOG_EVERY: u64 = 1000;

/// The scope of an IP rule that applies to every site.
pub const GLOBAL_SCOPE: &str = "global";

/// Interval between two published snapshots.
const PUBLISH_TICK: Duration = Duration::from_secs(1);

// ─────────────────────────────────────────────────────────────────
//  Client geo
// ─────────────────────────────────────────────────────────────────

/// The geo of a client, as reported by the provider's first-level
/// headers.
///
/// A borrowed, `Copy` view of the values the gateway has already
/// resolved for the `P-Client-Country` / `P-Client-Region` headers
/// (see [`crate::pgl`]), so the hot path hands them to the limiter
/// without a second header read and without allocating.
///
/// Both fields are `None` when the provider reported nothing — in
/// `direct` mode they are *always* `None`, because there a
/// `CF-IPCountry` header could only have been sent by the client.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientGeo<'a> {
    /// The country code, e.g. `JP`.
    pub country: Option<&'a str>,
    /// The region code, e.g. `13`.
    pub region: Option<&'a str>,
}

// ─────────────────────────────────────────────────────────────────
//  Configuration
// ─────────────────────────────────────────────────────────────────

/// The per-site rate-limit policy. Persisted in `site_rate_limits`.
///
/// A limit of `0` disables that dimension; `enabled = false` disables
/// the limits entirely (the IP rules still apply).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RateLimitPolicy {
    /// Master switch for the limits of this site.
    pub enabled: bool,
    /// Requests per client IP per counting window. `0` disables the
    /// request dimension.
    pub req_limit: u32,
    /// Length of the request counting window, in seconds.
    pub req_window_secs: u64,
    /// Distinct pages (path + query) per client IP per counting
    /// window. `0` disables the page dimension.
    pub page_limit: u32,
    /// Length of the page counting window, in seconds.
    pub page_window_secs: u64,
    /// Number of client-IP slots in each per-site ring.
    pub ip_capacity: u32,
    /// Number of client-IP slots in the penalty box.
    pub throttle_capacity: u32,
    /// How long a throttled client stays in the penalty box.
    pub throttle_secs: u64,
    /// Raw HTML served as the body of this site's `429` responses.
    ///
    /// `None` (or an empty body) → the built-in default page
    /// ([`default_429_page`]). The body is served **verbatim** — the
    /// operator owns it, exactly like the HTML of a custom error
    /// page on a plain reverse proxy.
    #[serde(default)]
    pub custom_429_body: Option<String>,
    /// Raw HTML served as the body of this site's `403` responses.
    ///
    /// Used for every `403` the gateway itself produces — the origin
    /// guard and the IP-blacklist rule. A `403` produced by the
    /// upstream backend is passed through unchanged.
    ///
    /// `None` (or an empty body) → the built-in default page
    /// ([`default_403_page`]).
    #[serde(default)]
    pub custom_403_body: Option<String>,
}

impl Default for RateLimitPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            req_limit: 0,
            req_window_secs: 60,
            page_limit: 0,
            page_window_secs: 3600,
            ip_capacity: 16_384,
            throttle_capacity: 65_536,
            throttle_secs: 600,
            custom_429_body: None,
            custom_403_body: None,
        }
    }
}

/// Upper bound of a custom error page (raw HTML), in bytes.
///
/// The same limit applies to the custom `429` and the custom `403`
/// pages — they are siblings, and a page bigger than this is almost
/// certainly a paste accident.
pub const MAX_CUSTOM_PAGE_BYTES: usize = 64 * 1024;

/// The default `429` page — a self-contained HTML document (no
/// external assets, no JavaScript) served when a site has no custom
/// body.
///
/// `retry_after` is the number of seconds the client should wait
/// before retrying; it is also sent in the `Retry-After` header.
///
/// The template is split in two around the number: the page is built
/// **once** per rejection, and the parts that never change are
/// constants (issue #338).
pub fn default_429_page(retry_after: u64) -> String {
    use std::fmt::Write;
    let mut page = String::with_capacity(
        DEFAULT_429_PREFIX.len() + decimal_digits(retry_after) + DEFAULT_429_SUFFIX.len(),
    );
    page.push_str(DEFAULT_429_PREFIX);
    let _ = write!(page, "{retry_after}");
    page.push_str(DEFAULT_429_SUFFIX);
    page
}

/// The default `429` page as bytes.
///
/// The one allocation the built-in page costs: the two constant parts
/// and the number are joined into a single buffer, and the buffer is
/// handed to the response as it is (issue #338).
pub fn default_429_page_bytes(retry_after: u64) -> Bytes {
    use std::fmt::Write;
    // The buffer is sized **exactly**: a buffer with room to spare
    // cannot be handed over as it is, and the copy that follows would
    // cost an allocation the page does not need.
    let mut page = BytesMut::with_capacity(
        DEFAULT_429_PREFIX.len() + decimal_digits(retry_after) + DEFAULT_429_SUFFIX.len(),
    );
    page.extend_from_slice(DEFAULT_429_PREFIX.as_bytes());
    let _ = write!(page, "{retry_after}");
    page.extend_from_slice(DEFAULT_429_SUFFIX.as_bytes());
    page.freeze()
}

/// The number of decimal digits of `value`.
///
/// The page's buffer is sized with it, so the number never makes the
/// buffer grow.
fn decimal_digits(value: u64) -> usize {
    value
        .checked_ilog10()
        .map_or(1, |exponent| exponent as usize + 1)
}

/// The part of the default `429` page before the retry delay.
const DEFAULT_429_PREFIX: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>429 Too Many Requests</title>
<style>
  :root { color-scheme: light dark; }
  body {
    margin: 0; min-height: 100vh; display: flex; align-items: center;
    justify-content: center; padding: 2rem;
    font-family: ui-sans-serif, system-ui, -apple-system, "Segoe UI",
                 Roboto, "Helvetica Neue", Arial, "PingFang SC",
                 "Hiragino Sans GB", "Microsoft YaHei", sans-serif;
    background: #f8fafc; color: #0f172a;
  }
  @media (prefers-color-scheme: dark) {
    body { background: #0f172a; color: #e2e8f0; }
    .card { background: #1e293b !important; border-color: #334155 !important; }
    .muted { color: #94a3b8; }
  }
  .card {
    max-width: 34rem; width: 100%; background: #fff; border: 1px solid #e2e8f0;
    border-radius: 1rem; padding: 2.5rem; box-shadow: 0 10px 30px rgba(15,23,42,.08);
  }
  .code { font-size: 3rem; font-weight: 700; letter-spacing: -.02em; margin: 0; }
  h1 { font-size: 1.25rem; margin: .5rem 0 1rem; }
  p { line-height: 1.6; margin: .75rem 0; }
  .muted { color: #64748b; font-size: .875rem; }
  strong { font-variant-numeric: tabular-nums; }
</style>
</head>
<body>
  <main class="card">
    <p class="code">429</p>
    <h1>Too Many Requests</h1>
    <p>Your client sent too many requests to this site in a short period of time,
       so the request was rejected before it reached the origin server.</p>
    <p class="muted">Please wait <strong>"#;

/// The part of the default `429` page after the retry delay.
const DEFAULT_429_SUFFIX: &str = r#"</strong> second(s) and try again.</p>
  </main>
</body>
</html>
"#;

/// The default `403` page — a self-contained HTML document (no
/// external assets, no JavaScript) served when a site has no custom
/// body.
///
/// The wording is deliberately generic: it must not tell the client
/// that the site sits behind a CDN or that its address was rejected,
/// because that leaks the deployment's topology to a scanner.
pub fn default_403_page() -> String {
    DEFAULT_403_PAGE.to_string()
}

/// The default `403` page as bytes.
///
/// The page is a constant: it is built at compile time and served
/// without an allocation (issue #338).
pub static DEFAULT_403_PAGE_BYTES: Bytes = Bytes::from_static(DEFAULT_403_PAGE.as_bytes());

/// The default `403` page.
const DEFAULT_403_PAGE: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>403 Forbidden</title>
<style>
  :root { color-scheme: light dark; }
  body {
    margin: 0; min-height: 100vh; display: flex; align-items: center;
    justify-content: center; padding: 2rem;
    font-family: ui-sans-serif, system-ui, -apple-system, "Segoe UI",
                 Roboto, "Helvetica Neue", Arial, "PingFang SC",
                 "Hiragino Sans GB", "Microsoft YaHei", sans-serif;
    background: #f8fafc; color: #0f172a;
  }
  @media (prefers-color-scheme: dark) {
    body { background: #0f172a; color: #e2e8f0; }
    .card { background: #1e293b !important; border-color: #334155 !important; }
    .muted { color: #94a3b8; }
  }
  .card {
    max-width: 34rem; width: 100%; background: #fff; border: 1px solid #e2e8f0;
    border-radius: 1rem; padding: 2.5rem; box-shadow: 0 10px 30px rgba(15,23,42,.08);
  }
  .code { font-size: 3rem; font-weight: 700; letter-spacing: -.02em; margin: 0; }
  h1 { font-size: 1.25rem; margin: .5rem 0 1rem; }
  p { line-height: 1.6; margin: .75rem 0; }
  .muted { color: #64748b; font-size: .875rem; }
</style>
</head>
<body>
  <main class="card">
    <p class="code">403</p>
    <h1>Forbidden</h1>
    <p>The request was rejected by this site's access policy.</p>
    <p class="muted">If you believe this is a mistake, please contact the site's owner.</p>
  </main>
</body>
</html>
"#;

/// Whether an IP rule lets traffic through or blocks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleKind {
    /// The client is exempt from every count and every limit.
    Whitelist,
    /// The client is rejected with 403.
    Blacklist,
}

impl RuleKind {
    /// The wire label used in the `ip_rules.kind` column.
    pub fn as_str(self) -> &'static str {
        match self {
            RuleKind::Whitelist => "whitelist",
            RuleKind::Blacklist => "blacklist",
        }
    }

    /// Parse the wire label. `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "whitelist" => Some(RuleKind::Whitelist),
            "blacklist" => Some(RuleKind::Blacklist),
            _ => None,
        }
    }
}

impl std::fmt::Display for RuleKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One row of the `ip_rules` table.
///
/// `scope` is either the literal `"global"` (applies to every site)
/// or a site name (applies to that site only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IpRule {
    /// Natural key `"<scope>|<kind>|<cidr>"`.
    pub id: String,
    pub scope: String,
    pub kind: RuleKind,
    /// The address or CIDR range, in its canonical text form.
    pub cidr: String,
    pub note: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// A set of IP addresses and CIDR ranges, all of the same kind.
///
/// The set is matched by longest prefix: a `/32` beats a `/8`. A bare
/// address counts as a `/32` (or `/128`).
///
/// The implementation is shared with the origin guard's allowlist —
/// see [`crate::cidr::CidrSet`].
pub use crate::cidr::CidrSet as IpRules;

/// The error pages of one site, built once with the routing revision.
///
/// The pages are **bytes**, not strings: a rejected request is served
/// the page as it is, and copying it per rejection was two copies of
/// up to 64 KiB (issue #338).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ErrorPages {
    /// The site's own `403` page.
    ///
    /// `None` when the site has none — the built-in default page
    /// answers then. An **empty** page is a page: the operator wrote
    /// it, and it is served verbatim.
    pub custom_403: Option<Bytes>,
    /// The site's own `429` page.
    ///
    /// `None` when the site has none, or when the body it has is
    /// blank: a blank body is not a page, and the built-in default
    /// answers then.
    pub custom_429: Option<Bytes>,
}

impl ErrorPages {
    /// The pages of a site, built from its policy.
    ///
    /// The **raw** policy keeps its own copy of the operator's HTML:
    /// the statistics report whether a site has a custom page, and
    /// that answer must not change when the page is pre-built
    /// (issue #338).
    pub fn build(policy: &RateLimitPolicy) -> Self {
        Self {
            custom_403: policy
                .custom_403_body
                .as_deref()
                .map(|body| Bytes::copy_from_slice(body.as_bytes())),
            custom_429: policy
                .custom_429_body
                .as_deref()
                .filter(|body| !body.trim().is_empty())
                .map(|body| Bytes::copy_from_slice(body.as_bytes())),
        }
    }
}

/// The effective rate-limit configuration of one site: its policy
/// plus the rules that apply to it.
///
/// The policy and the rules live in the same value so a request can
/// never see the limits of one revision and the rules of another —
/// the whole configuration is swapped under a single lock.
#[derive(Clone, Default)]
pub struct SiteLimitConfig {
    pub policy: RateLimitPolicy,
    /// The site's error pages, built with the configuration.
    ///
    /// The pages are pre-built: a rejected request is served the
    /// bytes as they are, without a copy per rejection (issue #338).
    pub pages: ErrorPages,
    /// Clients that are exempt from every count and every limit.
    pub whitelist: IpRules,
    /// Clients that are rejected with 403.
    pub blacklist: IpRules,
    /// Registry ids of the known bots that are **not** exempt on this
    /// site (issue #131).
    ///
    /// A verified bot whose id is in this set is counted against the
    /// site's limits and answered `429` when it is over them. Every
    /// other verified bot stays exempt. An empty set — the default —
    /// exempts every verified bot.
    ///
    /// Being counted means being counted like any other client, not
    /// like a bot: a static asset is counted for a listed bot
    /// neither, exactly as it is for anybody else.
    pub bot_limited: BTreeSet<String>,
    /// The runtime state of the site, filled by
    /// [`RateLimiter::reconfigure`].
    ///
    /// The configuration travels to the request path inside the
    /// routing revision, so carrying the handle with it saves the
    /// request a lookup in the limiter's registry — a hash of the
    /// site name, a read lock on the registry and a second reference
    /// count on the site name, per request.
    ///
    /// The slot is written once, before the revision that carries
    /// this configuration is published, so a request never sees it
    /// empty. A configuration that was never reconciled — one the
    /// limiter does not know — keeps the empty slot and falls back
    /// to the registry.
    runtime: Arc<OnceLock<Arc<SiteRuntime>>>,
}

impl std::fmt::Debug for SiteLimitConfig {
    /// The runtime state is not part of the dump: it is a lock, three
    /// rings and a hash map, and none of it describes the
    /// configuration the operator configured.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiteLimitConfig")
            .field("policy", &self.policy)
            .field("whitelist", &self.whitelist)
            .field("blacklist", &self.blacklist)
            .field("bot_limited", &self.bot_limited)
            .finish_non_exhaustive()
    }
}

impl SiteLimitConfig {
    /// The runtime state of the site, if the limiter has reconciled
    /// this configuration.
    ///
    /// `None` for a configuration the limiter never saw: the request
    /// path then falls back to the registry, and a site the registry
    /// does not know either is not counted at all.
    pub(crate) fn runtime(&self) -> Option<Arc<SiteRuntime>> {
        self.runtime.get().cloned()
    }

    /// Publish the runtime state of the site.
    ///
    /// The slot is written once. A configuration that is reconciled
    /// twice keeps the handle it had: the runtime state of a site
    /// outlives the configuration revisions that describe it.
    fn publish_runtime(&self, runtime: Arc<SiteRuntime>) {
        let _ = self.runtime.set(runtime);
    }

    /// Resolve the rule that applies to `ip`.
    ///
    /// The longest prefix wins. A whitelist match beats a blacklist
    /// match of the same prefix length — the tie-break errs towards
    /// letting traffic through.
    pub fn rule_match(&self, ip: IpAddr) -> Option<RuleKind> {
        let w = self.whitelist.longest_prefix(ip);
        let b = self.blacklist.longest_prefix(ip);
        match (w, b) {
            (None, None) => None,
            (Some(_), None) => Some(RuleKind::Whitelist),
            (None, Some(_)) => Some(RuleKind::Blacklist),
            (Some(lw), Some(lb)) => {
                if lb > lw {
                    Some(RuleKind::Blacklist)
                } else {
                    Some(RuleKind::Whitelist)
                }
            }
        }
    }
}

/// Build the effective configuration of every site.
///
/// `policies` holds the persisted policy of the sites that have one;
/// a site without a row gets the default (limits off) policy.
/// `rules` holds the global and site-scoped rules — the global ones
/// are merged into every site.
/// `bot_limits` holds the per-site list of known bots that are **not**
/// exempt on that site (issue #131); a site without an entry exempts
/// every verified bot.
pub fn build_limit_configs(
    site_names: &[String],
    policies: &HashMap<String, RateLimitPolicy>,
    rules: &[IpRule],
    bot_limits: &HashMap<String, BTreeSet<String>>,
) -> HashMap<String, Arc<SiteLimitConfig>> {
    let mut owned: HashMap<String, SiteLimitConfig> = site_names
        .iter()
        .map(|name| {
            let policy = policies.get(name).cloned().unwrap_or_default();
            let pages = ErrorPages::build(&policy);
            let bot_limited = bot_limits.get(name).cloned().unwrap_or_default();
            (
                name.clone(),
                SiteLimitConfig {
                    policy,
                    bot_limited,
                    pages,
                    ..Default::default()
                },
            )
        })
        .collect();

    for rule in rules {
        let Ok(ip) = normalize_cidr(&rule.cidr) else {
            // A malformed row is ignored — the admin form rejects
            // those, so this only happens if the row was hand-edited.
            log::warn!(
                "ratelimit: ignoring ip_rules row {:?} with malformed cidr {:?}",
                rule.id,
                rule.cidr
            );
            continue;
        };
        if rule.scope == GLOBAL_SCOPE {
            for cfg in owned.values_mut() {
                let target = match rule.kind {
                    RuleKind::Whitelist => &mut cfg.whitelist,
                    RuleKind::Blacklist => &mut cfg.blacklist,
                };
                let _ = target.insert(&ip);
            }
        } else if let Some(cfg) = owned.get_mut(&rule.scope) {
            let target = match rule.kind {
                RuleKind::Whitelist => &mut cfg.whitelist,
                RuleKind::Blacklist => &mut cfg.blacklist,
            };
            let _ = target.insert(&ip);
        }
    }

    owned
        .into_iter()
        .map(|(name, cfg)| (name, Arc::new(cfg)))
        .collect()
}

/// Normalise the text form of a rule (`1.2.3.4` or `10.0.0.0/8`) into
/// its canonical form — the form the `ip_rules.cidr` column stores.
///
/// This is the one place the canonicalisation lives: the admin UI
/// stores what it returns, and the rule loader parses it back.
pub fn normalize_cidr(cidr: &str) -> Result<String, String> {
    crate::cidr::normalize_cidr(cidr)
}

// ─────────────────────────────────────────────────────────────────
//  Distinct-page sketch
// ─────────────────────────────────────────────────────────────────

/// Per-client distinct-page sketch.
///
/// A 64-register HyperLogLog over the request target (path + query),
/// plus an exact prefix of the first [`EXACT_PREFIX`] distinct page
/// hashes. While the exact prefix is complete the count is *exact*;
/// once it overflows the HyperLogLog estimate takes over.
#[derive(Clone, Copy)]
struct PageSketch {
    registers: [u8; HLL_REGISTERS],
    exact: [u64; EXACT_PREFIX],
    exact_len: u8,
    overflowed: bool,
}

impl Default for PageSketch {
    fn default() -> Self {
        Self {
            registers: [0u8; HLL_REGISTERS],
            exact: [0u64; EXACT_PREFIX],
            exact_len: 0,
            overflowed: false,
        }
    }
}

impl PageSketch {
    /// Record one distinct page.
    fn insert(&mut self, hash: u64) {
        // The registers are always updated so the estimate covers
        // every page, including the ones in the exact prefix.
        let index = (hash >> 58) as usize;
        // The remaining 58 bits of the hash. The mask must cover
        // exactly bits 57..0 — a shorter mask would leave a gap
        // between the index bits and the suffix bits, and the rank
        // (the number of leading zeros of the suffix) would then be
        // biased upwards.
        let suffix = hash & 0x03FF_FFFF_FFFF_FFFF;
        let rank = ((suffix << 6).leading_zeros() + 1).min(64) as u8;
        if rank > self.registers[index] {
            self.registers[index] = rank;
        }

        if self.overflowed {
            return;
        }
        let n = self.exact_len as usize;
        if self.exact[..n].contains(&hash) {
            return;
        }
        if n < EXACT_PREFIX {
            self.exact[n] = hash;
            self.exact_len += 1;
        } else {
            self.overflowed = true;
        }
    }

    /// The current estimate of the number of distinct pages.
    fn estimate(&self) -> f64 {
        if !self.overflowed {
            return self.exact_len as f64;
        }
        let m = HLL_REGISTERS as f64;
        let mut sum = 0.0f64;
        let mut zeros = 0usize;
        for &r in &self.registers {
            if r == 0 {
                zeros += 1;
            }
            sum += 2f64.powi(-(r as i32));
        }
        // Classic HyperLogLog estimator.
        let alpha = 0.7213 / (1.0 + 1.079 / m);
        let estimate = alpha * m * m / sum;
        // Small-range correction: with any empty register left the
        // linear-counting estimator is far more accurate.
        if zeros > 0 && estimate <= 2.5 * m {
            return m * (m / zeros as f64).ln();
        }
        estimate
    }
}

// ─────────────────────────────────────────────────────────────────
//  Runtime state
// ─────────────────────────────────────────────────────────────────

/// One slot of the request ring.
#[derive(Clone, Default)]
struct ReqSlot {
    ip: Option<IpAddr>,
    /// The counting window this slot's counter belongs to.
    epoch: u32,
    count: u32,
    /// Sticky "over the limit" flag — cleared only when the window
    /// advances.
    over: bool,
    /// Number of rejections seen in this window (drives the log
    /// rate-limit and the "top over-limit" table).
    over_events: u32,
}

/// One slot of the page ring.
#[derive(Clone, Default)]
struct PageSlot {
    ip: Option<IpAddr>,
    epoch: u32,
    sketch: PageSketch,
    /// Sticky "over the limit" flag.
    over: bool,
    /// The page limit that was in force when `over` was set. A later
    /// (higher) limit clears the flag; a lower one keeps it.
    over_limit: u32,
}

/// One slot of the penalty box.
#[derive(Clone, Default)]
struct PenaltySlot {
    ip: Option<IpAddr>,
    expiry: Option<Instant>,
}

/// What a recorded rejection produced.
///
/// The two cases have to be told apart: a client the limiter
/// **remembers** has a counter of its own, and that counter is the
/// cadence of its log line, while a client the list is too full to
/// remember has no counter at all (issue #329). One counter cannot
/// carry both meanings — a "not remembered" that reads as the count
/// zero is logged on every single rejection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RejectionOutcome {
    /// The client is remembered; this is its new total — the log
    /// counter.
    Remembered { total: u64 },
    /// The list of blocked clients is full: the client was rejected
    /// but not remembered. The value is the number of rejections this
    /// site dropped so far — the summary's cadence counter.
    Dropped { dropped: u64 },
}

/// The counters of one site.
///
/// Every counter is an atomic: the request path updates them
/// **outside** every lock, and the publisher reads them without
/// taking the site's lock at all.
#[derive(Default)]
struct SiteCounters {
    /// Content requests counted since the process started. A static
    /// asset is counted by neither dimension, so it is not part of
    /// this figure.
    counted: AtomicU64,
    /// Requests that could not be tracked (the ring was full).
    untracked: AtomicU64,
    /// 429 responses sent.
    throttled: AtomicU64,
    /// 403 responses sent (blacklist).
    rule_blocks: AtomicU64,
    /// Requests exempted (whitelist or verified known bot).
    exempt: AtomicU64,
    /// Times the request dimension tripped.
    req_over_events: AtomicU64,
    /// Times the page dimension tripped.
    page_over_events: AtomicU64,
    /// The clients that currently hold a slot in the request ring.
    ///
    /// The counter replaces the full scan of the ring the snapshot
    /// used to walk: a client that takes over a slot adds one, and
    /// the epoch advance clears the counter. It is the same number
    /// the scan produced — the scan saw the slots of the current
    /// epoch, and so does the counter, which is cleared exactly when
    /// the epoch moves on.
    ///
    /// The two can differ for the few instructions in which the
    /// window is turned over: the counter and the epoch are two
    /// separate words, and a snapshot that reads between them sees
    /// the count of the window that just ended.
    tracked: AtomicUsize,
    /// How many rejections this site dropped because the list of
    /// blocked clients was full (issue #329).
    ///
    /// It is the cadence counter of the site-level summary line, and
    /// it counts the **current saturation episode** — the rejections
    /// dropped since the list last had room again. A counter that
    /// ran for the life of the process would leave the operator
    /// without a line for the whole of a second episode: its first
    /// drop would carry a lifetime count of, say, 1001, and the
    /// summary's cadence would not fire until 2000.
    blocked_overflow: AtomicU64,
}

/// The mutable part of a site's runtime state — the hot path.
///
/// It holds the two rings and the penalty box, and it is behind its
/// own lock: the traffic of a site contends for exactly this lock.
/// The blocked-clients list and the counters live outside it, so a
/// rejection never holds it while it writes the list, and the
/// publisher thread never takes it at all.
struct LimiterState {
    req_epoch: u32,
    req_epoch_start: Instant,
    page_epoch: u32,
    page_epoch_start: Instant,
    req_ring: Vec<ReqSlot>,
    page_ring: Vec<PageSlot>,
    penalty: Vec<PenaltySlot>,
}

/// The runtime state of one site.
///
/// The state is split by **access pattern**:
///
/// * `limiter` — the hot path: the request ring, the page ring and
///   the penalty box. A counted request takes this lock once.
/// * `blocked` — the cold path: the clients the site rejected. Only
///   a rejection and the publisher thread take it, so a rejection
///   never waits for the traffic of the site.
/// * `counters` — outside every lock.
pub(crate) struct SiteRuntime {
    /// The hot path.
    limiter: Mutex<LimiterState>,
    /// The cold path: the client IPs this site rejected, with their
    /// counters. Backs the dashboard's live "blocked clients" list
    /// and the log rate-limit.
    blocked: Mutex<HashMap<IpAddr, BlockedIpStat>>,
    /// The counters, outside every lock.
    counters: SiteCounters,
    /// How many times the hot lock was taken.
    ///
    /// A test hook: it pins that the exempt paths take no lock at
    /// all, that a rejected request takes it once, and that the
    /// publisher thread never takes it (issue #330).
    #[cfg(test)]
    hot_lock_acquisitions: AtomicUsize,
}

/// The rejection counters of one client IP.
///
/// The `total` is the log counter: the first rejection of a client is
/// logged, then every [`LOG_EVERY`]-th one, so an attack cannot flood
/// the log.
#[derive(Clone, Debug)]
struct BlockedIpStat {
    /// 403 answers — a blacklist rule matched the client.
    rule_blocks: u64,
    /// 429 answers — the client was over one of the site's limits.
    throttled: u64,
    /// The total number of rejections (the log counter).
    total: u64,
    /// When the client was first rejected on this site.
    first_seen: Instant,
    /// Wall clock of that first rejection (for the operator).
    first_seen_at: chrono::DateTime<chrono::Utc>,
    /// The country of the first rejection that carried one.
    ///
    /// An `Arc<str>`: the snapshot copies the list of blocked
    /// clients under the site's lock, and a plain `String` would
    /// make that copy copy every user agent (issue #330).
    country: Option<Arc<str>>,
    /// The region of the first rejection that carried one.
    region: Option<Arc<str>>,
    /// The registry id of the verified known bot the client was
    /// identified as — `None` for every client that is not one.
    ///
    /// The **most recent** observation wins (issue #134): a rejection
    /// that names a bot replaces the name, a rejection that names none
    /// leaves the recorded name alone — an unidentified request never
    /// clears a known identity.
    bot_name: Option<Arc<str>>,
    /// When the bot name above was observed.
    bot_name_at: Option<Instant>,
    /// What the IP reputation library said about this client
    /// (issue #141).
    ///
    /// `None` for a client the library was never asked about — a
    /// verified known bot, a request without an authoritative client
    /// IP, or a gateway without the reputation check.
    ///
    /// The **most recent** observation wins, like the bot name: a
    /// later verdict replaces an earlier one, and a request that
    /// produced no verdict leaves the recorded one alone.
    badbot: Option<crate::reputation::BadbotVerdict>,
    /// When the verdict above was observed.
    badbot_at: Option<Instant>,
    /// The `User-Agent` the client sent on the most recent rejection
    /// that carried one — `None` for every client that never sent
    /// one.
    ///
    /// The **most recent** observation wins (issue #149): a rejection
    /// that carried a user agent replaces it, a rejection that
    /// carried none leaves it alone — an unidentified request never
    /// clears what was seen before.
    user_agent: Option<Arc<str>>,
    /// When the user agent above was observed.
    user_agent_at: Option<Instant>,
    /// When the client was last rejected.
    last_seen: Instant,
}

impl LimiterState {
    fn new(policy: &RateLimitPolicy) -> Self {
        let mut st = Self {
            req_epoch: 0,
            req_epoch_start: Instant::now(),
            page_epoch: 0,
            page_epoch_start: Instant::now(),
            req_ring: Vec::new(),
            page_ring: Vec::new(),
            penalty: Vec::new(),
        };
        st.allocate(policy);
        st
    }

    /// (Re)allocate the rings for the given policy.
    ///
    /// The rings are only allocated for a policy that is enabled — a
    /// site without limits must not cost any memory.
    fn allocate(&mut self, policy: &RateLimitPolicy) {
        if !policy.enabled {
            self.req_ring = Vec::new();
            self.page_ring = Vec::new();
            self.penalty = Vec::new();
            return;
        }
        let ip_cap = ring_len(policy.ip_capacity);
        let throttle_cap = ring_len(policy.throttle_capacity);
        if self.req_ring.len() != ip_cap {
            self.req_ring = vec![ReqSlot::default(); ip_cap];
        }
        if self.page_ring.len() != ip_cap {
            self.page_ring = vec![PageSlot::default(); ip_cap];
        }
        if self.penalty.len() != throttle_cap {
            self.penalty = vec![PenaltySlot::default(); throttle_cap];
        }
    }

    /// Release every slot by moving to a fresh epoch.
    fn bump_epochs(&mut self) {
        let now = Instant::now();
        self.req_epoch = self.req_epoch.wrapping_add(1);
        self.req_epoch_start = now;
        self.page_epoch = self.page_epoch.wrapping_add(1);
        self.page_epoch_start = now;
    }

    /// Forget every throttled client.
    fn clear_penalty(&mut self) {
        for slot in self.penalty.iter_mut() {
            slot.ip = None;
            slot.expiry = None;
        }
    }

    /// Advance the request epoch if its window elapsed.
    ///
    /// Reports whether the epoch moved on: the caller clears the
    /// "tracked clients" counter when it did, because every slot of
    /// the request ring is free again.
    fn advance_req_epoch(&mut self, now: Instant, window_secs: u64) -> bool {
        let before = self.req_epoch;
        advance_epoch(
            &mut self.req_epoch,
            &mut self.req_epoch_start,
            window_secs,
            now,
        );
        self.req_epoch != before
    }

    /// Advance the page epoch if its window elapsed.
    fn advance_page_epoch(&mut self, now: Instant, window_secs: u64) {
        advance_epoch(
            &mut self.page_epoch,
            &mut self.page_epoch_start,
            window_secs,
            now,
        );
    }

    /// The remaining seconds of the current request window.
    fn req_window_remaining(&self, now: Instant, window_secs: u64) -> u64 {
        window_remaining(window_secs, self.req_epoch_start, now)
    }

    /// The remaining seconds of the current page window.
    fn page_window_remaining(&self, now: Instant, window_secs: u64) -> u64 {
        window_remaining(window_secs, self.page_epoch_start, now)
    }

    /// The slot index a client IP maps to.
    fn slot_index(len: usize, ip: &IpAddr) -> Option<usize> {
        if len == 0 {
            return None;
        }
        Some(hash_ip(ip) as usize & (len - 1))
    }

    /// Whether the client is currently in the penalty box, and for
    /// how much longer.
    fn penalty_remaining(&self, ip: IpAddr, now: Instant) -> Option<Duration> {
        let idx = Self::slot_index(self.penalty.len(), &ip)?;
        let slot = &self.penalty[idx];
        if slot.ip != Some(ip) {
            return None;
        }
        let expiry = slot.expiry?;
        if expiry > now {
            Some(expiry - now)
        } else {
            None
        }
    }

    /// Put a client into the penalty box.
    ///
    /// Best effort: when the slot is held by another client whose
    /// penalty is still live, the entry is dropped (the client is
    /// still rejected, it is just not remembered).
    fn insert_penalty(&mut self, ip: IpAddr, now: Instant, ttl_secs: u64) {
        if ttl_secs == 0 {
            return;
        }
        let Some(idx) = Self::slot_index(self.penalty.len(), &ip) else {
            return;
        };
        let slot = &mut self.penalty[idx];
        let occupied = slot.ip.is_some()
            && slot.ip != Some(ip)
            && slot.expiry.map(|e| e > now).unwrap_or(false);
        if occupied {
            return;
        }
        slot.ip = Some(ip);
        slot.expiry = Some(now + Duration::from_secs(ttl_secs));
    }
}

impl SiteRuntime {
    /// Take the hot lock.
    ///
    /// The counter is a test hook: it pins that the exempt paths take
    /// no lock at all, that a rejected request takes it once, and that
    /// the publisher thread never takes it (issue #330).
    fn lock_limiter(&self) -> parking_lot::MutexGuard<'_, LimiterState> {
        #[cfg(test)]
        self.hot_lock_acquisitions.fetch_add(1, Ordering::Relaxed);
        self.limiter.lock()
    }

    /// How many times the hot lock was taken (test hook).
    #[cfg(test)]
    fn hot_lock_acquisitions(&self) -> usize {
        self.hot_lock_acquisitions.load(Ordering::Relaxed)
    }

    /// Build the runtime state of a site.
    fn new(policy: &RateLimitPolicy) -> Self {
        Self {
            limiter: Mutex::new(LimiterState::new(policy)),
            blocked: Mutex::new(HashMap::new()),
            counters: SiteCounters::default(),
            #[cfg(test)]
            hot_lock_acquisitions: AtomicUsize::new(0),
        }
    }

    /// Apply a new configuration.
    ///
    /// A configuration change releases the site's counting windows and
    /// its penalty box, so the new limits take effect on the very next
    /// request (an operator who raises a limit must not have to wait
    /// out the block window of the clients that tripped the old one).
    /// The lifetime counters — the requests counted, the rejections
    /// sent — describe the process, not the window, and keep
    /// counting.
    ///
    /// The site's **bot-limited list** is part of that configuration
    /// (issue #131): removing a bot from the list must not leave it in
    /// the penalty box, and re-adding it must not make it over the
    /// limit on the strength of counters it collected before it was
    /// listed.
    ///
    /// An *unchanged* configuration keeps the state — a reload
    /// triggered by an unrelated admin write must not hand every
    /// client a fresh window.
    fn apply_config(&self, old: &SiteLimitConfig, new: &SiteLimitConfig) {
        if old.policy == new.policy && old.bot_limited == new.bot_limited {
            return;
        }
        let structure_changed = new.policy.enabled != old.policy.enabled
            || new.policy.ip_capacity != old.policy.ip_capacity
            || new.policy.throttle_capacity != old.policy.throttle_capacity;

        let mut state = self.lock_limiter();
        if structure_changed {
            state.allocate(&new.policy);
        }
        // Any configuration change releases the current windows.
        state.bump_epochs();
        state.clear_penalty();
        // The clients the request ring tracked are gone with the
        // window they belonged to.
        self.counters.tracked.store(0, Ordering::Relaxed);
    }

    /// The evaluation of one request against this site's state.
    ///
    /// The order of the steps is the contract: the operator's rules
    /// come first, then the known-bot exemption, then the site's own
    /// switch. The first three steps touch **no lock at all** — a
    /// whitelisted client, a verified bot and a site whose limits are
    /// off never wait for the site's ring (issue #330).
    fn check(
        &self,
        site: &str,
        cfg: &SiteLimitConfig,
        ip: IpAddr,
        bot_name: Option<&str>,
        target: Option<&str>,
        geo: ClientGeo<'_>,
    ) -> LimitDecision {
        // 1. The operator's rules come first: an explicit block is
        //    stronger than the implicit crawler exemption.
        match cfg.rule_match(ip) {
            Some(RuleKind::Whitelist) => {
                self.counters.exempt.fetch_add(1, Ordering::Relaxed);
                return LimitDecision::Allow;
            }
            Some(RuleKind::Blacklist) => {
                self.counters.rule_blocks.fetch_add(1, Ordering::Relaxed);
                let outcome = self.record_rejection(ip, /* rule_block */ true, geo, bot_name);
                self.log_rejection(site, ip, outcome, "blacklist", "403", None);
                return LimitDecision::Blocked;
            }
            None => {}
        }

        // 2. A verified known bot is exempt from every limit — unless
        //    the site lists it as subject to the limits (issue #131).
        if let Some(name) = bot_name
            && !cfg.bot_limited.contains(name)
        {
            self.counters.exempt.fetch_add(1, Ordering::Relaxed);
            return LimitDecision::Allow;
        }

        // 3. Limits disabled for this site.
        if !cfg.policy.enabled {
            return LimitDecision::Allow;
        }

        let now = Instant::now();
        let policy = &cfg.policy;

        // 4. A client in the penalty box is rejected without being
        //    counted again.
        let mut state = self.lock_limiter();
        if let Some(remaining) = state.penalty_remaining(ip, now) {
            self.counters.throttled.fetch_add(1, Ordering::Relaxed);
            let retry_after = remaining.as_secs().max(1);
            drop(state);
            let outcome = self.record_rejection(ip, /* rule_block */ false, geo, bot_name);
            self.log_rejection(site, ip, outcome, "penalty", "429", Some(retry_after));
            return LimitDecision::Throttled { retry_after };
        }

        // 5. A static asset is not content: it is counted by neither
        //    dimension. The skip comes after the penalty box, so a
        //    client the limiter has already caught stays rejected even
        //    when it switches to images.
        if let Some(target) = target
            && crate::static_asset::is_static_asset_target(target)
        {
            return LimitDecision::Allow;
        }

        let mut req_over = false;
        let mut page_over = false;
        let mut counted = false;

        // 6. The request-count dimension.
        if policy.req_limit > 0 {
            if state.advance_req_epoch(now, policy.req_window_secs) {
                // The window advanced: every slot of the request ring
                // is free again, so no client holds one.
                self.counters.tracked.store(0, Ordering::Relaxed);
            }
            let outcome = state.count_request(ip, policy.req_limit);
            counted |= outcome.counted;
            if outcome.took_over {
                self.counters.tracked.fetch_add(1, Ordering::Relaxed);
            }
            if outcome.untracked {
                self.counters.untracked.fetch_add(1, Ordering::Relaxed);
            }
            if outcome.over {
                req_over = true;
                self.counters
                    .req_over_events
                    .fetch_add(1, Ordering::Relaxed);
            }
        }

        // 7. The distinct-page dimension.
        if policy.page_limit > 0 {
            state.advance_page_epoch(now, policy.page_window_secs);
            let outcome = state.count_page(ip, target, policy.page_limit);
            counted |= outcome.counted;
            if outcome.untracked {
                self.counters.untracked.fetch_add(1, Ordering::Relaxed);
            }
            if outcome.over {
                page_over = true;
                self.counters
                    .page_over_events
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        if counted {
            self.counters.counted.fetch_add(1, Ordering::Relaxed);
        }

        // 8. The verdict is the union of the two dimensions.
        if req_over || page_over {
            self.counters.throttled.fetch_add(1, Ordering::Relaxed);
            state.insert_penalty(ip, now, policy.throttle_secs);
            let mut retry_after = 1;
            if req_over {
                retry_after =
                    retry_after.max(state.req_window_remaining(now, policy.req_window_secs));
            }
            if page_over {
                retry_after =
                    retry_after.max(state.page_window_remaining(now, policy.page_window_secs));
            }
            // The hot lock is released before the rejection is
            // recorded: the blocked-clients list has its own lock, and
            // the traffic of the site must not queue behind it.
            drop(state);
            let outcome = self.record_rejection(ip, /* rule_block */ false, geo, bot_name);
            self.log_rejection(site, ip, outcome, "limit", "429", Some(retry_after));
            return LimitDecision::Throttled { retry_after };
        }

        LimitDecision::Allow
    }

    /// Record a rejection of `ip` and report what it produced.
    ///
    /// A client the list of blocked clients has room for is
    /// **remembered**: the row carries its counters and its evidence,
    /// and the outcome is its new total — the log counter. A client
    /// the list is too full to hold is rejected but **not** remembered
    /// (issue #329), and the outcome is the number of rejections this
    /// site has dropped so far — the summary's cadence counter.
    ///
    /// `rule_block` is `true` for a rule block (403) and `false` for a
    /// throttle (429).
    ///
    /// `geo` is the geo of the rejected client. The **first** value
    /// wins: a client that rotates through exit nodes keeps the geo
    /// of its first rejection, so the column does not jump around. A
    /// rejection that carries a geo fills an empty one — a client that
    /// was first rejected while the provider reported nothing gets
    /// its geo on a later rejection. The country and the region are
    /// one observation: a region is only filled in from a rejection
    /// of the *same* country, so the row never shows a country and a
    /// region that no request reported together.
    ///
    /// `bot_name` is the registry id of the request's bot — `Some`
    /// only for a **verified** known bot. Unlike the geo, the most
    /// recent observation wins: a rejection that names a bot replaces
    /// the recorded name, while a rejection that names none leaves it
    /// alone — an unidentified request never clears a known identity
    /// (issue #134).
    fn record_rejection(
        &self,
        ip: IpAddr,
        rule_block: bool,
        geo: ClientGeo<'_>,
        bot_name: Option<&str>,
    ) -> RejectionOutcome {
        let mut blocked = self.blocked.lock();
        if blocked.len() >= MAX_BLOCKED_IPS && !blocked.contains_key(&ip) {
            // The list is full — the client is still rejected, it is
            // just not remembered (issue #329). The drop is counted
            // so the site can say in one line how many rejections it
            // is no longer remembering.
            let dropped = self
                .counters
                .blocked_overflow
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            return RejectionOutcome::Dropped { dropped };
        }
        let now = Instant::now();
        // `or_insert_with`, not `or_insert`: the wall clock is only
        // read when the record is created.
        let stat = blocked.entry(ip).or_insert_with(|| BlockedIpStat {
            rule_blocks: 0,
            throttled: 0,
            total: 0,
            first_seen: now,
            first_seen_at: chrono::Utc::now(),
            country: None,
            region: None,
            bot_name: None,
            bot_name_at: None,
            badbot: None,
            badbot_at: None,
            user_agent: None,
            user_agent_at: None,
            last_seen: now,
        });
        if rule_block {
            stat.rule_blocks = stat.rule_blocks.saturating_add(1);
        } else {
            stat.throttled = stat.throttled.saturating_add(1);
        }
        stat.total = stat.total.saturating_add(1);
        stat.last_seen = now;
        // The country and the region are **one observation** of the
        // client. A later rejection may fill an empty field, but the
        // region is only taken from an observation of the *same*
        // country — otherwise the row would show a country and a
        // region that no request ever reported (a client that rotates
        // through exit nodes, first seen without a region and later
        // seen in another country).
        if stat.country.is_none() {
            stat.country = geo.country.map(Arc::from);
        }
        if stat.region.is_none()
            && (geo.country.is_none() || geo.country == stat.country.as_deref())
        {
            stat.region = geo.region.map(Arc::from);
        }
        // The bot name: the most recent observation that named a bot
        // wins. A rejection without a bot identity leaves the recorded
        // name alone.
        if let Some(name) = bot_name
            && !name.is_empty()
        {
            stat.bot_name = Some(Arc::from(name));
            stat.bot_name_at = Some(now);
        }
        RejectionOutcome::Remembered { total: stat.total }
    }

    /// Record the evidence of a rejection and report whether the
    /// rejection is due a line of its own.
    ///
    /// The evidence is the `User-Agent` the client sent (issue #149)
    /// and what the IP reputation library said about it (issue
    /// #141). Both are attached to the client's row, which the
    /// rate-limit tables show.
    ///
    /// A client the limiter never rejected has no row and is not
    /// remembered — the gateway only records the evidence of a
    /// request it has just rejected.
    ///
    /// The **most recent** observation that carried one wins: a
    /// request without a user agent leaves the recorded one alone,
    /// exactly like the bot name (issue #134).
    ///
    /// The return value is the log cadence: the client's own counter
    /// decides whether the rejection gets a line — the first one,
    /// then every [`LOG_EVERY`]-th one. A client the limiter does
    /// **not** remember — the list of blocked clients is full — has
    /// no counter of its own, so it gets no line (issue #329).
    ///
    /// The whole recording takes the cold lock **once**, so the
    /// rejected path does not walk the site's lock again for the
    /// user agent, again for the verdict and again for the cadence.
    fn record_rejection_details(
        &self,
        ip: IpAddr,
        user_agent: Option<&str>,
        verdict: Option<crate::reputation::BadbotVerdict>,
    ) -> bool {
        // The user agent is cut down and copied **before** the lock:
        // the truncation depends on the argument alone, and the copy
        // is an allocation — neither belongs in the critical section
        // (issue #330).
        let user_agent = user_agent
            .filter(|u| !u.is_empty())
            .map(|ua| Arc::from(truncate_user_agent(ua)));
        let mut blocked = self.blocked.lock();
        let Some(stat) = blocked.get_mut(&ip) else {
            return false;
        };
        if let Some(ua) = user_agent {
            stat.user_agent = Some(ua);
            stat.user_agent_at = Some(Instant::now());
        }
        if let Some(verdict) = verdict {
            stat.badbot = Some(verdict);
            stat.badbot_at = Some(Instant::now());
        }
        should_log(stat.total)
    }

    /// Log a rejection of a client.
    ///
    /// A client the limiter **remembers** gets a line of its own, on
    /// its own counter's cadence. A client the list of blocked
    /// clients is too full to hold gets no line — the site writes
    /// one summary line instead, on the dropped-rejection counter's
    /// cadence (issue #329).
    ///
    /// The two lines live here, not at the call sites, so that a
    /// rejection path added later cannot drift from the others.
    fn log_rejection(
        &self,
        site: &str,
        ip: IpAddr,
        outcome: RejectionOutcome,
        reason: &str,
        action: &str,
        retry_after: Option<u64>,
    ) {
        match outcome {
            RejectionOutcome::Remembered { total } if should_log(total) => {
                if let Some(retry_after) = retry_after {
                    log::warn!(
                        "ratelimit: site={} ip={} reason={} action={} retry_after={}",
                        site,
                        ip,
                        reason,
                        action,
                        retry_after
                    );
                } else {
                    log::warn!(
                        "ratelimit: site={} ip={} reason={} action={}",
                        site,
                        ip,
                        reason,
                        action
                    );
                }
            }
            RejectionOutcome::Dropped { dropped } if should_log(dropped) => {
                log::warn!(
                    "ratelimit: site={} blocked_clients_full entries={} dropped_rejections={}",
                    site,
                    MAX_BLOCKED_IPS,
                    dropped
                );
            }
            _ => {}
        }
    }

    /// Drop the clients that have not been rejected for a while.
    ///
    /// The list of blocked clients is a live view of the rejections,
    /// not an audit log: an entry that has not been refreshed for
    /// [`BLOCKED_IP_TTL`] is forgotten, so a site that was attacked
    /// once does not stay saturated — and its log flood with it — for
    /// the life of the process (issue #329).
    ///
    /// A list that has room again starts a new saturation episode,
    /// so the drop counter restarts with it — see
    /// [`SiteCounters::blocked_overflow`].
    ///
    /// `now` is a parameter so the test can move the clock forward
    /// instead of waiting for it.
    fn sweep_expired_blocked_ips(&self, now: Instant) {
        let mut blocked = self.blocked.lock();
        blocked.retain(|_, stat| {
            // `saturating_duration_since`, not `duration_since`: a
            // request thread can record a rejection between the
            // clock reading and this lock, so `last_seen` may be
            // *after* `now`.
            now.saturating_duration_since(stat.last_seen) < BLOCKED_IP_TTL
        });
        if blocked.len() < MAX_BLOCKED_IPS {
            // The list has room again: the next client is
            // remembered, and the next episode's drops start their
            // count from one.
            self.counters.blocked_overflow.store(0, Ordering::Relaxed);
        }
    }

    /// A shallow copy of the clients this site rejected.
    ///
    /// The copy is taken under the cold lock and the formatting of the
    /// rows happens outside it: the four string fields of a row are
    /// `Arc<str>`, so the copy is a refcount bump and not a copy of
    /// the user agent (issue #330).
    fn blocked_snapshot(&self) -> Vec<(IpAddr, BlockedIpStat)> {
        let blocked = self.blocked.lock();
        blocked
            .iter()
            .map(|(ip, stat)| (*ip, stat.clone()))
            .collect()
    }
}

/// Round a capacity up to a power of two (at least 1) so the slot
/// index can be computed with a mask.
fn ring_len(capacity: u32) -> usize {
    let c = capacity.max(1) as usize;
    c.next_power_of_two()
}

/// Advance an epoch when its window elapsed.
///
/// O(1): the number of elapsed windows is computed, not simulated.
fn advance_epoch(epoch: &mut u32, start: &mut Instant, window_secs: u64, now: Instant) {
    if window_secs == 0 {
        return;
    }
    let elapsed = now.saturating_duration_since(*start).as_secs();
    if elapsed < window_secs {
        return;
    }
    let windows = elapsed / window_secs;
    *epoch = epoch.wrapping_add(windows as u32);
    *start += Duration::from_secs(windows.saturating_mul(window_secs));
}

/// The number of seconds left in the current window, clamped to
/// `1..=window_secs`.
fn window_remaining(window_secs: u64, epoch_start: Instant, now: Instant) -> u64 {
    if window_secs == 0 {
        return 1;
    }
    let elapsed = now.saturating_duration_since(epoch_start).as_secs();
    window_secs.saturating_sub(elapsed).clamp(1, window_secs)
}

/// Whether this occurrence of an event should be logged: the first
/// one, then every [`LOG_EVERY`]-th.
///
/// A count of **zero** is never logged. Zero is a multiple of every
/// number, so a counter that never moved would otherwise pass the
/// "every LOG_EVERY-th" test and produce a line per event — the
/// flood the counter exists to stop (issue #330).
fn should_log(count: u64) -> bool {
    count != 0 && (count == 1 || count.is_multiple_of(LOG_EVERY))
}

/// Cut a user agent down to at most [`MAX_USER_AGENT_BYTES`] bytes.
///
/// The cut happens at a character boundary — a byte offset in the
/// middle of a multi-byte character is not a `&str` — and the
/// ellipsis is part of the budget, so the result is at most 512 bytes
/// long. A user agent that already fits is kept unchanged.
fn truncate_user_agent(user_agent: &str) -> String {
    if user_agent.len() <= MAX_USER_AGENT_BYTES {
        return user_agent.to_string();
    }
    // "…" is three bytes — the budget it leaves is what the cut has
    // to fit in.
    let budget = MAX_USER_AGENT_BYTES - "…".len();
    let mut end = budget;
    while end > 0 && !user_agent.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + "…".len());
    out.push_str(&user_agent[..end]);
    out.push('…');
    out
}

/// splitmix64 finalizer — a strong avalanche mixer.
fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Hash a client IP onto a ring slot.
///
/// The address is mixed with a strong finaliser before the low bits
/// are taken: structured IPv4 addresses (the low bytes vary fastest)
/// would otherwise cluster in the slots the mask selects.
fn hash_ip(ip: &IpAddr) -> u64 {
    let (hi, lo) = match ip {
        IpAddr::V4(v4) => (
            0x0000_0000_0000_FFFFu64,
            u32::from_be_bytes(v4.octets()) as u64,
        ),
        IpAddr::V6(v6) => {
            let o = v6.octets();
            (
                u64::from_be_bytes([o[0], o[1], o[2], o[3], o[4], o[5], o[6], o[7]]),
                u64::from_be_bytes([o[8], o[9], o[10], o[11], o[12], o[13], o[14], o[15]]),
            )
        }
    };
    mix64(hi ^ mix64(lo))
}

/// Hash a request target (path + query) for the page sketch.
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    mix64(h)
}

// ─────────────────────────────────────────────────────────────────
//  Decisions and snapshots
// ─────────────────────────────────────────────────────────────────

/// The outcome of the rate-limit evaluation for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitDecision {
    /// The request may proceed.
    Allow,
    /// The client's IP matches a blacklist rule → 403.
    Blocked,
    /// The client exceeded one of the site's limits → 429.
    Throttled {
        /// Seconds the client should wait before retrying.
        retry_after: u64,
    },
}

impl LimitDecision {
    /// The HTTP status this decision maps to (`None` for `Allow`).
    pub fn status(&self) -> Option<u16> {
        match self {
            LimitDecision::Allow => None,
            LimitDecision::Blocked => Some(403),
            LimitDecision::Throttled { .. } => Some(429),
        }
    }

    /// The `Retry-After` value in seconds (`None` unless throttled).
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            LimitDecision::Throttled { retry_after } => Some(*retry_after),
            _ => None,
        }
    }
}

/// Per-site counters, published for the admin UI.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SiteLimitStat {
    pub site: String,
    pub enabled: bool,
    pub req_limit: u32,
    pub req_window_secs: u64,
    pub page_limit: u32,
    pub page_window_secs: u64,
    pub ip_capacity: u32,
    pub throttle_capacity: u32,
    pub throttle_secs: u64,
    /// Client IPs currently holding a slot in the request ring.
    pub tracked_clients: usize,
    /// Content requests counted since the process started. A static
    /// asset is counted by neither dimension, so it is not part of
    /// this figure.
    pub counted: u64,
    /// Requests that could not be tracked (the ring was full).
    pub untracked: u64,
    /// Times the request dimension tripped.
    pub req_over_events: u64,
    /// Times the page dimension tripped.
    pub page_over_events: u64,
    /// 429 responses sent.
    pub throttled: u64,
    /// 403 responses sent (blacklist).
    pub rule_blocks: u64,
    /// Requests exempted (whitelist or verified known bot).
    pub exempt: u64,
    /// True when the site serves its own 429 page instead of the
    /// built-in default one.
    pub custom_429: bool,
}

/// One entry of the "top over-limit clients" table.
#[derive(Debug, Clone, Serialize)]
pub struct OverLimitClient {
    pub site: String,
    pub ip: String,
    /// The country code of the first rejection that carried one.
    pub country: Option<String>,
    /// The region code of the first rejection that carried one.
    pub region: Option<String>,
    /// The registry id of the verified known bot the client was
    /// identified as — `None` for a client that is not one (issue
    /// #134).
    pub bot_name: Option<String>,
    /// What the IP reputation library said about the client (issue
    /// #141) — `None` when the library was never asked about it.
    pub badbot: Option<crate::reputation::BadbotVerdict>,
    /// The `User-Agent` the client sent on the most recent rejection
    /// that carried one (issue #149) — `None` when it never sent one.
    pub user_agent: Option<String>,
    /// 403 answers — a blacklist rule matched the client.
    pub rule_blocks: u64,
    /// 429 answers — the client was over one of the site's limits.
    pub throttled: u64,
    /// Seconds since the client was first rejected on this site.
    pub first_seen_secs: u64,
    /// RFC3339 UTC timestamp of the first rejection on this site.
    pub first_seen_at: chrono::DateTime<chrono::Utc>,
}

/// A client IP the limiter rejected — the live "blocked clients"
/// list of the admin dashboard.
///
/// The counters are per IP across every site: an address that is
/// blocked on three sites shows one row with the summed counters and
/// the site that rejected it last.
#[derive(Debug, Clone, Serialize)]
pub struct BlockedClient {
    /// The client address.
    pub ip: String,
    /// The site that rejected the client last.
    pub site: String,
    /// The registry id of the verified known bot the client was
    /// identified as — `None` for a client that is not one.
    ///
    /// The address is merged across the sites, so this is the **most
    /// recent** observation that named a bot: a rejection without a
    /// bot identity never clears a name that was already recorded
    /// (issue #134).
    pub bot_name: Option<String>,
    /// What the IP reputation library said about the client (issue
    /// #141) — `None` when the library was never asked about it.
    ///
    /// The address is merged across the sites, so this is the **most
    /// recent** observation that carried a verdict.
    pub badbot: Option<crate::reputation::BadbotVerdict>,
    /// The `User-Agent` the client sent on the most recent rejection
    /// that carried one (issue #149) — `None` when it never sent one.
    ///
    /// The address is merged across the sites, so this is the **most
    /// recent** observation that carried one: a site that recorded no
    /// user agent never clears the one another site recorded.
    pub user_agent: Option<String>,
    /// 403 answers — a blacklist rule matched the client.
    pub rule_blocks: u64,
    /// 429 answers — the client was over one of the site's limits.
    pub throttled: u64,
    /// Seconds since the client was last rejected.
    pub last_seen_secs: u64,
}

/// The totals shown in the KPI row.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RateLimitTotals {
    /// Sites whose limits are enabled.
    pub enabled_sites: usize,
    pub counted: u64,
    pub untracked: u64,
    pub over_events: u64,
    pub throttled: u64,
    pub rule_blocks: u64,
    pub exempt: u64,
}

/// The published snapshot of the whole rate-limit subsystem.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RateLimitSnapshot {
    /// Seconds since the process started.
    pub uptime_secs: u64,
    pub totals: RateLimitTotals,
    pub sites: Vec<SiteLimitStat>,
    /// The 20 clients with the most over-limit rejections.
    pub top_over: Vec<OverLimitClient>,
    /// The clients the limiter rejected, most recent first. Backs
    /// the dashboard's live "blocked clients" list.
    pub blocked: Vec<BlockedClient>,
}

// ─────────────────────────────────────────────────────────────────
//  RateLimiter
// ─────────────────────────────────────────────────────────────────

/// Owner of the per-site runtime state.
///
/// The configuration (policy + rules) lives in
/// [`crate::index::Indexes::limits`] so it is swapped atomically with
/// the routing table; this struct owns the *counters*, which are
/// in-memory only and reset when the process restarts.
pub struct RateLimiter {
    sites: Arc<RwLock<HashMap<String, SiteEntry>>>,
    published: Arc<RwLock<Arc<RateLimitSnapshot>>>,
    shutdown: Arc<AtomicBool>,
    /// Sleep handle of the publisher thread — notified on shutdown so
    /// `Drop` does not have to wait for the tick to elapse.
    wake: Arc<(Mutex<()>, Condvar)>,
    started_at: Instant,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// One site's entry in the limiter's registry.
///
/// The entry carries the site's runtime state **and** the
/// configuration the state was reconciled with: the publisher reads
/// the policy from the configuration (it is immutable, so it needs no
/// lock) and the reconciliation compares the new configuration
/// against this one.
struct SiteEntry {
    /// The runtime state of the site.
    runtime: Arc<SiteRuntime>,
    /// The configuration this entry was reconciled with.
    config: Arc<SiteLimitConfig>,
}

impl RateLimiter {
    /// Build the limiter and start the snapshot publisher.
    ///
    /// The publisher is a plain OS thread (no tokio runtime needed),
    /// like the traffic aggregator.
    pub fn new() -> Arc<Self> {
        let published = Arc::new(RwLock::new(Arc::new(RateLimitSnapshot::default())));
        let shutdown = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(()), Condvar::new()));
        let started_at = Instant::now();

        let sites: Arc<RwLock<HashMap<String, SiteEntry>>> = Arc::new(RwLock::new(HashMap::new()));
        let sites_t = Arc::clone(&sites);
        let published_t = Arc::clone(&published);
        let shutdown_t = Arc::clone(&shutdown);
        let wake_t = Arc::clone(&wake);
        let started_t = started_at;
        let thread = std::thread::Builder::new()
            .name("pangolin-ratelimit".into())
            .spawn(move || {
                let (lock, cvar) = &*wake_t;
                loop {
                    if shutdown_t.load(Ordering::Relaxed) {
                        break;
                    }
                    // The list of blocked clients ages out here, on
                    // the publisher thread (issue #329): the sweep
                    // rides on the site lock the snapshot takes
                    // anyway, and a rejected request — the hottest
                    // path in the gateway — never pays for it.
                    let snap = build_snapshot(&sites_t, started_t, true);
                    *published_t.write() = Arc::new(snap);
                    // Sleep until the next tick — or until the
                    // shutdown wakes us, so `Drop` never waits for
                    // the tick to elapse.
                    //
                    // The flag is checked *while the lock is held*:
                    // the shutdown path takes the same lock before
                    // it notifies, so the notification cannot be lost
                    // between the check and the wait.
                    let mut guard = lock.lock();
                    if shutdown_t.load(Ordering::Relaxed) {
                        break;
                    }
                    cvar.wait_for(&mut guard, PUBLISH_TICK);
                    drop(guard);
                }
            })
            .ok();

        Arc::new(Self {
            sites,
            published,
            shutdown,
            wake,
            started_at,
            thread: Mutex::new(thread),
        })
    }

    /// Rebuild the runtime state for the given configurations.
    ///
    /// Called on every index reload. A site that disappeared loses its
    /// runtime state; a site whose policy or bot-limited list changed
    /// releases its counting windows and its penalty box, so the new
    /// limits take effect on the very next request.
    ///
    /// The runtime state of a site outlives the configuration
    /// revisions that describe it: the registry keeps it, and the
    /// configuration that goes out with the new routing revision
    /// carries a handle to it (see [`SiteLimitConfig::runtime`]).
    /// The handle is filled **before** the revision is published, so
    /// a request never sees an empty one.
    pub fn reconfigure(&self, configs: &HashMap<String, Arc<SiteLimitConfig>>) {
        let mut sites = self.sites.write();
        sites.retain(|name, entry| {
            let Some(cfg) = configs.get(name) else {
                // The site is gone: its runtime state goes with it.
                return false;
            };
            // `apply_config` owns the comparison: an unchanged
            // configuration keeps the state, and it decides that
            // before it takes the site's lock.
            entry.runtime.apply_config(&entry.config, cfg);
            true
        });

        for (name, cfg) in configs {
            let runtime = cfg
                .runtime()
                .or_else(|| sites.get(name).map(|entry| entry.runtime.clone()))
                .unwrap_or_else(|| Arc::new(SiteRuntime::new(&cfg.policy)));
            cfg.publish_runtime(runtime.clone());
            sites.insert(
                name.clone(),
                SiteEntry {
                    runtime,
                    config: cfg.clone(),
                },
            );
        }
    }

    /// The runtime state of a site.
    ///
    /// The configuration carries the handle, so the request path does
    /// not look the site up in the registry — the lookup is the
    /// fallback for a configuration the limiter never reconciled.
    fn runtime_for(&self, site: &str, cfg: Option<&SiteLimitConfig>) -> Option<Arc<SiteRuntime>> {
        if let Some(cfg) = cfg
            && let Some(runtime) = cfg.runtime()
        {
            return Some(runtime);
        }
        self.sites
            .read()
            .get(site)
            .map(|entry| entry.runtime.clone())
    }

    /// Evaluate the limits for one request.
    ///
    /// `ip` is the client IP the counters and the rules are keyed on.
    /// `bot_name` is the registry id of the request's bot — `Some`
    /// only for a **verified** known bot, because the caller reuses
    /// the verdict the gateway already computed for the `P-Known-Bot`
    /// header. A bot whose id is in the site's `bot_limited` list is
    /// not exempt: it is counted and limited like any other client —
    /// the static-asset exclusion applies to it as well, so a listed
    /// bot that only fetches images is not counted either.
    ///
    /// `target` is the request target (path + query). It gates both
    /// counting dimensions: a target that names a static asset is
    /// counted by neither of them — see
    /// [`crate::static_asset::is_static_asset_target`].
    ///
    /// `geo` is the client's geo, as reported by the provider. It is
    /// recorded when the client is rejected — it never influences the
    /// verdict.
    pub fn check(
        &self,
        site: &str,
        cfg: &SiteLimitConfig,
        ip: Option<IpAddr>,
        bot_name: Option<&str>,
        target: Option<&str>,
        geo: ClientGeo<'_>,
    ) -> LimitDecision {
        let Some(ip) = ip else {
            // No client IP at all: the request is neither counted nor
            // limited (it is still forwarded).
            return LimitDecision::Allow;
        };
        let Some(runtime) = self.runtime_for(site, Some(cfg)) else {
            // The site is not known to the limiter (should not happen
            // — every site in the index has an entry). Fail open.
            return match cfg.rule_match(ip) {
                Some(RuleKind::Blacklist) => LimitDecision::Blocked,
                _ => LimitDecision::Allow,
            };
        };
        runtime.check(site, cfg, ip, bot_name, target, geo)
    }

    /// Record the evidence of a rejection and report whether the
    /// rejection is due a line of its own.
    ///
    /// The evidence is the `User-Agent` the client sent (issue #149)
    /// and what the IP reputation library said about it (issue #141).
    /// Both are attached to the row of a client that was already
    /// rejected, so the operator can tell a scraper from a
    /// misconfigured crawler from a residential client without
    /// leaving the admin UI.
    ///
    /// The recording never changes the limiter's verdict — it only
    /// annotates the row of a client that was already rejected. A
    /// client the limiter never rejected is not recorded: there is
    /// no row to attach the evidence to.
    ///
    /// The return value is the log cadence: the client's own counter
    /// decides whether the rejection gets a line — the first one,
    /// then every [`LOG_EVERY`]-th one. A caller that writes its
    /// **own** rejection line — the escalation the reputation check
    /// produces (issue #141) — uses it, so its line follows the same
    /// cadence as the limiter's. A client the limiter does **not**
    /// remember — the list of blocked clients is full — has no
    /// counter of its own and is not logged: the limiter's own
    /// summary already says the list is full (issue #329). An unknown
    /// **site** fails open: the line is written.
    ///
    /// The whole recording takes the site's cold lock **once**, so
    /// the rejected path does not walk the lock again for the user
    /// agent, again for the verdict and again for the cadence.
    ///
    /// `cfg` is the site's configuration — the request path has it
    /// at hand, and it carries the handle to the site's runtime
    /// state. A caller that does not have it passes `None`: the
    /// limiter then finds the site in its registry.
    pub fn record_rejection_details(
        &self,
        site: &str,
        cfg: Option<&SiteLimitConfig>,
        ip: IpAddr,
        user_agent: Option<&str>,
        verdict: Option<crate::reputation::BadbotVerdict>,
    ) -> bool {
        let Some(runtime) = self.runtime_for(site, cfg) else {
            // An unknown **site** fails open: the line is written.
            return true;
        };
        runtime.record_rejection_details(ip, user_agent, verdict)
    }

    /// The latest published snapshot.
    pub fn snapshot(&self) -> Arc<RateLimitSnapshot> {
        self.published.read().clone()
    }

    /// Build a snapshot right now, bypassing the publisher.
    ///
    /// Used by the publisher thread itself and by tests that need a
    /// fresh reading.
    ///
    /// The list of blocked clients is **not** swept here: the sweep
    /// belongs to the publisher's tick, so that a reading never
    /// mutates the state it reads.
    pub fn snapshot_now(&self) -> Arc<RateLimitSnapshot> {
        Arc::new(build_snapshot(&self.sites, self.started_at, false))
    }

    /// Stop the publisher thread.
    ///
    /// Wakes the publisher so it does not sleep out the rest of its
    /// tick before it notices the flag. The lock is taken first — the
    /// publisher checks the flag while holding it, so the
    /// notification cannot be lost.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let _guard = self.wake.0.lock();
        self.wake.1.notify_all();
    }
}

impl Drop for RateLimiter {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        // Wake the publisher so the join does not wait for the tick.
        // The lock is taken first — see `shutdown`.
        {
            let _guard = self.wake.0.lock();
            self.wake.1.notify_all();
        }
        if let Some(handle) = self.thread.lock().take() {
            let _ = handle.join();
        }
    }
}

/// The merge state of one blocked client, across the sites.
///
/// The `Instant`s are the merge keys: `site_at` picks the site that
/// rejected the client last, `bot_at` picks the bot name of the most
/// recent observation that named one.
struct MergedBlocked {
    client: BlockedClient,
    /// When the site that rejected the client last did it.
    site_at: Instant,
    /// When the recorded bot name was observed.
    bot_at: Option<Instant>,
    /// When the recorded reputation verdict was observed.
    badbot_at: Option<Instant>,
    /// When the recorded user agent was observed.
    ua_at: Option<Instant>,
}

/// Build the snapshot from the current runtime state.
///
/// `sweep` says whether the list of blocked clients is expired as
/// part of the build. The publisher sweeps on its tick, so that the
/// list ages out once a second without the request path ever walking
/// it (issue #329); a reader that only wants a reading does not
/// mutate the state it reads.
fn build_snapshot(
    sites: &RwLock<HashMap<String, SiteEntry>>,
    started_at: Instant,
    sweep: bool,
) -> RateLimitSnapshot {
    let sites = sites.read();
    let now = Instant::now();
    let mut out = Vec::with_capacity(sites.len());
    let mut top: Vec<OverLimitClient> = Vec::new();
    let mut totals = RateLimitTotals::default();
    // The rejected clients, merged across the sites.
    let mut blocked: HashMap<IpAddr, MergedBlocked> = HashMap::new();

    for (name, entry) in sites.iter() {
        let runtime = &entry.runtime;
        let policy = &entry.config.policy;
        if sweep {
            // The sweep takes the cold lock — the list of blocked
            // clients — and never the hot one: the traffic of the
            // site does not wait for the publisher (issue #330).
            runtime.sweep_expired_blocked_ips(now);
        }
        // The counters and the number of tracked clients are atomics:
        // the snapshot reads them without taking the site's lock at
        // all (issue #330).
        let counters = &runtime.counters;
        let stat = SiteLimitStat {
            site: name.clone(),
            enabled: policy.enabled,
            req_limit: policy.req_limit,
            req_window_secs: policy.req_window_secs,
            page_limit: policy.page_limit,
            page_window_secs: policy.page_window_secs,
            ip_capacity: policy.ip_capacity,
            throttle_capacity: policy.throttle_capacity,
            throttle_secs: policy.throttle_secs,
            tracked_clients: counters.tracked.load(Ordering::Relaxed),
            counted: counters.counted.load(Ordering::Relaxed),
            untracked: counters.untracked.load(Ordering::Relaxed),
            req_over_events: counters.req_over_events.load(Ordering::Relaxed),
            page_over_events: counters.page_over_events.load(Ordering::Relaxed),
            throttled: counters.throttled.load(Ordering::Relaxed),
            rule_blocks: counters.rule_blocks.load(Ordering::Relaxed),
            exempt: counters.exempt.load(Ordering::Relaxed),
            custom_429: policy.custom_429_body.is_some(),
        };
        if stat.enabled {
            totals.enabled_sites += 1;
        }
        totals.counted += stat.counted;
        totals.untracked += stat.untracked;
        totals.over_events += stat.req_over_events + stat.page_over_events;
        totals.throttled += stat.throttled;
        totals.rule_blocks += stat.rule_blocks;
        totals.exempt += stat.exempt;

        // The list of blocked clients: one cold lock, a shallow copy,
        // and the formatting of the rows outside it.
        for (ip, client) in runtime.blocked_snapshot() {
            top.push(OverLimitClient {
                site: name.clone(),
                ip: ip.to_string(),
                country: client.country.as_ref().map(|c| c.to_string()),
                region: client.region.as_ref().map(|r| r.to_string()),
                bot_name: client.bot_name.as_ref().map(|b| b.to_string()),
                badbot: client.badbot,
                user_agent: client.user_agent.as_ref().map(|u| u.to_string()),
                rule_blocks: client.rule_blocks,
                throttled: client.throttled,
                first_seen_secs: now.duration_since(client.first_seen).as_secs(),
                first_seen_at: client.first_seen_at,
            });
            let entry = blocked.entry(ip).or_insert_with(|| MergedBlocked {
                client: BlockedClient {
                    ip: ip.to_string(),
                    site: name.clone(),
                    bot_name: None,
                    badbot: None,
                    user_agent: None,
                    rule_blocks: 0,
                    throttled: 0,
                    last_seen_secs: 0,
                },
                site_at: client.last_seen,
                bot_at: None,
                badbot_at: None,
                ua_at: None,
            });
            entry.client.rule_blocks = entry.client.rule_blocks.saturating_add(client.rule_blocks);
            entry.client.throttled = entry.client.throttled.saturating_add(client.throttled);
            // The site that rejected the client last wins.
            if client.last_seen >= entry.site_at {
                entry.client.site = name.clone();
                entry.site_at = client.last_seen;
            }
            // The bot name of the most recent observation that named
            // one wins (issue #134). A site that did not name a bot
            // never clears the name another site recorded — the merge
            // iterates a `HashMap`, so "first one wins" would let the
            // column change between two renders of the same state.
            if let (Some(bot), Some(at)) = (&client.bot_name, client.bot_name_at)
                && entry.bot_at.is_none_or(|seen| at >= seen)
            {
                entry.client.bot_name = Some(bot.to_string());
                entry.bot_at = Some(at);
            }
            // The reputation verdict of the most recent observation
            // that carried one wins (issue #141), by the same rule as
            // the bot name: a site that produced no verdict never
            // clears the verdict another site recorded.
            if let (Some(verdict), Some(at)) = (client.badbot, client.badbot_at)
                && entry.badbot_at.is_none_or(|seen| at >= seen)
            {
                entry.client.badbot = Some(verdict);
                entry.badbot_at = Some(at);
            }
            // The user agent of the most recent observation that
            // carried one wins (issue #149), by the same rule as the
            // bot name: a site that recorded no user agent never
            // clears the one another site recorded.
            if let (Some(ua), Some(at)) = (&client.user_agent, client.user_agent_at)
                && entry.ua_at.is_none_or(|seen| at >= seen)
            {
                entry.client.user_agent = Some(ua.to_string());
                entry.ua_at = Some(at);
            }
            entry.client.last_seen_secs = now.duration_since(client.last_seen).as_secs();
        }
        out.push(stat);
    }

    out.sort_by(|a, b| a.site.cmp(&b.site));
    // The rows are ordered by the total number of rejections — the
    // number the table displays — so a client with more rejections can
    // never sit below one with fewer.
    top.sort_by_key(|row| std::cmp::Reverse(row.rule_blocks + row.throttled));
    top.truncate(20);

    // The blocked clients: the most recent first, then the most
    // rejected.
    let mut blocked: Vec<BlockedClient> = blocked.into_values().map(|m| m.client).collect();
    blocked.sort_by(|a, b| {
        b.last_seen_secs
            .cmp(&a.last_seen_secs)
            .then_with(|| (b.rule_blocks + b.throttled).cmp(&(a.rule_blocks + a.throttled)))
    });
    blocked.truncate(MAX_BLOCKED_CLIENTS);

    RateLimitSnapshot {
        uptime_secs: started_at.elapsed().as_secs(),
        totals,
        sites: out,
        top_over: top,
        blocked,
    }
}

/// What one counting step produced.
#[derive(Clone, Copy, Debug, Default)]
struct CountOutcome {
    /// The client is over the limit of this dimension.
    over: bool,
    /// The request was counted against the client's slot.
    counted: bool,
    /// The client took over a slot that was free — it holds one now.
    ///
    /// Only the request ring counts: the number of clients the ring
    /// tracks is the number of slots it holds.
    took_over: bool,
    /// The client could not be tracked — the slot was held by
    /// somebody else.
    untracked: bool,
}

impl LimiterState {
    /// Count one request in the request ring.
    ///
    /// A client whose slot is held by somebody else is not counted and
    /// not limited (fail open).
    fn count_request(&mut self, ip: IpAddr, limit: u32) -> CountOutcome {
        let Some(idx) = Self::slot_index(self.req_ring.len(), &ip) else {
            return CountOutcome {
                untracked: true,
                ..Default::default()
            };
        };
        let epoch = self.req_epoch;
        let (stale, empty, mine) = {
            let slot = &self.req_ring[idx];
            (slot.epoch != epoch, slot.ip.is_none(), slot.ip == Some(ip))
        };
        let mut took_over = false;
        if stale || empty {
            // The slot was written in an older window (or is unused) —
            // take it over and start a fresh count.
            let slot = &mut self.req_ring[idx];
            slot.ip = Some(ip);
            slot.epoch = epoch;
            slot.count = 0;
            slot.over = false;
            slot.over_events = 0;
            took_over = true;
        } else if !mine {
            // The slot is held by *another* client in the current
            // window — the incumbent is never evicted, so the newcomer
            // is left untracked (and therefore unlimited).
            return CountOutcome {
                untracked: true,
                ..Default::default()
            };
        }
        let over;
        {
            let slot = &mut self.req_ring[idx];
            slot.count = slot.count.saturating_add(1);
            if slot.count > limit {
                slot.over = true;
                slot.over_events = slot.over_events.saturating_add(1);
            }
            over = slot.over;
        }
        CountOutcome {
            over,
            counted: true,
            took_over,
            untracked: false,
        }
    }

    /// Count one distinct page in the page ring.
    fn count_page(&mut self, ip: IpAddr, key: Option<&str>, limit: u32) -> CountOutcome {
        let Some(idx) = Self::slot_index(self.page_ring.len(), &ip) else {
            return CountOutcome {
                untracked: true,
                ..Default::default()
            };
        };
        let epoch = self.page_epoch;
        let (stale, empty, mine) = {
            let slot = &self.page_ring[idx];
            (slot.epoch != epoch, slot.ip.is_none(), slot.ip == Some(ip))
        };
        if stale || empty {
            let slot = &mut self.page_ring[idx];
            slot.ip = Some(ip);
            slot.epoch = epoch;
            slot.sketch = PageSketch::default();
            slot.over = false;
            slot.over_limit = 0;
        } else if !mine {
            return CountOutcome {
                untracked: true,
                ..Default::default()
            };
        }
        let over;
        {
            let slot = &mut self.page_ring[idx];
            if let Some(page) = key {
                slot.sketch.insert(hash_bytes(page.as_bytes()));
            }
            let estimate = slot.sketch.estimate();
            if estimate > limit as f64 {
                slot.over = true;
                slot.over_limit = limit;
            } else if slot.over && limit > slot.over_limit {
                // The operator raised the limit — release the client.
                slot.over = false;
            }
            over = slot.over;
        }
        CountOutcome {
            over,
            counted: true,
            took_over: false,
            untracked: false,
        }
    }
}

#[cfg(test)]
mod tests;
