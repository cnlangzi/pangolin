//! Domains templates — list, new, edit, site_domains, table view, form fields view.
//!
//! The domain form has four templates — the new page, the edit page,
//! the wide shell and the narrow shell (the modal of the site's domain
//! page) — and every one of them renders the same fields. Askama
//! resolves `self.field` against the struct that includes the
//! fragment, so each of the four structs carries the whole set of
//! fields and methods; the `domain_form_template!` macro writes that
//! set once. See the macro's own comment below.

use askama::Template;

use std::borrow::Cow;

use crate::i18n::Lang;
use pangolin_core::types::{DnsProvider, Domain, Site};

/// True if the form's `challenge_kind_value` matches the given kind.
/// The empty string is treated as "auto" (the planner's NULL default)
/// so the "Auto" dropdown option is selected by default on a fresh
/// form. The 4-arm match is shared across the three template impls.
pub(super) fn is_challenge_kind_selected(value: &str, kind: &str) -> bool {
    let current = if value.is_empty() { "auto" } else { value };
    current == kind
}

/// `http-01` must be disabled when the domain is a wildcard
/// (issue #55 / RFC 8555 §8.3). The new form has no domain yet, so
/// this returns `false` (`None` → not a wildcard). The edit form
/// passes the PK through; if it starts with `*.`, http-01 is not
/// allowed.
pub(super) fn http01_disabled_for(edit_domain: Option<&str>) -> bool {
    edit_domain.map(|d| d.starts_with("*.")).unwrap_or(false)
}

// ─── List page (GET /domains) ──────────────────────────────────────────────────

#[derive(Template)]
#[template(path = "pages/domains/list.html")]
pub struct DomainsListTemplate<'a> {
    pub domains: Vec<Domain>,
    pub sites: Vec<Site>,
    pub active_nav: &'a str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

impl<'a> DomainsListTemplate<'a> {
    /// URL-encoded `domain` for use inside `href="..."` attributes in
    /// the included `views/domains/_table.html` partial. Wildcard
    /// domains (`*.example.com`) and any other name with URL-reserved
    /// characters must be percent-encoded for the Edit link
    /// (`/domains/{domain}/edit`).
    pub fn domain_encoded(&self, domain: &str) -> String {
        crate::templates::domains::domain_encoded(domain)
    }
}

// ─── The domain form ──────────────────────────────────────────────────────────
//
// The domain form has four templates: the new page, the edit page, the
// wide shell (`views/domains/_form_fields.html`) and the narrow shell
// (`views/domains/_form_fields_narrow.html` — the modal of the site's
// domain page). All four render the **same** fields, so that the page
// and the modal cannot drift apart (issue #386).
//
// Askama resolves `self.field` against the struct that includes the
// fragment, so every one of the four structs has to carry the whole set
// of fields and the whole set of methods. The macro below writes that
// set once — the same shape the sites form spells out three times, but
// four times over would be too much copy-paste to review.

/// The fields of the domain form, and the methods its templates read.
///
/// `$path` is the template the struct renders.
macro_rules! domain_form_template {
    ($name:ident, $path:literal) => {
        #[derive(Template)]
        #[template(path = $path)]
        pub struct $name<'a> {
            pub sites: Vec<Site>,
            /// Available DNS providers, for the DNS-01 association dropdown.
            pub dns_providers: Vec<DnsProvider>,
            pub error: Option<&'a str>,
            pub active_nav: &'a str,
            /// When set, the site dropdown is pre-selected to this value
            /// (used when creating from a site sub-page).
            pub preselected_site: Option<String>,
            /// Flattened preselected site name for template convenience.
            pub preselected_site_name: Option<String>,
            /// Pre-selected DNS provider name (from editing an existing domain).
            pub dns_provider_value: String,
            /// Whether the auto_issue checkbox should render as checked.
            pub auto_issue_checked: bool,
            /// The domain being edited — `None` on the "new" form. It is
            /// the primary key, so the edit form renders it read-only.
            pub edit_domain: Option<String>,
            pub current_auto_issue: bool,
            /// Whether the `enabled` checkbox should render as checked.
            pub enabled_checked: bool,
            /// Pre-selected challenge kind (issue #55). One of
            /// `"auto"` (NULL — the planner picks), `"http-01"`,
            /// `"dns-01"`, `"dns-persist-01"`. Empty string means
            /// "auto" (the default).
            pub challenge_kind_value: String,
            /// `"create"` on the new page, `"update"` on the edit page.
            pub action: &'a str,
            /// The tab that is open (issue #386): `basic` or `cert`.
            pub active_tab: &'a str,
            /// The interface language this page is rendered in.
            pub lang: Lang,
        }

        impl<'a> $name<'a> {
            /// The URL the form posts to.
            ///
            /// The edit form posts to the API endpoint the domain row
            /// lives behind; the `tab` rides along so a failed
            /// submission comes back to the panel the operator was on.
            pub fn form_action(&self) -> String {
                if let Some(domain) = &self.edit_domain {
                    return format!(
                        "/api/domains/{}/edit?tab={}",
                        urlencoding::encode(domain),
                        self.active_tab
                    );
                }
                if self.preselected_site_name.is_some() {
                    // The modal of a site's domain page.
                    return "/api/domains".to_string();
                }
                format!("/domains/new?tab={}", self.active_tab)
            }

            /// The label of the submit button.
            pub fn submit_label(&self) -> Cow<'static, str> {
                if self.action == "update" {
                    self.lang.t("common.update")
                } else {
                    self.lang.t("common.create")
                }
            }

            /// The URL of one tab of the form (issue #386).
            ///
            /// Every tab is a real link, so the page works without
            /// JavaScript and a deep link survives a refresh.
            pub fn tab_url(&self, tab: &str) -> String {
                if let Some(domain) = &self.edit_domain {
                    return format!("/domains/{}/edit?tab={}", urlencoding::encode(domain), tab);
                }
                format!("/domains/new?tab={tab}")
            }

            /// Returns true if the given site name matches the preselected site.
            pub fn is_site_preselected(&self, site_name: &str) -> bool {
                self.preselected_site_name.as_deref() == Some(site_name)
            }

            pub fn lock_site(&self) -> bool {
                self.edit_domain.is_some() || self.preselected_site_name.is_some()
            }
            pub fn lock_domain(&self) -> bool {
                self.edit_domain.is_some()
            }
            pub fn is_dns_provider_selected(&self, name: &str) -> bool {
                self.dns_provider_value == name
            }
            /// True if the given challenge kind matches the form's current
            /// selection. The empty string is treated as "auto" (NULL).
            pub fn is_challenge_kind_selected(&self, kind: &str) -> bool {
                is_challenge_kind_selected(&self.challenge_kind_value, kind)
            }
            /// `http-01` must be disabled when the domain is a wildcard
            /// (issue #55 / RFC 8555 §8.3). The new form has no domain
            /// yet, so the option starts enabled and the inline script
            /// in the certificate fields toggles it as the operator
            /// types.
            pub fn http01_disabled(&self) -> bool {
                http01_disabled_for(self.edit_domain.as_deref())
            }
            pub fn edit_domain_value(&self) -> &str {
                self.edit_domain.as_deref().unwrap_or("")
            }
            pub fn preselected_site_name_value(&self) -> &str {
                self.preselected_site_name.as_deref().unwrap_or("")
            }
            pub fn enabled_checked(&self) -> bool {
                self.enabled_checked
            }
            /// Where the operator lands after a successful submit.
            pub fn next_redirect(&self) -> String {
                if let Some(site) = &self.preselected_site_name {
                    return format!("/site/{}/domains", site);
                }
                "/domains".to_string()
            }
        }
    };
}

// ─── New page (GET /domains/new) ───────────────────────────────────────────────

domain_form_template!(DomainsNewTemplate, "pages/domains/new.html");

// ─── Edit page (GET /domains/{domain}/edit) ────────────────────────────────────

domain_form_template!(DomainsEditTemplate, "pages/domains/edit.html");

// ─── Form fields view (the wide shell, shared by new + edit) ───────────────────

domain_form_template!(DomainsFormFieldsView, "views/domains/_form_fields.html");

// ─── The narrow shell — the modal of the site's domain page ────────────────────

domain_form_template!(
    DomainsFormNarrowView,
    "views/domains/_form_fields_narrow.html"
);

// ─── The two field fragments ──────────────────────────────────────────────────
//
// The shells include them, so askama resolves their `self.*` against the
// shell's struct; the structs below register the two fragments with
// askama, the way every other form fragment of the tree is registered.

domain_form_template!(DomainsFieldsView, "views/domains/_fields.html");

domain_form_template!(DomainsCertFieldsView, "views/domains/_cert_fields.html");

// ─── Site-specific domains page (GET /site/{name}/domains) ────────────────────

#[derive(Template)]
#[template(path = "pages/domains/site_domains.html")]
pub struct SiteDomainsTemplate {
    pub site: Site,
    pub domains: Vec<Domain>,
    pub sites: Vec<Site>,
    pub active_nav: &'static str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

impl SiteDomainsTemplate {
    /// URL-encoded `site.name` for use inside `href="..."` attributes.
    /// Site names are the natural primary key, but they can contain
    /// spaces, dots, hyphens, etc.; embedding them raw in a query
    /// string produces invalid links for anything outside
    /// `[A-Za-z0-9_-]`. Encoding at render time keeps the template
    /// declarative and the URL well-formed.
    pub fn site_name_encoded(&self) -> String {
        urlencoding::encode(&self.site.name).into_owned()
    }
}

// ─── Table view (HTMX partial) ────────────────────────────────────────────────
//
// `views/domains/_table.html` is only `{% include %}`-d by
// `pages/domains/list.html`, so askama resolves `self.*` against the
// `DomainsListTemplate` parent. The struct only exists to register the
// template path with askama; the `domain_encoded` helper is provided by
// `DomainsListTemplate`.

/// Shared URL-encoder for `domain` names. Wildcard domains
/// (`*.example.com`) and any other name with URL-reserved characters
/// must be percent-encoded for the Edit link
/// (`/domains/{domain}/edit`).
fn domain_encoded(domain: &str) -> String {
    urlencoding::encode(domain).into_owned()
}

#[derive(Template)]
#[template(path = "views/domains/_table.html")]
pub struct DomainsTableView<'a> {
    pub domains: Vec<Domain>,
    pub active_nav: &'a str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}

impl<'a> DomainsTableView<'a> {
    /// URL-encoded `domain.domain` for use inside `href="..."` attributes.
    pub fn domain_encoded(&self, domain: &str) -> String {
        crate::templates::domains::domain_encoded(domain)
    }
}

// ─── Site-specific table view (HTMX partial for /api/site/{name}/domains) ────

#[derive(Template)]
#[template(path = "views/domains/_site_table.html")]
pub struct SiteDomainsTableView<'a> {
    pub domains: Vec<Domain>,
    pub site_name: &'a str,
    pub active_nav: &'a str,
    /// The interface language this page is rendered in.
    pub lang: Lang,
}
