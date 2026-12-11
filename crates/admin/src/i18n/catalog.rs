//! The language catalogs.
//!
//! One JSON file per language, embedded at compile time with
//! `include_str!` and parsed once per process into a
//! `HashMap<String, String>`. A file that is not valid JSON is logged
//! and treated as an empty catalog — the interface then falls back
//! to English instead of failing the request.
//!
//! The English catalog is the fallback for every other language: a
//! key a translation has not covered yet still renders in English.

use std::collections::HashMap;
use std::sync::OnceLock;

use super::Lang;

/// The English catalog. Also the fallback for every other language.
const EN_JSON: &str = include_str!("../../i18n/en.json");

/// The Simplified Chinese catalog.
///
/// The catalog is complete: it carries every key of the English
/// catalog, and every area is listed in [`COMPLETED_AREAS`]. The
/// completeness gate rejects a key that one catalog has and the other
/// does not, so the Chinese interface never falls back to English.
const ZH_CN_JSON: &str = include_str!("../../i18n/zh-CN.json");

/// A parsed catalog: key → text.
pub type Catalog = HashMap<String, String>;

static EN: OnceLock<Catalog> = OnceLock::new();
static ZH_CN: OnceLock<Catalog> = OnceLock::new();

/// The areas a catalog key may live in.
///
/// The list is closed on purpose: a key that names an area nobody
/// declared is a typo, and the gate test turns it red.
pub const AREAS: &[&str] = &[
    "nav",
    "common",
    "login",
    "dashboard",
    "components",
    "sites",
    "domains",
    "tunnels",
    "certs",
    "dns",
    "ratelimit",
    "settings",
    "logs",
    "logs_tun",
    "bots",
    "referers",
    "traffic",
    "cache",
    "time",
    "activity",
    "lang",
    "js",
];

/// The areas whose translation is complete.
///
/// A translation issue adds its areas here once every key of the area
/// exists in every non-empty catalog. The completeness gate test then
/// fails if one of those keys goes missing — so "translated" cannot
/// silently rot into "half translated".
///
/// Issue #179 translated the global chrome: the navigation, the
/// shared labels, the login page, the dashboard, the shared
/// components, the relative times, the activity feed and the
/// client-side strings. The `lang` area is listed too: the language
/// switcher shows every language in its own name, so there is
/// nothing to translate in it — but the two catalogs have to agree
/// about that.
///
/// Issue #180 translated the core configuration objects: the sites,
/// the domains and the tunnels — their forms, their tables and the
/// validation errors the routes report back to the operator.
///
/// Issue #181 translated the infrastructure and the policy: the
/// certificates, the DNS providers, the rate limit and the system
/// settings — the pages an operator reads when something went wrong.
///
/// Issue #182 translated the logs: the live access log and the bot
/// logs with their history and their stats. The two live in one
/// issue because they share the same vocabulary — a request, a bot,
/// a status code, a host, a duration — and a term that is translated
/// two ways on two pages is how an interface starts to feel
/// untranslated.
///
/// Issue #183 translated the last two areas: the referer logs (the
/// live tail, the history and the stats) and the traffic page. They
/// share one issue for the same reason — a host, a path, a hit count
/// are the same words on both pages.
///
/// Issue #260 added the cache area: the edge cache's card and its
/// "clear the cache" button. It is listed here because the card is
/// translated with the rest of the dashboard.
pub const COMPLETED_AREAS: &[&str] = &[
    "activity",
    "bots",
    "cache",
    "certs",
    "common",
    "components",
    "dashboard",
    "dns",
    "domains",
    "js",
    "lang",
    "login",
    "logs",
    "logs_tun",
    "nav",
    "ratelimit",
    "referers",
    "settings",
    "sites",
    "time",
    "traffic",
    "tunnels",
];

/// The catalog of one language.
pub fn catalog_for(lang: Lang) -> &'static Catalog {
    match lang {
        Lang::En => en(),
        Lang::ZhCn => zh_cn(),
    }
}

/// The English catalog.
pub fn en() -> &'static Catalog {
    EN.get_or_init(|| parse(EN_JSON, "en"))
}

/// The Simplified Chinese catalog.
pub fn zh_cn() -> &'static Catalog {
    ZH_CN.get_or_init(|| parse(ZH_CN_JSON, "zh-CN"))
}

/// Parse a catalog file. A malformed file is an empty catalog, not a
/// panic: the request must still render (in English, not a panic).
fn parse(source: &str, label: &str) -> Catalog {
    match serde_json::from_str::<Catalog>(source) {
        Ok(catalog) => catalog,
        Err(err) => {
            log::error!("i18n: catalog {label} is not valid JSON: {err}");
            Catalog::new()
        }
    }
}

/// Whether `key` has the shape every catalog key must have.
///
/// `area.item`, lower-case snake_case, at least two segments. The
/// first segment starts with a letter, the others may start with a
/// digit or an underscore.
pub fn is_valid_key(key: &str) -> bool {
    let mut segments = key.split('.');
    let Some(first) = segments.next() else {
        return false;
    };
    let mut first_chars = first.chars();
    match first_chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    if !first_chars.all(is_key_char) {
        return false;
    }
    let mut seen_rest = false;
    for segment in segments {
        if segment.is_empty() || !segment.chars().all(is_key_char) {
            return false;
        }
        seen_rest = true;
    }
    seen_rest
}

/// Whether `c` may appear in a catalog key.
fn is_key_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'
}

/// The area of a key — the part before the first dot.
pub fn area_of(key: &str) -> &str {
    key.split('.').next().unwrap_or("")
}

#[cfg(test)]
mod tests;
