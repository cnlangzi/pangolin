//! Tunnels templates — list, new, edit, form fields view.
//!
//! Each struct has its own fields so the new.html and edit.html pages
//! can both include `views/tun/_form_fields.html` (askama renders the
//! include with the parent struct's context). `tun` is `None` on the
//! "new" page but is still a field so the shared fragment compiles.

use askama::Template;

use crate::i18n::Lang;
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
            // The match is exhaustive on purpose: a sixth kind does
            // not compile until it comes with its catalog key, and the
            // key is named literally so the catalog gate sees it.
            Some(known) => match known {
                TunErrorKind::TokenMismatch => lang.t("tunnels.error_kind.token_mismatch"),
                TunErrorKind::Expired => lang.t("tunnels.error_kind.expired"),
                TunErrorKind::Disabled => lang.t("tunnels.error_kind.disabled"),
                TunErrorKind::ProtocolVersion => lang.t("tunnels.error_kind.protocol_version"),
                TunErrorKind::DuplicateName => lang.t("tunnels.error_kind.duplicate_name"),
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

// ─── List page (GET /tun) ──────────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "pages/tun/list.html")]
pub struct TunnelsListTemplate<'a> {
    pub tuns: Vec<Tun>,
    pub active_nav: &'a str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

impl TunErrorView for TunnelsListTemplate<'_> {
    fn lang(&self) -> Lang {
        self.lang
    }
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
mod tests {
    use super::*;

    use chrono::{TimeZone, Utc};

    /// A tun row carrying a recorded connection error.
    fn failing_tun() -> Tun {
        Tun {
            name: "office".into(),
            token: Some("the-token".into()),
            token_hash: None,
            enabled: true,
            online: false,
            registered_at: None,
            last_seen_at: None,
            expires_at: None,
            last_error: Some(
                "the tunnel node presented a token that does not match the stored one".into(),
            ),
            last_error_kind: Some("token_mismatch".into()),
            last_error_at: Some(Utc.with_ymd_and_hms(2026, 12, 8, 1, 45, 11).unwrap()),
            last_error_transport: Some("quic".into()),
        }
    }

    /// The list page shows the kind's label, the gateway's wording and
    /// the time of the failure — in the desktop table and in the mobile
    /// card (issue #285, R12).
    #[test]
    fn tun_list_page_shows_the_last_error() {
        let html = TunnelsListTemplate {
            tuns: vec![failing_tun()],
            active_nav: "tun",
            lang: Lang::En,
        }
        .render()
        .expect("the list page renders");

        // The kind's label, from the catalog.
        assert!(html.contains("token mismatch"), "{html}");
        // The gateway's own wording, twice — table and card.
        assert_eq!(
            html.matches("the tunnel node presented a token that does not match the stored one")
                .count(),
            4,
            "the table, the card and their two tooltips: {html}"
        );
        // The time it happened.
        assert!(html.contains("2026-12-08 01:45"), "{html}");
        // An offline tun with an error is an error, not "offline".
        assert!(html.contains(">error</span>"), "{html}");
        assert!(!html.contains(">offline</span>"), "{html}");
    }

    /// The edit page carries the same block (issue #285, R12).
    #[test]
    fn tun_edit_page_shows_the_last_error() {
        let html = TunnelsEditTemplate {
            tun: Some(failing_tun()),
            action: "update",
            error: None,
            active_nav: "tun",
            lang: Lang::En,
        }
        .render()
        .expect("the edit page renders");

        assert!(html.contains("token mismatch"), "{html}");
        assert!(
            html.contains("the tunnel node presented a token that does not match the stored one"),
            "{html}"
        );
        assert!(html.contains("2026-12-08 01:45"), "{html}");
    }

    /// A long reason is cut for the row, and the whole text stays in the
    /// tooltip (issue #285, R12).
    #[test]
    fn a_long_error_is_cut_and_the_whole_text_stays_in_the_title() {
        let long = "x".repeat(500);
        let mut tun = failing_tun();
        tun.last_error = Some(long.clone());
        let html = TunnelsListTemplate {
            tuns: vec![tun],
            active_nav: "tun",
            lang: Lang::En,
        }
        .render()
        .expect("the list page renders");

        assert!(
            html.contains(&format!("{}…", "x".repeat(ERROR_TEXT_CHARS))),
            "{html}"
        );
        assert!(html.contains(&format!("title=\"{long}\"")), "{html}");
    }

    /// A tun that never failed shows no error line (issue #285, R12).
    #[test]
    fn a_tun_without_an_error_shows_no_error_line() {
        let mut tun = failing_tun();
        tun.last_error = None;
        tun.last_error_kind = None;
        tun.last_error_at = None;
        tun.last_error_transport = None;
        let html = TunnelsListTemplate {
            tuns: vec![tun],
            active_nav: "tun",
            lang: Lang::En,
        }
        .render()
        .expect("the list page renders");
        assert!(!html.contains("token mismatch"), "{html}");
        assert!(html.contains(">offline</span>"), "{html}");
    }

    /// A kind the closed set does not carry is shown as it is — it is an
    /// identifier, not prose (issue #285).
    #[test]
    fn an_unknown_kind_is_shown_verbatim() {
        let mut tun = failing_tun();
        tun.last_error_kind = Some("some_future_kind".into());
        let html = TunnelsListTemplate {
            tuns: vec![tun],
            active_nav: "tun",
            lang: Lang::ZhCn,
        }
        .render()
        .expect("the list page renders");
        assert!(html.contains("some_future_kind"), "{html}");
    }
}
