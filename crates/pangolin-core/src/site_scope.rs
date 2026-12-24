//! Site scope — the set of one site's own domain literals.
//!
//! The scope carries a *restricted* copy of the router's domain
//! index: only the selected site's own domain literals (exact FQDNs
//! and wildcard literals), each pointing at that site. A row belongs
//! to the site when its host resolves through that map — the same
//! [`site_of_host`] rule the router uses, so the request-time
//! decision and the query-time grouping can never drift.
//!
//! The map is small (one entry per domain of one site) and the
//! `Arc<Site>` clones are cheap, which is what makes it safe to hand
//! across the `spawn_blocking` boundary.
//!
//! The type is **shared**: the referer log's `RefererSiteFilter` is a
//! type alias of it, so the two readers cannot grow two copies of the
//! same rule.

use std::collections::HashMap;
use std::sync::Arc;

use crate::index::site_of_host;
use crate::types::Site;

/// Scope a query to one site's configured domains.
#[derive(Clone, Debug, Default)]
pub struct SiteScope {
    /// The site's name. Kept for display and for the admin URL.
    pub site: String,
    /// Domain index restricted to the site's own domains.
    pub domains: HashMap<String, Arc<Site>>,
}

impl SiteScope {
    /// Build the scope for `site` out of the router's domain index.
    ///
    /// A site with no configured domain yields an empty scope, which
    /// matches no row — the honest answer for "this site has no
    /// domains, so it received no traffic".
    pub fn from_index(site: &str, domain: &HashMap<String, Arc<Site>>) -> Self {
        let domains = domain
            .iter()
            .filter(|(_, s)| s.name == site)
            .map(|(d, s)| (d.clone(), s.clone()))
            .collect();
        Self {
            site: site.to_string(),
            domains,
        }
    }

    /// Does `host` belong to this site?
    pub fn matches(&self, host: &str) -> bool {
        site_of_host(&self.domains, host).is_some()
    }
}

#[cfg(test)]
mod tests;
