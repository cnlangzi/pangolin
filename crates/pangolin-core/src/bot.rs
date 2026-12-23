//! Bot identity types + thin adapter over [`knownbots`].
//!
//! The previous substring UA table (`BOT_RULES` / `detect_bot(ua)`) fully
//! trusted the client-supplied User-Agent. That let forged UAs pollute
//! `/logs/bots`. Verification now requires UA **and** IP ownership
//! (official CIDR or cached RDNS). Only [`knownbots::VerifyStatus::Verified`]
//! produces a [`BotIdentity`]; pending / failed / unknown are treated as
//! "not a bot" for the side-channel (fail closed).

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::OnceLock;

use knownbots::{Validator, VerifyResult, VerifyStatus};

/// The coarse bucket of a bot — **the crate's** vocabulary.
///
/// The `knownbots` crate states the bucket of a crawler in its own
/// definition and publishes the type together with the wire labels a
/// host persists. A second copy of the enum here would be a second
/// source of truth for a value the JSONL rows carry: the two would
/// drift, and a drifted label makes the downstream queries filter on a
/// value that is no longer written (issue #230).
pub use knownbots::BotCategory;

/// Identity of a verified bot, ready for the JSONL / SSE / stats sinks.
///
/// `name` is the registry id (YAML `name`, e.g. `"googlebot"`).
/// It is stored as JSONL `bot_name` so readers do not scan the
/// raw User-Agent again. Strings are owned because they come from
/// the YAML-loaded knownbots registry rather than a `'static` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotIdentity {
    /// Registry id written to JSONL `bot_name`, e.g. `"googlebot"`.
    pub name: String,
    /// Owning organisation, e.g. `"Google"`.
    pub vendor: String,
    /// Coarse bucket for filtering / colouring in the UI.
    pub category: BotCategory,
}

/// The badge of a category the host does not know — the neutral style.
///
/// The live-tail page's `categoryClass()` uses the same string for a
/// label it does not know, so the two render paths stay in step.
pub const NEUTRAL_CATEGORY_CLASS: &str =
    "bg-slate-100 dark:bg-slate-800 text-slate-700 dark:text-slate-300";

/// The Tailwind class token of a category's badge.
///
/// The **badge** is pangolin's vocabulary, the **bucket** is the
/// crate's — and a type the crate owns cannot carry an inherent
/// method, so the mapping is an extension trait. `BotCategory` is
/// `#[non_exhaustive]`: a bucket the crate adds later falls into the
/// neutral style instead of breaking the build.
pub trait BotCategoryStyle {
    /// The Tailwind class token of the category badge.
    ///
    /// The admin UI colours a bot's category the same way everywhere:
    /// the badge on the bot-log rows, the badge on the site's
    /// bot-limited list. One mapping, so the two never drift.
    fn class(&self) -> &'static str;
}

impl BotCategoryStyle for BotCategory {
    fn class(&self) -> &'static str {
        match self {
            BotCategory::SearchEngine => {
                "bg-blue-100 dark:bg-blue-900/30 text-blue-800 dark:text-blue-200"
            }
            BotCategory::AiBot => {
                "bg-purple-100 dark:bg-purple-900/30 text-purple-800 dark:text-purple-200"
            }
            BotCategory::Social => {
                "bg-pink-100 dark:bg-pink-900/30 text-pink-800 dark:text-pink-200"
            }
            BotCategory::Monitoring => {
                "bg-amber-100 dark:bg-amber-900/30 text-amber-800 dark:text-amber-200"
            }
            BotCategory::AdsBot => {
                "bg-orange-100 dark:bg-orange-900/30 text-orange-800 dark:text-orange-200"
            }
            // A bucket the crate gains later: the neutral badge, the
            // same one the live-tail page's `categoryClass()` uses for
            // a label it does not know.
            _ => NEUTRAL_CATEGORY_CLASS,
        }
    }
}

impl BotIdentity {
    /// Build from a knownbots verified result.
    ///
    /// A verified result always carries the category of the bot the
    /// crate matched — the crate fills it in `VerifyResult::verified`
    /// and clears it for every other outcome — so the fallback below
    /// only covers a caller that passes a result it did not check.
    pub fn from_verified(r: &VerifyResult) -> Self {
        debug_assert!(
            r.status == VerifyStatus::Verified,
            "from_verified takes a verified result"
        );
        Self {
            name: r.name.clone(),
            vendor: r.vendor.clone(),
            // `monitoring` is the bucket the crate gives a crawler
            // whose kind it cannot place.
            category: r.category.unwrap_or(BotCategory::Monitoring),
        }
    }
}

/// Verify `ua` + `ip` against the knownbots registry.
///
/// Returns `Some(BotIdentity)` **only** when status is `Verified`.
/// Pending (async RDNS in flight), Failed, and Unknown all return
/// `None` — the caller must not write a bot-log entry.
pub fn verify_bot(validator: &Validator, ua: &str, ip: IpAddr) -> Option<BotIdentity> {
    let result = validator.verify(ua, ip);
    if result.status == VerifyStatus::Verified {
        Some(BotIdentity::from_verified(&result))
    } else {
        None
    }
}

/// One entry of the knownbots registry, as the admin UI shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotInfo {
    /// Registry id — the same string the JSONL bot log writes as
    /// `bot_name` and the same string the `P-Known-Bot` header
    /// carries.
    pub name: String,
    /// Owning organisation, e.g. `"Google"`.
    pub vendor: String,
    /// Coarse bucket for filtering / colouring in the UI.
    pub category: BotCategory,
}

/// The embedded registry, parsed once.
///
/// The YAML is compiled into the binary, so the result is a constant:
/// parsing it per call would cost every YAML document of the registry,
/// and every CIDR in them, for nothing.
static EMBEDDED_REGISTRY: OnceLock<Vec<BotInfo>> = OnceLock::new();

/// Every bot of the knownbots registry.
///
/// `verifier` is the **runtime** registry: the bots the verifier
/// knows, which include the YAML an operator dropped into
/// `<cache root>/conf.d/`. `None` falls back to the embedded
/// registry — what a deployment without a verifier sees.
pub fn registry(verifier: Option<&Validator>) -> Vec<BotInfo> {
    match verifier {
        Some(v) => v.bots().iter().map(bot_info).collect(),
        None => EMBEDDED_REGISTRY
            .get_or_init(|| {
                knownbots::load_bots(None)
                    .map(|bots| bots.iter().map(bot_info).collect())
                    .unwrap_or_default()
            })
            .clone(),
    }
}

/// Map one registry entry to its admin-facing shape.
fn bot_info(bot: &knownbots::Bot) -> BotInfo {
    BotInfo {
        name: bot.name.clone(),
        vendor: bot.vendor.clone(),
        category: bot.category,
    }
}

/// The state of one bot's IP list.
///
/// Plain data so the admin crate can render it without depending on
/// `knownbots`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BotVerificationState {
    /// The bot can be verified against a loaded address space.
    Ready,
    /// URL-backed bot whose IP list has never been downloaded.
    Cold,
    /// The last refresh failed.
    Failed,
}

impl std::fmt::Display for BotVerificationState {
    /// Lower-case wire label (`ready`, `cold`, `failed`) — the same
    /// shape as [`BotCategory`]'s labels.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            BotVerificationState::Ready => "ready",
            BotVerificationState::Cold => "cold",
            BotVerificationState::Failed => "failed",
        };
        f.write_str(s)
    }
}

/// Why a bot's IP list could not be refreshed.
///
/// The split matters: `Unreachable` is an *environment* signal (the
/// vendor's endpoint refused us, the network was down) while
/// `Broken` points at this codebase (the list did not parse, our own
/// TLS handshake failed). It decides whether the operator waits or
/// files a bug.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BotRefreshErrorKind {
    /// The vendor's endpoint could not be reached or refused the
    /// request.
    Unreachable,
    /// The list arrived but is unusable, or our own client failed.
    Broken,
}

impl BotRefreshErrorKind {
    /// The wire label (`unreachable` / `broken`).
    pub fn as_str(self) -> &'static str {
        match self {
            BotRefreshErrorKind::Unreachable => "unreachable",
            BotRefreshErrorKind::Broken => "broken",
        }
    }
}

impl std::fmt::Display for BotRefreshErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Health of one bot's IP list, as plain data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotVerificationStatus {
    /// Registry id (e.g. `googlebot`).
    pub name: String,
    /// Owning organisation (e.g. `Google`).
    pub vendor: String,
    /// Coarse bucket for filtering / colouring in the UI.
    pub category: BotCategory,
    /// The derived state.
    pub state: BotVerificationState,
    /// Prefixes currently loaded (downloaded + custom).
    pub prefixes: usize,
    /// The failure kind, when `state == Failed`.
    pub error_kind: Option<BotRefreshErrorKind>,
    /// The failure message, when `state == Failed`.
    pub error_message: Option<String>,
}

impl BotVerificationStatus {
    /// The failure kind as a word (`unreachable` / `broken`), or an
    /// empty string when the bot is not failed.
    pub fn error_kind_label(&self) -> &'static str {
        match self.error_kind {
            Some(kind) => kind.as_str(),
            None => "",
        }
    }

    /// The failure message, or an empty string when there is none.
    pub fn error_message_text(&self) -> &str {
        self.error_message.as_deref().unwrap_or("")
    }

    /// The panel row's detail cell.
    ///
    /// A failed bot whose prefix set is still loaded is **not**
    /// fail-closed — the cached list keeps verifying — so the row
    /// says how many prefixes are still in use instead of implying
    /// the bot stopped verifying.
    pub fn detail_text(&self) -> String {
        match self.state {
            BotVerificationState::Failed => {
                let cached = match self.prefixes {
                    0 => String::new(),
                    1 => "1 prefix still loaded".to_string(),
                    n => format!("{n} prefixes still loaded"),
                };
                let msg = self.error_message_text();
                match (msg.is_empty(), cached.is_empty()) {
                    (true, true) => String::new(),
                    (true, false) => cached,
                    (false, true) => msg.to_string(),
                    (false, false) => format!("{msg} ({cached})"),
                }
            }
            BotVerificationState::Cold => "IP list never downloaded".to_string(),
            BotVerificationState::Ready => String::new(),
        }
    }
}

/// A bot config file that was skipped at load time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotConfigError {
    /// Path of the offending file.
    pub path: String,
    /// Why the file was skipped.
    pub message: String,
}

/// Health of the knownbots verification layer.
///
/// `crates/admin` does not depend on `knownbots`, so the state
/// crosses that boundary as these plain types.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BotVerificationHealth {
    /// One entry per registry bot.
    pub bots: Vec<BotVerificationStatus>,
    /// Operator config files that were skipped at load time.
    pub config_errors: Vec<BotConfigError>,
    /// Reverse-DNS lookups dropped because the work queue was full.
    pub rdns_overflow: u64,
    /// `false` when no verifier is attached — the panel then says
    /// the status is unavailable instead of claiming health.
    pub available: bool,
}

impl BotVerificationHealth {
    /// Bots whose address space is loaded and usable.
    pub fn ready_count(&self) -> usize {
        self.count(BotVerificationState::Ready)
    }

    /// URL-backed bots whose IP list has never been downloaded.
    pub fn cold_count(&self) -> usize {
        self.count(BotVerificationState::Cold)
    }

    /// Bots whose last refresh failed.
    pub fn failed_count(&self) -> usize {
        self.count(BotVerificationState::Failed)
    }

    /// The bots whose address list is missing or stale — cold (never
    /// downloaded) or failed (the last refresh failed).
    ///
    /// Such a bot *may* fail closed: its traffic stays out of the bot
    /// log and it gets no rate-limit exemption. A failed bot that
    /// still holds its cached prefix set keeps verifying from that
    /// cache, so it is counted anyway — a failed refresh has to stay
    /// visible, and the badge says "may", not "does".
    ///
    /// The count equals `problem_bots().len()` — the same set the
    /// admin panel lists as needing attention — so the badge and the
    /// table can never disagree. `Ready` bots and `config_errors` are
    /// not counted: the count is about address *lists*, not about
    /// broken operator files.
    pub fn not_ready_count(&self) -> usize {
        self.bots.iter().filter(|b| Self::is_not_ready(b)).count()
    }

    /// The bots that need the operator's attention — everything that
    /// is not `Ready`.
    pub fn problem_bots(&self) -> Vec<&BotVerificationStatus> {
        self.bots.iter().filter(|b| Self::is_not_ready(b)).collect()
    }

    /// One definition of "the bot's address list is not usable", so
    /// the badge count and the attention table can never disagree —
    /// even if a new state is added to [`BotVerificationState`].
    fn is_not_ready(bot: &BotVerificationStatus) -> bool {
        bot.state != BotVerificationState::Ready
    }

    /// True when something needs the operator's attention.
    pub fn needs_attention(&self) -> bool {
        !self.problem_bots().is_empty() || !self.config_errors.is_empty()
    }

    fn count(&self, state: BotVerificationState) -> usize {
        self.bots.iter().filter(|b| b.state == state).count()
    }
}

/// The health of the knownbots verification layer.
///
/// `None` (no verifier attached) yields an empty — and
/// *unavailable* — health value, never a panic and never a
/// "everything is fine" claim.
pub fn verification_health(verifier: Option<&Validator>) -> BotVerificationHealth {
    let Some(v) = verifier else {
        return BotVerificationHealth::default();
    };

    let bots = v
        .refresh_status()
        .into_iter()
        .map(|s| {
            let category = s.category;
            let (error_kind, error_message) = match &s.error {
                Some(knownbots::RefreshFailure::Unreachable(m)) => {
                    (Some(BotRefreshErrorKind::Unreachable), Some(m.clone()))
                }
                Some(knownbots::RefreshFailure::Broken(m)) => {
                    (Some(BotRefreshErrorKind::Broken), Some(m.clone()))
                }
                None => (None, None),
            };
            BotVerificationStatus {
                name: s.name,
                vendor: s.vendor,
                category,
                state: match s.state {
                    knownbots::BotRefreshState::Ready => BotVerificationState::Ready,
                    knownbots::BotRefreshState::Cold => BotVerificationState::Cold,
                    knownbots::BotRefreshState::Failed => BotVerificationState::Failed,
                },
                prefixes: s.prefixes,
                error_kind,
                error_message,
            }
        })
        .collect();

    BotVerificationHealth {
        bots,
        config_errors: v
            .config_errors()
            .into_iter()
            .map(|e| BotConfigError {
                path: e.path,
                message: e.message,
            })
            .collect(),
        rdns_overflow: v.rdns_overflow(),
        available: true,
    }
}

/// Whether `id` is safe to use as a form field name.
///
/// The per-site bot list is edited as one checkbox per bot, and the
/// field name is `rate_limit_bot_<id>`. An id carrying anything but
/// `A-Z`, `a-z`, `0-9`, `-` and `_` would produce a field name the
/// browser would not submit back under the same key, so such a bot
/// is not offered as a checkbox.
pub fn is_safe_bot_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// How many of the site's bots the form can show as ticked.
///
/// The site's stored list can hold ids the form never renders — a bot
/// whose registry id is not safe as a form field name, or one the
/// registry does not know at all. Such an id has no checkbox, so the
/// operator cannot see it; counting it would claim more ticked boxes
/// than the page shows.
///
/// The count is therefore over the **registry**: the bots the form
/// renders, of which the ticked ones are the site's list. The single
/// algorithm lives here so the counter the operator reads and the
/// checkboxes the operator sees cannot disagree.
pub fn checked_bot_count(stored: &BTreeSet<String>, registry: &[BotInfo]) -> usize {
    registry
        .iter()
        .filter(|bot| stored.contains(&bot.name))
        .count()
}

#[cfg(test)]
mod tests;
