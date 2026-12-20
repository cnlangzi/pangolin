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
    /// The IP reputation settings (issue #141).
    ///
    /// The settings live in the database, not in `ngx.yml` — the only
    /// credential they carry is a provider API key.
    pub badbots: BadbotsSettingsView,
    /// The dashboard API's connection settings (issue #185).
    pub dashboard: DashboardApiView,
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
/// (issue #185, reworked by issue #262, reworked again by issue #364
/// and issue #366).
///
/// The two credentials are rendered **in cleartext**: the operator
/// has to be able to read the node key the gateway generated — and to
/// correct it by hand when the dashboard issued one of its own. The
/// page that carries them is served with `Cache-Control: no-store`.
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
    pub node_key: String,
    /// Whether a node key is configured.
    pub has_node_key: bool,
    /// The organisation's access token, in cleartext — the enrolment
    /// token the dashboard issued.
    pub access_token: String,
    /// Whether an access token is configured.
    pub has_access_token: bool,
    /// Whether the address in force puts the channel on the wire in
    /// clear text — a plain-HTTP address that leaves the machine.
    ///
    /// The protocol does not forbid such an address (issue #366), but
    /// the operator has to be told: the credentials **and** the command
    /// stream travel in clear text there.
    pub plaintext_remote: bool,
    /// Whether the channel is up.
    pub online: bool,
    /// When the last successful handshake happened. Empty when there
    /// was none yet.
    pub last_handshake_at: String,
    /// The last error the channel ran into. Empty when there was
    /// none.
    pub last_error: String,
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
            .field("has_access_token", &self.has_access_token)
            .field("plaintext_remote", &self.plaintext_remote)
            .field("online", &self.online)
            .field("last_handshake_at", &self.last_handshake_at)
            .field("last_error", &self.last_error)
            .finish()
    }
}
