use super::*;
use std::net::Ipv4Addr;
use std::sync::Arc;

use async_trait::async_trait;
use badbots::{
    Assertion, CoverageLevel, Evidence, EvidenceStrength, MatchScope, ProviderCapability,
    ProviderCost, ProviderError, ProviderFinding, ProviderId, ProviderRuntime, SourceFamily,
    ThreatCategory,
};

/// A provider that convicts one address and says nothing about
/// the rest.
///
/// The stub is what makes the escalation testable without an
/// upstream: the library asks the provider in process, so no
/// packet leaves the host and the verdict is deterministic.
struct StubProvider {
    runtime: Arc<ProviderRuntime>,
}

#[async_trait]
impl badbots::LookupProvider for StubProvider {
    fn id(&self) -> ProviderId {
        ProviderId::new("stub")
    }
    fn family(&self) -> SourceFamily {
        SourceFamily::new("stub")
    }
    fn capability(&self) -> ProviderCapability {
        ProviderCapability::Corroborating
    }
    fn cost(&self) -> ProviderCost {
        ProviderCost::Free
    }
    async fn lookup(&self, ip: IpAddr) -> Result<ProviderFinding, ProviderError> {
        let now = self.runtime.clock().now();
        let evidence = if ip == IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)) {
            vec![Evidence {
                provider: ProviderId::new("stub"),
                family: SourceFamily::new("stub"),
                assertion: Assertion::Attack,
                category: ThreatCategory::WebAttack,
                upstream_category: None,
                strength: EvidenceStrength::Convicting,
                scope: MatchScope::Exact,
                observed_at: Some(now),
                published_at: Some(now),
                retrieved_at: Some(now),
                // No expiry: the observation stays valid for the
                // lifetime of the test.
                expires_at: None,
                observation_window: None,
                count: Some(1),
                upstream_values: Default::default(),
            }]
        } else {
            Vec::new()
        };
        Ok(ProviderFinding {
            provider: ProviderId::new("stub"),
            coverage: CoverageLevel::Partial,
            evidence,
            suppression: None,
            expires_at: None,
        })
    }
}

/// A library that convicts `8.8.8.8` and nothing else.
///
/// The address has to be routable: the library refuses to assess a
/// loopback, private or documentation address, so the RFC 5737
/// test addresses every other test in this repo uses would answer
/// `Unknown` forever.
fn stub_library() -> Arc<BadBots> {
    let config = Config {
        evidence_policy: EvidencePolicy::Lenient,
        ..Config::default()
    };
    Arc::new(
        BadBots::builder()
            .config(config)
            .lookup_provider(badbots::daily_guard(100), |runtime| StubProvider {
                runtime,
            })
            .build()
            .expect("the stub library builds"),
    )
}

fn ip(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(a, b, c, d))
}

#[test]
fn a_library_without_providers_never_convicts() {
    let library = BadBots::builder()
        .config(Config::default())
        .build()
        .expect("builds");
    let verdict = assess(Some(&library), Some(ip(1, 1, 1, 1)), Some("curl/8.0"), None);
    assert_eq!(verdict, Some(BadbotVerdict::BotUserAgent));
}
#[test]
fn a_verified_known_bot_is_never_escalated() {
    // Knownbots has priority: the library is not asked at all, so
    // even a bot user agent stays a soft rejection.
    let library = stub_library();
    let verdict = assess(
        Some(&library),
        Some(ip(8, 8, 8, 8)),
        Some("Googlebot/2.1"),
        Some("googlebot"),
    );
    assert_eq!(verdict, None);
}

#[test]
fn an_unknown_client_ip_is_never_escalated() {
    let library = stub_library();
    assert_eq!(assess(Some(&library), None, Some("curl/8.0"), None), None);
}

#[test]
fn a_gateway_without_the_library_never_escalates() {
    assert_eq!(
        assess(None, Some(ip(8, 8, 8, 8)), Some("curl/8.0"), None),
        None
    );
}

#[test]
fn a_browser_user_agent_is_not_a_bot() {
    let library = BadBots::builder()
        .config(Config::default())
        .build()
        .expect("builds");
    let verdict = assess(
        Some(&library),
        Some(ip(1, 1, 1, 1)),
        Some(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36",
        ),
        None,
    );
    assert_eq!(verdict, Some(BadbotVerdict::Unknown));
    assert!(!verdict.unwrap().escalates());
}

#[test]
fn a_crawler_user_agent_is_a_bot() {
    let library = BadBots::builder()
        .config(Config::default())
        .build()
        .expect("builds");
    let verdict = assess(Some(&library), Some(ip(1, 1, 1, 1)), Some("curl/8.0"), None);
    assert_eq!(verdict, Some(BadbotVerdict::BotUserAgent));
    assert!(verdict.unwrap().escalates());
}

#[tokio::test]
async fn a_convicted_address_escalates_once_the_verification_ran() {
    // The first assessment of an address answers from the local
    // state, which knows nothing about it yet: the answer is
    // `Unknown` and the verification is scheduled in the
    // background. The next assessment of the same address reports
    // the conviction.
    let library = stub_library();
    let first = assess(Some(&library), Some(ip(8, 8, 8, 8)), Some("curl/8.0"), None);
    assert_eq!(first, Some(BadbotVerdict::BotUserAgent));

    let verified = library.verify_ip(ip(8, 8, 8, 8)).await;
    assert_eq!(verified.classification, Classification::Bad);

    let second = assess(Some(&library), Some(ip(8, 8, 8, 8)), Some("curl/8.0"), None);
    assert_eq!(second, Some(BadbotVerdict::BadAddressAndBotUserAgent));
    assert!(second.unwrap().escalates());
}

#[test]
fn a_library_without_a_keyed_provider_is_built_without_it() {
    let settings = BadbotsSettings::default();
    // The credential-free publishers are always there.
    let config = library_config(&settings);
    assert!(config.providers.spamhaus_enabled());
    assert!(config.providers.dshield_enabled());
    assert!(config.providers.blocklist_de_enabled());
    // The two attack-list publishers added in badbots 0.1.4 —
    // steeman and the CINS Army — need no credential either, so
    // they join the always-on group.
    assert!(config.providers.steeman_enabled());
    assert!(config.providers.cins_enabled());
    // The keyed ones are not.
    assert!(!config.providers.abuseipdb_enabled());
    assert!(!config.providers.crowdsec_enabled());
    // And the library builds without any key.
    build_library(&settings).expect("builds without any key");
}

#[test]
fn a_keyed_provider_is_enabled_when_its_key_is_present() {
    let settings = BadbotsSettings {
        abuseipdb_api_key: Some("secret".into()),
        ..BadbotsSettings::default()
    };
    let config = library_config(&settings);
    assert!(config.providers.abuseipdb_enabled());
    assert!(!config.providers.crowdsec_enabled());
    build_library(&settings).expect("builds with a key");
}

#[test]
fn an_empty_key_does_not_enable_its_provider() {
    let settings = BadbotsSettings {
        abuseipdb_api_key: Some("   ".into()),
        ..BadbotsSettings::default()
    };
    let config = library_config(&settings);
    assert!(!config.providers.abuseipdb_enabled());
}

#[test]
fn the_library_is_built_with_the_lenient_policy_by_default() {
    let settings = BadbotsSettings::default();
    assert_eq!(
        library_config(&settings).evidence_policy,
        EvidencePolicy::Lenient
    );
    let strict = BadbotsSettings {
        evidence_policy: BadbotsEvidencePolicy::Strict,
        ..BadbotsSettings::default()
    };
    assert_eq!(
        library_config(&strict).evidence_policy,
        EvidencePolicy::Strict
    );
}
