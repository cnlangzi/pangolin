use super::*;
use crate::types::{
    DnsProvider, DnsProviderKind, Domain, HostMode, Site, SystemConfig, Tun, TunErrorKind,
};

fn make_conn() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "foreign_keys", "ON").unwrap();
    // migrate() takes &mut, so we need a mutable binding here even
    // though we never mutate the binding itself after.
    let mut conn = conn;
    migrate(&mut conn).unwrap();
    conn
}

fn dt(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

/// The `api_config` table carries exactly the columns of the
/// outbound dashboard channel (issue #262, R10) — the node key and the
/// access token (issue #366) — and no instance id any more (issue
/// #364): the node id is the hostname, read at runtime.
///
/// The **order** of the columns is not pinned: SQLite appends a new
/// column at the end of the table, so the physical order follows the
/// append-only migrations. What matters is the set of columns — and
/// that the row type carries exactly the same six.
#[test]
fn the_api_config_table_has_the_outbound_channel_columns() {
    let conn = make_conn();
    let mut stmt = conn.prepare("PRAGMA table_info(api_config)").unwrap();
    let mut columns: Vec<String> = stmt
        .query_map([], |row| row.get(1))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    columns.sort();
    assert_eq!(
        columns,
        vec![
            "access_token",
            "dash_api",
            "id",
            "is_cluster",
            "node_key",
            "updated_at"
        ]
    );
}

/// The V21 migration derives the runtime mode from the facts the row
/// already carried (issue #371, R2).
///
/// A row with a node key or an access token was dialling the dashboard
/// before the migration, so it is a **cluster** node. A row without any
/// credential never dialled, so it stays **standalone**. The upgrade
/// changes no node's behaviour — the flag only records what was
/// already true.
#[test]
fn the_api_config_migration_derives_the_runtime_mode_from_the_existing_row() {
    let mut conn = Connection::open_in_memory().unwrap();
    crate::embedded_migrations::run_migrations_up_to(&mut conn, 20).unwrap();
    conn.execute(
        "INSERT INTO api_config (id, node_key, access_token, dash_api, updated_at)
         VALUES (1, 'the-node-key', '', 'https://dash.example.com/api/v1/',
                 '2026-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    crate::embedded_migrations::run_migrations_up_to(&mut conn, 21).unwrap();

    let row = get_api_config(&conn).unwrap().expect("the row survived");
    assert!(
        row.is_cluster,
        "a row that dialled the dashboard is a cluster node"
    );
    assert_eq!(row.node_key, "the-node-key");
    assert_eq!(row.dash_api, "https://dash.example.com/api/v1/");
}

/// A row without any credential stays standalone across the upgrade.
#[test]
fn the_api_config_migration_leaves_a_credential_less_row_standalone() {
    let mut conn = Connection::open_in_memory().unwrap();
    crate::embedded_migrations::run_migrations_up_to(&mut conn, 20).unwrap();
    conn.execute(
        "INSERT INTO api_config (id, node_key, access_token, dash_api, updated_at)
         VALUES (1, '', '', '', '2026-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    crate::embedded_migrations::run_migrations_up_to(&mut conn, 21).unwrap();

    let row = get_api_config(&conn).unwrap().expect("the row survived");
    assert!(
        !row.is_cluster,
        "a row that never dialled the dashboard stays standalone"
    );
}

/// A fresh node is a standalone node (issue #371, R1).
#[test]
fn ensure_api_config_seeds_a_standalone_node() {
    let conn = make_conn();
    let row = ensure_api_config(&conn).unwrap();
    assert!(!row.is_cluster, "a fresh node dials nobody");
    let stored = get_api_config(&conn).unwrap().expect("the row is there");
    assert!(
        !stored.is_cluster,
        "the seeded row really carries the standalone mode"
    );
}

/// The mode is a flag, not an enum: any non-zero integer is the
/// cluster mode (issue #371, R1).
#[test]
fn get_api_config_reads_any_non_zero_mode_as_cluster() {
    let conn = make_conn();
    ensure_api_config(&conn).unwrap();
    conn.execute("UPDATE api_config SET is_cluster = 2 WHERE id = 1", [])
        .unwrap();
    let row = get_api_config(&conn).unwrap().expect("the row is there");
    assert!(row.is_cluster, "a non-zero mode is the cluster mode");
}

/// The V16 migration keeps the instance id and drops the old
/// token's hash (issue #262, R10 and R11).
///
/// The old `token_hash` was a one-way hash: it cannot become the
/// token again, so the migration leaves the token empty and the
/// operator has to paste a new one into the "Dashboard" card.
///
/// The instance id is read from the column rather than through
/// [`get_api_config`]: V19 drops the column, so the row type no
/// longer carries it — but the migration itself is applied and may
/// not be edited.
#[test]
fn the_api_config_migration_keeps_the_instance_id_and_drops_the_hash() {
    let mut conn = Connection::open_in_memory().unwrap();
    crate::embedded_migrations::run_migrations_up_to(&mut conn, 15).unwrap();
    conn.execute(
        "INSERT INTO api_config
             (id, instance_id, token_hash, dashboard_port, dashboard_ip, enabled, updated_at)
         VALUES (1, 'the-instance', 'deadbeef', 443, '10.0.0.1', 1, '2026-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    crate::embedded_migrations::run_migrations_up_to(&mut conn, 16).unwrap();

    let instance_id: String = conn
        .query_row(
            "SELECT instance_id FROM api_config WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .expect("the row survived");
    assert_eq!(instance_id, "the-instance");
    // The row is read through the current row type, so the remaining
    // migrations are applied first: V19 drops the instance id, V20
    // drops the token and V21 adds the runtime mode.
    crate::embedded_migrations::run_migrations_up_to(&mut conn, 21).unwrap();
    let row = get_api_config(&conn).unwrap().expect("the row survived");
    assert_eq!(row.node_key, "", "the old hash cannot become the token");
    assert_eq!(row.dash_api, "", "the dash API is set by the operator");
}

/// The V19 migration drops the instance id and keeps the channel's
/// own state (issue #364).
///
/// The node id is the hostname now, so the column has nothing left to
/// store. The token, the dash API and the timestamp of the last
/// change are the channel's state and must survive the upgrade.
#[test]
fn the_api_config_migration_drops_the_instance_id_and_keeps_the_channel_state() {
    let mut conn = Connection::open_in_memory().unwrap();
    crate::embedded_migrations::run_migrations_up_to(&mut conn, 18).unwrap();
    conn.execute(
        "INSERT INTO api_config (id, instance_id, token, dash_api, updated_at)
         VALUES (1, 'the-instance', 'the-token', 'https://dash.example.com/api/v1/',
                 '2026-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    crate::embedded_migrations::run_migrations_up_to(&mut conn, 19).unwrap();

    let columns: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(api_config)").unwrap();
        stmt.query_map([], |row| row.get(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert!(
        !columns.contains(&"instance_id".to_string()),
        "the instance id column is gone: {columns:?}"
    );

    // V20 drops the token and adds the node key — the old shared
    // secret is dead, so it is not carried over (issue #366). V21
    // adds the runtime mode (issue #371).
    crate::embedded_migrations::run_migrations_up_to(&mut conn, 21).unwrap();
    let row = get_api_config(&conn).unwrap().expect("the row survived");
    assert_eq!(
        row.node_key, "",
        "the old token is dead — it is not carried over as the node key"
    );
    assert_eq!(row.dash_api, "https://dash.example.com/api/v1/");
    assert_eq!(row.updated_at, "2026-01-01T00:00:00Z");
}

/// The V20 migration drops the token and adds the node key and the
/// access token (issue #366).
///
/// The old shared token is **not** carried over: the dashboard does
/// not know it any more, and a node that presents it would be
/// refused — a node key the settings page cannot even clear.
#[test]
fn the_api_config_migration_drops_the_token_and_adds_the_node_key() {
    let mut conn = Connection::open_in_memory().unwrap();
    crate::embedded_migrations::run_migrations_up_to(&mut conn, 19).unwrap();
    conn.execute(
        "INSERT INTO api_config (id, token, dash_api, updated_at)
         VALUES (1, 'the-old-shared-token', 'https://dash.example.com/api/v1/',
                 '2026-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    crate::embedded_migrations::run_migrations_up_to(&mut conn, 21).unwrap();

    let mut stmt = conn.prepare("PRAGMA table_info(api_config)").unwrap();
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get(1))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        !columns.contains(&"token".to_string()),
        "the token column is gone: {columns:?}"
    );
    assert!(
        columns.contains(&"node_key".to_string()),
        "the node key column is there: {columns:?}"
    );
    assert!(
        columns.contains(&"access_token".to_string()),
        "the access token column is there: {columns:?}"
    );

    let row = get_api_config(&conn).unwrap().expect("the row survived");
    assert_eq!(
        row.node_key, "",
        "the old token is not carried over — the dashboard does not know it"
    );
    assert_eq!(
        row.access_token, "",
        "the access token is the operator's to fill in"
    );
    assert_eq!(row.dash_api, "https://dash.example.com/api/v1/");
    assert_eq!(row.updated_at, "2026-01-01T00:00:00Z");
}

/// The settings form writes **only** the columns it carries
/// (issue #366).
///
/// A form that does not mention the node key must not blank a key
/// the channel generated in the meantime: "keep the stored value"
/// means "do not write the column at all", not "write back what was
/// read".
#[test]
fn update_api_settings_writes_only_the_columns_it_carries() {
    let conn = make_conn();
    ensure_api_config(&conn).unwrap();
    update_api_settings(
        &conn,
        Some("the-node-key"),
        Some("the-access-token"),
        Some("https://dash.example.com/api/v1/"),
        None,
    )
    .unwrap();

    // A form that mentions the access token only.
    update_api_settings(&conn, None, Some("another-token"), None, None).unwrap();

    let row = get_api_config(&conn).unwrap().expect("the row survived");
    assert_eq!(
        row.node_key, "the-node-key",
        "a form that does not mention the node key must not touch it"
    );
    assert_eq!(row.access_token, "another-token");
    assert_eq!(
        row.dash_api, "https://dash.example.com/api/v1/",
        "a form that does not mention the address must not touch it"
    );
}

/// The runtime mode is written like every other optional column: the
/// form carries it or it does not (issue #371, R1).
#[test]
fn update_api_settings_writes_the_runtime_mode_only_when_it_carries_it() {
    let conn = make_conn();
    ensure_api_config(&conn).unwrap();

    update_api_settings(&conn, None, None, None, Some(true)).unwrap();
    let row = get_api_config(&conn).unwrap().expect("the row survived");
    assert!(row.is_cluster, "the mode was written");

    // A form that does not mention the mode keeps it.
    update_api_settings(&conn, Some("a-node-key"), None, None, None).unwrap();
    let row = get_api_config(&conn).unwrap().expect("the row survived");
    assert!(row.is_cluster, "the mode was kept");
    assert_eq!(row.node_key, "a-node-key");

    update_api_settings(&conn, None, None, None, Some(false)).unwrap();
    let row = get_api_config(&conn).unwrap().expect("the row survived");
    assert!(!row.is_cluster, "the mode was written back");
}

/// The channel's key generation never overwrites a key the operator
/// pasted in the meantime (issue #366).
#[test]
fn store_node_key_if_absent_does_not_overwrite_an_existing_key() {
    let conn = make_conn();
    ensure_api_config(&conn).unwrap();
    update_api_settings(&conn, Some("the-operator-key"), None, None, None).unwrap();

    assert!(
        !store_node_key_if_absent(&conn, "the-generated-key").unwrap(),
        "an existing key must not be overwritten"
    );
    let row = get_api_config(&conn).unwrap().expect("the row survived");
    assert_eq!(row.node_key, "the-operator-key");

    // And it does fill an empty column.
    update_api_settings(&conn, Some(""), None, None, None).unwrap();
    assert!(
        store_node_key_if_absent(&conn, "the-generated-key").unwrap(),
        "an empty column must be filled"
    );
    let row = get_api_config(&conn).unwrap().expect("the row survived");
    assert_eq!(row.node_key, "the-generated-key");
}

/// The per-site bot list round trips: what was written is what
/// comes back (issue #131).
#[test]
fn site_rate_limit_bots_round_trip() {
    let conn = make_conn();
    let bots: BTreeSet<String> = ["gptbot".to_string(), "ccbot".to_string()]
        .into_iter()
        .collect();
    set_site_rate_limit_bots(&conn, "a", &bots).unwrap();

    assert_eq!(get_site_rate_limit_bots(&conn, "a").unwrap(), bots);
    let all = list_site_rate_limit_bots(&conn).unwrap();
    assert_eq!(all.get("a"), Some(&bots));
    // A site without a row has an empty list.
    assert_eq!(
        get_site_rate_limit_bots(&conn, "b").unwrap(),
        BTreeSet::new()
    );
    assert!(!all.contains_key("b"));
}

/// Saving the list replaces it — the old ids are gone, not merged.
#[test]
fn setting_the_bot_list_replaces_it() {
    let conn = make_conn();
    let first: BTreeSet<String> = ["gptbot".to_string()].into_iter().collect();
    set_site_rate_limit_bots(&conn, "a", &first).unwrap();
    let second: BTreeSet<String> = ["ccbot".to_string()].into_iter().collect();
    set_site_rate_limit_bots(&conn, "a", &second).unwrap();
    assert_eq!(get_site_rate_limit_bots(&conn, "a").unwrap(), second);

    // An empty list empties the site's list.
    set_site_rate_limit_bots(&conn, "a", &BTreeSet::new()).unwrap();
    assert!(get_site_rate_limit_bots(&conn, "a").unwrap().is_empty());
}

/// Deleting a site removes its bot list — a site recreated under
/// the same name must not inherit the old list.
#[test]
fn deleting_a_site_removes_its_bot_list() {
    let conn = make_conn();
    upsert_site(
        &conn,
        &Site {
            name: "a".into(),
            backend: "http://127.0.0.1:8080".into(),
            enabled: true,
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
            host_mode: HostMode::Passthrough,
            host_custom: None,
            domain_count: 0,
        },
    )
    .unwrap();
    let bots: BTreeSet<String> = ["gptbot".to_string()].into_iter().collect();
    set_site_rate_limit_bots(&conn, "a", &bots).unwrap();
    assert!(delete_site(&conn, "a").unwrap());
    assert!(get_site_rate_limit_bots(&conn, "a").unwrap().is_empty());
}

#[test]
fn schema_applies_idempotently() {
    let mut conn = make_conn();
    // Calling migrate again should be a no-op (refinery skips applied migrations).
    migrate(&mut conn).unwrap();
}

#[test]
fn schema_version_table_tracks_applied_migrations() {
    #[allow(unused_mut)]
    let mut conn = make_conn();
    // refinery creates a `refinery_schema_history` table — verify
    // it's there and lists V1..V15 as applied. (V2 merges
    // tokens into tun; V3 stores token as sha256; V4 adds the
    // ACME-lifecycle columns on `certs` for issue #45; V5 adds
    // next_retry_at / error_class / attempt_count / order_url for
    // the per-row backoff schedule; V6 adds per-domain challenge_kind
    // for issue #55; V7 adds the system_config singleton; V8 adds
    // the gateway-header configuration for issue #115; V9 adds the
    // per-site rate limits + IP rules for issue #117; V10 adds the
    // per-site provider configuration + origin guard for issue #122;
    // V11 adds the per-site known-bot rate-limit list for issue #131;
    // V12 adds the badbots_config singleton for issue #141; V13
    // drops the list-refresh-interval setting for issue #151; V14
    // rewrites the per-site bot list for the removed crawlers; V15
    // adds the api_config singleton for issue #185; V16 rewrites it
    // for the outbound dashboard channel of issue #262; V17 adds the
    // revision counters of the two global singletons for issue #273;
    // V18 adds the tun row's last connection error for issue #285;
    // V19 drops the api_config instance id for issue #364; V20
    // renames the api_config token to the node key and adds the
    // access token for issue #366; V21 adds the node's runtime mode
    // for issue #371; V22 extends the provider values to the whole
    // registry for issue #378; V23 adds the log-retention columns
    // for issue #406.)
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM refinery_schema_history", [], |r| {
            r.get(0)
        })
        .expect("refinery_schema_history must exist after migrate()");
    assert_eq!(
        count, 23,
        "expected V1 + V2 + V3 + V4 + V5 + V6 + V7 + V8 + V9 + V10 + V11 + V12 + V13 + V14 + V15 + V16 + V17 + V18 + V19 + V20 + V21 + V22 + V23 to be applied"
    );

    // Verify V2 is recorded.
    let v2_present: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM refinery_schema_history WHERE version = 2",
            [],
            |r| r.get(0),
        )
        .expect("version column present");
    assert_eq!(v2_present, 1, "V2 (merge tokens into tun) must be applied");

    // Verify V4 is recorded.
    let v4_present: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM refinery_schema_history WHERE version = 4",
            [],
            |r| r.get(0),
        )
        .expect("version column present");
    assert_eq!(v4_present, 1, "V4 (cert status lifecycle) must be applied");
}

#[test]
fn sha256_hex_is_lowercase_64_chars() {
    // Empty input is the well-known sha256("") — regression pin.
    assert_eq!(
        sha256_hex(""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    // sha256("abc") — well-known.
    assert_eq!(
        sha256_hex("abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    // Length + character-class invariant.
    let h = sha256_hex("anything");
    assert_eq!(h.len(), 64);
    assert!(
        h.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
}

#[test]
fn backfill_populates_token_hash_for_legacy_rows() {
    // Simulate a v2 database with a tun whose `token` is cleartext
    // but `token_hash` is empty (the post-V3 starting state). The
    // backfill helper should compute sha256(token) and write it.
    let conn = make_conn();
    conn.execute(
        "INSERT INTO tun (name, token, enabled, online) VALUES (?1, ?2, 1, 0)",
        params!["legacy", "cleartext-credential"],
    )
    .unwrap();
    let n = backfill_tun_token_hashes(&conn).unwrap();
    assert_eq!(n, 1, "backfilled exactly the one legacy row");
    let stored: String = conn
        .query_row(
            "SELECT token_hash FROM tun WHERE name = 'legacy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, sha256_hex("cleartext-credential"));

    // Idempotent: a second call should skip the row because
    // `token_hash` is now non-empty.
    let n2 = backfill_tun_token_hashes(&conn).unwrap();
    assert_eq!(n2, 0, "no rows to backfill on second pass");
}

#[test]
fn upsert_tun_populates_token_hash_from_cleartext() {
    // Inserting a tun via the public API must end up with a
    // matching token_hash even if the caller didn't set it.
    let conn = make_conn();
    upsert_tun(
        &conn,
        &Tun {
            name: "auto".into(),
            token: Some("caller-supplied".into()),
            token_hash: None,
            enabled: true,
            online: false,
            registered_at: None,
            last_seen_at: None,
            expires_at: None,
            last_error: None,
            last_error_kind: None,
            last_error_at: None,
            last_error_transport: None,
        },
    )
    .unwrap();
    let back = get_tun(&conn, "auto").unwrap().unwrap();
    assert_eq!(
        back.token_hash.as_deref(),
        Some(sha256_hex("caller-supplied").as_str())
    );
}

#[test]
fn domains_v2_columns_exist_after_migrate() {
    // Regression: V1 (post-merge) must include the v2 columns on
    // `domains` (auto_issue, dns_provider) and the dns_providers
    // table. If a future refactor accidentally drops them, this
    // test catches it.
    #[allow(unused_mut)]
    let mut conn = make_conn();

    let mut stmt = conn
        .prepare("PRAGMA table_info(domains)")
        .expect("PRAGMA domains");
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        cols.contains(&"auto_issue".to_string()),
        "domains.auto_issue missing: {cols:?}"
    );
    assert!(
        cols.contains(&"dns_provider".to_string()),
        "domains.dns_provider missing: {cols:?}"
    );

    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='dns_providers'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(exists, 1, "dns_providers table must exist post-migrate");
}

#[test]
fn site_upsert_and_get() {
    let conn = make_conn();
    let s = Site {
        name: "app".into(),
        backend: "http://127.0.0.1:8080".into(),
        enabled: true,
        created_at: dt("2026-01-01T00:00:00+00:00"),
        updated_at: dt("2026-01-01T00:00:00+00:00"),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    upsert_site(&conn, &s).unwrap();
    let back = get_site(&conn, "app").unwrap().unwrap();
    assert_eq!(back.name, s.name);
    assert_eq!(back.backend, s.backend);
    assert!(back.enabled);
}

#[test]
fn site_upsert_overwrites() {
    let conn = make_conn();
    let s1 = Site {
        name: "app".into(),
        backend: "http://x:80".into(),
        enabled: true,
        created_at: dt("2026-01-01T00:00:00+00:00"),
        updated_at: dt("2026-01-01T00:00:00+00:00"),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    upsert_site(&conn, &s1).unwrap();
    let s2 = Site {
        backend: "https://y:443".into(),
        updated_at: dt("2026-02-01T00:00:00+00:00"),
        ..s1.clone()
    };
    upsert_site(&conn, &s2).unwrap();
    let back = get_site(&conn, "app").unwrap().unwrap();
    assert_eq!(back.backend, "https://y:443");
    // created_at preserved
    assert_eq!(back.created_at, s1.created_at);
}

#[test]
fn site_delete() {
    let conn = make_conn();
    let s = Site {
        name: "app".into(),
        backend: "http://x:80".into(),
        enabled: true,
        created_at: dt("2026-01-01T00:00:00+00:00"),
        updated_at: dt("2026-01-01T00:00:00+00:00"),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    upsert_site(&conn, &s).unwrap();
    assert!(delete_site(&conn, "app").unwrap());
    assert!(!delete_site(&conn, "app").unwrap());
}

#[test]
fn domain_upsert_and_list() {
    let conn = make_conn();
    let s = Site {
        name: "app".into(),
        backend: "http://x:80".into(),
        enabled: true,
        created_at: dt("2026-01-01T00:00:00+00:00"),
        updated_at: dt("2026-01-01T00:00:00+00:00"),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    upsert_site(&conn, &s).unwrap();
    let d = Domain {
        domain: "app.example.com".into(),
        site_name: "app".into(),
        enabled: true,
        auto_issue: false,
        dns_provider: None,
        challenge_kind: None,
        created_at: dt("2026-01-01T00:00:00+00:00"),
    };
    upsert_domain(&conn, &d).unwrap();
    let list = list_domains(&conn).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].domain, "app.example.com");
}

#[test]
fn domain_delete() {
    let conn = make_conn();
    let s = Site {
        name: "app".into(),
        backend: "http://x:80".into(),
        enabled: true,
        created_at: dt("2026-01-01T00:00:00+00:00"),
        updated_at: dt("2026-01-01T00:00:00+00:00"),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    upsert_site(&conn, &s).unwrap();
    let d = Domain {
        domain: "app.example.com".into(),
        site_name: "app".into(),
        enabled: true,
        auto_issue: false,
        dns_provider: None,
        challenge_kind: None,
        created_at: dt("2026-01-01T00:00:00+00:00"),
    };
    upsert_domain(&conn, &d).unwrap();
    assert!(delete_domain(&conn, "app.example.com").unwrap());
    assert!(!delete_domain(&conn, "app.example.com").unwrap());
}

#[test]
fn domain_challenge_kind_db_roundtrip_each_variant() {
    // Issue #55: V5 migration adds the `challenge_kind` column.
    // Each variant must round-trip cleanly through upsert +
    // get_domain + list_domains so the admin form value
    // survives a refresh. NULL is also exercised (the auto
    // default for pre-existing rows).
    let conn = make_conn();
    let s = Site {
        name: "app".into(),
        backend: "http://x:80".into(),
        enabled: true,
        created_at: dt("2026-01-01T00:00:00+00:00"),
        updated_at: dt("2026-01-01T00:00:00+00:00"),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    upsert_site(&conn, &s).unwrap();

    let cases: Vec<(&str, Option<ChallengeKind>)> = vec![
        ("none.example.com", None),
        ("http.example.com", Some(ChallengeKind::Http01)),
        ("dns.example.com", Some(ChallengeKind::Dns01)),
        ("persist.example.com", Some(ChallengeKind::DnsPersist01)),
    ];
    for (i, (name, kind)) in cases.iter().enumerate() {
        let d = Domain {
            domain: name.to_string(),
            site_name: "app".into(),
            enabled: true,
            auto_issue: true,
            dns_provider: if i == 0 { None } else { Some("main-cf".into()) },
            challenge_kind: *kind,
            created_at: dt("2026-01-01T00:00:00+00:00"),
        };
        upsert_domain(&conn, &d).unwrap();
    }

    // list_domains path.
    let listed = list_domains(&conn).unwrap();
    assert_eq!(listed.len(), 4);
    for (name, expected) in &cases {
        let row = listed.iter().find(|d| d.domain == *name).expect("row");
        assert_eq!(
            &row.challenge_kind, expected,
            "challenge_kind mismatch for {name}"
        );
    }

    // get_domain path (separate code path that also parses the
    // column).
    for (name, expected) in &cases {
        let row = get_domain(&conn, name).unwrap().expect("row");
        assert_eq!(
            &row.challenge_kind, expected,
            "get_domain mismatch for {name}"
        );
    }
}

#[test]
fn domain_challenge_kind_upsert_overwrites() {
    // Switching a domain from auto to explicit http-01 (and back)
    // must round-trip through ON CONFLICT(domain) DO UPDATE. The
    // UPSERT path is the only one operators can change a domain
    // after the initial save (there is no separate "update"
    // endpoint), so any bug here would silently lock the kind.
    let conn = make_conn();
    let s = Site {
        name: "app".into(),
        backend: "http://x:80".into(),
        enabled: true,
        created_at: dt("2026-01-01T00:00:00+00:00"),
        updated_at: dt("2026-01-01T00:00:00+00:00"),
        host_mode: HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    };
    upsert_site(&conn, &s).unwrap();

    let mut d = Domain {
        domain: "switch.example.com".into(),
        site_name: "app".into(),
        enabled: true,
        auto_issue: true,
        dns_provider: Some("main-cf".into()),
        challenge_kind: None,
        created_at: dt("2026-01-01T00:00:00+00:00"),
    };
    upsert_domain(&conn, &d).unwrap();
    d.challenge_kind = Some(ChallengeKind::Dns01);
    upsert_domain(&conn, &d).unwrap();
    assert_eq!(
        get_domain(&conn, "switch.example.com")
            .unwrap()
            .unwrap()
            .challenge_kind,
        Some(ChallengeKind::Dns01)
    );

    d.challenge_kind = Some(ChallengeKind::Http01);
    upsert_domain(&conn, &d).unwrap();
    assert_eq!(
        get_domain(&conn, "switch.example.com")
            .unwrap()
            .unwrap()
            .challenge_kind,
        Some(ChallengeKind::Http01)
    );

    // Back to auto.
    d.challenge_kind = None;
    upsert_domain(&conn, &d).unwrap();
    assert_eq!(
        get_domain(&conn, "switch.example.com")
            .unwrap()
            .unwrap()
            .challenge_kind,
        None
    );
}

#[test]
fn tun_upsert_and_set_online() {
    let conn = make_conn();
    let t = Tun {
        name: "office".into(),
        token: Some("dev".into()),
        token_hash: None,
        enabled: true,
        online: false,
        registered_at: None,
        last_seen_at: None,
        expires_at: None,
        last_error: None,
        last_error_kind: None,
        last_error_at: None,
        last_error_transport: None,
    };
    upsert_tun(&conn, &t).unwrap();
    let back = get_tun(&conn, "office").unwrap().unwrap();
    assert!(!back.online);
    assert_eq!(back.token.as_deref(), Some("dev"));
    // V3: upsert populated token_hash from sha256(token).
    assert_eq!(back.token_hash.as_deref(), Some(sha256_hex("dev").as_str()));
    set_tun_online(&conn, "office", true).unwrap();
    let back = get_tun(&conn, "office").unwrap().unwrap();
    assert!(back.online);
}

#[test]
fn auth_tun_match_and_mismatch() {
    let conn = make_conn();
    let t = Tun {
        name: "office".into(),
        token: Some("dev".into()),
        token_hash: None,
        enabled: true,
        online: false,
        registered_at: None,
        last_seen_at: None,
        expires_at: None,
        last_error: None,
        last_error_kind: None,
        last_error_at: None,
        last_error_transport: None,
    };
    upsert_tun(&conn, &t).unwrap();

    // Match → Some((enabled, _))
    let r = auth_tun(&conn, "office", "dev").unwrap();
    assert_eq!(r.map(|(e, _)| e), Some(true));

    // Wrong token → None
    assert!(auth_tun(&conn, "office", "wrong").unwrap().is_none());

    // Wrong name → None
    assert!(auth_tun(&conn, "nope", "dev").unwrap().is_none());
}

#[test]
fn auth_tun_disabled_returns_none() {
    // If the admin explicitly disabled a tun, the WS server must
    // not authenticate against it even when the (name, token)
    // pair matches.
    let conn = make_conn();
    upsert_tun(
        &conn,
        &Tun {
            name: "office".into(),
            token: Some("dev".into()),
            token_hash: None,
            enabled: false,
            online: false,
            registered_at: None,
            last_seen_at: None,
            expires_at: None,
            last_error: None,
            last_error_kind: None,
            last_error_at: None,
            last_error_transport: None,
        },
    )
    .unwrap();
    // auth_tun is "row matches (name, token)" — caller's auth
    // check is then `row.enabled && not expired`. Verify the
    // matching row surfaces enabled=false so the caller can drop it.
    let (enabled, _) = auth_tun(&conn, "office", "dev").unwrap().unwrap();
    assert!(!enabled);
}

// ──────────────────────────────────────────────────────────────────
// V18 — the tun row's last connection error (issue #285).
// ──────────────────────────────────────────────────────────────────

/// A tun row with no recorded error, enabled and with `token`.
fn tun_row(name: &str, token: &str) -> Tun {
    Tun {
        name: name.into(),
        token: Some(token.into()),
        token_hash: None,
        enabled: true,
        online: false,
        registered_at: None,
        last_seen_at: None,
        expires_at: None,
        last_error: None,
        last_error_kind: None,
        last_error_at: None,
        last_error_transport: None,
    }
}

/// The V18 columns are there on a fresh database and read back as
/// `None` (issue #285, R1).
#[test]
fn the_v18_migration_adds_the_last_error_columns() {
    let conn = make_conn();
    let mut stmt = conn.prepare("PRAGMA table_info(tun)").unwrap();
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get(1))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    for column in [
        "last_error",
        "last_error_kind",
        "last_error_at",
        "last_error_transport",
    ] {
        assert!(columns.iter().any(|c| c == column), "{column}: {columns:?}");
    }

    upsert_tun(&conn, &tun_row("office", "dev")).unwrap();
    let back = get_tun(&conn, "office").unwrap().unwrap();
    assert_eq!(back.last_error, None);
    assert_eq!(back.last_error_kind, None);
    assert_eq!(back.last_error_at, None);
    assert_eq!(back.last_error_transport, None);
}

/// A database built at V17 upgrades in place: the four columns
/// arrive, the row keeps its content, and the error reads as "none"
/// (issue #285, R1).
#[test]
fn the_v18_migration_upgrades_an_existing_row() {
    let mut conn = Connection::open_in_memory().unwrap();
    crate::embedded_migrations::run_migrations_up_to(&mut conn, 17).unwrap();
    conn.execute(
        "INSERT INTO tun (name, token, token_hash, enabled, online) VALUES ('office', 'dev', ?, 1, 1)",
        params![sha256_hex("dev")],
    )
    .unwrap();

    crate::embedded_migrations::run_migrations_up_to(&mut conn, 18).unwrap();

    let back = get_tun(&conn, "office").unwrap().expect("the row survived");
    assert_eq!(back.token.as_deref(), Some("dev"));
    assert!(back.online);
    assert_eq!(back.last_error, None);
    assert_eq!(back.last_error_kind, None);
}

/// Rotating a tun's token through the admin's write path leaves the
/// recorded error alone (issue #285, R2).
///
/// The admin reads the whole row, changes a field and hands it to
/// `upsert_tun` — so `upsert_tun` must not write the four columns,
/// or every edit would blank the operator's only clue.
#[test]
fn admin_tun_update_keeps_the_recorded_error() {
    let conn = make_conn();
    upsert_tun(&conn, &tun_row("office", "old-token")).unwrap();
    assert!(
        set_tun_last_error(
            &conn,
            "office",
            TunErrorKind::TokenMismatch,
            "the tunnel node presented a token that does not match the stored one",
            "quic",
        )
        .unwrap()
    );
    let recorded = get_tun(&conn, "office").unwrap().unwrap();

    // What `routes::tun::mutate::handle_update` does: read the row,
    // rotate the token, write it back.
    let mut tun = get_tun(&conn, "office").unwrap().unwrap();
    tun.token = Some("new-token".into());
    tun.token_hash = None;
    upsert_tun(&conn, &tun).unwrap();

    let back = get_tun(&conn, "office").unwrap().unwrap();
    assert_eq!(
        back.token_hash.as_deref(),
        Some(sha256_hex("new-token").as_str())
    );
    assert_eq!(back.last_error, recorded.last_error);
    assert_eq!(back.last_error_kind.as_deref(), Some("token_mismatch"));
    assert_eq!(back.last_error_at, recorded.last_error_at);
    assert_eq!(back.last_error_transport.as_deref(), Some("quic"));
}

/// An attempt against a name the table does not hold adds no row
/// (issue #285, R3).
#[test]
fn unknown_tun_name_writes_no_error_row() {
    let conn = make_conn();
    upsert_tun(&conn, &tun_row("office", "dev")).unwrap();

    let updated = set_tun_last_error(
        &conn,
        "ghost",
        TunErrorKind::TokenMismatch,
        "whatever",
        "tcp",
    )
    .unwrap();

    assert!(!updated, "there is no row to update");
    assert_eq!(list_tuns(&conn).unwrap().len(), 1);
    assert!(!tun_exists(&conn, "ghost").unwrap());
}

/// The stored kind is the closed set's own spelling, verbatim
/// (issue #285, R4).
#[test]
fn set_tun_last_error_stores_each_kind_verbatim() {
    let conn = make_conn();
    upsert_tun(&conn, &tun_row("office", "dev")).unwrap();

    for kind in TunErrorKind::ALL {
        assert!(
            set_tun_last_error(&conn, "office", kind, "the reason", "tcp").unwrap(),
            "{kind} must reach the row"
        );
        let back = get_tun(&conn, "office").unwrap().unwrap();
        assert_eq!(back.last_error_kind.as_deref(), Some(kind.as_str()));
        assert_eq!(back.last_error.as_deref(), Some("the reason"));
        assert_eq!(back.last_error_transport.as_deref(), Some("tcp"));
        assert!(back.last_error_at.is_some(), "{kind} must carry a time");
    }
    assert_eq!(TunErrorKind::ALL.len(), 4, "the set is closed");
}

/// Clearing forgets all four columns (issue #285, R9).
#[test]
fn clear_tun_last_error_forgets_the_four_columns() {
    let conn = make_conn();
    upsert_tun(&conn, &tun_row("office", "dev")).unwrap();
    set_tun_last_error(
        &conn,
        "office",
        TunErrorKind::Expired,
        "the tunnel node's token has expired",
        "quic",
    )
    .unwrap();

    assert!(clear_tun_last_error(&conn, "office").unwrap());

    let back = get_tun(&conn, "office").unwrap().unwrap();
    assert_eq!(back.last_error, None);
    assert_eq!(back.last_error_kind, None);
    assert_eq!(back.last_error_at, None);
    assert_eq!(back.last_error_transport, None);
    // A row that never failed is not an error.
    assert!(!clear_tun_last_error(&conn, "ghost").unwrap());
}

/// A generation that starts owns no session, so every tun is
/// offline (issue #285, R10).
#[test]
fn mark_all_tuns_offline_resets_every_row() {
    let conn = make_conn();
    upsert_tun(&conn, &tun_row("office", "dev")).unwrap();
    upsert_tun(&conn, &tun_row("branch", "dev")).unwrap();
    set_tun_online(&conn, "office", true).unwrap();
    set_tun_online(&conn, "branch", true).unwrap();

    assert_eq!(mark_all_tuns_offline(&conn).unwrap(), 2);

    for tun in list_tuns(&conn).unwrap() {
        assert!(!tun.online, "{} is still online", tun.name);
    }
    // Nothing to reset is not an error.
    assert_eq!(mark_all_tuns_offline(&conn).unwrap(), 0);
}

/// `tun_auth_state` says *why* a credential was refused, and agrees
/// with `auth_tun` on every answer the tun is given (issue #285, R5).
#[test]
fn tun_auth_state_names_the_reason_and_matches_auth_tun() {
    let conn = make_conn();
    let mut tun = tun_row("office", "dev");
    tun.expires_at = Some(dt("2000-01-01T00:00:00+00:00"));
    upsert_tun(&conn, &tun).unwrap();

    // Wrong token: `auth_tun` finds nothing, the state says why.
    assert!(auth_tun(&conn, "office", "wrong").unwrap().is_none());
    assert_eq!(
        tun_auth_state(&conn, "office", "wrong").unwrap(),
        TunAuthState::TokenMismatch
    );

    // Right token, expired.
    assert!(auth_tun(&conn, "office", "dev").unwrap().is_some());
    assert_eq!(
        tun_auth_state(&conn, "office", "dev").unwrap(),
        TunAuthState::Expired
    );

    // A name nobody registered.
    assert!(auth_tun(&conn, "ghost", "dev").unwrap().is_none());
    assert_eq!(
        tun_auth_state(&conn, "ghost", "dev").unwrap(),
        TunAuthState::UnknownName
    );

    // Disabled, and not expired any more.
    let mut tun = tun_row("office", "dev");
    tun.enabled = false;
    upsert_tun(&conn, &tun).unwrap();
    assert_eq!(
        tun_auth_state(&conn, "office", "dev").unwrap(),
        TunAuthState::Disabled
    );

    let mut tun = tun_row("office", "dev");
    tun.expires_at = Some(dt("2999-01-01T00:00:00+00:00"));
    upsert_tun(&conn, &tun).unwrap();
    assert_eq!(
        tun_auth_state(&conn, "office", "dev").unwrap(),
        TunAuthState::Authenticated
    );
}

#[test]
fn cert_upsert_and_list() {
    let conn = make_conn();
    let c = Cert {
        domain: "example.com".into(),
        cert_file: "/etc/ssl/example.com.crt".into(),
        key_file: "/etc/ssl/example.com.key".into(),
        expires_at: Some(dt("2026-12-31T00:00:00+00:00")),
        created_at: dt("2026-01-01T00:00:00+00:00"),
        sans: vec!["example.com".into(), "www.example.com".into()],
        source: "manual".into(),
        acme_dns_provider: None,
        acme_account_id: None,
        issued_at: 0,
        status: CertStatus::Issued,
        started_at: None,
        last_error: None,
        next_retry_at: None,
        error_class: None,
        attempt_count: 0,
        order_url: None,
    };
    upsert_cert(&conn, &c).unwrap();
    let list = list_certs(&conn).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].sans, vec!["example.com", "www.example.com"]);
    assert_eq!(list[0].status, CertStatus::Issued);
    assert!(list[0].started_at.is_none());
    assert!(list[0].last_error.is_none());
    assert!(list[0].next_retry_at.is_none());
    assert!(list[0].error_class.is_none());
    assert_eq!(list[0].attempt_count, 0);
    assert!(delete_cert(&conn, "example.com").unwrap());
}

// ──────────────────────────────────────────────────────────────────
// V4 — cert status lifecycle helpers (issue #45).
// ──────────────────────────────────────────────────────────────────

fn make_cert(domain: &str, status: CertStatus, last_error: Option<&str>) -> Cert {
    Cert {
        domain: domain.into(),
        cert_file: format!("/blob/{}", domain),
        key_file: format!("/blob/{}", domain),
        expires_at: None,
        created_at: dt("2026-01-01T00:00:00+00:00"),
        sans: vec![domain.into()],
        source: "acme".into(),
        acme_dns_provider: None,
        acme_account_id: None,
        issued_at: 0,
        status,
        started_at: None,
        last_error: last_error.map(String::from),
        next_retry_at: None,
        error_class: None,
        attempt_count: 0,
        order_url: None,
    }
}

#[test]
fn cert_status_defaults_to_issued_for_legacy_rows() {
    // A row inserted before V4 carried no `status` column. V4's
    // `DEFAULT 'issued'` should leave that row valid and visible.
    let conn = make_conn();
    conn.execute(
        "INSERT INTO certs (domain, cert_file, key_file, created_at, sans, source, issued_at)
             VALUES (?1, ?2, ?3, ?4, '[]', 'manual', 0)",
        params![
            "legacy.example.com",
            "/blob/legacy.example.com",
            "/blob/legacy.example.com",
            "2026-01-01T00:00:00+00:00",
        ],
    )
    .unwrap();
    let list = list_certs(&conn).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].status, CertStatus::Issued);
    assert!(list[0].last_error.is_none());
}

#[test]
fn set_cert_status_atomic_updates_existing_row() {
    let conn = make_conn();
    upsert_cert(
        &conn,
        &make_cert("a.example.com", CertStatus::Pending, None),
    )
    .unwrap();
    let updated = set_cert_status_atomic(
        &conn,
        "a.example.com",
        CertStatus::Issuing,
        None,
        Some(dt("2026-06-01T00:00:00+00:00")),
    )
    .unwrap();
    assert!(updated);
    let c = get_cert(&conn, "a.example.com").unwrap().unwrap();
    assert_eq!(c.status, CertStatus::Issuing);
    assert_eq!(c.started_at, Some(dt("2026-06-01T00:00:00+00:00")));
    assert!(c.last_error.is_none());

    // Transition to Failed — last_error captured, started_at preserved
    // (None means "don't touch").
    let updated = set_cert_status_atomic(
        &conn,
        "a.example.com",
        CertStatus::Failed,
        Some("boom"),
        None,
    )
    .unwrap();
    assert!(updated);
    let c = get_cert(&conn, "a.example.com").unwrap().unwrap();
    assert_eq!(c.status, CertStatus::Failed);
    assert_eq!(c.last_error.as_deref(), Some("boom"));
    assert_eq!(c.started_at, Some(dt("2026-06-01T00:00:00+00:00")));

    // Transition to Issued clears last_error.
    let updated =
        set_cert_status_atomic(&conn, "a.example.com", CertStatus::Issued, None, None).unwrap();
    assert!(updated);
    let c = get_cert(&conn, "a.example.com").unwrap().unwrap();
    assert_eq!(c.status, CertStatus::Issued);
    assert!(c.last_error.is_none());
}

#[test]
fn set_cert_status_atomic_returns_false_for_missing_row() {
    let conn = make_conn();
    let updated =
        set_cert_status_atomic(&conn, "ghost.example.com", CertStatus::Failed, None, None).unwrap();
    assert!(!updated);
}

#[test]
fn list_certs_by_status_returns_only_matching_rows() {
    let conn = make_conn();
    upsert_cert(
        &conn,
        &make_cert("a.example.com", CertStatus::Pending, None),
    )
    .unwrap();
    upsert_cert(
        &conn,
        &make_cert("b.example.com", CertStatus::Failed, Some("err")),
    )
    .unwrap();
    upsert_cert(&conn, &make_cert("c.example.com", CertStatus::Issued, None)).unwrap();

    let only_failed = list_certs_by_status(&conn, &[CertStatus::Failed]).unwrap();
    assert_eq!(only_failed.len(), 1);
    assert_eq!(only_failed[0].domain, "b.example.com");

    let in_flight =
        list_certs_by_status(&conn, &[CertStatus::Pending, CertStatus::Issuing]).unwrap();
    assert_eq!(in_flight.len(), 1);
    assert_eq!(in_flight[0].domain, "a.example.com");

    // Empty status list → empty result (caller's responsibility to
    // use list_certs() for the unfiltered case).
    let empty = list_certs_by_status(&conn, &[]).unwrap();
    assert!(empty.is_empty());
}

#[test]
fn count_certs_by_status_includes_zero_buckets() {
    let conn = make_conn();
    upsert_cert(
        &conn,
        &make_cert("a.example.com", CertStatus::Pending, None),
    )
    .unwrap();
    upsert_cert(
        &conn,
        &make_cert("b.example.com", CertStatus::Failed, Some("err")),
    )
    .unwrap();
    upsert_cert(&conn, &make_cert("c.example.com", CertStatus::Issued, None)).unwrap();
    upsert_cert(&conn, &make_cert("d.example.com", CertStatus::Issued, None)).unwrap();

    let counts = count_certs_by_status(&conn).unwrap();
    // Every variant present, including the zero-valued ones.
    // (V5 added `RateLimited` and `Permanent` to the CertStatus
    // enum, so the count goes from 5 to 7.)
    assert_eq!(counts.len(), 7);
    assert_eq!(counts[&CertStatus::Pending], 1);
    assert_eq!(counts[&CertStatus::Issuing], 0);
    assert_eq!(counts[&CertStatus::Issued], 2);
    assert_eq!(counts[&CertStatus::Failed], 1);
    assert_eq!(counts[&CertStatus::Skipped], 0);
    assert_eq!(counts[&CertStatus::RateLimited], 0);
    assert_eq!(counts[&CertStatus::Permanent], 0);
}

#[test]
fn ensure_pending_cert_row_inserts_when_missing() {
    let conn = make_conn();
    let dir = std::path::Path::new("/tmp/certs");
    let inserted = ensure_pending_cert_row(&conn, "new.example.com", dir).unwrap();
    assert!(inserted);
    let c = get_cert(&conn, "new.example.com").unwrap().unwrap();
    assert_eq!(c.status, CertStatus::Pending);
    assert!(c.started_at.is_some());
    assert!(c.last_error.is_none());
    assert_eq!(c.source, "acme");
    // Placeholder blob path follows CertManager::resolve_cert's
    // host-named convention so the row's path matches the eventual
    // ACME-written blob.
    assert!(c.cert_file.ends_with("/new.example.com"));
    assert_eq!(c.cert_file, c.key_file);
}

#[test]
fn ensure_pending_cert_row_preserves_existing_history() {
    let conn = make_conn();
    let dir = std::path::Path::new("/tmp/certs");
    // Pre-existing Failed row: must NOT be overwritten back to
    // Pending — the operator needs to see the failure history.
    upsert_cert(
        &conn,
        &make_cert("old.example.com", CertStatus::Failed, Some("boom")),
    )
    .unwrap();
    let inserted = ensure_pending_cert_row(&conn, "old.example.com", dir).unwrap();
    assert!(!inserted, "second call must be a no-op");
    let c = get_cert(&conn, "old.example.com").unwrap().unwrap();
    assert_eq!(c.status, CertStatus::Failed);
    assert_eq!(c.last_error.as_deref(), Some("boom"));
}

#[test]
fn recover_stuck_issuing_demotes_old_rows_only() {
    // The startup watchdog must sweep rows whose Issuing transition
    // happened long ago (process restart / OOM / panic), but leave
    // recent rows alone — a fresh restart on a still-running ACME
    // call would otherwise stomp on an in-flight issuance.
    let conn = make_conn();
    // Stale row: started_at well past the 10-minute window.
    let mut stale = make_cert("stale.example.com", CertStatus::Issuing, None);
    stale.started_at = Some(dt("2026-01-01T00:00:00+00:00"));
    upsert_cert(&conn, &stale).unwrap();
    // Recent row: started_at "now" — should NOT be touched.
    let mut recent = make_cert("recent.example.com", CertStatus::Issuing, None);
    recent.started_at = Some(chrono::Utc::now());
    upsert_cert(&conn, &recent).unwrap();
    // Unrelated row in a different status — never touched regardless.
    upsert_cert(
        &conn,
        &make_cert("ok.example.com", CertStatus::Issued, None),
    )
    .unwrap();

    let swept = recover_stuck_issuing_rows(&conn, chrono::Duration::minutes(10)).unwrap();
    assert_eq!(swept, vec!["stale.example.com".to_string()]);

    let stale_after = get_cert(&conn, "stale.example.com").unwrap().unwrap();
    assert_eq!(stale_after.status, CertStatus::Failed);
    assert_eq!(
        stale_after.last_error.as_deref(),
        Some("issuance interrupted (process restart or timeout)")
    );
    let recent_after = get_cert(&conn, "recent.example.com").unwrap().unwrap();
    assert_eq!(recent_after.status, CertStatus::Issuing);
    let ok_after = get_cert(&conn, "ok.example.com").unwrap().unwrap();
    assert_eq!(ok_after.status, CertStatus::Issued);
}

#[test]
fn recover_stuck_issuing_skips_null_started_at() {
    // Rows poked directly into the DB without `started_at` (e.g. a
    // manual SQL repair) must NOT be swept — we can't tell whether
    // they're old or new. Operator can still hit Retry.
    let conn = make_conn();
    let mut row = make_cert("nullstart.example.com", CertStatus::Issuing, None);
    row.started_at = None;
    upsert_cert(&conn, &row).unwrap();
    let swept = recover_stuck_issuing_rows(&conn, chrono::Duration::seconds(0)).unwrap();
    assert!(swept.is_empty(), "NULL started_at must be left alone");
    let after = get_cert(&conn, "nullstart.example.com").unwrap().unwrap();
    assert_eq!(after.status, CertStatus::Issuing);
}

#[test]
fn domain_with_auto_issue_and_dns_provider() {
    let conn = make_conn();
    upsert_site(
        &conn,
        &Site {
            name: "app".into(),
            backend: "http://x:80".into(),
            enabled: true,
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
            host_mode: HostMode::Passthrough,
            host_custom: None,
            domain_count: 0,
        },
    )
    .unwrap();
    upsert_domain(
        &conn,
        &Domain {
            domain: "*.example.com".into(),
            site_name: "app".into(),
            enabled: true,
            auto_issue: true,
            dns_provider: Some("main-cf".into()),
            challenge_kind: None,
            created_at: dt("2026-01-01T00:00:00+00:00"),
        },
    )
    .unwrap();
    let d = list_domains(&conn).unwrap();
    assert_eq!(d.len(), 1);
    assert!(d[0].auto_issue);
    assert_eq!(d[0].dns_provider.as_deref(), Some("main-cf"));
}

#[test]
fn domain_default_auto_issue_is_false() {
    let conn = make_conn();
    upsert_site(
        &conn,
        &Site {
            name: "app".into(),
            backend: "http://x:80".into(),
            enabled: true,
            created_at: dt("2026-01-01T00:00:00+00:00"),
            updated_at: dt("2026-01-01T00:00:00+00:00"),
            host_mode: HostMode::Passthrough,
            host_custom: None,
            domain_count: 0,
        },
    )
    .unwrap();
    // Insert without specifying auto_issue/dns_provider.
    upsert_domain(
        &conn,
        &Domain {
            domain: "foo.example.com".into(),
            site_name: "app".into(),
            enabled: true,
            auto_issue: false,
            dns_provider: None,
            challenge_kind: None,
            created_at: dt("2026-01-01T00:00:00+00:00"),
        },
    )
    .unwrap();
    let d = list_domains(&conn).unwrap();
    assert!(!d[0].auto_issue);
    assert!(d[0].dns_provider.is_none());
}

#[test]
fn dns_provider_upsert_and_list() {
    let conn = make_conn();
    let p = DnsProvider {
        name: "main-cf".into(),
        kind: DnsProviderKind::Cloudflare,
        enabled: true,
        config: r#"{"api_token":"abc"}"#.into(),
        created_at: dt("2026-01-01T00:00:00+00:00"),
        updated_at: dt("2026-01-01T00:00:00+00:00"),
    };
    upsert_dns_provider(&conn, &p).unwrap();
    let back = get_dns_provider(&conn, "main-cf").unwrap().unwrap();
    assert_eq!(back.kind, DnsProviderKind::Cloudflare);
    assert_eq!(back.config, r#"{"api_token":"abc"}"#);
    let list = list_dns_providers(&conn).unwrap();
    assert_eq!(list.len(), 1);

    // Update kind + config.
    let mut p2 = p.clone();
    p2.kind = DnsProviderKind::Aliyun;
    p2.config = r#"{"access_key_id":"x","access_key_secret":"y"}"#.into();
    p2.updated_at = dt("2026-02-01T00:00:00+00:00");
    upsert_dns_provider(&conn, &p2).unwrap();
    let back = get_dns_provider(&conn, "main-cf").unwrap().unwrap();
    assert_eq!(back.kind, DnsProviderKind::Aliyun);
    assert_eq!(back.updated_at, dt("2026-02-01T00:00:00+00:00"));
    // created_at preserved.
    assert_eq!(back.created_at, dt("2026-01-01T00:00:00+00:00"));
}

#[test]
fn dns_provider_delete() {
    let conn = make_conn();
    let p = DnsProvider {
        name: "main-cf".into(),
        kind: DnsProviderKind::Cloudflare,
        enabled: true,
        config: "{}".into(),
        created_at: dt("2026-01-01T00:00:00+00:00"),
        updated_at: dt("2026-01-01T00:00:00+00:00"),
    };
    upsert_dns_provider(&conn, &p).unwrap();
    assert!(delete_dns_provider(&conn, "main-cf").unwrap());
    assert!(!delete_dns_provider(&conn, "main-cf").unwrap());
}

#[test]
fn system_config_seeded_after_migrate() {
    // V7 must INSERT the default row as part of the migration,
    // so a fresh DB never sees `QueryReturnedNoRows` from
    // `get_system_config` (the App::new/reload_indexes fallback
    // path exists for defensive coverage but should not fire
    // in practice).
    //
    // The default row carries provider='direct' and the
    // gateway-header knobs keep their documented defaults: the
    // `P-*` headers are enabled, `client_ip_header` holds the
    // value V8 migrated over from the old `trusted_headers`
    // list, and the two geo keys are unset.
    let conn = make_conn();
    let cfg = get_system_config(&conn).expect("system_config row exists post-V7");
    assert_eq!(cfg.provider, ProviderKey::Direct);
    assert!(
        !cfg.origin_guard_enabled,
        "the origin guard must be off by default"
    );
    assert!(
        cfg.pgl_headers_enabled,
        "the P-* gateway headers must be enabled by default"
    );
    // V8 copies the first entry of the old `trusted_headers`
    // list into `client_ip_header`, seeding `X-Real-IP` when
    // the list was empty. That keeps the pre-migration
    // behaviour of `custom_lb` mode (which read `X-Real-IP`
    // when no list was configured) intact across the upgrade.
    assert_eq!(
        cfg.client_ip_header.as_deref(),
        Some("X-Real-IP"),
        "V8 must seed client_ip_header from the old trusted_headers list"
    );
    assert_eq!(
        cfg.client_country_header, None,
        "default client_country_header must be unset"
    );
    assert_eq!(
        cfg.client_region_header, None,
        "default client_region_header must be unset"
    );
}

/// V17 adds the two version counters to both global singletons
/// (issue #273).
///
/// The seeded rows read `revision = 1` — the row is the first
/// version of itself — and `synced_revision = 0`, which means
/// "never synchronised with the dashboard". The two differ, so an
/// upgraded node tells the dashboard to push its desired state
/// once.
#[test]
fn the_v17_migration_adds_the_revision_counters() {
    for table in ["system_config", "badbots_config"] {
        let conn = make_conn();
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .expect("the table is readable");
        let columns: Vec<String> = stmt
            .query_map([], |row| row.get(1))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            columns.iter().any(|c| c == "revision"),
            "{table} must carry the revision column: {columns:?}"
        );
        assert!(
            columns.iter().any(|c| c == "synced_revision"),
            "{table} must carry the synced_revision column: {columns:?}"
        );
    }

    let conn = make_conn();
    let cfg = get_system_config(&conn).expect("the system_config row exists");
    assert_eq!(cfg.revision, 1);
    assert_eq!(cfg.synced_revision, 0);

    let badbots = get_badbots_config(&conn).expect("the badbots_config row exists");
    assert_eq!(badbots.revision, 1);
    assert_eq!(badbots.synced_revision, 0);
}

/// The V17 migration upgrades a database that already carries the
/// two rows (issue #273, R17).
///
/// The rows keep their content and read `revision = 1` /
/// `synced_revision = 0` — "never synchronised" — so an upgraded
/// node tells the dashboard to push its desired state once.
#[test]
fn the_v17_migration_upgrades_an_existing_row() {
    let mut conn = Connection::open_in_memory().unwrap();
    crate::embedded_migrations::run_migrations_up_to(&mut conn, 16).unwrap();
    conn.execute(
        "UPDATE system_config SET provider = 'cloudflare' WHERE id = 1",
        [],
    )
    .unwrap();

    // The read reads the whole row, so the database has to be on
    // the latest schema — the later migrations do not touch the two
    // counters (issue #406, R1).
    crate::embedded_migrations::run_migrations_up_to(&mut conn, 23).unwrap();

    let cfg = get_system_config(&conn).expect("the row survived");
    assert_eq!(cfg.provider, ProviderKey::Cloudflare);
    assert_eq!(cfg.revision, 1);
    assert_eq!(cfg.synced_revision, 0);

    let badbots = get_badbots_config(&conn).expect("the row survived");
    assert_eq!(badbots.revision, 1);
    assert_eq!(badbots.synced_revision, 0);
}

/// A write that changes nothing does not move the revision
/// (issue #273, R7).
///
/// The `updated_at` timestamp and the two counters are not
/// content: a write that re-states the same configuration leaves
/// the revision alone, so the dashboard's "has this drifted?"
/// question is not answered by a no-op write.
#[test]
fn a_write_that_changes_nothing_leaves_the_revision_alone() {
    let conn = make_conn();
    let stored = get_system_config(&conn).unwrap();
    let mut same = stored.clone();
    same.updated_at = dt("2026-05-01T00:00:00Z");
    let written = update_system_config(&conn, &same, ConfigWriteSource::Admin).unwrap();
    assert_eq!(
        written.revision, stored.revision,
        "the revision must not move when the content does not change"
    );
    assert_eq!(written.synced_revision, stored.synced_revision);
}

/// A local write after a dashboard write leaves the row drifted
/// (issue #273, R9).
///
/// The dashboard's write marks the row as synchronised; a local
/// change moves the revision but not the sync counter, so the two
/// differ and the dashboard can see that it has to push again.
#[test]
fn a_local_write_makes_the_row_drift() {
    let conn = make_conn();
    let mut cfg = get_system_config(&conn).unwrap();
    cfg.provider = ProviderKey::Cloudflare;
    let pushed = update_system_config(&conn, &cfg, ConfigWriteSource::Dashboard).unwrap();
    assert_eq!(pushed.revision, pushed.synced_revision);
    assert_eq!(
        pushed.revision, 2,
        "the content changed, so the revision moved"
    );

    let mut local = pushed.clone();
    local.provider = ProviderKey::CustomLb;
    local.updated_at = dt("2026-05-02T00:00:00Z");
    let drifted = update_system_config(&conn, &local, ConfigWriteSource::Admin).unwrap();
    assert_eq!(drifted.revision, 3);
    assert_eq!(
        drifted.synced_revision, pushed.synced_revision,
        "a local write must not move the sync counter"
    );
    assert_ne!(drifted.revision, drifted.synced_revision);
}

/// A dashboard write aligns the sync counter even when the content
/// did not change (issue #273, R8).
///
/// The dashboard's push is the desired state — re-stating it is
/// still a synchronisation, so the row counts as clean afterwards.
#[test]
fn a_dashboard_write_aligns_the_sync_counter_even_without_a_change() {
    let conn = make_conn();
    let mut cfg = get_system_config(&conn).unwrap();
    cfg.provider = ProviderKey::Cloudflare;
    let pushed = update_system_config(&conn, &cfg, ConfigWriteSource::Dashboard).unwrap();
    assert_eq!(pushed.revision, 2);
    assert_eq!(pushed.synced_revision, 2);

    // The same content again — the revision stays, the row is
    // clean.
    let mut same = pushed.clone();
    same.updated_at = dt("2026-05-03T00:00:00Z");
    let again = update_system_config(&conn, &same, ConfigWriteSource::Dashboard).unwrap();
    assert_eq!(again.revision, 2, "the content did not change");
    assert_eq!(again.synced_revision, 2, "the row is synchronised");
    assert_eq!(again.revision, again.synced_revision);
}

/// A corrupt row fails the write loudly (issue #273).
///
/// A row the read cannot parse is a corrupt row, not a missing
/// one: the write must fail instead of resetting the counters to
/// 1 / 0 and overwriting the evidence. The enum columns carry a
/// CHECK constraint, so the timestamp is the field a hand-edited
/// row can break.
#[test]
fn a_corrupt_row_fails_the_write_instead_of_resetting_the_counters() {
    let conn = make_conn();
    conn.execute(
        "UPDATE system_config SET updated_at = 'not a timestamp' WHERE id = 1",
        [],
    )
    .unwrap();
    let cfg = SystemConfig {
        provider: ProviderKey::Cloudflare,
        pgl_headers_enabled: true,
        client_ip_header: None,
        client_country_header: None,
        client_region_header: None,
        origin_guard_enabled: false,
        log_access_retention_days: 7,
        log_bot_retention_days: 30,
        log_referer_retention_days: 30,
        log_cleanup_interval_secs: 3600,
        revision: 0,
        synced_revision: 0,
        updated_at: dt("2026-05-06T00:00:00Z"),
    };
    let err = update_system_config(&conn, &cfg, ConfigWriteSource::Admin)
        .expect_err("the corrupt row must fail the write");
    assert!(
        err.to_string().contains("invalid"),
        "the read error must surface: {err}"
    );
    // The row is untouched — the counters did not move.
    let (provider, updated_at): (String, String) = conn
        .query_row(
            "SELECT provider, updated_at FROM system_config WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(provider, "direct", "the corrupt row must survive");
    assert_eq!(updated_at, "not a timestamp");
}

/// A row that is gone is written back.
///
/// The operator's recovery path after a manual `DELETE FROM
/// system_config` is to save the form again — the write has to
/// land, and the row it re-creates has never been synchronised.
#[test]
fn a_deleted_row_is_written_back() {
    let conn = make_conn();
    conn.execute("DELETE FROM system_config WHERE id = 1", [])
        .unwrap();
    let cfg = SystemConfig {
        provider: ProviderKey::Cloudflare,
        pgl_headers_enabled: true,
        client_ip_header: None,
        client_country_header: None,
        client_region_header: None,
        origin_guard_enabled: false,
        log_access_retention_days: 7,
        log_bot_retention_days: 30,
        log_referer_retention_days: 30,
        log_cleanup_interval_secs: 3600,
        revision: 0,
        synced_revision: 0,
        updated_at: dt("2026-05-05T00:00:00Z"),
    };
    let written = update_system_config(&conn, &cfg, ConfigWriteSource::Admin).unwrap();
    assert_eq!(written.revision, 1);
    assert_eq!(written.synced_revision, 0);
    let back = get_system_config(&conn).expect("the row is back");
    assert_eq!(back.provider, ProviderKey::Cloudflare);
    assert_eq!(back, written);
}

/// A local credential rotation survives the next dashboard push
/// (issue #273, R3).
///
/// The credential is the one field the dashboard cannot read back,
/// so a key the operator rotated locally survives every sync: the
/// counters go back to "in sync" while the row still holds a key
/// the dashboard never sent. That is why the wording says "the
/// fields the dashboard manages".
#[test]
fn a_local_credential_rotation_survives_the_next_dashboard_push() {
    let conn = make_conn();
    let mut cfg = get_badbots_config(&conn).unwrap();
    cfg.abuseipdb_api_key = Some("key-1".into());
    let pushed = update_badbots_config(&conn, &cfg, ConfigWriteSource::Dashboard).unwrap();
    assert_eq!(pushed.revision, 2);

    // The operator rotates the key locally.
    let mut local = pushed.clone();
    local.abuseipdb_api_key = Some("key-2".into());
    local.updated_at = dt("2026-05-07T00:00:00Z");
    let drifted = update_badbots_config(&conn, &local, ConfigWriteSource::Admin).unwrap();
    assert_eq!(drifted.revision, 3);
    assert_eq!(
        drifted.synced_revision, 2,
        "the local write did not sync it"
    );

    // The dashboard pushes its desired state again. The body does
    // not mention the key, so the parser kept the stored one —
    // and the write aligns the counters.
    let mut again = drifted.clone();
    again.updated_at = dt("2026-05-08T00:00:00Z");
    let resynced = update_badbots_config(&conn, &again, ConfigWriteSource::Dashboard).unwrap();
    assert_eq!(resynced.revision, 3, "the content did not change");
    assert_eq!(resynced.synced_revision, 3, "the row is in sync again");
    assert_eq!(
        resynced.abuseipdb_api_key.as_deref(),
        Some("key-2"),
        "the operator's key survives the dashboard's push"
    );
}

/// The reputation row carries the same counters (issue #273).
#[test]
fn the_reputation_row_counts_its_revisions_too() {
    let conn = make_conn();
    let mut cfg = get_badbots_config(&conn).unwrap();
    cfg.evidence_policy = BadbotsEvidencePolicy::Strict;
    let pushed = update_badbots_config(&conn, &cfg, ConfigWriteSource::Dashboard).unwrap();
    assert_eq!(pushed.revision, 2);
    assert_eq!(pushed.synced_revision, 2);

    let mut local = pushed.clone();
    local.enabled = false;
    local.updated_at = dt("2026-05-04T00:00:00Z");
    let drifted = update_badbots_config(&conn, &local, ConfigWriteSource::Admin).unwrap();
    assert_eq!(drifted.revision, 3);
    assert_eq!(drifted.synced_revision, 2);
    assert_ne!(drifted.revision, drifted.synced_revision);
}

#[test]
fn badbots_config_seeded_after_migrate() {
    // V12 must INSERT the default row as part of the migration, so
    // a fresh DB never sees `QueryReturnedNoRows` from
    // `get_badbots_config` — the reputation check is on out of the
    // box and needs no configuration.
    let conn = make_conn();
    let cfg = get_badbots_config(&conn).expect("badbots_config row exists post-V12");
    assert!(
        cfg.enabled,
        "the reputation check must be on by default — the feature needs no configuration"
    );
    assert_eq!(
        cfg.evidence_policy,
        BadbotsEvidencePolicy::Lenient,
        "the gateway asks for a second opinion about a client it already rejected, \
             so the lenient bar is the default"
    );
    assert_eq!(cfg.abuseipdb_api_key, None);
    assert_eq!(cfg.crowdsec_api_key, None);
}

#[test]
fn badbots_config_update_round_trip() {
    let conn = make_conn();
    let mut cfg = get_badbots_config(&conn).unwrap();
    cfg.enabled = false;
    cfg.evidence_policy = BadbotsEvidencePolicy::Strict;
    cfg.abuseipdb_api_key = Some("key-a".into());
    cfg.crowdsec_api_key = Some("key-c".into());
    cfg.updated_at = dt("2026-01-02T03:04:05Z");
    let written = update_badbots_config(&conn, &cfg, ConfigWriteSource::Admin).unwrap();

    let read = get_badbots_config(&conn).unwrap();
    assert!(!read.enabled);
    assert_eq!(read.evidence_policy, BadbotsEvidencePolicy::Strict);
    assert_eq!(read.abuseipdb_api_key.as_deref(), Some("key-a"));
    assert_eq!(read.crowdsec_api_key.as_deref(), Some("key-c"));
    assert_eq!(read.updated_at, dt("2026-01-02T03:04:05Z"));
    assert_eq!(read, written);
}

#[test]
fn badbots_config_check_constraint_blocks_a_bogus_policy() {
    let conn = make_conn();
    let err = conn
        .execute(
            "UPDATE badbots_config SET evidence_policy = 'bogus' WHERE id = 1",
            [],
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("CHECK constraint failed"),
        "the policy column must refuse an unknown value, got: {err}"
    );
}

#[test]
fn system_config_update_round_trip() {
    // Each ProviderKey variant must survive
    // update → get round-trip through the DB.
    let conn = make_conn();
    for provider in [
        ProviderKey::Direct,
        ProviderKey::Cloudflare,
        ProviderKey::CustomLb,
    ] {
        let updated = SystemConfig {
            provider,
            pgl_headers_enabled: provider == ProviderKey::Direct,
            client_ip_header: Some("X-Client-IP".into()),
            client_country_header: Some("X-Client-Country".into()),
            client_region_header: None,
            origin_guard_enabled: true,
            log_access_retention_days: 7,
            log_bot_retention_days: 30,
            log_referer_retention_days: 30,
            log_cleanup_interval_secs: 3600,
            revision: 0,
            synced_revision: 0,
            updated_at: dt("2026-03-15T12:34:56+00:00"),
        };
        let written = update_system_config(&conn, &updated, ConfigWriteSource::Admin).unwrap();
        let back = get_system_config(&conn).unwrap();
        assert_eq!(back, written);
    }
}

/// The four log-retention columns are seeded with the documented
/// defaults (issue #406, R1).
///
/// An upgraded row reads them without a backfill, because the V23
/// migration gives the columns their defaults.
#[test]
fn the_log_retention_columns_carry_the_documented_defaults() {
    let conn = make_conn();

    let cfg = get_system_config(&conn).expect("system_config row exists post-V23");

    assert_eq!(
        cfg.log_access_retention_days, 7,
        "the access log keeps a week"
    );
    assert_eq!(cfg.log_bot_retention_days, 30, "the bot log keeps a month");
    assert_eq!(
        cfg.log_referer_retention_days, 30,
        "the referer log keeps a month"
    );
    assert_eq!(
        cfg.log_cleanup_interval_secs, 3600,
        "the cleanup worker sweeps every hour"
    );
}

/// A negative retention is a broken row: the read fails loudly
/// instead of wrapping it into "keep the files forever" (issue
/// #406).
#[test]
fn a_negative_retention_fails_the_read() {
    let conn = make_conn();
    conn.execute(
        "UPDATE system_config SET log_access_retention_days = -1 WHERE id = 1",
        [],
    )
    .unwrap();

    let err = get_system_config(&conn).expect_err("a negative retention is a broken row");
    assert!(
        err.to_string().contains("log_access_retention_days"),
        "the error names the column: {err}"
    );
}
/// A changed retention is a changed row: the write stores it and the
/// revision moves (issue #406, R12).
#[test]
fn a_changed_retention_moves_the_revision() {
    let conn = make_conn();
    let mut cfg = get_system_config(&conn).expect("the row exists");
    let revision = cfg.revision;

    cfg.log_access_retention_days = 14;
    let written = update_system_config(&conn, &cfg, ConfigWriteSource::Admin).unwrap();

    assert_eq!(written.log_access_retention_days, 14);
    assert_eq!(
        written.revision,
        revision + 1,
        "a changed retention is a changed row"
    );
    assert_eq!(
        written.synced_revision, 0,
        "a local write leaves the sync counter alone"
    );

    let back = get_system_config(&conn).unwrap();
    assert_eq!(back.log_access_retention_days, 14);
    assert_eq!(back.revision, revision + 1);
}

/// The dashboard's push owns the row: it aligns the sync counter
/// with the revision (issue #406, R12).
#[test]
fn a_dashboard_push_aligns_the_sync_counter() {
    let conn = make_conn();
    let mut cfg = get_system_config(&conn).expect("the row exists");

    cfg.log_bot_retention_days = 21;
    let written = update_system_config(&conn, &cfg, ConfigWriteSource::Dashboard).unwrap();

    assert_eq!(written.log_bot_retention_days, 21);
    assert_eq!(
        written.synced_revision, written.revision,
        "the dashboard's push marks the row as synchronised"
    );
}
#[test]
fn system_config_v8_drops_trusted_headers_column() {
    // R21: the `trusted_headers` column is gone entirely — no
    // fallback to it remains anywhere.
    let conn = make_conn();
    let cols: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('system_config')")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert!(
        !cols.iter().any(|c| c == "trusted_headers"),
        "trusted_headers column still present: {cols:?}"
    );
    for expected in [
        "pgl_headers_enabled",
        "client_ip_header",
        "client_country_header",
        "client_region_header",
        "provider",
        "origin_guard_enabled",
    ] {
        assert!(
            cols.iter().any(|c| c == expected),
            "missing column {expected}: {cols:?}"
        );
    }
}

#[test]
fn system_config_check_constraint_blocks_bogus_mode() {
    // The DB CHECK constraint is the primary defence against an
    // invalid provider — the FromStr parse in
    // `row_to_system_config` is the second line of defence if a
    // future migration accidentally drops it. We assert that
    // the constraint fires, so a reviewer who weakens the
    // schema must also remove this test.
    let conn = make_conn();
    let res = conn.execute(
        "UPDATE system_config SET provider = 'bogus' WHERE id = 1",
        [],
    );
    let err = res.expect_err("CHECK constraint must reject 'bogus'");
    let msg = format!("{err}");
    assert!(
        msg.contains("CHECK constraint failed"),
        "expected CHECK constraint violation, got: {msg}"
    );
}

/// The defaults the migration seeds are the ones the code carries
/// (issue #406).
///
/// The four defaults live in two places — the V23 migration and the
/// `DEFAULT_LOG_*` constants — and nothing else ties them together.
/// This test is the tie: a fresh database has to read the values the
/// code says the product ships.
#[test]
fn the_migration_defaults_are_the_ones_the_code_carries() {
    let conn = make_conn();

    let cfg = get_system_config(&conn).expect("system_config row exists post-V23");

    assert_eq!(
        cfg.log_access_retention_days,
        crate::log_retention::DEFAULT_LOG_ACCESS_RETENTION_DAYS
    );
    assert_eq!(
        cfg.log_bot_retention_days,
        crate::log_retention::DEFAULT_LOG_BOT_RETENTION_DAYS
    );
    assert_eq!(
        cfg.log_referer_retention_days,
        crate::log_retention::DEFAULT_LOG_REFERER_RETENTION_DAYS
    );
    assert_eq!(
        cfg.log_cleanup_interval_secs,
        crate::log_retention::DEFAULT_LOG_CLEANUP_INTERVAL_SECS
    );
}

/// A cleanup interval that does not fit the row's integer is refused
/// instead of wrapped (issue #406).
///
/// The interval counts seconds and is a `u64`, so it is wider than
/// SQLite's `INTEGER`. A wrapped negative would make the row
/// unreadable — and the next start of the gateway would fail on it,
/// which means a hand-written `UPDATE` to repair it. The write has
/// to fail first, with the stored row untouched.
#[test]
fn a_cleanup_interval_that_does_not_fit_the_row_is_refused() {
    let conn = make_conn();
    let mut cfg = get_system_config(&conn).expect("the row exists");
    cfg.log_cleanup_interval_secs = u64::MAX;

    let err = update_system_config(&conn, &cfg, ConfigWriteSource::Admin)
        .expect_err("the interval does not fit an integer");
    assert!(
        err.to_string().contains("log_cleanup_interval_secs"),
        "the error names the column: {err}"
    );

    let back = get_system_config(&conn).expect("the row is still readable");
    assert_eq!(
        back.log_cleanup_interval_secs, 3600,
        "the stored row is unchanged"
    );
}
