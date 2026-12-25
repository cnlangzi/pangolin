//! Settings page template — `/settings`.
//!
//! Single-page form for the `system_config` singleton
//! (fix-client-ip + issue #115 + issue #122). Renders the current
//! provider, the gateway-header switch, the first-level header keys,
//! the global origin-guard default and the state of every provider's
//! published range list, and re-renders with an inline error message
//! if the POST handler rejects the operator's input. CSRF is enforced
//! globally in `lib.rs`.

use askama::Template;

use crate::i18n::Lang;
use pangolin_core::ChannelState;

use crate::routes::provider::ProviderRangeStatus;

/// One provider of the registry, as the settings page shows it.
///
/// The list is built from `pangolin_core::provider::ProviderKey::all`
/// — a provider added to the registry appears here without touching
/// the template.
#[derive(Debug, Clone)]
pub struct ProviderOption {
    /// The registry key (the value the form posts).
    pub key: &'static str,
    /// The display label.
    pub label: String,
    /// The explanation shown under the label.
    pub description: String,
}

/// `/settings` page — operator-facing editor for the system_config
/// singleton (fix-client-ip).
///
/// The page carries three panels — the gateway settings, the IP
/// reputation settings and the dashboard channel's — and shows one of
/// them at a time. The tab is a **link** (`/settings?tab=…`), not a
/// client-side switch, so a deep link, a refresh and the back button
/// all work without any JavaScript.
#[derive(Template)]
#[template(path = "pages/settings/edit.html")]
pub struct SettingsTemplate<'a> {
    /// The registry key of the selected provider.
    pub provider: &'a str,
    /// Every provider of the registry — the radio group is built from
    /// this list.
    pub providers: Vec<ProviderOption>,
    /// Master switch for the four `P-*` gateway headers. When
    /// unchecked the headers are not added to forwarded requests —
    /// their names are still stripped, so a client can never
    /// impersonate them.
    pub pgl_headers_enabled: bool,
    /// The first-level header carrying the visitor's IP. Empty when
    /// not configured.
    pub client_ip_header: &'a str,
    /// The first-level header carrying the country code. Empty when
    /// not configured.
    pub client_country_header: &'a str,
    /// The first-level header carrying the region code. Empty when
    /// not configured.
    pub client_region_header: &'a str,
    /// The global default of the origin guard: whether a site that
    /// does not override it refuses requests whose TCP peer is
    /// outside its allowlist.
    pub origin_guard_enabled: bool,
    /// The state of every provider's published range list.
    pub provider_ranges: Vec<ProviderRangeStatus>,
    /// The total number of origin-guard rejections, across every
    /// provider.
    pub guard_rejections: u64,
    /// RFC-3339 timestamp of the last successful update. Shown as
    /// a small "Last updated" line under the form so operators can
    /// tell at a glance how stale the config is.
    pub updated_at: String,
    /// The node's own version of the global configuration (issue
    /// #273).
    pub revision: i64,
    /// The version the dashboard last pushed. The two differ once
    /// something changed the configuration locally.
    pub synced_revision: i64,
    /// The log-retention settings (issue #406).
    ///
    /// The four values live on the `system_config` row, so the card
    /// belongs to the gateway panel: one row, one form, one POST
    /// endpoint.
    pub log_retention: LogRetentionView,
    /// The IP reputation settings (issue #141).
    ///
    /// The settings live in the database, not in `ngx.yml` — the only
    /// credential they carry is a provider API key.
    pub badbots: BadbotsSettingsView,
    /// The dashboard API's connection settings (issue #185).
    pub dashboard: DashboardApiView,
    /// The dashboard channel's connection status (issue #368).
    ///
    /// The status block is a fragment of its own — the panel polls it
    /// — so it is rendered from a view of its own and not from the
    /// settings view.
    pub dashboard_status: DashboardStatusView,
    /// The tab the page shows: `"gateway"`, `"reputation"` or
    /// `"dashboard"`.
    ///
    /// The value is decided on the server — the tab bar is a set of
    /// links, so the page that comes back is the one the operator
    /// asked for.
    pub active_tab: &'a str,
    /// `Some(msg)` when the **gateway** panel is re-rendered after a
    /// failed POST; `None` on the initial GET and on a successful
    /// POST (which 302s back to this URL).
    pub error: Option<&'a str>,
    /// The error of the **IP reputation** panel, when its own form
    /// was rejected. A page with three forms needs one slot per
    /// form, or the message ends up in a panel the operator did not
    /// submit.
    pub badbots_error: Option<&'a str>,
    /// The error of the **dashboard** panel, when its own form was
    /// rejected.
    pub dashboard_error: Option<&'a str>,
    /// Active-nav tag, always `"settings"`.
    pub active_nav: &'a str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

/// The log-retention settings as the settings page renders them
/// (issue #406).
///
/// The three retentions are counted in days and the cleanup interval
/// in seconds — the unit the row stores them in.
#[derive(Clone, Debug)]
pub struct LogRetentionView {
    /// How many days of access-log files are kept.
    pub access_retention_days: u32,
    /// How many days of bot-log files are kept.
    pub bot_retention_days: u32,
    /// How many days of referer-log files are kept.
    pub referer_retention_days: u32,
    /// How often the cleanup worker sweeps the directories, in
    /// seconds.
    pub cleanup_interval_secs: u64,
    /// The largest retention the form accepts, in days.
    ///
    /// The bound lives in the parser
    /// (`MAX_RETENTION_DAYS`); the template takes it from here so
    /// that the form and the server share one number.
    pub max_retention_days: u32,
    /// The three directories the retention applies to.
    pub dirs: LogDirsView,
}

/// The three log directories, as the card names them.
///
/// The paths come from the YAML configuration — the card shows them
/// read-only, because the operator cannot move a log directory from
/// the settings page.
#[derive(Clone, Debug)]
pub struct LogDirsView {
    /// The access log's directory.
    pub access: String,
    /// The bot log's directory.
    pub bot: String,
    /// The referer log's directory.
    pub referer: String,
}

/// The IP reputation settings as the settings page renders them.
///
/// The API keys are **not** part of this view: the form shows whether
/// a key is configured and takes a new one to replace it. The stored
/// key is never rendered back.
#[derive(Clone, Debug)]
pub struct BadbotsSettingsView {
    /// Whether the reputation check runs.
    pub enabled: bool,
    /// The evidence policy — `"strict"` or `"lenient"`.
    pub evidence_policy: &'static str,
    /// Whether an AbuseIPDB key is configured.
    pub abuseipdb_key_configured: bool,
    /// Whether a CrowdSec key is configured.
    pub crowdsec_key_configured: bool,
    /// RFC-3339 timestamp of the last successful update.
    pub updated_at: String,
    /// The node's own version of the reputation configuration
    /// (issue #273).
    pub revision: i64,
    /// The version the dashboard last pushed. The two differ once
    /// something changed the configuration locally.
    pub synced_revision: i64,
}

/// The dashboard channel's settings as the settings page renders them
/// (issue #185, reworked by issue #262, reworked again by issue #364,
/// issue #366 and issue #368).
///
/// The credentials are rendered **in cleartext**: the operator has to
/// be able to read the node key the gateway generated and the access
/// token the dashboard handed them. The page that carries them is
/// served with `Cache-Control: no-store`.
#[derive(Clone)]
pub struct DashboardApiView {
    /// The id this node is known by in the dashboard: the machine's
    /// hostname, read at runtime.
    pub node_id: String,
    /// The dashboard's API base address, as the operator configured
    /// it. Empty means "the built-in default is in force".
    pub dash_api: String,
    /// The dashboard's API base address in force — the configured one,
    /// or the built-in default.
    pub effective_dash_api: String,
    /// The node key, in cleartext — the node's own credential on the
    /// channel.
    ///
    /// It is shown as **text**, not as a field: the operator cannot
    /// type a key any more (issue #368) — the gateway generates it,
    /// and the operator may only rotate it.
    pub node_key: String,
    /// Whether a node key is configured.
    pub has_node_key: bool,
    /// The organisation's access token, in cleartext — the enrolment
    /// token the dashboard issued.
    pub access_token: String,
    /// Whether the operator may rotate the node key.
    ///
    /// A rotation without an access token would lock the node out of
    /// its own channel: the dashboard cannot enrol the new key, and
    /// the old one is gone from the database (issue #368).
    pub can_rotate: bool,
    /// Whether the node runs in the **cluster** mode (issue #371).
    ///
    /// A cluster node dials the dashboard and shares its certificates
    /// with the fleet; a standalone node does neither.
    pub is_cluster: bool,
    /// Whether the address in force puts the channel on the wire in
    /// clear text — a plain-HTTP address that leaves the machine.
    ///
    /// The protocol does not forbid such an address (issue #366), but
    /// the operator has to be told: the credentials **and** the command
    /// stream travel in clear text there.
    pub plaintext_remote: bool,
    /// The notice of the last action, if any — the text the panel
    /// shows.
    ///
    /// The admin UI has no flash mechanism (issue #368): the success
    /// of a save, a rotation or a manual reconnect travels in the
    /// query string of the redirect, and the panel reads it back.
    pub notice: Option<String>,
}

/// The view without the credentials.
///
/// The node key and the access token are in cleartext in this view, so
/// a `{:?}` must not put either of them into a log line: every field
/// but the two credentials is printed, and the credentials are
/// reported as present or not.
impl std::fmt::Debug for DashboardApiView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DashboardApiView")
            .field("node_id", &self.node_id)
            .field("dash_api", &self.dash_api)
            .field("effective_dash_api", &self.effective_dash_api)
            .field("node_key", &"<redacted>")
            .field("has_node_key", &self.has_node_key)
            .field("access_token", &"<redacted>")
            .field("can_rotate", &self.can_rotate)
            .field("plaintext_remote", &self.plaintext_remote)
            .field("notice", &self.notice)
            .finish()
    }
}

/// The dashboard channel's connection status, as the status block
/// shows it (issue #368).
///
/// The block is polled by htmx: the operator must not have to reload
/// the page to see the channel come up. The same view is rendered
/// into the page and served as the polled fragment.
#[derive(Clone, Debug)]
pub struct DashboardStatusView {
    /// Where the channel is: offline, connecting or online.
    pub state: ChannelState,
    /// When the last successful handshake happened. Empty when there
    /// was none yet.
    pub last_handshake_at: String,
    /// The last error the channel ran into. Empty when there was
    /// none.
    pub last_error: String,
    /// Whether the channel has anything to dial with at all.
    ///
    /// Without a credential the node does not dial: the block says so
    /// instead of showing a channel that is merely down.
    pub configured: bool,
}

impl DashboardStatusView {
    /// Whether the channel holds a verified subscription.
    pub fn is_online(&self) -> bool {
        self.state.is_online()
    }

    /// Whether the channel is dialing.
    pub fn is_connecting(&self) -> bool {
        self.state == ChannelState::Connecting
    }
}

/// The connection status block — the fragment the panel polls.
///
/// The template is rendered twice: into the settings page and on its
/// own, for the poll. The fields are named the way the settings page
/// names them, so the page can `{% include %}` the fragment.
#[derive(Template)]
#[template(path = "views/settings/_dashboard_status.html")]
pub struct DashboardStatusTemplate {
    /// The status, as the block shows it.
    pub dashboard_status: DashboardStatusView,
    /// The interface language this block is rendered in.
    pub lang: Lang,
}
