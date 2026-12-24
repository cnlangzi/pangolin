//! The shared site scope (issue #403).
//!
//! One type, one resolution rule: the referer reader and the access
//! reader must agree on what "this row belongs to that site" means.

use std::collections::HashMap;
use std::sync::Arc;

use super::*;
use crate::types::{HostMode, Site};
use chrono::Utc;

fn site(name: &str) -> Site {
    let now = Utc::now();
    Site {
        name: name.into(),
        backend: "http://127.0.0.1:8080".into(),
        enabled: true,
        created_at: now,
        updated_at: now,
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    }
}

/// The domain index of two sites: `web` owns `a.example.com` and the
/// wildcard `*.a.example.com`, `shop` owns `shop.example.net`.
fn index() -> HashMap<String, Arc<Site>> {
    let web = Arc::new(site("web"));
    let mut map = HashMap::new();
    map.insert("a.example.com".to_string(), web.clone());
    map.insert("*.a.example.com".to_string(), web);
    map.insert("shop.example.net".to_string(), Arc::new(site("shop")));
    map
}

/// The scope resolves an exact domain and a wildcard domain of the
/// same site — and nothing else.
#[test]
fn site_scope_matches_an_exact_and_a_wildcard_domain() {
    let scope = SiteScope::from_index("web", &index());
    assert!(
        scope.matches("a.example.com"),
        "the exact domain of the site must match"
    );
    assert!(
        scope.matches("x.a.example.com"),
        "the wildcard domain of the site must match"
    );
    assert!(
        !scope.matches("b.example.com"),
        "another site's domain must not match"
    );
    assert!(
        !scope.matches("shop.example.net"),
        "another site's domain must not match"
    );
}

/// A site that does not exist yields an empty scope, which matches no
/// row: the scope stays *on*, it just has nothing in it.
#[test]
fn site_scope_of_an_unknown_site_matches_nothing() {
    let scope = SiteScope::from_index("nope", &index());
    assert!(scope.domains.is_empty());
    assert!(!scope.matches("a.example.com"));
    assert!(!scope.matches("x.a.example.com"));
}

/// The scope carries only the selected site's own domains — the
/// router's map is never copied whole.
#[test]
fn site_scope_carries_only_the_selected_site() {
    let scope = SiteScope::from_index("web", &index());
    assert_eq!(scope.site, "web");
    assert_eq!(scope.domains.len(), 2);
    assert!(scope.domains.contains_key("a.example.com"));
    assert!(scope.domains.contains_key("*.a.example.com"));
    assert!(!scope.domains.contains_key("shop.example.net"));
}
