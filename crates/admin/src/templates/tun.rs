//! Tunnels templates — list, new, edit, form fields view.
//!
//! Each struct has its own fields so the new.html and edit.html pages
//! can both include `views/tun/_form_fields.html` (askama renders the
//! include with the parent struct's context). `tun` is `None` on the
//! "new" page but is still a field so the shared fragment compiles.

use askama::Template;

use crate::i18n::Lang;
use chrono::{DateTime, Utc};
use pangolin_core::types::{Tun, TunErrorKind};

// ─── The recorded connection error (issue #285) ─────────────────────────────────

/// How much of the gateway's wording the row shows.
///
/// The whole text stays in the row's `title` attribute, so a long
/// technical reason never pushes the table apart and is still one
/// hover away.
const ERROR_TEXT_CHARS: usize = 120;

/// The label of a row's `last_error_kind`, in the page's language.
///
/// A kind outside the closed set — written by a gateway of another
/// version — is shown as it is: it is an identifier, not prose, and
/// guessing a translation for it would be worse than showing it.
fn error_kind_label(lang: Lang, tun: &Tun) -> String {
    match tun.last_error_kind.as_deref() {
        Some(kind) => match TunErrorKind::from_stored(kind) {
            // The match is exhaustive on purpose: a fifth kind does
            // not compile until it comes with its catalog key, and the
            // key is named literally so the catalog gate sees it.
            Some(known) => match known {
                TunErrorKind::TokenMismatch => lang.t("tunnels.error_kind.token_mismatch"),
                TunErrorKind::Expired => lang.t("tunnels.error_kind.expired"),
                TunErrorKind::Disabled => lang.t("tunnels.error_kind.disabled"),
                TunErrorKind::ProtocolVersion => lang.t("tunnels.error_kind.protocol_version"),
            }
            .into_owned(),
            None => kind.to_string(),
        },
        None => String::new(),
    }
}

/// The gateway's wording as the row shows it — cut to
/// [`ERROR_TEXT_CHARS`] characters.
fn error_text(tun: &Tun) -> String {
    let Some(text) = tun.last_error.as_deref() else {
        return String::new();
    };
    if text.chars().count() <= ERROR_TEXT_CHARS {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(ERROR_TEXT_CHARS).collect();
    cut.push('…');
    cut
}

/// The helpers the tun pages call from their templates.
///
/// Askama renders a method call as `self.method(..)`, so the shared
/// logic above hangs off both page structs instead of being spelled
/// twice in the templates.
trait TunErrorView {
    fn lang(&self) -> Lang;

    /// The label of `tun`'s error kind.
    fn error_kind_label(&self, tun: &Tun) -> String {
        error_kind_label(self.lang(), tun)
    }

    /// `tun`'s error text, cut for display.
    fn error_text(&self, tun: &Tun) -> String {
        error_text(tun)
    }
}

// ─── The live sessions (issue #291) ───────────────────────────────────────────

/// One live tunnel session, as the page shows it.
///
/// The pid and the host name are **reported by the client**: they are
/// diagnostics that tell two sessions of the same node apart, never
/// an identity. The page says so next to them.
#[derive(Clone, Debug)]
pub struct TunSessionView {
    /// The gateway's identity for the session.
    pub id: u64,
    /// The address the gateway saw the session come from.
    pub remote: String,
    /// The process id the **client reported**.
    pub client_pid: Option<u32>,
    /// The host name the **client reported**.
    pub client_hostname: Option<String>,
    /// The transport the session runs on — `quic` or `tcp`.
    pub transport: String,
    /// When the session registered.
    pub connected_at: DateTime<Utc>,
    /// Whether the session carries the traffic.
    pub is_active: bool,
}

/// One tunnel node and its live sessions.
#[derive(Clone, Debug)]
pub struct TunNodeView {
    /// The node's name.
    pub name: String,
    /// The node's live sessions, the Active one first.
    pub sessions: Vec<TunSessionView>,
}

// ─── List page (GET /tun) ──────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "pages/tun/list.html")]
pub struct TunnelsListTemplate<'a> {
    pub tuns: Vec<Tun>,
    /// The nodes that hold at least one live session (issue #291).
    pub nodes: Vec<TunNodeView>,
    pub active_nav: &'a str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

impl TunnelsListTemplate<'_> {
    /// The number of live sessions the node holds.
    ///
    /// Zero for a node that has none — the count is what tells the
    /// operator whether the node's "online" is one session or several
    /// (issue #291, R14).
    pub fn session_count(&self, name: &str) -> usize {
        self.nodes
            .iter()
            .find(|node| node.name == name)
            .map(|node| node.sessions.len())
            .unwrap_or(0)
    }
}

impl TunErrorView for TunnelsListTemplate<'_> {
    fn lang(&self) -> Lang {
        self.lang
    }
}

// ─── The sessions fragment (GET /api/tun/sessions) ─────────────────────────────

/// The live tunnel sessions, grouped by node (issue #291).
///
/// The fragment is rendered twice: into the `/tun` page, and on its
/// own for the page's poll. Both renderings carry the same markup, so
/// the desktop table and the mobile card always say the same thing.
#[derive(Template)]
#[template(path = "views/tun/_sessions.html")]
pub struct TunnelsSessionsView {
    /// The nodes that hold at least one live session.
    pub nodes: Vec<TunNodeView>,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

// ─── New page (GET /tun/new) ───────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "pages/tun/new.html")]
pub struct TunnelsNewTemplate<'a> {
    /// Always `None` for the "new" page. Present so the shared
    /// `views/tun/_form_fields.html` (which references `tun`) compiles
    /// in the new context.
    pub tun: Option<Tun>,
    pub action: &'a str,
    pub error: Option<&'a str>,
    pub active_nav: &'a str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

// ─── Edit page (GET /tun/edit?name=…) ──────────────────────────────────────────

#[derive(Template)]
#[template(path = "pages/tun/edit.html")]
pub struct TunnelsEditTemplate<'a> {
    pub tun: Option<Tun>,
    pub action: &'a str,
    pub error: Option<&'a str>,
    pub active_nav: &'a str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

impl TunErrorView for TunnelsEditTemplate<'_> {
    fn lang(&self) -> Lang {
        self.lang
    }
}

// ─── Form fields view (shared by new + edit) ──────────────────────────────────

#[derive(Template)]
#[template(path = "views/tun/_form_fields.html")]
pub struct TunnelsFormFieldsView<'a> {
    pub tun: Option<Tun>,
    pub action: &'a str,
    pub error: Option<&'a str>,
    pub active_nav: &'a str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

#[cfg(test)]
mod tests;
