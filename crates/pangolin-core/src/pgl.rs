//! The unified `P-*` gateway headers pangolin adds to every
//! forwarded request.
//!
//! Four headers, one meaning each:
//!
//! | Header              | Value                                    |
//! | ------------------- | ---------------------------------------- |
//! | `P-Known-Bot`       | the verified bot's registry id (or empty) |
//! | `P-Client-Ip`       | the authoritative visitor IP (or empty)    |
//! | `P-Client-Country`  | country code (or empty)                   |
//! | `P-Client-Region`   | region code (or empty)                    |
//!
//! The names use the `P-` prefix rather than `X-` because RFC 6648
//! reserves the `X-` prefix for non-standard fields and discourages
//! new uses of it. `P-` is a valid HTTP token, so the names survive
//! every proxy and framework in the path.
//!
//! ## Why the values live here (and not in `ngx`)
//!
//! Only the gateway (`ngx`) has both the CDN's first-level headers
//! and the knownbots verifier, so the values are computed there —
//! but the *computation* is pure and lives in `pangolin-core` so it
//! can be unit-tested without pingora. This module holds no
//! pingora dependency: it computes values, it does not write
//! headers. Writing them is `ngx`'s job, because the header
//! container there is pingora's `RequestHeader`.
//!
//! See `docs/design/gateway-headers.md` for the full contract.

use std::borrow::Cow;
use std::net::{IpAddr, SocketAddr};

use knownbots::Validator;

use crate::client_ip::resolve_authoritative;
use crate::provider::{ProviderKey, SiteProviderConfig, spec};

/// The registry id of the verified bot, empty when the request did
/// not come from one.
pub const HEADER_KNOWN_BOT: &str = "P-Known-Bot";

/// The authoritative visitor IP (normalized), empty when unknown.
pub const HEADER_CLIENT_IP: &str = "P-Client-Ip";

/// The visitor's country code, empty when unknown.
pub const HEADER_CLIENT_COUNTRY: &str = "P-Client-Country";

/// The visitor's region code, empty when unknown.
pub const HEADER_CLIENT_REGION: &str = "P-Client-Region";

/// Every gateway header name, in the canonical order.
///
/// Used to strip client-supplied copies before forwarding: a client
/// must never be able to impersonate a gateway header, so the names
/// are removed **unconditionally** — even when
/// `pgl_headers_enabled = false`.
pub const PGL_HEADER_NAMES: [&str; 4] = [
    HEADER_KNOWN_BOT,
    HEADER_CLIENT_IP,
    HEADER_CLIENT_COUNTRY,
    HEADER_CLIENT_REGION,
];

/// The computed values of the four gateway headers.
///
/// The country and the region are **borrowed** from the request
/// headers they were read out of: the request path holds them already,
/// and copying them per request was an allocation per value
/// (issue #338). The client IP is the one value that has to be built
/// — an address has no borrowed form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PglHeaders<'a> {
    /// The registry id of the knownbots-**verified** crawler
    /// (`googlebot`, `gptbot`, …); `None` when the request did not
    /// come from one.
    ///
    /// The **whole** identity travels with the request, not just the
    /// registry id: the `P-Known-Bot` header needs the id, the rate
    /// limiter needs the id, and the bot log needs the vendor and the
    /// category too. Carrying the verdict is what lets the request
    /// path verify the crawler **once** (issue #253) instead of once
    /// per consumer.
    pub bot: Option<crate::bot::BotIdentity>,
    /// The authoritative client IP; `None` when there is none.
    pub client_ip: Option<IpAddr>,
    /// Country code; `None` when unknown.
    pub country: Option<&'a str>,
    /// Region code; `None` when unknown.
    pub region: Option<&'a str>,
}

impl<'a> PglHeaders<'a> {
    /// The `P-Known-Bot` value: the verified bot's registry id, or an
    /// empty string when there is no verified bot.
    ///
    /// The value is the same string the JSONL bot log writes as
    /// `bot_name` — never the raw User-Agent.
    pub fn known_bot_value(&self) -> &str {
        self.bot.as_ref().map(|b| b.name.as_str()).unwrap_or("")
    }

    /// The `P-Client-Ip` value: the normalized IP, empty when unknown.
    pub fn client_ip_value(&self) -> String {
        self.client_ip.map(|ip| ip.to_string()).unwrap_or_default()
    }

    /// The `P-Client-Country` value: the country code, empty when
    /// unknown.
    pub fn country_value(&self) -> &'a str {
        self.country.unwrap_or("")
    }

    /// The `P-Client-Region` value: the region code, empty when
    /// unknown.
    pub fn region_value(&self) -> &'a str {
        self.region.unwrap_or("")
    }

    /// The four `(name, value)` pairs, in the canonical order.
    ///
    /// The pairs are a **fixed-size array**: the four headers are
    /// always the same four, and a `Vec` of them was an allocation on
    /// every request (issue #338). Only the client IP is owned — the
    /// other three values are borrowed from the request.
    pub fn to_pairs(&self) -> [(&'static str, Cow<'_, str>); 4] {
        [
            (HEADER_KNOWN_BOT, Cow::Borrowed(self.known_bot_value())),
            (HEADER_CLIENT_IP, Cow::Owned(self.client_ip_value())),
            (HEADER_CLIENT_COUNTRY, Cow::Borrowed(self.country_value())),
            (HEADER_CLIENT_REGION, Cow::Borrowed(self.region_value())),
        ]
    }
}

/// Compute the four gateway header values.
///
/// Pure: no I/O, no async. `verifier` is `None` when the gateway
/// headers are disabled — that is how `P-Known-Bot` becomes empty
/// without any verification work being done. When a verifier is
/// present, `P-Known-Bot` carries the registry id of the bot only for
/// [`knownbots::VerifyStatus::Verified`]; pending / failed / unknown
/// all yield an empty value (fail closed), matching the existing
/// bot-log side channel.
///
/// The geo values are only read outside `direct` mode: in `direct`
/// mode a `CF-IPCountry` header could only have been sent by the
/// client, so trusting it would be spoofing.
///
/// `provider_cfg` is the **effective provider of the site being
/// served** — the site's own setting when it has one, the global
/// default otherwise. The header names therefore always come from
/// the same provider whose published ranges the origin guard uses.
pub fn resolve_headers<'a, F>(
    provider_cfg: &SiteProviderConfig,
    peer: Option<SocketAddr>,
    get_header: F,
    user_agent: Option<&str>,
    verifier: Option<&Validator>,
) -> PglHeaders<'a>
where
    F: Fn(&str) -> Option<&'a str>,
{
    let client_ip = resolve_authoritative(provider_cfg, peer, &get_header);
    let bot = match (verifier, user_agent, client_ip) {
        (Some(v), Some(ua), Some(ip)) => crate::bot::verify_bot(v, ua, ip),
        _ => None,
    };
    PglHeaders {
        bot,
        client_ip,
        country: resolve_country(provider_cfg, &get_header),
        region: resolve_region(provider_cfg, &get_header),
    }
}

/// The maximum number of first-level header names a provider names.
///
/// The registry names five of them (`cloudflare`) and `custom_lb` at
/// most three, so five is the ceiling. A provider added to the
/// registry may not name more — the index build asserts it.
pub const MAX_FIRST_LEVEL_HEADERS: usize = 5;

/// A snapshot of the first-level header values the resolver consults.
///
/// The values are **borrowed** from the request header map: the
/// snapshot is taken before the gateway headers are written, and it
/// lives only for the duration of the resolution.
///
/// Fixed-capacity on purpose — the number of names a provider uses is
/// bounded by [`MAX_FIRST_LEVEL_HEADERS`], so the snapshot is a small
/// array on the stack. The request path used to build a
/// `HashMap<String, String>` per request (issue #253).
#[derive(Debug, Clone, Copy)]
pub struct FirstLevelHeaders<'a> {
    entries: [(&'a str, &'a str); MAX_FIRST_LEVEL_HEADERS],
    len: usize,
}

impl<'a> FirstLevelHeaders<'a> {
    /// An empty snapshot.
    pub fn new() -> Self {
        Self {
            entries: [("", ""); MAX_FIRST_LEVEL_HEADERS],
            len: 0,
        }
    }

    /// Add one `(name, value)` pair.
    ///
    /// A snapshot that is already full drops the pair — but that must
    /// not happen silently: the ceiling is the number of names a
    /// provider may consult, and a provider that named more would
    /// lose its tail (a client IP or a country that reads as
    /// unknown). The index build asserts the count, and this
    /// assertion catches it in the tests.
    pub fn push(&mut self, name: &'a str, value: &'a str) {
        debug_assert!(
            self.len < MAX_FIRST_LEVEL_HEADERS,
            "the first-level header snapshot is full — a provider names more \
             headers than the snapshot holds"
        );
        if self.len < MAX_FIRST_LEVEL_HEADERS {
            self.entries[self.len] = (name, value);
            self.len += 1;
        }
    }

    /// The value of the named header, if the snapshot carries it.
    pub fn get(&self, name: &str) -> Option<&'a str> {
        self.entries[..self.len]
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, value)| *value)
    }

    /// How many pairs the snapshot carries.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the snapshot carries nothing.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Default for FirstLevelHeaders<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// Compute the four gateway header values from a **snapshot** of the
/// first-level headers.
///
/// The snapshot is the fixed-length structure the request path builds
/// (issue #253): the lookup is a scan over at most
/// [`MAX_FIRST_LEVEL_HEADERS`] entries, so the request path allocates
/// neither a map nor a name list.
pub fn resolve_headers_from_snapshot<'a>(
    provider_cfg: &SiteProviderConfig,
    peer: Option<SocketAddr>,
    first_level: &FirstLevelHeaders<'a>,
    user_agent: Option<&str>,
    verifier: Option<&Validator>,
) -> PglHeaders<'a> {
    let get = |name: &str| first_level.get(name);
    resolve_headers(provider_cfg, peer, get, user_agent, verifier)
}

/// The country code, or `None` when there is none.
fn resolve_country<'a, F>(provider_cfg: &SiteProviderConfig, get_header: &F) -> Option<&'a str>
where
    F: Fn(&str) -> Option<&'a str>,
{
    match provider_cfg.provider {
        ProviderKey::Direct => None,
        ProviderKey::CustomLb => provider_cfg
            .country_header
            .as_deref()
            .and_then(|name| header_value(get_header, name)),
        provider => {
            let name = spec(provider).headers.country?;
            header_value(get_header, name)
        }
    }
}

/// The region code, or `None` when there is none.
///
/// A provider may expose the region under two headers depending on
/// the zone / plan — Cloudflare's `CF-Region-Code` wins over its
/// `CF-Region` fallback — so the registry names both and the
/// primary wins when both are present.
fn resolve_region<'a, F>(provider_cfg: &SiteProviderConfig, get_header: &F) -> Option<&'a str>
where
    F: Fn(&str) -> Option<&'a str>,
{
    match provider_cfg.provider {
        ProviderKey::Direct => None,
        ProviderKey::CustomLb => provider_cfg
            .region_header
            .as_deref()
            .and_then(|name| header_value(get_header, name)),
        provider => {
            let headers = spec(provider).headers;
            let primary = headers.region.and_then(|n| header_value(get_header, n));
            primary.or_else(|| {
                headers
                    .region_fallback
                    .and_then(|n| header_value(get_header, n))
            })
        }
    }
}

/// Read a header and return its trimmed value, or `None` when the
/// header is absent or empty.
///
/// The value is a **slice** of the header's own bytes: the trimmed
/// form of a value that needs no trimming is the value itself, and
/// copying it was an allocation per request (issue #338).
fn header_value<'a, F>(get_header: &F, name: &str) -> Option<&'a str>
where
    F: Fn(&str) -> Option<&'a str>,
{
    let raw = get_header(name)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

#[cfg(test)]
mod tests;
