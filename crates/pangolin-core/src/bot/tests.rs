use super::*;
use std::collections::BTreeSet;
use std::net::Ipv4Addr;

#[test]
fn verified_googlebot_with_seeded_cidr() {
    let dir = tempfile::tempdir().unwrap();
    let v = Validator::with_root(dir.path()).unwrap();
    v.seed_prefix("googlebot", "66.249.64.0/19").unwrap();
    let ua = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
    let ip = IpAddr::V4(Ipv4Addr::new(66, 249, 66, 1));
    let ident = verify_bot(&v, ua, ip).expect("verified");
    assert_eq!(ident.name, "googlebot");
    assert_eq!(ident.vendor, "Google");
    assert_eq!(ident.category, BotCategory::SearchEngine);
}

#[test]
fn forged_ip_returns_none() {
    let dir = tempfile::tempdir().unwrap();
    let v = Validator::with_root(dir.path()).unwrap();
    v.seed_prefix("googlebot", "66.249.64.0/19").unwrap();
    let ua = "Mozilla/5.0 (compatible; Googlebot/2.1)";
    let ip = IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4));
    assert!(verify_bot(&v, ua, ip).is_none());
}

#[test]
fn pending_rdns_returns_none() {
    // Fail closed: cold RDNS must not enter the bot log.
    let dir = tempfile::tempdir().unwrap();
    let v = Validator::with_root(dir.path()).unwrap();
    let ua = "Mozilla/5.0 (compatible; Baiduspider/2.0)";
    let ip = IpAddr::V4(Ipv4Addr::new(220, 181, 108, 94));
    assert!(verify_bot(&v, ua, ip).is_none());
}

#[test]
fn wrong_case_ua_returns_none() {
    let dir = tempfile::tempdir().unwrap();
    let v = Validator::with_root(dir.path()).unwrap();
    v.seed_prefix("googlebot", "66.249.64.0/19").unwrap();
    let ip = IpAddr::V4(Ipv4Addr::new(66, 249, 66, 1));
    assert!(verify_bot(&v, "GOOGLEBOT/2.1", ip).is_none());
}

#[test]
fn facebook_custom_cidr_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let v = Validator::with_root(dir.path()).unwrap();
    let ua = "facebookexternalhit/1.1 (+http://www.facebook.com/externalhit_uatext.php)";
    let ip = IpAddr::V4(Ipv4Addr::new(31, 13, 24, 10));
    let ident = verify_bot(&v, ua, ip).expect("verified");
    assert_eq!(ident.category, BotCategory::Social);
}

/// The wire labels of the crate's vocabulary, and the badge class
/// of every bucket.
///
/// One table, so the two tests below cannot drift apart: the
/// label is what the JSONL row carries, the class is what the
/// admin UI paints the badge with.
const CATEGORY_LABELS: [(BotCategory, &str); 5] = [
    (BotCategory::SearchEngine, "search_engine"),
    (BotCategory::AiBot, "ai_bot"),
    (BotCategory::Social, "social"),
    (BotCategory::Monitoring, "monitoring"),
    (BotCategory::AdsBot, "ads_bot"),
];

/// The serde form of a category is the JSONL `bot_category` — the
/// key the downstream `jq` / DuckDB queries filter on. Every label
/// of the crate's vocabulary is pinned byte for byte, so a change
/// of the vocabulary cannot silently move the rows of a query.
#[test]
fn bot_category_serializes_as_snake_case() {
    for (category, label) in CATEGORY_LABELS {
        let json = serde_json::to_string(&category).unwrap();
        assert_eq!(json, format!("\"{label}\""));
        // And it must NOT contain the Rust debug repr.
        assert!(!json.contains("SearchEngine"), "{json}");
    }
}

/// A request whose `User-Agent` carries the token the vendor
/// actually publishes verifies as that crawler.
///
/// The marker match is **case-sensitive**, so a marker that does
/// not spell the vendor's token exactly can never fire — the
/// crawler stays invisible to the gateway and is not exempt from
/// the rate limits. knownbots 0.1.0 shipped the markers
/// `twitterbot` and `PinterestBot`, which no real crawler ever
/// sends; 0.2.0 spells them `Twitterbot` and `Pinterestbot`, the
/// way the vendors publish them.
#[test]
fn a_vendor_published_marker_verifies_as_that_crawler() {
    let dir = tempfile::tempdir().unwrap();
    let v = Validator::with_root(dir.path()).unwrap();
    v.seed_prefix("twitterbot", "104.244.42.0/24").unwrap();
    v.seed_prefix("pinterestbot", "157.55.0.0/16").unwrap();

    let twitter = verify_bot(
        &v,
        "Mozilla/5.0 (compatible; Twitterbot/1.0)",
        IpAddr::V4(Ipv4Addr::new(104, 244, 42, 129)),
    )
    .expect("the published marker must verify");
    assert_eq!(twitter.name, "twitterbot");

    let pinterest = verify_bot(
        &v,
        "Mozilla/5.0 (compatible; Pinterestbot/0.2; +http://www.pinterest.com/bot.html)",
        IpAddr::V4(Ipv4Addr::new(157, 55, 39, 1)),
    )
    .expect("the published marker must verify");
    assert_eq!(pinterest.name, "pinterestbot");
}

/// The registry the admin UI offers as checkboxes — the embedded
/// bots when there is no verifier.
#[test]
fn registry_falls_back_to_the_embedded_bots() {
    let bots = registry(None);
    assert!(bots.iter().any(|b| b.name == "googlebot"));
    assert!(bots.iter().any(|b| b.name == "gptbot"));
    let google = bots.iter().find(|b| b.name == "googlebot").unwrap();
    assert_eq!(google.vendor, "Google");
    assert_eq!(google.category, BotCategory::SearchEngine);
}

/// The runtime registry — the bots the verifier knows, including
/// the YAML an operator dropped into the cache root.
#[test]
fn registry_follows_the_verifier() {
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("conf.d");
    std::fs::create_dir_all(&conf).unwrap();
    // The crate requires a `category` in every definition — a
    // document without one is skipped and reported.
    std::fs::write(
        conf.join("custombot.yaml"),
        "name: custombot\nua: \"CustomBot\"\nvendor: \"Example\"\nkind: AITraining\ncategory: ai_bot\n",
    )
    .unwrap();
    let v = Validator::with_root(dir.path()).unwrap();
    let bots = registry(Some(&v));
    assert!(bots.iter().any(|b| b.name == "custombot"));
    // The category the definition states is the category the host
    // hands the admin UI — the row of a custom bot carries the
    // bucket the operator wrote down.
    let custom = bots.iter().find(|b| b.name == "custombot").unwrap();
    assert_eq!(custom.category, BotCategory::AiBot);
    assert!(
        !bots.iter().any(|b| b.name == "not-in-the-registry"),
        "only the bots the verifier knows are offered"
    );
}

/// An operator definition that names no `category` is skipped and
/// reported — the crate refuses to guess the bucket. The bot is
/// then not in the registry at all, so its traffic is never
/// recognised and it loses the rate-limit exemption.
#[test]
fn an_operator_bot_without_a_category_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("conf.d");
    std::fs::create_dir_all(&conf).unwrap();
    std::fs::write(
        conf.join("uncategorised.yaml"),
        "name: uncategorisedbot\nua: \"UncategorisedBot\"\nvendor: \"Example\"\nkind: AITraining\n",
    )
    .unwrap();
    let v = Validator::with_root(dir.path()).unwrap();

    let bots = registry(Some(&v));
    assert!(
        !bots.iter().any(|b| b.name == "uncategorisedbot"),
        "a definition without a category never reaches the registry"
    );
    // The operator learns why, from the panel's config errors.
    let errors = v.config_errors();
    assert!(
        errors.iter().any(|e| e.message.contains("category")),
        "the missing category is reported: {errors:?}"
    );
}

/// Only ids that are safe as a form field name are offered as a
/// checkbox — the field name is `rate_limit_bot_<id>`.
#[test]
fn safe_bot_ids_are_the_form_field_safe_ones() {
    assert!(is_safe_bot_id("googlebot"));
    assert!(is_safe_bot_id("adsbot-mobile"));
    assert!(is_safe_bot_id("chatgpt_user"));
    assert!(is_safe_bot_id("bot2"));
    assert!(!is_safe_bot_id(""));
    assert!(!is_safe_bot_id("bot name"));
    assert!(!is_safe_bot_id("bot.name"));
    assert!(!is_safe_bot_id("bot/name"));
    assert!(!is_safe_bot_id("bot\"onmouseover"));
}

/// The ticked count is over the bots the form can show.
///
/// A stored id the registry does not know — a bot an operator wrote
/// into a hand-made YAML, or one whose id is not safe as a form field
/// name — has no checkbox on the page, so the counter must not claim
/// it: the operator would see fewer ticked boxes than the number says.
#[test]
fn checked_bot_count_ignores_ids_the_form_cannot_show() {
    let registry = vec![
        BotInfo {
            name: "googlebot".to_string(),
            vendor: "Google".to_string(),
            category: BotCategory::SearchEngine,
        },
        BotInfo {
            name: "gptbot".to_string(),
            vendor: "OpenAI".to_string(),
            category: BotCategory::AiBot,
        },
    ];

    let mut stored = BTreeSet::new();
    stored.insert("googlebot".to_string());
    stored.insert("gptbot".to_string());
    // A bot the registry does not know — the operator cannot tick it
    // and untick it, so it is not part of what the form shows.
    stored.insert("handwritten".to_string());
    // And one whose id is not safe as a form field name.
    stored.insert("bot with space".to_string());

    assert_eq!(checked_bot_count(&stored, &registry), 2);
    // The stored list itself is untouched — the count is a reading of
    // it, not a filter applied to it.
    assert_eq!(stored.len(), 4);

    // An empty registry has nothing to show, whatever is stored.
    assert_eq!(checked_bot_count(&stored, &[]), 0);
    // And an empty stored list counts nothing.
    assert_eq!(checked_bot_count(&BTreeSet::new(), &registry), 0);
}

/// Every category has a badge class — the admin UI colours the
/// category the same way on the bot log and on the site's
/// bot-limited list.
///
/// The five classes are pinned **exactly**: they are the UI's
/// look, and the `#[non_exhaustive]` fallback means a loose
/// assertion ("the class is not empty") could never fail. A
/// bucket the crate gains later is covered by the second half —
/// it has to fall into the neutral style, not into an arbitrary
/// one.
#[test]
fn every_category_has_a_badge_class() {
    for (category, class) in [
        (
            BotCategory::SearchEngine,
            "bg-blue-100 dark:bg-blue-900/30 text-blue-800 dark:text-blue-200",
        ),
        (
            BotCategory::AiBot,
            "bg-purple-100 dark:bg-purple-900/30 text-purple-800 dark:text-purple-200",
        ),
        (
            BotCategory::Social,
            "bg-pink-100 dark:bg-pink-900/30 text-pink-800 dark:text-pink-200",
        ),
        (
            BotCategory::Monitoring,
            "bg-amber-100 dark:bg-amber-900/30 text-amber-800 dark:text-amber-200",
        ),
        (
            BotCategory::AdsBot,
            "bg-orange-100 dark:bg-orange-900/30 text-orange-800 dark:text-orange-200",
        ),
    ] {
        assert_eq!(category.class(), class, "category {category:?}");
    }

    // A bucket the crate gains later: the neutral style, and
    // nothing else.
    let known = [
        "bg-blue-100 dark:bg-blue-900/30 text-blue-800 dark:text-blue-200",
        "bg-purple-100 dark:bg-purple-900/30 text-purple-800 dark:text-purple-200",
        "bg-pink-100 dark:bg-pink-900/30 text-pink-800 dark:text-pink-200",
        "bg-amber-100 dark:bg-amber-900/30 text-amber-800 dark:text-amber-200",
        "bg-orange-100 dark:bg-orange-900/30 text-orange-800 dark:text-orange-200",
        NEUTRAL_CATEGORY_CLASS,
    ];
    for category in BotCategory::ALL {
        assert!(
            known.contains(&category.class()),
            "category {category:?} has an unknown badge class: {:?}",
            category.class()
        );
    }
}

/// The wire labels of the buckets are the JSONL `bot_category` of
/// every row — they must not drift. The vocabulary belongs to the
/// crate; this pins the labels **as this host persists them**, so
/// a change of the crate's vocabulary cannot silently move the
/// rows of the queries that filter on them.
#[test]
fn category_wire_labels_are_unchanged() {
    for (category, label) in CATEGORY_LABELS {
        assert_eq!(category.as_str(), label);
        // The admin UI's `/logs/bots` page renders the category
        // through `{{ row.bot_category }}` — the label it shows is
        // this one.
        assert_eq!(category.to_string(), label);
    }
    // Every label the crate publishes is one this host knows: a
    // bucket the crate gains is a label the JSONL rows start
    // carrying, so the host has to document it.
    for category in BotCategory::ALL {
        assert!(
            CATEGORY_LABELS
                .iter()
                .any(|(_, label)| *label == category.as_str()),
            "the crate publishes a label this host does not document: {:?}",
            category.as_str()
        );
    }
}

/// No validator → an empty, *unavailable* health value. Not a
/// panic, and not a "everything is fine" claim.
#[test]
fn verification_health_without_a_validator_is_empty() {
    let health = verification_health(None);
    assert!(health.bots.is_empty());
    assert!(health.config_errors.is_empty());
    assert_eq!(health.rdns_overflow, 0);
    assert!(!health.available);
    assert!(!health.needs_attention());
}

/// The health view maps the validator's state onto plain data:
/// a URL-backed bot with no list is `cold`, an RDNS bot is
/// `ready`, and a recorded refresh failure is `failed` with the
/// failure kind.
#[test]
fn verification_health_maps_the_validator_state() {
    let dir = tempfile::tempdir().unwrap();
    let v = Validator::with_root(dir.path()).unwrap();

    let health = verification_health(Some(&v));
    assert!(health.available);
    let google = health.bots.iter().find(|b| b.name == "googlebot").unwrap();
    assert_eq!(google.state, BotVerificationState::Cold);
    assert_eq!(google.vendor, "Google");
    assert_eq!(google.category, BotCategory::SearchEngine);
    assert_eq!(google.error_kind, None);
    // An RDNS bot has no list to download — it is ready.
    let baidu = health
        .bots
        .iter()
        .find(|b| b.name == "baiduspider")
        .unwrap();
    assert_eq!(baidu.state, BotVerificationState::Ready);
    // Every URL-backed bot is cold until its list arrives.
    assert_eq!(health.cold_count(), health.problem_bots().len());
    assert!(health.cold_count() >= 1);
    assert_eq!(health.failed_count(), 0);
    assert!(health.ready_count() >= 1);

    // A seeded refresh failure becomes `failed` + a kind.
    v.seed_refresh_error(
        "googlebot",
        knownbots::RefreshFailure::Unreachable("vendor refused us".into()),
    )
    .unwrap();
    let health = verification_health(Some(&v));
    let google = health.bots.iter().find(|b| b.name == "googlebot").unwrap();
    assert_eq!(google.state, BotVerificationState::Failed);
    assert_eq!(google.error_kind, Some(BotRefreshErrorKind::Unreachable));
    assert_eq!(google.error_message.as_deref(), Some("vendor refused us"));
    assert_eq!(health.failed_count(), 1);
    assert!(health.problem_bots().iter().any(|b| b.name == "googlebot"));
    assert!(health.needs_attention());
}

/// A bot whose refresh failed but whose prefix set is still
/// loaded keeps verifying from the cached list — it is *not*
/// fail-closed. The panel must say so instead of implying the
/// bot stopped verifying.
#[test]
fn a_failed_bot_with_a_loaded_prefix_set_still_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let v = Validator::with_root(dir.path()).unwrap();
    v.seed_prefix("googlebot", "66.249.64.0/19").unwrap();
    v.seed_refresh_error(
        "googlebot",
        knownbots::RefreshFailure::Unreachable("vendor refused us".into()),
    )
    .unwrap();

    // The bot still verifies from the cached prefixes …
    let ua = "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
    let ip = IpAddr::V4(Ipv4Addr::new(66, 249, 66, 1));
    assert!(verify_bot(&v, ua, ip).is_some(), "still verifies");

    // … and the panel says the cached prefixes are still in use.
    let health = verification_health(Some(&v));
    let google = health.bots.iter().find(|b| b.name == "googlebot").unwrap();
    assert_eq!(google.state, BotVerificationState::Failed);
    assert_eq!(google.prefixes, 1);
    let detail = google.detail_text();
    assert!(
        detail.contains("vendor refused us"),
        "the failure message must survive: {detail}"
    );
    assert!(
        detail.contains("1 prefix still loaded"),
        "the row must say the cached prefixes are still in use: {detail}"
    );
}

/// A failed bot with **no** loaded prefixes is fail-closed — the
/// row must not claim a cached list is still there.
#[test]
fn a_failed_bot_without_a_loaded_prefix_set_is_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let v = Validator::with_root(dir.path()).unwrap();
    v.seed_refresh_error(
        "googlebot",
        knownbots::RefreshFailure::Broken("list did not parse".into()),
    )
    .unwrap();

    let health = verification_health(Some(&v));
    let google = health.bots.iter().find(|b| b.name == "googlebot").unwrap();
    assert_eq!(google.state, BotVerificationState::Failed);
    assert_eq!(google.prefixes, 0);
    let detail = google.detail_text();
    assert!(detail.contains("list did not parse"), "{detail}");
    assert!(
        !detail.contains("prefixes still loaded"),
        "no cached list to report: {detail}"
    );
}

/// A malformed operator file reaches the health view as a
/// config error — path and reason — so the admin panel can show
/// it.
#[test]
fn verification_health_carries_config_errors() {
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("conf.d");
    std::fs::create_dir_all(&conf).unwrap();
    let broken = conf.join("broken.yaml");
    std::fs::write(&broken, "name: brokenbot\n  ua: [unclosed\n").unwrap();
    let v = Validator::with_root(dir.path()).unwrap();

    let health = verification_health(Some(&v));
    assert_eq!(health.config_errors.len(), 1);
    assert_eq!(health.config_errors[0].path, broken.display().to_string());
    assert!(!health.config_errors[0].message.is_empty());
    assert!(health.needs_attention());
}

/// The not-ready count — the badge on the admin panel's
/// "Verification status" header (issue #158).
///
/// It counts the bots whose address list is missing (`Cold`) or
/// whose last refresh failed (`Failed`), and nothing else: a
/// `Ready` bot has a loaded list, and a config error is a broken
/// operator file, not a missing address list.
#[test]
fn not_ready_count_counts_the_cold_and_the_failed_bots() {
    fn bot(name: &str, state: BotVerificationState) -> BotVerificationStatus {
        BotVerificationStatus {
            name: name.into(),
            vendor: "Example".into(),
            category: BotCategory::Monitoring,
            state,
            prefixes: 0,
            error_kind: None,
            error_message: None,
        }
    }

    let health = BotVerificationHealth {
        bots: vec![
            bot("coldbot", BotVerificationState::Cold),
            bot("failedbot", BotVerificationState::Failed),
            bot("readybot", BotVerificationState::Ready),
        ],
        config_errors: vec![BotConfigError {
            path: "/var/lib/pangolin/cache/conf.d/broken.yaml".into(),
            message: "parse bot config broken.yaml: did not find expected key".into(),
        }],
        rdns_overflow: 0,
        available: true,
    };

    assert_eq!(health.not_ready_count(), 2);
    // The badge and the panel's table list the same set — they
    // can never disagree.
    assert_eq!(health.not_ready_count(), health.problem_bots().len());
}

/// A failed bot whose cached prefix set is still loaded keeps
/// verifying — it is **not** fail-closed — but its refresh
/// failed, so the badge still counts it. A failed refresh has to
/// stay visible; the badge's wording says "may fail closed", not
/// "fails closed".
#[test]
fn not_ready_count_includes_a_failed_bot_that_still_holds_its_cache() {
    let health = BotVerificationHealth {
        bots: vec![BotVerificationStatus {
            name: "googlebot".into(),
            vendor: "Google".into(),
            category: BotCategory::SearchEngine,
            state: BotVerificationState::Failed,
            prefixes: 42,
            error_kind: Some(BotRefreshErrorKind::Unreachable),
            error_message: Some("vendor refused us".into()),
        }],
        config_errors: vec![],
        rdns_overflow: 0,
        available: true,
    };

    assert_eq!(health.not_ready_count(), 1);
    assert_eq!(health.not_ready_count(), health.problem_bots().len());
}
