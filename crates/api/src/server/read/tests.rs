use std::collections::BTreeSet;
use std::sync::Arc;

use pangolin_core::provider::SiteProviderOverride;
use pangolin_core::ratelimit::{IpRule, RateLimitPolicy, RuleKind};
use pangolin_core::types::{DnsProvider, DnsProviderKind, Domain, HostMode, Site, Tun};
use pangolin_core::{App, CertManager};

use crate::protocol::signature::dashboard_key;
use crate::server::{ApiRequest, ApiState};

/// The nine list endpoints that take the paging parameters.
const LIST_ENDPOINTS: &[&str] = &[
    "/api/v1/sites",
    "/api/v1/domains",
    "/api/v1/dns_providers",
    "/api/v1/tun",
    "/api/v1/ip_rules",
    "/api/v1/site_rate_limits",
    "/api/v1/site_rate_limit_bots",
    "/api/v1/site_providers",
    "/api/v1/site_origin_allow",
    "/api/v1/certs",
];

/// A gateway behind the router, on a temporary database.
struct TestServer {
    app: Arc<App>,
    state: ApiState,
    _dir: tempfile::TempDir,
}

impl TestServer {
    /// Call the router and parse the answer as JSON.
    async fn call(&self, method: &str, path: &str) -> (u16, serde_json::Value) {
        let request = ApiRequest::new(method, path, Vec::new());
        let response = crate::server::route(&self.state, request).await;
        let json = serde_json::from_slice(&response.body).unwrap_or(serde_json::Value::Null);
        (response.status, json)
    }

    /// Call the router with a body and parse the answer as JSON.
    async fn call_with(&self, method: &str, path: &str, body: &[u8]) -> (u16, serde_json::Value) {
        let request = ApiRequest::new(method, path, body.to_vec());
        let response = crate::server::route(&self.state, request).await;
        let json = serde_json::from_slice(&response.body).unwrap_or(serde_json::Value::Null);
        (response.status, json)
    }

    /// Call the router and keep the answer's bytes.
    async fn call_raw(&self, method: &str, path: &str) -> (u16, Vec<u8>) {
        let request = ApiRequest::new(method, path, Vec::new());
        let response = crate::server::route(&self.state, request).await;
        (response.status, response.body)
    }
}

/// Start a gateway behind the router.
async fn start_api() -> TestServer {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("pangolin.db");
    // The log directories point into the tempdir — the default ones
    // are relative to the working directory, and a test must not
    // write into the repository.
    let mut config = pangolin_core::Config::default();
    config.log.bot.dir = dir.path().join("logs/bots");
    config.log.bot.cache_dir = dir.path().join("logs/bots/cache");
    config.log.referer.dir = dir.path().join("logs/referers");
    // The certificate directory points into the tempdir: the default
    // one is relative ("./certs"), and a test must not write into the
    // repository.
    let cert_manager = CertManager::new(
        dir.path().join("certs"),
        None,
        "https://acme-v02.api.letsencrypt.org/directory".to_string(),
        14,
        6,
        "ecdsa".to_string(),
    );
    let app = Arc::new(
        App::new(db_path.to_str().expect("utf8"), config, cert_manager).expect("App::new"),
    );
    let state = ApiState::new(app.clone(), dashboard_key());
    TestServer {
        app,
        state,
        _dir: dir,
    }
}

/// Seed one of every resource, so every list has an entry.
///
/// `n` is the last octet of the address the rule and the allow
/// range carry — the two are addresses, so they have to differ.
///
/// The writes go through `App::with_db_res` — the blocking pool,
/// like every other query of the gateway. A test must not take
/// the database lock on an async worker either.
async fn seed_all(app: &App, name: &str, n: u8) {
    let name = name.to_string();
    app.with_db_res(move |db| {
        let site_name = name.clone();
        let now = chrono::Utc::now();

        pangolin_core::db::upsert_site(
            db,
            &Site {
                name: site_name.clone(),
                backend: "http://127.0.0.1:8080".into(),
                enabled: true,
                created_at: now,
                updated_at: now,
                host_mode: HostMode::Passthrough,
                host_custom: None,
                domain_count: 0,
            },
        )?;

        pangolin_core::db::upsert_domain(
            db,
            &Domain {
                domain: format!("{site_name}.test"),
                site_name: site_name.clone(),
                enabled: true,
                auto_issue: false,
                dns_provider: None,
                challenge_kind: None,
                created_at: now,
            },
        )?;

        pangolin_core::db::upsert_dns_provider(
            db,
            &DnsProvider {
                name: site_name.clone(),
                kind: DnsProviderKind::Cloudflare,
                enabled: true,
                config: "{}".into(),
                created_at: now,
                updated_at: now,
            },
        )?;

        pangolin_core::db::upsert_tun(
            db,
            &Tun {
                name: site_name.clone(),
                token: None,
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
        )?;

        let cidr = format!("10.0.0.{n}");
        pangolin_core::db::upsert_ip_rule(
            db,
            &IpRule {
                id: format!("global|blacklist|{cidr}"),
                scope: "global".into(),
                kind: RuleKind::Blacklist,
                cidr: cidr.clone(),
                note: None,
                created_at: now,
            },
        )?;

        pangolin_core::db::upsert_site_rate_limit(db, &site_name, &RateLimitPolicy::default())?;

        pangolin_core::db::set_site_rate_limit_bots(
            db,
            &site_name,
            &BTreeSet::from([format!("bot-{n}")]),
        )?;

        pangolin_core::db::upsert_site_provider(db, &site_name, &SiteProviderOverride::default())?;

        pangolin_core::db::replace_site_origin_allow(db, &site_name, &[cidr])?;

        // One certificate per seeded site, so the certificate list has
        // an entry too (issue #371).
        let domain = format!("{site_name}.test");
        pangolin_core::db::upsert_cert(
            db,
            &pangolin_core::types::Cert {
                domain: domain.clone(),
                cert_file: format!("/certs/{domain}"),
                key_file: format!("/certs/{domain}"),
                expires_at: Some(now),
                created_at: now,
                sans: vec![domain.clone()],
                source: "acme".into(),
                acme_dns_provider: None,
                acme_account_id: None,
                issued_at: now.timestamp(),
                status: pangolin_core::types::CertStatus::Issued,
                started_at: None,
                last_error: None,
                next_retry_at: None,
                error_class: None,
                attempt_count: 0,
                order_url: None,
            },
        )?;
        Ok(())
    })
    .await
    .expect("the seed");
}

/// The entries of an answer, or a panic that names the answer.
fn entries<'a>(path: &str, json: &'a serde_json::Value) -> &'a [serde_json::Value] {
    json.as_array()
        .unwrap_or_else(|| panic!("{path} -> {json}"))
}

/// Every list endpoint answers a page of one.
///
/// The regression this pins: a list endpoint that forgot the
/// paging would answer the whole list whatever the `limit` says.
#[tokio::test]
async fn every_list_endpoint_answers_a_page() {
    let server = start_api().await;
    seed_all(&server.app, "one", 1).await;
    seed_all(&server.app, "two", 2).await;

    for path in LIST_ENDPOINTS {
        let (status, json) = server.call("GET", &format!("{path}?limit=1")).await;
        assert_eq!(status, 200, "{path} -> {json}");
        assert_eq!(entries(path, &json).len(), 1, "{path} -> {json}");

        let (status, json) = server.call("GET", &format!("{path}?offset=1")).await;
        assert_eq!(status, 200, "{path} -> {json}");
        assert_eq!(entries(path, &json).len(), 1, "{path} -> {json}");
    }
}

/// A list is read in the same order with and without the paging
/// parameters, and no entry is lost or repeated between the pages.
#[tokio::test]
async fn a_long_list_is_paged_without_losing_an_entry() {
    let server = start_api().await;
    server
        .app
        .with_db_res(|db| {
            // One transaction — 1200 single writes would be 1200
            // commits.
            let tx = db.unchecked_transaction()?;
            let now = chrono::Utc::now();
            for n in 0..1200 {
                pangolin_core::db::upsert_site(
                    &tx,
                    &Site {
                        name: format!("site-{n:04}"),
                        backend: "http://127.0.0.1:8080".into(),
                        enabled: true,
                        created_at: now,
                        updated_at: now,
                        host_mode: HostMode::Passthrough,
                        host_custom: None,
                        domain_count: 0,
                    },
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .expect("the sites");

    let (status, all) = server.call("GET", "/api/v1/sites").await;
    assert_eq!(status, 200, "{all}");
    let expected = entries("/api/v1/sites", &all)
        .iter()
        .map(|e| e["name"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert_eq!(expected.len(), 1200);

    let mut paged = Vec::new();
    for offset in (0..1200).step_by(500) {
        let path = format!("/api/v1/sites?limit=500&offset={offset}");
        let (status, page) = server.call("GET", &path).await;
        assert_eq!(status, 200, "{path} -> {page}");
        let page_entries = entries(&path, &page);
        assert!(page_entries.len() <= 500, "{path} -> {page}");
        paged.extend(
            page_entries
                .iter()
                .map(|e| e["name"].as_str().unwrap_or_default().to_string()),
        );
    }

    let mut unique = paged.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        1200,
        "an entry was repeated between the pages"
    );
    assert_eq!(
        paged, expected,
        "the pages have to follow the order of the whole list"
    );
}

/// The two parameters are independent.
#[tokio::test]
async fn the_limit_and_the_offset_are_independent() {
    fn names(json: &serde_json::Value) -> Vec<String> {
        json.as_array()
            .expect("the list")
            .iter()
            .map(|e| e["name"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    let server = start_api().await;
    for n in 1..=5 {
        seed_all(&server.app, &format!("site-{n}"), n).await;
    }

    let (_, json) = server.call("GET", "/api/v1/sites?limit=2").await;
    assert_eq!(names(&json), vec!["site-1", "site-2"], "{json}");

    let (_, json) = server.call("GET", "/api/v1/sites?offset=3").await;
    assert_eq!(names(&json), vec!["site-4", "site-5"], "{json}");

    let (_, json) = server.call("GET", "/api/v1/sites?limit=2&offset=3").await;
    assert_eq!(names(&json), vec!["site-4", "site-5"], "{json}");
}

/// A paged answer is still a bare JSON array.
///
/// The regression this pins: the paging must not wrap the list in
/// an envelope or add a total to it — the shape of the answer is
/// the shape it was.
#[tokio::test]
async fn a_paged_answer_is_a_bare_json_array() {
    let server = start_api().await;
    seed_all(&server.app, "one", 1).await;
    seed_all(&server.app, "two", 2).await;

    let request = ApiRequest::new("GET", "/api/v1/sites?limit=1", Vec::new());
    let response = crate::server::route(&server.state, request).await;
    assert_eq!(response.status, 200);
    assert_eq!(response.content_type, "application/json");
    let json: serde_json::Value = serde_json::from_slice(&response.body).expect("the body is json");
    assert!(json.is_array(), "{json}");
    assert_eq!(json.as_array().map(|a| a.len()), Some(1), "{json}");
}

/// A parameter that is not an integer is refused.
#[tokio::test]
async fn a_bad_paging_parameter_is_refused() {
    let server = start_api().await;
    for (query, code, field) in [
        ("?limit=abc", "limit_invalid", "limit"),
        ("?limit=1.5", "limit_invalid", "limit"),
        ("?limit=0", "limit_invalid", "limit"),
        ("?limit=", "limit_invalid", "limit"),
        ("?offset=-1", "offset_invalid", "offset"),
        ("?offset=abc", "offset_invalid", "offset"),
    ] {
        let path = format!("/api/v1/sites{query}");
        let (status, json) = server.call("GET", &path).await;
        assert_eq!(status, 422, "{path} -> {json}");
        assert_eq!(json["error"]["code"], code, "{path} -> {json}");
        assert_eq!(json["error"]["field"], field, "{path} -> {json}");
    }
}

/// The query string spells the parameters the way it wants to.
///
/// The regression this pins: the paging reads its parameters the
/// way the rest of the API reads its query string — a percent-
/// encoded name is the same name, and a repeated parameter is the
/// first one.
#[tokio::test]
async fn the_paging_parameters_are_read_the_way_the_query_string_spells_them() {
    let server = start_api().await;
    seed_all(&server.app, "one", 1).await;
    seed_all(&server.app, "two", 2).await;

    let (status, json) = server.call("GET", "/api/v1/sites?%6Cimit=1").await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(entries("/api/v1/sites", &json).len(), 1, "{json}");

    let (status, json) = server.call("GET", "/api/v1/sites?limit=1&limit=2").await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(entries("/api/v1/sites", &json).len(), 1, "{json}");
}

/// An offset past the end of the list is an empty list — reading to
/// the end is a normal path, not an error.
#[tokio::test]
async fn an_offset_past_the_end_is_an_empty_list() {
    let server = start_api().await;
    seed_all(&server.app, "one", 1).await;
    let (status, json) = server.call("GET", "/api/v1/sites?offset=100000").await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(json, serde_json::json!([]));
}

/// The per-site lists are ordered by their site name.
///
/// The regression this pins: the lists come out of a `HashMap`, so
/// without an order of their own a page could repeat an entry or
/// skip one.
#[tokio::test]
async fn the_per_site_lists_are_ordered_by_site_name() {
    let server = start_api().await;
    seed_all(&server.app, "b-site", 2).await;
    seed_all(&server.app, "a-site", 1).await;

    for path in [
        "/api/v1/site_rate_limits",
        "/api/v1/site_rate_limit_bots",
        "/api/v1/site_providers",
        "/api/v1/site_origin_allow",
    ] {
        let (status, json) = server.call("GET", path).await;
        assert_eq!(status, 200, "{path} -> {json}");
        let names = entries(path, &json)
            .iter()
            .map(|e| e["site_name"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec!["a-site".to_string(), "b-site".to_string()],
            "{path} -> {json}"
        );
    }
}

/// A single resource ignores the paging parameters.
#[tokio::test]
async fn a_single_resource_ignores_the_paging_parameters() {
    let server = start_api().await;
    seed_all(&server.app, "one", 1).await;
    let (status, plain) = server.call("GET", "/api/v1/sites/one").await;
    assert_eq!(status, 200, "{plain}");
    let (status, paged) = server.call("GET", "/api/v1/sites/one?limit=2").await;
    assert_eq!(status, 200, "{paged}");
    assert_eq!(plain, paged, "a single resource is not paged");
}

/// A write ignores the paging parameters too.
#[tokio::test]
async fn a_write_ignores_the_paging_parameters() {
    let server = start_api().await;
    let body = serde_json::json!({
        "name": "written",
        "backend": "http://127.0.0.1:8080",
    })
    .to_string();
    let (status, json) = server
        .call_with("POST", "/api/v1/sites?limit=2", body.as_bytes())
        .await;
    assert_eq!(status, 201, "{json}");
}

/// The paging is not a new capability — the published view of the
/// node does not change.
#[tokio::test]
async fn the_paging_is_not_a_new_capability() {
    let server = start_api().await;
    let (status, json) = server.call("GET", "/api/v1/instance").await;
    assert_eq!(status, 200, "{json}");
    let capabilities = json["capabilities"]
        .as_array()
        .unwrap_or_else(|| panic!("the capabilities -> {json}"));
    assert!(
        !capabilities.iter().any(|c| c == "paging"),
        "{capabilities:?}"
    );
}

// ── The certificates (issue #371) ─────────────────────────────────────────

/// A certificate row with a blob on disk.
///
/// The blob is the file the view's digest and size describe, so the
/// test writes a real one.
async fn seed_cert(app: &App, domain: &str, source: &str) {
    let cert_dir = app.cert_manager.cert_dir.clone();
    let path = cert_dir.join(domain);
    let blob = format!("the blob of {domain}");
    tokio::fs::create_dir_all(&cert_dir)
        .await
        .expect("the cert dir");
    tokio::fs::write(&path, blob.as_bytes())
        .await
        .expect("the blob");

    let domain = domain.to_string();
    let path = path.to_string_lossy().into_owned();
    let source = source.to_string();
    app.with_db_res(move |db| {
        let now = chrono::Utc::now();
        pangolin_core::db::upsert_cert(
            db,
            &pangolin_core::types::Cert {
                domain: domain.clone(),
                cert_file: path.clone(),
                key_file: path,
                expires_at: Some(now),
                created_at: now,
                sans: vec![domain.clone()],
                source: source.clone(),
                acme_dns_provider: None,
                acme_account_id: None,
                issued_at: 1_700_000_000,
                status: pangolin_core::types::CertStatus::Issued,
                started_at: None,
                last_error: None,
                next_retry_at: None,
                error_class: None,
                attempt_count: 0,
                order_url: None,
            },
        )?;
        Ok(())
    })
    .await
    .expect("the certificate row is written");
}

/// The list carries the certificates the node holds.
#[tokio::test]
async fn the_certificate_list_carries_the_nodes_certificates() {
    let server = start_api().await;
    seed_cert(&server.app, "example.com", "central").await;

    let (status, json) = server.call("GET", "/api/v1/certs").await;
    assert_eq!(status, 200, "{json}");
    let items = entries("/api/v1/certs", &json);
    assert_eq!(items.len(), 1, "{json}");
    assert_eq!(items[0]["domain"], "example.com");
    assert_eq!(items[0]["source"], "central");
    assert_eq!(items[0]["status"], "issued");
    assert_eq!(
        items[0]["size"].as_u64(),
        Some(("the blob of example.com").len() as u64),
        "{json}"
    );
    assert!(
        !items[0]["sha256"].as_str().unwrap_or_default().is_empty(),
        "the digest must be there: {json}"
    );
}

/// One certificate answers with its own view.
#[tokio::test]
async fn one_certificate_answers_with_its_view() {
    let server = start_api().await;
    seed_cert(&server.app, "example.com", "central").await;

    let (status, json) = server.call("GET", "/api/v1/certs/example.com").await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(json["domain"], "example.com");
    assert_eq!(json["source"], "central");
}

/// A certificate the node does not hold is a `404`.
#[tokio::test]
async fn a_certificate_the_node_does_not_hold_is_a_not_found() {
    let server = start_api().await;

    let (status, json) = server.call("GET", "/api/v1/certs/example.com").await;
    assert_eq!(status, 404, "{json}");
    assert_eq!(json["error"]["code"], "cert_not_found", "{json}");

    let (status, json) = server.call("GET", "/api/v1/certs/example.com/blob").await;
    assert_eq!(status, 404, "{json}");
    assert_eq!(json["error"]["code"], "cert_not_found", "{json}");
}

/// The blob is the material, byte for byte.
#[tokio::test]
async fn the_blob_is_the_material_byte_for_byte() {
    let server = start_api().await;
    seed_cert(&server.app, "example.com", "central").await;

    let (status, body) = server
        .call_raw("GET", "/api/v1/certs/example.com/blob")
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        String::from_utf8_lossy(&body),
        "the blob of example.com",
        "the blob must be returned unchanged"
    );
}

/// A wildcard in the path is percent-decoded before the lookup.
#[tokio::test]
async fn a_wildcard_in_the_path_is_decoded() {
    let server = start_api().await;
    seed_cert(&server.app, "*.example.com", "central").await;

    let (status, json) = server.call("GET", "/api/v1/certs/%2A.example.com").await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(json["domain"], "*.example.com");
}

/// The instance view reports the node's runtime mode (issue #371).
#[tokio::test]
async fn the_instance_reports_the_runtime_mode() {
    let server = start_api().await;

    let (status, json) = server.call("GET", "/api/v1/instance").await;
    assert_eq!(status, 200, "{json}");
    assert_eq!(json["is_cluster"].as_bool(), Some(false), "{json}");
    assert!(
        json["capabilities"]
            .as_array()
            .expect("the capabilities")
            .contains(&serde_json::Value::String("certs".to_string())),
        "the API must offer the certificates: {json}"
    );
}
