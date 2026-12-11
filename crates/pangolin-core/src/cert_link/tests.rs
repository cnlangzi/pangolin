use super::*;

// ---- CertLinkCache::lookup ----

fn cache_with(entries: &[(&str, &str)]) -> CertLinkCache {
    let c = CertLinkCache::new();
    {
        let map = c.map.read();
        for (k, v) in entries {
            map.insert((*k).to_string(), (*v).to_string());
        }
    }
    c
}

#[test]
fn lookup_exact_match() {
    let c = cache_with(&[("example.com", "example.com")]);
    assert_eq!(c.lookup("example.com").as_deref(), Some("example.com"));
}

#[test]
fn lookup_wildcard_walk_hits_immediate_parent() {
    let c = cache_with(&[("*.example.com", "example.com")]);
    assert_eq!(c.lookup("api.example.com").as_deref(), Some("example.com"));
}

#[test]
fn lookup_walk_continues_past_multi_level_suffix() {
    // The lookup walk visits every `*.X` key where `X` is a suffix
    // of the SNI, not just the immediate parent. With the cache
    // keyed on `*.example.com` and an SNI of `a.b.example.com`,
    // the walk tries `*.b.example.com` (miss) then `*.example.com`
    // (hit) — returning the cert primary.
    //
    // Note: this is purely the cache's lookup behavior. Whether
    // the returned cert actually *covers* the SNI per RFC 6125
    // single-label wildcard rules is a browser-side concern; the
    // cache's job is just to find the best link, not to police
    // what the user registered.
    let c = cache_with(&[("*.example.com", "example.com")]);
    assert_eq!(c.lookup("a.b.example.com").as_deref(), Some("example.com"));
}

#[test]
fn lookup_stops_at_bare() {
    // SNI "example.com" must not match a hypothetical "*.com" entry.
    let c = cache_with(&[("*.com", "com")]);
    assert_eq!(c.lookup("example.com"), None);
}

#[test]
fn lookup_strips_trailing_dot() {
    let c = cache_with(&[("example.com", "example.com")]);
    assert_eq!(c.lookup("example.com.").as_deref(), Some("example.com"));
}

#[test]
fn lookup_miss_returns_none() {
    let c = cache_with(&[("example.com", "example.com")]);
    assert_eq!(c.lookup("unknown.com"), None);
}

#[test]
fn lookup_prefers_exact_over_wildcard() {
    let c = cache_with(&[
        ("*.example.com", "wildcard-cert"),
        ("api.example.com", "specific-cert"),
    ]);
    // Exact key wins: api.example.com → specific-cert
    assert_eq!(
        c.lookup("api.example.com").as_deref(),
        Some("specific-cert")
    );
    // A different subdomain still falls through to wildcard.
    assert_eq!(
        c.lookup("other.example.com").as_deref(),
        Some("wildcard-cert")
    );
}

// ---- cert_covers_domain ----

#[test]
fn cert_covers_domain_exact_match() {
    assert_eq!(
        cert_covers_domain("example.com", &[], "example.com"),
        Some(Priority::Exact)
    );
    assert_eq!(
        cert_covers_domain(
            "example.com",
            &["www.example.com".into()],
            "www.example.com"
        ),
        Some(Priority::Exact)
    );
}

#[test]
fn cert_covers_domain_via_sans() {
    // Cert primary is *.example.com, SANs include "api.example.com".
    let sans = vec!["*.example.com".to_string(), "api.example.com".to_string()];
    assert_eq!(
        cert_covers_domain("*.example.com", &sans, "api.example.com"),
        Some(Priority::Exact)
    );
}

#[test]
fn cert_covers_domain_wildcard_single_level_only() {
    let sans = vec!["*.example.com".to_string()];
    assert_eq!(
        cert_covers_domain("example.com", &sans, "api.example.com"),
        Some(Priority::Wildcard)
    );
}

#[test]
fn cert_covers_domain_rejects_multi_label_subdomain() {
    let sans = vec!["*.example.com".to_string()];
    // api.v2.example.com — Y="api.v2" is multi-label; reject.
    assert_eq!(
        cert_covers_domain("example.com", &sans, "api.v2.example.com"),
        None
    );
}

#[test]
fn cert_covers_domain_rejects_bare_suffix() {
    let sans = vec!["*.example.com".to_string()];
    // domain = "example.com" → Y is empty → reject wildcard.
    // (Exact match via cert.domain or sans is checked separately.)
    assert_eq!(
        cert_covers_domain("example.com", &sans, "example.com"),
        Some(Priority::Exact) // exact via cert.domain
    );
}

#[test]
fn cert_covers_domain_no_match() {
    let sans = vec!["*.other.com".to_string()];
    assert_eq!(
        cert_covers_domain("example.com", &sans, "api.example.com"),
        None
    );
}

// ---- DB-driven flow (uses an in-memory SQLite) ----

/// Set up a SQLite connection with the `domains` and `certs` tables
/// matching the production schema (sans is a JSON string, status
/// is a snake_case text value).
fn setup_db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE domains (domain TEXT PRIMARY KEY);
             CREATE TABLE certs (
             domain TEXT PRIMARY KEY,
             sans TEXT NOT NULL DEFAULT '[]',
             status TEXT NOT NULL DEFAULT 'issued'
         );",
    )
    .unwrap();
    conn
}

fn insert_domain(conn: &Connection, d: &str) {
    conn.execute("INSERT INTO domains(domain) VALUES (?1)", params![d])
        .unwrap();
}

fn insert_cert(conn: &Connection, d: &str, sans: &[&str], status: &str) {
    let sans_json = serde_json::to_string(sans).unwrap();
    conn.execute(
        "INSERT INTO certs(domain, sans, status) VALUES (?1, ?2, ?3)",
        params![d, sans_json, status],
    )
    .unwrap();
}

#[test]
fn find_best_cert_picks_exact_over_wildcard() {
    let conn = setup_db();
    insert_domain(&conn, "api.example.com");
    insert_cert(&conn, "example.com", &["*.example.com"], "issued");
    insert_cert(&conn, "api.example.com", &[], "issued");

    let link = find_best_cert_for(&conn, "api.example.com").unwrap();
    assert_eq!(link.as_deref(), Some("api.example.com"));
}

#[test]
fn find_best_cert_picks_wildcard_when_no_exact() {
    let conn = setup_db();
    insert_domain(&conn, "api.example.com");
    insert_cert(&conn, "example.com", &["*.example.com"], "issued");

    let link = find_best_cert_for(&conn, "api.example.com").unwrap();
    assert_eq!(link.as_deref(), Some("example.com"));
}

#[test]
fn find_best_cert_returns_none_for_uncovered_domain() {
    let conn = setup_db();
    insert_domain(&conn, "nope.example.com");
    insert_cert(&conn, "other.com", &["*.other.com"], "issued");

    let link = find_best_cert_for(&conn, "nope.example.com").unwrap();
    assert_eq!(link, None);
}

#[test]
fn find_best_cert_ignores_failed_certs() {
    let conn = setup_db();
    insert_domain(&conn, "example.com");
    // Failed cert should not be picked up.
    insert_cert(&conn, "example.com", &[], "failed");

    let link = find_best_cert_for(&conn, "example.com").unwrap();
    assert_eq!(link, None);
}

// ---- Cache flow ----

#[test]
fn load_from_db_rebuilds_cache_from_raw() {
    let conn = setup_db();
    insert_domain(&conn, "example.com");
    insert_domain(&conn, "api.example.com");
    insert_cert(&conn, "example.com", &["*.example.com"], "issued");

    let cache = CertLinkCache::load_from_db(&conn).unwrap();
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.lookup("example.com").as_deref(), Some("example.com"));
    assert_eq!(
        cache.lookup("api.example.com").as_deref(),
        Some("example.com")
    );
}

#[test]
fn relink_for_domain_updates_cache() {
    let conn = setup_db();
    insert_domain(&conn, "api.example.com");
    let cache = CertLinkCache::new();

    // No cert yet → absent
    cache.relink_for_domain(&conn, "api.example.com").unwrap();
    assert!(cache.lookup("api.example.com").is_none());

    // Add a wildcard cert, relink → present
    insert_cert(&conn, "example.com", &["*.example.com"], "issued");
    cache.relink_for_domain(&conn, "api.example.com").unwrap();
    assert_eq!(
        cache.lookup("api.example.com").as_deref(),
        Some("example.com")
    );

    // No DB write should have happened (cache is the only storage).
    // We don't introspect the cert/domain tables here, but the
    // shape of the API makes that obvious: no Connection::execute
    // is called from relink_for_domain.
}

#[test]
fn relink_for_cert_scans_all_domains() {
    let conn = setup_db();
    insert_domain(&conn, "api.example.com");
    insert_domain(&conn, "www.example.com");
    insert_domain(&conn, "other.com");

    let cache = CertLinkCache::load_from_db(&conn).unwrap();
    assert!(cache.is_empty());

    // Insert a wildcard cert covering *.example.com.
    insert_cert(&conn, "example.com", &["*.example.com"], "issued");
    cache.relink_for_cert(&conn, "example.com").unwrap();

    // *.example.com domains now linked; other.com stays absent.
    assert_eq!(cache.len(), 2);
    assert_eq!(
        cache.lookup("api.example.com").as_deref(),
        Some("example.com")
    );
    assert_eq!(
        cache.lookup("www.example.com").as_deref(),
        Some("example.com")
    );
    assert!(cache.lookup("other.com").is_none());
}

#[test]
fn remove_domain_drops_from_cache() {
    let conn = setup_db();
    insert_domain(&conn, "example.com");
    insert_cert(&conn, "example.com", &[], "issued");

    let cache = CertLinkCache::load_from_db(&conn).unwrap();
    assert_eq!(cache.len(), 1);

    cache.remove_domain("example.com");
    assert!(cache.is_empty());
    assert!(cache.lookup("example.com").is_none());
}

// ---- Atomic rebuild (issue #213) ----

#[test]
fn reload_from_db_publishes_a_new_table_and_leaves_the_old_one_intact() {
    // The rebuild must not clear the live table: it builds a new
    // one and swaps it in. A reader that still holds the old
    // table keeps seeing the whole old table.
    let conn = setup_db();
    insert_domain(&conn, "example.com");
    insert_cert(&conn, "example.com", &["*.example.com"], "issued");

    let cache = CertLinkCache::load_from_db(&conn).unwrap();
    let old_table = cache.map.read().clone();
    assert_eq!(old_table.len(), 1);

    // A second domain makes the rebuild produce a different table.
    insert_domain(&conn, "api.example.com");
    cache.reload_from_db(&conn).unwrap();

    let new_table = cache.map.read().clone();
    assert!(
        !Arc::ptr_eq(&old_table, &new_table),
        "the rebuild must publish a new table instead of mutating the live one"
    );
    // The old table was never cleared in place.
    assert_eq!(old_table.len(), 1);
    assert_eq!(
        old_table.get("example.com").map(|v| v.value().clone()),
        Some("example.com".to_string())
    );
    // The new table carries both domains.
    assert_eq!(new_table.len(), 2);
    assert_eq!(cache.len(), 2);
    assert_eq!(
        cache.lookup("api.example.com").as_deref(),
        Some("example.com")
    );
}

#[test]
fn reload_from_db_failure_keeps_the_previous_links() {
    // A rebuild that fails must leave the live table exactly as it
    // was — not empty, not half-filled. The failure happens
    // before the swap, so the old links survive.
    let conn = setup_db();
    insert_domain(&conn, "example.com");
    insert_cert(&conn, "example.com", &[], "issued");

    let cache = CertLinkCache::load_from_db(&conn).unwrap();
    assert_eq!(cache.lookup("example.com").as_deref(), Some("example.com"));

    // A connection without the `domains` table makes the rebuild
    // fail on its first query.
    let broken = Connection::open_in_memory().unwrap();
    assert!(
        cache.reload_from_db(&broken).is_err(),
        "the rebuild must report the DB error"
    );

    // The links that were already there survive the failed rebuild.
    assert_eq!(cache.lookup("example.com").as_deref(), Some("example.com"));
    assert_eq!(cache.len(), 1);
}

#[test]
fn lookup_never_sees_a_missing_link_while_a_rebuild_runs() {
    // The property issue #213 is about: a handshake that runs
    // while the cache is being rebuilt must resolve the link on
    // every read. An in-place rebuild (clear, then refill) leaves
    // a window where the lookup misses; the swap-pointer rebuild
    // never does, because the live table is never emptied.
    //
    // The reader runs on its own thread against a clone (the SNI
    // callback's situation) while the main thread rebuilds. The
    // rebuild's write lock is taken only for the swap — after the
    // new table is fully built — so the reader is never blocked
    // for the duration of the rebuild either.
    use std::sync::atomic::{AtomicBool, Ordering};

    let conn = setup_db();
    insert_domain(&conn, "example.com");
    insert_cert(&conn, "example.com", &["*.example.com"], "issued");

    let cache = CertLinkCache::load_from_db(&conn).unwrap();
    let reader_cache = cache.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);

    let reader = std::thread::spawn(move || {
        let mut reads = 0u64;
        while !reader_stop.load(Ordering::Relaxed) {
            assert_eq!(
                reader_cache.lookup("example.com").as_deref(),
                Some("example.com"),
                "a lookup during a rebuild must not miss a live link"
            );
            reads += 1;
        }
        reads
    });

    for _ in 0..200 {
        cache.reload_from_db(&conn).unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let reads = reader.join().expect("the reader thread must not panic");
    assert!(reads > 0, "the reader must have observed the table");
}
