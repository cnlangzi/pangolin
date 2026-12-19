use super::*;
use std::net::Ipv4Addr;

fn ip(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(a, b, c, d))
}

#[test]
fn the_default_403_page_is_a_self_contained_document() {
    // R12: the built-in 403 page must be a complete HTML
    // document with no external references — the page is served
    // by the gateway, so it cannot depend on anything the client
    // may not be able to reach.
    let page = default_403_page();
    assert!(page.starts_with("<!DOCTYPE html>"), "{page}");
    assert!(page.contains("<html lang=\"en\">"), "{page}");
    assert!(page.trim_end().ends_with("</html>"), "{page}");
    assert!(page.contains("403"), "{page}");
    // No external references: no scripts, no stylesheets, no
    // images, no absolute URLs.
    for forbidden in ["<script", "src=", "href=", "http://", "https://"] {
        assert!(
            !page.contains(forbidden),
            "the default 403 page must not reference {forbidden}: {page}"
        );
    }
}

#[test]
fn the_default_403_page_does_not_leak_the_deployment_topology() {
    // R12: the wording must not tell the client that the site
    // sits behind a CDN or that its address was rejected — that
    // would leak the deployment's topology to a scanner.
    let page = default_403_page().to_lowercase();
    for forbidden in ["cdn", "cloudflare", "origin", "allowlist", "ip range"] {
        assert!(
            !page.contains(forbidden),
            "the default 403 page must not mention {forbidden}: {page}"
        );
    }
}

fn policy(req_limit: u32, page_limit: u32) -> RateLimitPolicy {
    RateLimitPolicy {
        enabled: true,
        req_limit,
        req_window_secs: 60,
        page_limit,
        page_window_secs: 3600,
        ip_capacity: 64,
        throttle_capacity: 64,
        throttle_secs: 600,
        custom_429_body: None,
        custom_403_body: None,
    }
}

fn config(p: RateLimitPolicy) -> SiteLimitConfig {
    SiteLimitConfig {
        policy: p,
        ..Default::default()
    }
}

fn limiter_with(p: RateLimitPolicy) -> (Arc<RateLimiter>, SiteLimitConfig) {
    let limiter = RateLimiter::new();
    let cfg = config(p);
    let mut configs = HashMap::new();
    configs.insert("site".to_string(), Arc::new(cfg.clone()));
    limiter.reconfigure(&configs);
    (limiter, cfg)
}

/// A limiter with one site per name. Every site lists `bots` in
/// its bot-limited set, so a request that carries one of those
/// bot identities is counted and limited like any other client
/// (issue #131) — the static-asset exclusion applies to it as
/// well — and the limiter records the name.
fn limiter_with_bot_limited_sites(
    p: RateLimitPolicy,
    names: &[&str],
    bots: &[&str],
) -> (Arc<RateLimiter>, HashMap<String, SiteLimitConfig>) {
    let limiter = RateLimiter::new();
    let mut configs = HashMap::new();
    for name in names {
        configs.insert(
            name.to_string(),
            Arc::new(SiteLimitConfig {
                policy: p.clone(),
                bot_limited: bots.iter().map(|b| b.to_string()).collect(),
                ..Default::default()
            }),
        );
    }
    limiter.reconfigure(&configs);
    (
        limiter,
        configs
            .into_iter()
            .map(|(name, cfg)| (name, (*cfg).clone()))
            .collect(),
    )
}

#[test]
fn default_429_page_is_a_self_contained_html_document() {
    let page = default_429_page(42);
    assert!(page.starts_with("<!DOCTYPE html>"), "{page}");
    assert!(
        page.contains("<title>429 Too Many Requests</title>"),
        "{page}"
    );
    // The wait time is part of the page.
    assert!(page.contains(">42<"), "{page}");
    // No external resources — the page is served by the gateway.
    assert!(!page.contains("http://"), "{page}");
    assert!(!page.contains("https://"), "{page}");
}

#[test]
fn ip_rules_longest_prefix_wins() {
    let mut wl = IpRules::new();
    wl.insert("10.0.0.0/8").unwrap();
    let mut bl = IpRules::new();
    bl.insert("10.1.2.3").unwrap();
    let cfg = SiteLimitConfig {
        policy: RateLimitPolicy::default(),
        whitelist: wl,
        blacklist: bl,
        ..Default::default()
    };
    // The /32 is the longer prefix → blacklist wins.
    assert_eq!(cfg.rule_match(ip(10, 1, 2, 3)), Some(RuleKind::Blacklist));
    // Only the /8 matches → whitelist.
    assert_eq!(cfg.rule_match(ip(10, 9, 9, 9)), Some(RuleKind::Whitelist));
}

#[test]
fn ip_rules_whitelist_wins_ties() {
    let mut wl = IpRules::new();
    wl.insert("10.1.2.3").unwrap();
    let mut bl = IpRules::new();
    bl.insert("10.1.2.0/24").unwrap();
    let cfg = SiteLimitConfig {
        policy: RateLimitPolicy::default(),
        whitelist: wl,
        blacklist: bl,
        ..Default::default()
    };
    assert_eq!(cfg.rule_match(ip(10, 1, 2, 3)), Some(RuleKind::Whitelist));
    assert_eq!(cfg.rule_match(ip(10, 1, 2, 4)), Some(RuleKind::Blacklist));
}

#[test]
fn ip_rules_reject_malformed_cidr() {
    let mut rules = IpRules::new();
    assert!(rules.insert("not-an-ip").is_err());
    assert!(rules.insert("10.0.0.0/99").is_err());
    assert!(rules.insert("").is_err());
    assert!(rules.insert("10.0.0.0/8").is_ok());
}

/// A site with a thousand IP rules must not pay a thousand
/// comparisons per request (issue #253).
///
/// `rule_match` consults the whitelist and the blacklist, so a
/// linear scan cost two thousand comparisons per request. The
/// rules are matched through a prefix tree now, which walks the
/// address bit by bit — the cost no longer depends on the number
/// of rules. The budget is the one the issue names: 1000 matches
/// in under 10 ms.
#[test]
fn a_thousand_ip_rules_are_matched_in_milliseconds() {
    let mut wl = IpRules::new();
    let mut bl = IpRules::new();
    for i in 0..1000u32 {
        wl.insert(&format!("10.{}.{}.0/24", i / 256, i % 256))
            .unwrap();
        bl.insert(&format!("192.168.{}.0/24", i % 256)).unwrap();
    }
    let cfg = SiteLimitConfig {
        policy: RateLimitPolicy::default(),
        whitelist: wl,
        blacklist: bl,
        ..Default::default()
    };

    let start = std::time::Instant::now();
    let mut whitelist_hits = 0usize;
    for i in 0..1000u32 {
        if cfg.rule_match(ip(10, (i / 256) as u8, (i % 256) as u8, 7)) == Some(RuleKind::Whitelist)
        {
            whitelist_hits += 1;
        }
    }
    let elapsed = start.elapsed();

    assert_eq!(
        whitelist_hits, 1000,
        "every probe hits its own whitelist rule"
    );
    assert!(
        elapsed.as_millis() < 10,
        "1000 rule matches over 1000 rules took {elapsed:?} — the matching is \
             not independent of the number of rules"
    );
}

#[test]
fn request_limit_trips_after_n_requests() {
    let (limiter, cfg) = limiter_with(policy(2, 0));
    let client = ip(203, 0, 113, 5);
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    match limiter.check(
        "site",
        &cfg,
        Some(client),
        None,
        Some("/"),
        ClientGeo::default(),
    ) {
        LimitDecision::Throttled { retry_after } => {
            assert!((1..=60).contains(&retry_after));
        }
        other => panic!("expected throttled, got {other:?}"),
    }
}

#[test]
fn zero_request_limit_disables_the_dimension() {
    let (limiter, cfg) = limiter_with(policy(0, 0));
    let client = ip(203, 0, 113, 6);
    for _ in 0..100 {
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(client),
                None,
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Allow
        );
    }
}

#[test]
fn distinct_pages_are_counted_and_repeats_are_not() {
    let (limiter, cfg) = limiter_with(policy(0, 5));
    let client = ip(203, 0, 113, 7);
    // Five distinct pages are within the limit.
    for i in 0..5 {
        let key = format!("/page-{i}");
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(client),
                None,
                Some(&key),
                ClientGeo::default()
            ),
            LimitDecision::Allow,
            "page {i} should be within the limit"
        );
    }
    // The same page again does not grow the count.
    for _ in 0..20 {
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(client),
                None,
                Some("/page-0"),
                ClientGeo::default()
            ),
            LimitDecision::Allow
        );
    }
    // A twentieth distinct page is far above the limit.
    let mut decision = LimitDecision::Allow;
    for i in 5..20 {
        let key = format!("/page-{i}");
        decision = limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some(&key),
            ClientGeo::default(),
        );
    }
    assert!(
        matches!(decision, LimitDecision::Throttled { .. }),
        "twenty distinct pages must trip the limit, got {decision:?}"
    );
}

#[test]
fn query_string_makes_a_new_page() {
    let (limiter, cfg) = limiter_with(policy(0, 2));
    let client = ip(203, 0, 113, 8);
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/a?id=1"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/a?id=2"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    // Third distinct page → over the limit of 2.
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/a?id=3"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));
}

/// One request from `client` for `target` — no bot identity and no
/// geo, which is what the counter tests need.
fn check(
    limiter: &RateLimiter,
    cfg: &SiteLimitConfig,
    client: IpAddr,
    target: &str,
) -> LimitDecision {
    limiter.check(
        "site",
        cfg,
        Some(client),
        None,
        Some(target),
        ClientGeo::default(),
    )
}

#[test]
fn a_static_asset_is_counted_by_neither_dimension() {
    let (limiter, cfg) = limiter_with(policy(10, 10));
    let client = ip(203, 0, 113, 40);
    // A crawler that walks a hundred images has fetched no content:
    // it is served every time and none of it is counted.
    for i in 0..100 {
        let target = format!("/img/{i}.png");
        assert_eq!(
            check(&limiter, &cfg, client, &target),
            LimitDecision::Allow,
            "image {i} must be served"
        );
    }
    let snap = limiter.snapshot_now();
    assert_eq!(snap.sites[0].counted, 0);
    assert_eq!(snap.sites[0].req_over_events, 0);
    assert_eq!(snap.sites[0].page_over_events, 0);
    assert_eq!(snap.sites[0].throttled, 0);
}

#[test]
fn a_static_asset_request_is_not_counted_toward_the_request_limit() {
    let (limiter, cfg) = limiter_with(policy(10, 0));
    let client = ip(203, 0, 113, 41);
    for i in 0..100 {
        let target = format!("/img/{i}.png");
        assert_eq!(
            check(&limiter, &cfg, client, &target),
            LimitDecision::Allow,
            "image {i} must be served"
        );
    }
    // The images took none of the ten requests the limit allows, so
    // the tenth content request is still within it …
    for i in 0..10 {
        let target = format!("/page-{i}");
        assert_eq!(
            check(&limiter, &cfg, client, &target),
            LimitDecision::Allow,
            "content request {i} must be within the limit"
        );
    }
    // … and the eleventh one is over it.
    assert!(matches!(
        check(&limiter, &cfg, client, "/page-10"),
        LimitDecision::Throttled { .. }
    ));
}

#[test]
fn a_static_asset_does_not_consume_a_page_slot() {
    let (limiter, cfg) = limiter_with(policy(0, 1));
    let client = ip(203, 0, 113, 42);
    for i in 0..100 {
        let target = format!("/img/{i}.png");
        assert_eq!(
            check(&limiter, &cfg, client, &target),
            LimitDecision::Allow,
            "image {i} must be served"
        );
    }
    // The first content page is the client's first distinct page.
    assert_eq!(
        check(&limiter, &cfg, client, "/a.html"),
        LimitDecision::Allow
    );
    // The second one is over the limit of one page.
    assert!(matches!(
        check(&limiter, &cfg, client, "/b.html"),
        LimitDecision::Throttled { .. }
    ));
}

#[test]
fn a_content_page_still_trips_the_page_limit() {
    let (limiter, cfg) = limiter_with(policy(0, 5));
    let client = ip(203, 0, 113, 43);
    for i in 0..5 {
        let target = format!("/page-{i}.html");
        assert_eq!(
            check(&limiter, &cfg, client, &target),
            LimitDecision::Allow,
            "page {i} must be within the limit"
        );
    }
    assert!(matches!(
        check(&limiter, &cfg, client, "/page-5.html"),
        LimitDecision::Throttled { .. }
    ));
}

#[test]
fn a_throttled_client_is_still_rejected_on_a_static_asset() {
    let (limiter, cfg) = limiter_with(policy(1, 0));
    let client = ip(203, 0, 113, 44);
    check(&limiter, &cfg, client, "/");
    assert!(matches!(
        check(&limiter, &cfg, client, "/"),
        LimitDecision::Throttled { .. }
    ));
    // The penalty box is the limiter's backstop: switching to an
    // image does not release a client it has already caught.
    assert!(matches!(
        check(&limiter, &cfg, client, "/a.png"),
        LimitDecision::Throttled { .. }
    ));
}

#[test]
fn a_blacklisted_client_is_still_rejected_on_a_static_asset() {
    let (limiter, mut cfg) = limiter_with(policy(10, 10));
    cfg.blacklist.insert("192.0.2.8").unwrap();
    assert_eq!(
        check(&limiter, &cfg, ip(192, 0, 2, 8), "/a.png"),
        LimitDecision::Blocked
    );
}

#[test]
fn known_bot_is_exempt() {
    let (limiter, cfg) = limiter_with(policy(1, 1));
    let client = ip(66, 249, 66, 1);
    for _ in 0..50 {
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(client),
                Some("googlebot"),
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Allow
        );
    }
}

/// A bot the site lists is **not** exempt: it is counted against
/// the site's limits and answered 429 when it is over them
/// (issue #131).
#[test]
fn a_listed_bot_is_not_exempt() {
    let (limiter, mut cfg) = limiter_with(policy(1, 1));
    cfg.bot_limited.insert("googlebot".to_string());
    let client = ip(66, 249, 66, 1);

    // The first request fits the limit of 1 per window…
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    // …the second one is over it.
    assert!(
        matches!(
            limiter.check(
                "site",
                &cfg,
                Some(client),
                Some("googlebot"),
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Throttled { .. }
        ),
        "a listed bot must be counted against the site's limits"
    );
}

/// A bot the site does **not** list stays exempt, even on a site
/// that limits another bot.
#[test]
fn an_unlisted_bot_stays_exempt() {
    let (limiter, mut cfg) = limiter_with(policy(1, 1));
    cfg.bot_limited.insert("gptbot".to_string());
    let client = ip(66, 249, 66, 1);
    for _ in 0..50 {
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(client),
                Some("googlebot"),
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Allow
        );
    }
}

/// The IP rules keep their precedence over the bot list: a listed
/// bot whose IP is blacklisted is still rejected with 403, and a
/// whitelisted IP is still exempt.
#[test]
fn the_ip_rules_keep_their_precedence_over_the_bot_list() {
    let (limiter, mut cfg) = limiter_with(policy(10, 10));
    cfg.bot_limited.insert("googlebot".to_string());
    cfg.blacklist.insert("66.249.64.0/19").unwrap();
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(ip(66, 249, 66, 1)),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Blocked
    );

    let (limiter, mut cfg) = limiter_with(policy(1, 1));
    cfg.bot_limited.insert("googlebot".to_string());
    cfg.whitelist.insert("10.0.0.0/8").unwrap();
    for _ in 0..20 {
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(ip(10, 1, 1, 1)),
                Some("googlebot"),
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Allow
        );
    }
}

/// A bot id the site lists but the registry does not know never
/// matches a request — only a bot the verifier knows can produce
/// a verified bot.
#[test]
fn an_unknown_bot_id_never_matches() {
    let (limiter, mut cfg) = limiter_with(policy(1, 1));
    cfg.bot_limited.insert("not-a-real-bot".to_string());
    let client = ip(66, 249, 66, 1);
    for _ in 0..50 {
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(client),
                Some("googlebot"),
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Allow
        );
    }
}

/// Changing the site's bot-limited list releases the site's
/// runtime state, exactly like a policy change (issue #131).
///
/// Without it a bot that is removed from the list stays in the
/// penalty box, and a bot that is re-added is immediately over
/// the limit on the strength of the counters it collected before
/// it was listed.
#[test]
fn a_bot_list_change_releases_the_sites_state() {
    let limiter = RateLimiter::new();
    let client = ip(66, 249, 66, 1);
    let mut cfg = config(policy(1, 1));

    // The bot is listed and trips the limit.
    cfg.bot_limited.insert("googlebot".to_string());
    let mut configs = HashMap::new();
    configs.insert("site".to_string(), Arc::new(cfg.clone()));
    limiter.reconfigure(&configs);
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(
        matches!(
            limiter.check(
                "site",
                &cfg,
                Some(client),
                Some("googlebot"),
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Throttled { .. }
        ),
        "the listed bot trips the limit"
    );

    // The operator removes the bot from the list — the state is
    // released, so the bot is served again right away.
    cfg.bot_limited.clear();
    let mut configs = HashMap::new();
    configs.insert("site".to_string(), Arc::new(cfg.clone()));
    limiter.reconfigure(&configs);
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );

    // And listing it again starts it from a fresh window.
    cfg.bot_limited.insert("googlebot".to_string());
    let mut configs = HashMap::new();
    configs.insert("site".to_string(), Arc::new(cfg.clone()));
    limiter.reconfigure(&configs);
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
}

/// An *unchanged* configuration keeps the counters — a reload
/// triggered by an unrelated admin write must not hand every
/// client a fresh window.
#[test]
fn an_unchanged_bot_list_keeps_the_counters() {
    let limiter = RateLimiter::new();
    let client = ip(66, 249, 66, 1);
    let mut cfg = config(policy(1, 1));
    cfg.bot_limited.insert("googlebot".to_string());
    let mut configs = HashMap::new();
    configs.insert("site".to_string(), Arc::new(cfg.clone()));
    limiter.reconfigure(&configs);

    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    // The same configuration again — the counter survives, so the
    // bot is still over the limit.
    let mut configs = HashMap::new();
    configs.insert("site".to_string(), Arc::new(cfg.clone()));
    limiter.reconfigure(&configs);
    assert!(
        matches!(
            limiter.check(
                "site",
                &cfg,
                Some(client),
                Some("googlebot"),
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Throttled { .. }
        ),
        "an unchanged configuration must not reset the counters"
    );
}

#[test]
fn whitelist_is_exempt_and_blacklist_blocks() {
    let (limiter, mut cfg) = limiter_with(policy(1, 1));
    cfg.whitelist.insert("10.0.0.0/8").unwrap();
    cfg.blacklist.insert("192.0.2.7").unwrap();

    // Whitelisted → never limited.
    for _ in 0..20 {
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(ip(10, 1, 1, 1)),
                None,
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Allow
        );
    }
    // Blacklisted → 403, even before the limits are reached.
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(ip(192, 0, 2, 7)),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Blocked
    );
}

#[test]
fn blacklist_beats_the_known_bot_exemption() {
    let (limiter, mut cfg) = limiter_with(policy(10, 10));
    cfg.blacklist.insert("66.249.64.0/19").unwrap();
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(ip(66, 249, 66, 1)),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Blocked
    );
}

#[test]
fn missing_client_ip_is_not_counted() {
    let (limiter, cfg) = limiter_with(policy(1, 1));
    for _ in 0..10 {
        assert_eq!(
            limiter.check("site", &cfg, None, None, Some("/"), ClientGeo::default()),
            LimitDecision::Allow
        );
    }
}

#[test]
fn disabled_policy_does_not_limit_but_rules_still_apply() {
    let (limiter, mut cfg) = limiter_with(policy(1, 1));
    cfg.policy.enabled = false;
    cfg.blacklist.insert("192.0.2.9").unwrap();
    let client = ip(203, 0, 113, 20);
    for _ in 0..20 {
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(client),
                None,
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Allow
        );
    }
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(ip(192, 0, 2, 9)),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Blocked
    );
}

#[test]
fn penalty_box_keeps_rejecting_after_the_first_trip() {
    let (limiter, cfg) = limiter_with(policy(1, 0));
    let client = ip(203, 0, 113, 30);
    limiter.check(
        "site",
        &cfg,
        Some(client),
        None,
        Some("/"),
        ClientGeo::default(),
    );
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));
    // Still throttled — the penalty box remembers the client.
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));
}

#[test]
fn two_sites_have_independent_counters() {
    let limiter = RateLimiter::new();
    let cfg_a = Arc::new(config(policy(1, 0)));
    let cfg_b = Arc::new(config(policy(1, 0)));
    let mut configs = HashMap::new();
    configs.insert("a".to_string(), cfg_a.clone());
    configs.insert("b".to_string(), cfg_b.clone());
    limiter.reconfigure(&configs);

    let client = ip(203, 0, 113, 40);
    assert_eq!(
        limiter.check(
            "a",
            &cfg_a,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    // Site b has its own counter — the client is fresh there.
    assert_eq!(
        limiter.check(
            "b",
            &cfg_b,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "a",
            &cfg_a,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));
}

#[test]
fn sketch_counts_exactly_below_the_prefix_limit() {
    let mut sketch = PageSketch::default();
    for i in 0..EXACT_PREFIX as u64 {
        sketch.insert(mix64(i));
    }
    assert_eq!(sketch.estimate(), EXACT_PREFIX as f64);
    // A repeat does not grow the count.
    sketch.insert(mix64(0));
    assert_eq!(sketch.estimate(), EXACT_PREFIX as f64);
}

#[test]
fn sketch_estimate_grows_with_distinct_pages() {
    let mut sketch = PageSketch::default();
    for i in 0..1000u64 {
        sketch.insert(mix64(i));
    }
    let est = sketch.estimate();
    assert!((700.0..1300.0).contains(&est), "expected ~1000, got {est}");
}

#[test]
fn window_advance_releases_the_slots() {
    let mut st = LimiterState::new(&policy(1, 0));
    // Move the epoch start far into the past — the window elapsed.
    let now = Instant::now();
    st.req_epoch_start = now - Duration::from_secs(70);
    assert!(
        st.advance_req_epoch(now, 60),
        "the epoch must move on when the window elapsed"
    );
    assert_eq!(st.req_epoch, 1);
}

#[test]
fn epoch_advance_is_o1() {
    let mut epoch = 0u32;
    let mut start = Instant::now() - Duration::from_secs(3600);
    let now = Instant::now();
    advance_epoch(&mut epoch, &mut start, 60, now);
    assert_eq!(epoch, 60);
}

#[test]
fn log_throttle_logs_the_first_and_every_thousandth() {
    assert!(!should_log(0));
    assert!(should_log(1));
    assert!(!should_log(2));
    assert!(!should_log(999));
    assert!(should_log(1000));
    assert!(should_log(2000));
    assert!(!should_log(2001));
}

#[test]
fn two_thousand_rejections_produce_at_most_three_log_lines() {
    // R18: an attack must not flood the log — the first, the
    // 1000th and the 2000th rejection are logged, nothing else.
    let logged = (1..=2000u64).filter(|n| should_log(*n)).count();
    assert_eq!(logged, 3);
}

/// The per-site bot list travels into the site's configuration; a
/// site without an entry keeps an empty list (every verified bot
/// exempt).
#[test]
fn the_bot_list_is_filled_per_site() {
    let names = vec!["a".to_string(), "b".to_string()];
    let mut bot_limits: HashMap<String, BTreeSet<String>> = HashMap::new();
    bot_limits.insert(
        "a".to_string(),
        ["gptbot".to_string(), "ccbot".to_string()]
            .into_iter()
            .collect(),
    );
    let configs = build_limit_configs(&names, &HashMap::new(), &[], &bot_limits);
    assert_eq!(
        configs["a"].bot_limited,
        ["gptbot".to_string(), "ccbot".to_string()]
            .into_iter()
            .collect::<BTreeSet<String>>()
    );
    assert!(configs["b"].bot_limited.is_empty());
}

#[test]
fn global_rules_apply_to_every_site() {
    let rules = vec![IpRule {
        id: "global|blacklist|192.0.2.0/24".to_string(),
        scope: "global".to_string(),
        kind: RuleKind::Blacklist,
        cidr: "192.0.2.0/24".to_string(),
        note: None,
        created_at: chrono::Utc::now(),
    }];
    let names = vec!["a".to_string(), "b".to_string()];
    let configs = build_limit_configs(&names, &HashMap::new(), &rules, &HashMap::new());
    assert_eq!(
        configs["a"].rule_match(ip(192, 0, 2, 1)),
        Some(RuleKind::Blacklist)
    );
    assert_eq!(
        configs["b"].rule_match(ip(192, 0, 2, 1)),
        Some(RuleKind::Blacklist)
    );
}

#[test]
fn site_scoped_rules_do_not_leak() {
    let rules = vec![IpRule {
        id: "a|blacklist|192.0.2.0/24".to_string(),
        scope: "a".to_string(),
        kind: RuleKind::Blacklist,
        cidr: "192.0.2.0/24".to_string(),
        note: None,
        created_at: chrono::Utc::now(),
    }];
    let names = vec!["a".to_string(), "b".to_string()];
    let configs = build_limit_configs(&names, &HashMap::new(), &rules, &HashMap::new());
    assert_eq!(
        configs["a"].rule_match(ip(192, 0, 2, 1)),
        Some(RuleKind::Blacklist)
    );
    assert_eq!(configs["b"].rule_match(ip(192, 0, 2, 1)), None);
}

#[test]
fn published_snapshot_updates() {
    let limiter = RateLimiter::new();
    let cfg = Arc::new(config(policy(42, 0)));
    let mut configs = HashMap::new();
    configs.insert("limited".to_string(), cfg.clone());
    limiter.reconfigure(&configs);
    // The publisher refreshes the snapshot once per second — poll
    // for it instead of sleeping a fixed amount.
    let mut snap = limiter.snapshot();
    for _ in 0..50 {
        if !snap.sites.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        snap = limiter.snapshot();
    }
    assert_eq!(snap.sites.len(), 1);
    assert_eq!(snap.sites[0].req_limit, 42);
}

#[test]
fn the_reputation_verdict_reaches_the_snapshot() {
    // The verdict the reputation library reached for a throttled
    // client is recorded on the client's row, so the rate-limit
    // page can show it (issue #141). The recording does not touch
    // the limiter's own counters or its decision.
    use crate::reputation::BadbotVerdict;

    let mut p = policy(1, 0);
    p.req_window_secs = 60;
    let (limiter, cfg) = limiter_with(p);
    let client = ip(198, 51, 100, 30);

    // The first request is within the limit, the second is over it
    // — the limiter answers `429`.
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));

    // The proxy asks the library and records what it said.
    limiter.record_rejection_details(
        "site",
        None,
        client,
        None,
        Some(BadbotVerdict::BotUserAgent),
    );

    let snap = limiter.snapshot_now();
    assert_eq!(snap.blocked.len(), 1, "the client must be remembered");
    assert_eq!(
        snap.blocked[0].badbot,
        Some(BadbotVerdict::BotUserAgent),
        "the verdict must reach the snapshot"
    );
    // The limiter's own counters are untouched by the recording.
    assert_eq!(snap.blocked[0].throttled, 1);
    assert_eq!(snap.blocked[0].rule_blocks, 0);
    // And the per-site table carries the verdict too.
    assert_eq!(snap.top_over.len(), 1);
    assert_eq!(snap.top_over[0].badbot, Some(BadbotVerdict::BotUserAgent));
}

#[test]
fn a_verdict_for_a_client_that_was_never_rejected_is_dropped() {
    // The library is only consulted on the throttle path, so a
    // verdict always belongs to a client the limiter rejected —
    // there is no row to attach it to otherwise.
    use crate::reputation::BadbotVerdict;

    let (limiter, _cfg) = limiter_with(policy(1, 0));
    limiter.record_rejection_details(
        "site",
        None,
        ip(198, 51, 100, 31),
        None,
        Some(BadbotVerdict::BadAddress),
    );
    let snap = limiter.snapshot_now();
    assert!(snap.blocked.is_empty(), "no row, no verdict");
    assert!(snap.top_over.is_empty());
}

#[test]
fn the_penalty_box_expires_after_the_block_window() {
    // The block window is what keeps a throttled client out; once
    // it elapses the client is served again (and — with a block
    // window that is at least as long as the counting window —
    // it gets a fresh counting window).
    let mut p = policy(1, 0);
    p.req_window_secs = 1;
    p.throttle_secs = 1;
    let (limiter, cfg) = limiter_with(p);
    let client = ip(198, 51, 100, 20);

    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));

    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow,
        "the client must be served again once the block window elapsed"
    );
}

#[test]
fn the_blocked_list_records_the_rejected_clients() {
    let (limiter, mut cfg) = limiter_with(policy(1, 0));
    cfg.blacklist.insert("192.0.2.0/24").unwrap();

    // A blacklisted client → 403.
    let blocked_ip = ip(192, 0, 2, 5);
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(blocked_ip),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Blocked
    );

    // A client over the limit → 429.
    let throttled_ip = ip(198, 51, 100, 1);
    limiter.check(
        "site",
        &cfg,
        Some(throttled_ip),
        None,
        Some("/"),
        ClientGeo::default(),
    );
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(throttled_ip),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));

    let snap = limiter.snapshot_now();
    assert_eq!(snap.blocked.len(), 2, "{:?}", snap.blocked);
    let row = snap
        .blocked
        .iter()
        .find(|c| c.ip == blocked_ip.to_string())
        .expect("the blocked client is listed");
    assert_eq!(row.rule_blocks, 1);
    assert_eq!(row.throttled, 0);
    assert_eq!(row.site, "site");
    let row = snap
        .blocked
        .iter()
        .find(|c| c.ip == throttled_ip.to_string())
        .expect("the throttled client is listed");
    assert_eq!(row.rule_blocks, 0);
    assert_eq!(row.throttled, 1);
}

#[test]
fn snapshot_reports_the_counters() {
    let (limiter, cfg) = limiter_with(policy(1, 0));
    let client = ip(203, 0, 113, 60);
    limiter.check(
        "site",
        &cfg,
        Some(client),
        None,
        Some("/"),
        ClientGeo::default(),
    );
    limiter.check(
        "site",
        &cfg,
        Some(client),
        None,
        Some("/"),
        ClientGeo::default(),
    );
    let snap = limiter.snapshot_now();
    assert_eq!(snap.sites.len(), 1);
    assert_eq!(snap.sites[0].counted, 2);
    assert_eq!(snap.sites[0].req_over_events, 1);
    assert_eq!(snap.sites[0].throttled, 1);
    assert_eq!(snap.totals.enabled_sites, 1);
    assert_eq!(snap.top_over.len(), 1);
    assert_eq!(snap.top_over[0].ip, client.to_string());
}

#[test]
fn a_rejected_client_records_its_geo_and_the_first_rejection() {
    let (limiter, cfg) = limiter_with(policy(1, 0));
    let client = ip(203, 0, 113, 77);
    let geo = ClientGeo {
        country: Some("JP"),
        region: Some("13"),
    };
    // The first request is within the limit — nothing is recorded.
    assert_eq!(
        limiter.check("site", &cfg, Some(client), None, Some("/"), geo),
        LimitDecision::Allow
    );
    let before = chrono::Utc::now();
    assert!(matches!(
        limiter.check("site", &cfg, Some(client), None, Some("/"), geo),
        LimitDecision::Throttled { .. }
    ));

    let snap = limiter.snapshot_now();
    let row = snap
        .top_over
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the rejected client is listed");
    assert_eq!(row.country.as_deref(), Some("JP"));
    assert_eq!(row.region.as_deref(), Some("13"));
    assert_eq!(row.rule_blocks, 0);
    assert_eq!(row.throttled, 1);
    assert_eq!(row.first_seen_secs, 0);
    let delta = (row.first_seen_at - before).num_seconds();
    assert!(
        (-1..=1).contains(&delta),
        "the first rejection must be within a second of the check, got {delta}s"
    );
}

#[test]
fn the_first_geo_wins_and_a_missing_one_is_filled_in() {
    let (limiter, cfg) = limiter_with(policy(1, 0));

    // A client whose first rejection carried no geo: the next
    // rejection fills the empty one in.
    let client = ip(203, 0, 113, 78);
    limiter.check(
        "site",
        &cfg,
        Some(client),
        None,
        Some("/"),
        ClientGeo::default(),
    );
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo {
                country: Some("DE"),
                region: Some("BE"),
            }
        ),
        LimitDecision::Throttled { .. }
    ));
    let snap = limiter.snapshot_now();
    let row = snap
        .top_over
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the rejected client is listed");
    assert_eq!(row.country.as_deref(), Some("DE"));
    assert_eq!(row.region.as_deref(), Some("BE"));

    // A client whose first rejection carried a geo: the later one
    // does not overwrite it.
    let client = ip(203, 0, 113, 79);
    limiter.check(
        "site",
        &cfg,
        Some(client),
        None,
        Some("/"),
        ClientGeo::default(),
    );
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo {
                country: Some("FR"),
                region: Some("IDF"),
            }
        ),
        LimitDecision::Throttled { .. }
    ));
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo {
                country: Some("US"),
                region: Some("CA"),
            }
        ),
        LimitDecision::Throttled { .. }
    ));
    let snap = limiter.snapshot_now();
    let row = snap
        .top_over
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the rejected client is listed");
    assert_eq!(row.country.as_deref(), Some("FR"));
    assert_eq!(row.region.as_deref(), Some("IDF"));
}

#[test]
fn a_region_is_never_taken_from_another_country() {
    // The provider reported a country but no region on the first
    // rejection — the client then rotated to another exit node.
    // The row must not end up with the first country and the
    // second country's region: no request ever reported them
    // together.
    let (limiter, cfg) = limiter_with(policy(1, 0));
    let client = ip(203, 0, 113, 80);
    limiter.check(
        "site",
        &cfg,
        Some(client),
        None,
        Some("/"),
        ClientGeo::default(),
    );
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo {
                country: Some("JP"),
                region: None,
            }
        ),
        LimitDecision::Throttled { .. }
    ));
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo {
                country: Some("US"),
                region: Some("CA"),
            }
        ),
        LimitDecision::Throttled { .. }
    ));
    let snap = limiter.snapshot_now();
    let row = snap
        .top_over
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the rejected client is listed");
    assert_eq!(row.country.as_deref(), Some("JP"));
    assert_eq!(
        row.region, None,
        "the region belongs to another country and must not be recorded"
    );

    // The same country, though, does complete the row.
    let client = ip(203, 0, 113, 81);
    limiter.check(
        "site",
        &cfg,
        Some(client),
        None,
        Some("/"),
        ClientGeo::default(),
    );
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo {
                country: Some("JP"),
                region: None,
            }
        ),
        LimitDecision::Throttled { .. }
    ));
    assert!(matches!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo {
                country: Some("JP"),
                region: Some("13"),
            }
        ),
        LimitDecision::Throttled { .. }
    ));
    let snap = limiter.snapshot_now();
    let row = snap
        .top_over
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the rejected client is listed");
    assert_eq!(row.country.as_deref(), Some("JP"));
    assert_eq!(row.region.as_deref(), Some("13"));
}

#[test]
fn the_top_over_rows_are_ordered_by_the_total_rejections() {
    let (limiter, mut cfg) = limiter_with(policy(1, 0));
    cfg.blacklist.insert("192.0.2.7").unwrap();

    // The throttled client: five 429 answers.
    let throttled = ip(198, 51, 100, 20);
    limiter.check(
        "site",
        &cfg,
        Some(throttled),
        None,
        Some("/"),
        ClientGeo::default(),
    );
    for _ in 0..5 {
        assert!(matches!(
            limiter.check(
                "site",
                &cfg,
                Some(throttled),
                None,
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Throttled { .. }
        ));
    }
    // The blacklisted client: three 403 answers.
    let blocked = ip(192, 0, 2, 7);
    for _ in 0..3 {
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(blocked),
                None,
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Blocked
        );
    }

    let snap = limiter.snapshot_now();
    assert_eq!(snap.top_over.len(), 2, "{:?}", snap.top_over);
    // The 429 client is listed first — the rows are ordered by the
    // total number of rejections, not by the 429 count alone.
    assert_eq!(snap.top_over[0].ip, throttled.to_string());
    assert_eq!(snap.top_over[0].throttled, 5);
    assert_eq!(snap.top_over[0].rule_blocks, 0);
    assert_eq!(snap.top_over[1].ip, blocked.to_string());
    assert_eq!(snap.top_over[1].rule_blocks, 3);
    assert_eq!(snap.top_over[1].throttled, 0);
}

#[test]
fn the_top_over_table_shows_at_most_twenty_rows() {
    let (limiter, mut cfg) = limiter_with(policy(1, 0));
    cfg.blacklist.insert("192.0.2.0/24").unwrap();
    for i in 0..25u8 {
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(ip(192, 0, 2, i)),
                None,
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Blocked
        );
    }
    let snap = limiter.snapshot_now();
    assert_eq!(snap.top_over.len(), 20);
}

/// The bot name of a rejected client reaches the snapshot
/// (issue #134, R1).
#[test]
fn a_rejected_bot_reaches_the_snapshot_with_its_name() {
    let (limiter, cfgs) = limiter_with_bot_limited_sites(policy(1, 0), &["site"], &["googlebot"]);
    let cfg = &cfgs["site"];
    let client = ip(203, 0, 113, 40);
    // The first request fits the limit of 1, the second one is
    // over it.
    assert_eq!(
        limiter.check(
            "site",
            cfg,
            Some(client),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "site",
            cfg,
            Some(client),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));

    let snap = limiter.snapshot_now();
    let over = snap
        .top_over
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the rejected client is listed");
    assert_eq!(over.bot_name.as_deref(), Some("googlebot"));
    let blocked = snap
        .blocked
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the blocked client is listed");
    assert_eq!(blocked.bot_name.as_deref(), Some("googlebot"));
}

/// A rejected client that is not a verified known bot carries no
/// name (issue #134, R1).
#[test]
fn a_rejected_client_without_a_bot_carries_no_name() {
    let (limiter, cfgs) = limiter_with_bot_limited_sites(policy(1, 0), &["site"], &["googlebot"]);
    let cfg = &cfgs["site"];
    let client = ip(203, 0, 113, 41);
    assert_eq!(
        limiter.check(
            "site",
            cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "site",
            cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));

    let snap = limiter.snapshot_now();
    let over = snap
        .top_over
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the rejected client is listed");
    assert_eq!(over.bot_name, None);
    let blocked = snap
        .blocked
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the blocked client is listed");
    assert_eq!(blocked.bot_name, None);
}

/// A rejection without a bot identity never clears the name
/// another site recorded (issue #134, R2).
#[test]
fn the_merged_row_keeps_a_bot_name_a_later_rejection_did_not_name() {
    let (limiter, cfgs) = limiter_with_bot_limited_sites(policy(1, 0), &["a", "b"], &["googlebot"]);
    let client = ip(203, 0, 113, 42);
    // Site "a" rejects the client as a known bot…
    let cfg_a = &cfgs["a"];
    assert_eq!(
        limiter.check(
            "a",
            cfg_a,
            Some(client),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "a",
            cfg_a,
            Some(client),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));
    // …and site "b" rejects the very same address without naming
    // a bot.
    let cfg_b = &cfgs["b"];
    assert_eq!(
        limiter.check(
            "b",
            cfg_b,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "b",
            cfg_b,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));

    let snap = limiter.snapshot_now();
    let row = snap
        .blocked
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the blocked client is listed");
    assert_eq!(
        row.bot_name.as_deref(),
        Some("googlebot"),
        "a rejection that named no bot must not clear the recorded name"
    );
}

/// The merged row shows the bot name of the most recent
/// observation (issue #134, R2).
#[test]
fn the_merged_row_shows_the_most_recent_bot_name() {
    let (limiter, cfgs) =
        limiter_with_bot_limited_sites(policy(1, 0), &["a", "b"], &["googlebot", "bingbot"]);
    let client = ip(203, 0, 113, 43);
    // Site "a" rejects the client as googlebot…
    let cfg_a = &cfgs["a"];
    assert_eq!(
        limiter.check(
            "a",
            cfg_a,
            Some(client),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "a",
            cfg_a,
            Some(client),
            Some("googlebot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));
    // The two rejections must not share a timestamp — the merge
    // picks the more recent observation, so an identical clock
    // reading would make the result depend on the iteration order
    // of the site map.
    std::thread::sleep(Duration::from_millis(2));
    // …and site "b" rejects it later, as bingbot.
    let cfg_b = &cfgs["b"];
    assert_eq!(
        limiter.check(
            "b",
            cfg_b,
            Some(client),
            Some("bingbot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "b",
            cfg_b,
            Some(client),
            Some("bingbot"),
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));

    let snap = limiter.snapshot_now();
    let row = snap
        .blocked
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the blocked client is listed");
    assert_eq!(row.bot_name.as_deref(), Some("bingbot"));
}

/// Drive a client over the request limit of the site, the way the
/// gateway does before it records the user agent.
fn throttle(limiter: &RateLimiter, cfg: &SiteLimitConfig, client: IpAddr) {
    assert_eq!(
        limiter.check(
            "site",
            cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "site",
            cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));
}

/// The user agent of a rejected client reaches both tables
/// (issue #149, R1).
#[test]
fn the_user_agent_of_a_rejected_client_reaches_the_snapshot() {
    let (limiter, cfg) = limiter_with(policy(1, 0));
    let client = ip(198, 51, 100, 60);
    throttle(&limiter, &cfg, client);

    // The gateway records the header of the request it rejected.
    limiter.record_rejection_details("site", None, client, Some("scraper/1.0"), None);

    let snap = limiter.snapshot_now();
    let over = snap
        .top_over
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the rejected client is listed");
    assert_eq!(over.user_agent.as_deref(), Some("scraper/1.0"));
    let blocked = snap
        .blocked
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the rejected client is listed");
    assert_eq!(blocked.user_agent.as_deref(), Some("scraper/1.0"));
}

/// A client the limiter never rejected gets no row — the
/// recording never creates one (issue #149, R2).
#[test]
fn a_user_agent_for_a_client_that_was_never_rejected_is_dropped() {
    let (limiter, _cfg) = limiter_with(policy(1, 0));
    limiter.record_rejection_details(
        "site",
        None,
        ip(198, 51, 100, 61),
        Some("scraper/1.0"),
        None,
    );
    let snap = limiter.snapshot_now();
    assert!(snap.blocked.is_empty(), "no row, no user agent");
    assert!(snap.top_over.is_empty());
}

/// The most recent observation that carried a user agent wins — a
/// rejection without one never clears it (issue #149, R3).
#[test]
fn the_most_recent_user_agent_wins() {
    let (limiter, cfg) = limiter_with(policy(1, 0));
    let client = ip(198, 51, 100, 62);
    throttle(&limiter, &cfg, client);

    limiter.record_rejection_details("site", None, client, Some("A"), None);
    // A request without a user agent leaves the recorded one
    // alone.
    limiter.record_rejection_details("site", None, client, None, None);
    limiter.record_rejection_details("site", None, client, Some(""), None);
    let snap = limiter.snapshot_now();
    assert_eq!(
        snap.blocked[0].user_agent.as_deref(),
        Some("A"),
        "a request without a user agent must not clear the recorded one"
    );

    // A later request that carries one replaces it.
    limiter.record_rejection_details("site", None, client, Some("B"), None);
    let snap = limiter.snapshot_now();
    assert_eq!(snap.blocked[0].user_agent.as_deref(), Some("B"));
}

/// The recorded user agent is bounded — the header is
/// client-controlled (issue #149, R4).
#[test]
fn a_long_user_agent_is_truncated() {
    let (limiter, cfg) = limiter_with(policy(1, 0));
    let client = ip(198, 51, 100, 63);
    throttle(&limiter, &cfg, client);

    let long = "x".repeat(1000);
    limiter.record_rejection_details("site", None, client, Some(&long), None);
    let snap = limiter.snapshot_now();
    let recorded = snap.blocked[0]
        .user_agent
        .as_deref()
        .expect("the user agent is recorded");
    assert!(
        recorded.len() <= MAX_USER_AGENT_BYTES,
        "the recorded user agent must be bounded: {} bytes",
        recorded.len()
    );
    assert!(recorded.ends_with('…'), "{recorded}");

    // A user agent that fits is kept unchanged.
    let exact = "y".repeat(MAX_USER_AGENT_BYTES);
    limiter.record_rejection_details("site", None, client, Some(&exact), None);
    let snap = limiter.snapshot_now();
    assert_eq!(
        snap.blocked[0].user_agent.as_deref(),
        Some(exact.as_str()),
        "a user agent that fits must be stored unchanged"
    );
}

/// The truncation cuts at a character boundary — a multi-byte
/// character must not be split (issue #149, R4).
#[test]
fn the_truncation_cuts_at_a_character_boundary() {
    // Each "ä" is two bytes, so the cut lands inside one.
    let long = "ä".repeat(400);
    let cut = truncate_user_agent(&long);
    assert!(cut.len() <= MAX_USER_AGENT_BYTES, "{}", cut.len());
    assert!(cut.ends_with('…'), "{cut}");
    // The result is still valid UTF-8 — a split character would
    // have been replaced by the lossy conversion of the assert.
    assert_eq!(cut.chars().count(), 255);
}

/// A site that recorded no user agent never clears the one
/// another site recorded (issue #149, R5).
#[test]
fn the_merged_row_keeps_a_user_agent_a_later_rejection_did_not_carry() {
    let (limiter, cfgs) = limiter_with_bot_limited_sites(policy(1, 0), &["a", "b"], &[]);
    let client = ip(203, 0, 113, 44);
    // Site "a" rejects the client…
    let cfg_a = &cfgs["a"];
    assert_eq!(
        limiter.check(
            "a",
            cfg_a,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "a",
            cfg_a,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));
    limiter.record_rejection_details("a", None, client, Some("scraper/1.0"), None);
    // …and site "b" rejects the very same address.
    let cfg_b = &cfgs["b"];
    assert_eq!(
        limiter.check(
            "b",
            cfg_b,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert!(matches!(
        limiter.check(
            "b",
            cfg_b,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Throttled { .. }
    ));
    limiter.record_rejection_details("b", None, client, None, None);

    let snap = limiter.snapshot_now();
    let row = snap
        .blocked
        .iter()
        .find(|c| c.ip == client.to_string())
        .expect("the blocked client is listed");
    assert_eq!(
        row.user_agent.as_deref(),
        Some("scraper/1.0"),
        "a site that recorded no user agent must not clear the recorded one"
    );
}

// ─────────────────────────────────────────────────────────────────
//  Issue #329 — a full list of blocked clients must not flood the
//  log, and it must not stay full for the life of the process.
// ─────────────────────────────────────────────────────────────────

/// The n-th address of the `10.0.0.0/8` block, in the range that
/// `second` selects — two ranges never overlap, so a test can fill
/// the list of blocked clients with distinct addresses.
fn nth_ip(second: u8, n: u32) -> IpAddr {
    ip(10, second, (n / 256) as u8, (n % 256) as u8)
}

#[test]
fn the_rejected_client_list_full_logs_at_a_reduced_rate() {
    // R1 (issue #329), R7 (issue #330): once the list of blocked
    // clients is full, the rejection of a client that is not in it
    // must not produce a log line of its own — the site writes one
    // summary line instead, on the dropped-rejection counter's
    // cadence.
    let state = SiteRuntime::new(&policy(0, 0));
    for n in 0..MAX_BLOCKED_IPS as u32 {
        let outcome = state.record_rejection(
            nth_ip(0, n),
            /* rule_block */ true,
            ClientGeo::default(),
            None,
        );
        assert!(
            matches!(outcome, RejectionOutcome::Remembered { .. }),
            "the client fits in the list and must be remembered"
        );
    }
    assert_eq!(state.blocked.lock().len(), MAX_BLOCKED_IPS);

    // The list is full: every new client is rejected but not
    // remembered, and only the summary is logged — the first drop
    // and then every LOG_EVERY-th one.
    let mut summaries = 0;
    for n in 0..LOG_EVERY as u32 {
        match state.record_rejection(
            nth_ip(1, n),
            /* rule_block */ true,
            ClientGeo::default(),
            None,
        ) {
            RejectionOutcome::Remembered { .. } => {
                panic!("the list is full: the client must not be remembered")
            }
            RejectionOutcome::Dropped { dropped } => {
                if should_log(dropped) {
                    summaries += 1;
                }
            }
        }
    }
    assert_eq!(
        summaries, 2,
        "only the first and the LOG_EVERY-th dropped rejection are logged"
    );
    assert_eq!(
        state.blocked.lock().len(),
        MAX_BLOCKED_IPS,
        "the list must not grow past its cap"
    );
    assert_eq!(
        state.counters.blocked_overflow.load(Ordering::Relaxed),
        LOG_EVERY
    );

    // The real caller: a blacklisted client is still **rejected**,
    // it is just not remembered — the rejection goes to the summary,
    // not to a line of its own.
    let mut cfg = config(policy(0, 0));
    cfg.blacklist.insert("10.1.0.0/24").unwrap();
    assert_eq!(
        state.check("site", &cfg, nth_ip(1, 0), None, None, ClientGeo::default()),
        LimitDecision::Blocked
    );
    assert_eq!(
        state.counters.blocked_overflow.load(Ordering::Relaxed),
        LOG_EVERY + 1,
        "the rejection of an unremembered client is a drop"
    );
    assert_eq!(
        state.blocked.lock().len(),
        MAX_BLOCKED_IPS,
        "the client must not be remembered"
    );
}

#[test]
fn blocked_ips_entries_age_out_after_the_ttl() {
    // R2 (issue #329): the list of blocked clients must not stay full
    // for the life of the process — an entry that has not been
    // refreshed for the TTL is forgotten.
    let state = SiteRuntime::new(&policy(0, 0));
    state.record_rejection(
        ip(192, 0, 2, 5),
        /* rule_block */ true,
        ClientGeo::default(),
        None,
    );
    assert_eq!(state.blocked.lock().len(), 1);

    let now = Instant::now();
    // Not expired yet.
    state.sweep_expired_blocked_ips(now + Duration::from_secs(BLOCKED_IP_TTL.as_secs() - 1));
    assert_eq!(
        state.blocked.lock().len(),
        1,
        "a fresh entry must survive the sweep"
    );

    // Expired.
    state.sweep_expired_blocked_ips(now + Duration::from_secs(601));
    assert_eq!(
        state.blocked.lock().len(),
        0,
        "an entry past the TTL must be dropped"
    );

    // A client can be remembered again.
    let outcome = state.record_rejection(
        ip(192, 0, 2, 6),
        /* rule_block */ true,
        ClientGeo::default(),
        None,
    );
    assert!(
        matches!(outcome, RejectionOutcome::Remembered { .. }),
        "a client must be remembered again once the list has room"
    );
}

#[test]
fn an_unremembered_client_is_not_logged_by_the_badbot_path() {
    // R4 (issue #329): the escalation line the reputation check
    // writes asks the limiter whether to log — a client the limiter
    // does not remember has no counter of its own and must not
    // produce a line.
    let state = SiteRuntime::new(&policy(0, 0));
    for n in 0..MAX_BLOCKED_IPS as u32 {
        state.record_rejection(
            nth_ip(0, n),
            /* rule_block */ true,
            ClientGeo::default(),
            None,
        );
    }
    // A client in the list: its first rejection is logged.
    assert!(
        state.record_rejection_details(nth_ip(0, 0), None, None),
        "the first rejection of a remembered client is logged"
    );
    // A client that is not in the list — the list is full: not
    // logged.
    assert!(
        !state.record_rejection_details(nth_ip(1, 0), None, None),
        "a client the limiter does not remember must not be logged"
    );

    // An unknown site fails open: the line is written.
    let limiter = RateLimiter::new();
    assert!(
        limiter.record_rejection_details("site", None, nth_ip(1, 0), None, None),
        "a site the limiter does not know fails open"
    );
}

#[test]
fn the_dropped_counter_restarts_with_a_new_saturation_episode() {
    // The summary's cadence is per **episode**, not per process: a
    // counter that ran for the life of the process would leave the
    // operator without a line for the whole of a second episode —
    // its first drop would carry a lifetime count of 6 and the
    // cadence would not fire until 1000 (issue #329).
    let state = SiteRuntime::new(&policy(0, 0));
    // The first episode: the list fills up, and a few clients do not
    // fit into it.
    for n in 0..MAX_BLOCKED_IPS as u32 {
        state.record_rejection(
            nth_ip(0, n),
            /* rule_block */ true,
            ClientGeo::default(),
            None,
        );
    }
    for n in 0..5u32 {
        assert!(
            matches!(
                state.record_rejection(
                    nth_ip(1, n),
                    /* rule_block */ true,
                    ClientGeo::default(),
                    None,
                ),
                RejectionOutcome::Dropped { .. }
            ),
            "the list is full: the client must not be remembered"
        );
    }
    assert_eq!(state.counters.blocked_overflow.load(Ordering::Relaxed), 5);
    assert!(
        !should_log(state.counters.blocked_overflow.load(Ordering::Relaxed)),
        "the summary is throttled between the first and the LOG_EVERY-th drop"
    );

    // The list ages out: it has room again, so a new episode starts.
    state.sweep_expired_blocked_ips(Instant::now() + Duration::from_secs(601));
    assert_eq!(state.blocked.lock().len(), 0);
    assert_eq!(
        state.counters.blocked_overflow.load(Ordering::Relaxed),
        0,
        "the counter restarts with the episode"
    );

    // The list fills up again, and the first client that does not fit
    // is logged — the summary must not wait for the lifetime count.
    for n in 0..MAX_BLOCKED_IPS as u32 {
        state.record_rejection(
            nth_ip(2, n),
            /* rule_block */ true,
            ClientGeo::default(),
            None,
        );
    }
    assert_eq!(
        state.record_rejection(
            nth_ip(3, 0),
            /* rule_block */ true,
            ClientGeo::default(),
            None,
        ),
        RejectionOutcome::Dropped { dropped: 1 },
        "the first drop of the new episode is logged"
    );
}

#[test]
fn the_publisher_sweeps_the_expired_clients() {
    // The sweep has to run on the publisher's tick: a test that
    // calls the sweep itself stays green if the publisher stops
    // calling it — and the list would then stay saturated for the
    // life of the process (issue #329).
    let (limiter, _cfg) = limiter_with(policy(0, 0));
    let client = ip(192, 0, 2, 9);
    {
        let sites = limiter.sites.read();
        let entry = sites.get("site").expect("the site is known to the limiter");
        entry.runtime.record_rejection(
            client,
            /* rule_block */ true,
            ClientGeo::default(),
            None,
        );
        // Age the entry past the TTL, so the next sweep must take it.
        entry
            .runtime
            .blocked
            .lock()
            .get_mut(&client)
            .expect("the client is remembered")
            .last_seen = Instant::now() - Duration::from_secs(BLOCKED_IP_TTL.as_secs() + 60);
    }

    // The publisher ticks once a second.
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let sites = limiter.sites.read();
        let entry = sites.get("site").expect("the site is known to the limiter");
        if entry.runtime.blocked.lock().is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the publisher must sweep the expired clients");
}

// ─────────────────────────────────────────────────────────────────
//  Issue #330 — the lock-free fast path
// ─────────────────────────────────────────────────────────────────

/// Evaluate one request while the site's hot lock is held.
///
/// Returns the decision, or `None` when the evaluation had to wait
/// for the lock. The lock is released before the helper returns, so
/// an evaluation that did block does not leak its thread.
fn check_while_the_site_lock_is_held(
    limiter: &Arc<RateLimiter>,
    cfg: &SiteLimitConfig,
    ip: IpAddr,
    bot_name: Option<&str>,
) -> Option<LimitDecision> {
    let runtime = cfg.runtime().expect("the limiter reconciled the site");
    let guard = runtime.limiter.lock();
    let limiter = Arc::clone(limiter);
    let cfg = cfg.clone();
    // The thread outlives the call, so the borrowed bot name has to
    // become an owned one.
    let bot_name = bot_name.map(str::to_string);
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let decision = limiter.check(
            "site",
            &cfg,
            Some(ip),
            bot_name.as_deref(),
            Some("/"),
            ClientGeo::default(),
        );
        let _ = tx.send(decision);
    });
    let decision = rx.recv_timeout(Duration::from_secs(5)).ok();
    drop(guard);
    let _ = handle.join();
    decision
}

#[test]
fn ratelimit_disabled_policy_skips_the_site_lock() {
    // R1 (issue #330): a site whose limits are off must not make the
    // request path wait for the site's lock — the site's traffic is
    // the hot path of the gateway.
    let mut p = policy(1, 0);
    p.enabled = false;
    let (limiter, cfg) = limiter_with(p);
    let runtime = cfg.runtime().expect("the limiter reconciled the site");
    let before = runtime.hot_lock_acquisitions();

    let decision = check_while_the_site_lock_is_held(&limiter, &cfg, ip(198, 51, 100, 90), None)
        .expect("the check must not wait for the site's lock");
    assert_eq!(decision, LimitDecision::Allow);
    assert_eq!(
        runtime.hot_lock_acquisitions(),
        before,
        "a site whose limits are off must not take the site's lock at all"
    );
}

#[test]
fn a_whitelisted_client_skips_the_site_lock() {
    // R2 (issue #330): a whitelisted client is exempt from every
    // count and every limit — it must not queue behind the site's
    // traffic either.
    let mut cfg = config(policy(1, 0));
    cfg.whitelist.insert("198.51.100.91/32").unwrap();
    let limiter = RateLimiter::new();
    let mut configs = HashMap::new();
    configs.insert("site".to_string(), Arc::new(cfg.clone()));
    limiter.reconfigure(&configs);
    let runtime = cfg.runtime().expect("the limiter reconciled the site");
    let before = runtime.hot_lock_acquisitions();

    let decision = check_while_the_site_lock_is_held(&limiter, &cfg, ip(198, 51, 100, 91), None)
        .expect("the check must not wait for the site's lock");
    assert_eq!(decision, LimitDecision::Allow);
    assert_eq!(
        runtime.hot_lock_acquisitions(),
        before,
        "a whitelisted client must not take the site's lock at all"
    );
}

#[test]
fn a_verified_bot_skips_the_site_lock() {
    // R2 (issue #330): a verified bot that the site does not limit is
    // exempt — it must not queue behind the site's traffic either.
    let (limiter, cfg) = limiter_with(policy(1, 0));
    let runtime = cfg.runtime().expect("the limiter reconciled the site");
    let before = runtime.hot_lock_acquisitions();

    let decision =
        check_while_the_site_lock_is_held(&limiter, &cfg, ip(198, 51, 100, 92), Some("googlebot"))
            .expect("the check must not wait for the site's lock");
    assert_eq!(decision, LimitDecision::Allow);
    assert_eq!(
        runtime.hot_lock_acquisitions(),
        before,
        "an exempt bot must not take the site's lock at all"
    );
}

#[test]
fn rejected_request_takes_site_lock_once() {
    // R3 (issue #330): the rejected path must not walk the site's
    // lock twice — the rings are behind the hot lock, the list of
    // blocked clients behind the cold one, and the traffic of the
    // site waits for the hot lock alone.
    let (limiter, cfg) = limiter_with(policy(1, 0));
    let runtime = cfg.runtime().expect("the limiter reconciled the site");
    let client = ip(198, 51, 100, 93);

    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    let before = runtime.hot_lock_acquisitions();
    assert!(
        matches!(
            limiter.check(
                "site",
                &cfg,
                Some(client),
                None,
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Throttled { .. }
        ),
        "the second request trips the limit"
    );
    assert_eq!(
        runtime.hot_lock_acquisitions() - before,
        1,
        "the rejected path must take the site's lock once"
    );
}

#[test]
fn the_snapshot_takes_no_site_lock() {
    // R4 (issue #330): the publisher thread must not take the hot
    // lock of a site — the traffic of that site does not wait for
    // the snapshot.
    let (limiter, cfg) = limiter_with(policy(1, 0));
    let runtime = cfg.runtime().expect("the limiter reconciled the site");
    let client = ip(198, 51, 100, 94);
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(client),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    let before = runtime.hot_lock_acquisitions();
    let snap = limiter.snapshot_now();
    assert_eq!(snap.sites.len(), 1);
    assert_eq!(
        runtime.hot_lock_acquisitions(),
        before,
        "the snapshot must not take the site's hot lock"
    );
}

#[test]
fn the_snapshot_counts_the_tracked_clients() {
    // The "tracked clients" figure comes from a counter now, not
    // from a walk over the request ring: a client that takes over a
    // slot adds one, and the window that ends clears the counter.
    let (limiter, cfg) = limiter_with(policy(10, 0));
    let runtime = cfg.runtime().expect("the limiter reconciled the site");
    for n in 0..3u8 {
        assert_eq!(
            limiter.check(
                "site",
                &cfg,
                Some(ip(198, 51, 100, 100 + n)),
                None,
                Some("/"),
                ClientGeo::default()
            ),
            LimitDecision::Allow
        );
    }
    let snap = limiter.snapshot_now();
    assert_eq!(
        snap.sites[0].tracked_clients, 3,
        "three clients, three slots"
    );
    assert_eq!(runtime.counters.tracked.load(Ordering::Relaxed), 3);
    // The same client again: it holds a slot already, so the counter
    // does not move.
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(ip(198, 51, 100, 100)),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    let snap = limiter.snapshot_now();
    assert_eq!(snap.sites[0].tracked_clients, 3);
}

#[test]
fn the_window_turnover_clears_the_tracked_clients() {
    // The counter of the tracked clients has two halves: a client
    // that takes over a slot adds one, and the window that ends
    // clears the counter — the slots it held are free again. Without
    // the second half the figure would grow across the windows and
    // the admin's "tracked clients" column would be a lie.
    let (limiter, cfg) = limiter_with(policy(10, 0));
    let runtime = cfg.runtime().expect("the limiter reconciled the site");
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(ip(198, 51, 100, 120)),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert_eq!(limiter.snapshot_now().sites[0].tracked_clients, 1);

    // The counting window elapses: the next request opens a new one.
    {
        let mut state = runtime.limiter.lock();
        state.req_epoch_start = Instant::now() - Duration::from_secs(70);
    }
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(ip(198, 51, 100, 121)),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    let snap = limiter.snapshot_now();
    assert_eq!(
        snap.sites[0].tracked_clients, 1,
        "the client of the window that ended must not be counted any more"
    );
}

#[test]
fn a_configuration_change_clears_the_tracked_clients() {
    // A configuration change releases the site's state — the counting
    // windows and the penalty box — so the clients the request ring
    // held are gone with it.
    let mut cfg = config(policy(10, 0));
    let limiter = RateLimiter::new();
    let mut configs = HashMap::new();
    configs.insert("site".to_string(), Arc::new(cfg.clone()));
    limiter.reconfigure(&configs);
    assert_eq!(
        limiter.check(
            "site",
            &cfg,
            Some(ip(198, 51, 100, 122)),
            None,
            Some("/"),
            ClientGeo::default()
        ),
        LimitDecision::Allow
    );
    assert_eq!(limiter.snapshot_now().sites[0].tracked_clients, 1);

    // The operator changes the bot list: the site's state is
    // released.
    cfg.bot_limited.insert("googlebot".to_string());
    let mut configs = HashMap::new();
    configs.insert("site".to_string(), Arc::new(cfg.clone()));
    limiter.reconfigure(&configs);
    assert_eq!(
        limiter.snapshot_now().sites[0].tracked_clients,
        0,
        "a released state tracks no clients"
    );
}

/// A **blank** custom `429` body is not a page: the built-in default
/// answers instead.
///
/// The rule used to live in the request path — it trimmed the raw
/// string on every rejection — and it moved into
/// [`ErrorPages::build`] with the pre-built pages (issue #338). This
/// test pins it: a dropped filter would serve an empty `429` page to
/// every throttled client.
#[test]
fn error_pages_blank_429_falls_back_to_default() {
    let pages = ErrorPages::build(&RateLimitPolicy {
        custom_429_body: Some("   \n\t ".to_string()),
        ..Default::default()
    });
    assert!(
        pages.custom_429.is_none(),
        "a blank custom 429 body must fall back to the built-in page"
    );

    // A body with content is the site's own page.
    let pages = ErrorPages::build(&RateLimitPolicy {
        custom_429_body: Some("<html>too many</html>".to_string()),
        ..Default::default()
    });
    assert_eq!(
        pages.custom_429.as_deref(),
        Some("<html>too many</html>".as_bytes()),
        "the site's own 429 page must be served verbatim"
    );
}

/// An **empty** custom `403` body is served **verbatim** — the
/// operator wrote it, and a `403` is not the page that falls back to
/// the default (only the `429` does).
///
/// The rule is the mirror of the `429` one, and it moved into
/// [`ErrorPages::build`] with the pre-built pages (issue #338). This
/// test pins it, so a filter that was added by mistake does not
/// change the body a client receives.
#[test]
fn error_pages_empty_403_is_served_verbatim() {
    let pages = ErrorPages::build(&RateLimitPolicy {
        custom_403_body: Some(String::new()),
        ..Default::default()
    });
    assert_eq!(
        pages.custom_403.as_deref(),
        Some("".as_bytes()),
        "an empty custom 403 body is a page: it is served verbatim"
    );

    // A site without a page gets the built-in one.
    let pages = ErrorPages::build(&RateLimitPolicy::default());
    assert!(
        pages.custom_403.is_none(),
        "a site without a custom 403 page must fall back to the built-in one"
    );
}
