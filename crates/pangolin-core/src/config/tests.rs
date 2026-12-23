// `figment::Jail::expect_with`'s closure returns `Result<(),
// figment::Error>`. clippy flags the large Err variant
// (`result_large_err`), but we don't care about it in tests —
// the figment API is what it is, and these results are not
// propagated through hot paths.
#![allow(clippy::result_large_err)]

use super::*;

#[test]
fn default_config() {
    let c = Config::default();
    // addr defaults — must be 0.0.0.0:8000 + 0.0.0.0:8443 so a
    // non-root developer can run the binary straight from a
    // fresh clone. Privileged ports (80/443) are reserved for
    // production hosts that set them explicitly in their YAML
    // config. A regression to 127.0.0.1 would silently bind
    // loopback and exclude remote clients.
    assert_eq!(c.addr.http, "0.0.0.0:8000");
    assert_eq!(c.addr.https, "0.0.0.0:8443");
    // tunnel default — must be 0.0.0.0:9001 so a multi-host
    // deploy (tun on a separate host) works out of the box.
    // Loopback still works because 0.0.0.0 accepts 127.0.0.1
    // connections; a regression to 127.0.0.1 would silently
    // exclude remote tun clients.
    assert_eq!(c.tunnel.addr, "0.0.0.0:9001");
    assert_eq!(c.tunnel.ws_path, "/tunnel");
    // admin default — same reasoning: 0.0.0.0:9081 so a remote
    // admin (e.g. via SSH-tunneled port forward or a separate
    // mgmt network) works without an explicit override. The
    // shipped default password is `admin` and must be changed
    // in any environment that exposes this on a non-trusted
    // network — see docs/configuration.md.
    assert_eq!(c.admin.addr, "0.0.0.0:9081");
    // v2: cert.autorenew removed; per-domain auto_issue in DB
    assert_eq!(c.acme.renew_threshold_days, 14);
    assert_eq!(c.acme.key_type, "ecdsa");
}

#[test]
fn parse_minimal_yaml() {
    // Empty config: all fields take their defaults.
    // Wrap in Jail so an ambient NGX_ADDR__HTTP / NGX_ADDR__HTTPS
    // from another parallel test's set-env doesn't clobber the
    // defaults we're asserting here. Without this, the test
    // became flaky when client_ip / system_config test additions
    // changed the parallel scheduler.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("").unwrap();
        assert_eq!(c.addr.http, "0.0.0.0:8000");
        assert_eq!(c.addr.https, "0.0.0.0:8443");
        // v2: cert.autorenew removed; no global ACME toggle to assert
        assert_eq!(c.acme.key_type, "ecdsa");
        // v3 (issue #73): access log knobs default to 100 / 1000
        // so a YAML without `[log]` keys still parses.
        assert_eq!(c.log.access_log_recent, 100);
        assert_eq!(c.log.access_log_capacity, 1000);
        // Issue #293: the tun log's knobs default to 200 / 1000
        // so a YAML without a `[log.tun]` block still parses and
        // the log still works.
        assert_eq!(c.log.tun.recent, 200);
        assert_eq!(c.log.tun.capacity, 1000);
        assert!(c.log.traffic.enabled);
        Ok(())
    });
}

/// The configuration template the `pangolin-ngx` package installs
/// has to parse with the real loader.
///
/// The package ships this file as a conffile, and the service
/// reads it at startup: a template the loader rejects is a package
/// that installs a configuration the gateway cannot read, and the
/// failure surfaces on the operator's machine at the first start.
///
/// The paths are absolute on purpose — a relative path follows the
/// service's working directory (`/var/lib/pangolin`) instead of
/// meaning what it says.
#[test]
fn the_packaged_config_template_parses_with_the_real_loader() {
    let template = include_str!("../../../../packaging/config/ngx.yml");

    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str(template).expect("the packaged ngx.yml must parse");

        assert_eq!(c.addr.http, "0.0.0.0:80");
        assert_eq!(c.addr.https, "0.0.0.0:443");
        assert_eq!(c.acme.cert_dir, "/var/lib/pangolin/certs");
        assert_eq!(
            c.acme.acme_directory,
            "https://acme-v02.api.letsencrypt.org/directory"
        );
        assert_eq!(c.acme.renew_threshold_days, 14);
        assert_eq!(c.acme.renew_check_interval_hours, 6);
        assert_eq!(c.acme.key_type, "ecdsa");
        assert_eq!(c.log.bot.dir, PathBuf::from("/var/log/pangolin/bots"));
        assert_eq!(
            c.log.bot.cache_dir,
            PathBuf::from("/var/cache/pangolin/bots")
        );
        assert_eq!(
            c.log.referer.dir,
            PathBuf::from("/var/log/pangolin/referers")
        );
        // The PID file (issue #233) is named explicitly: the
        // derived path would sit next to this file in
        // `/etc/pangolin/`, which the service user cannot write
        // to.
        assert_eq!(
            c.pid.pid_file.as_deref(),
            Some(Path::new("/var/lib/pangolin/pangolin-ngx.pid"))
        );
        Ok(())
    });
}

#[test]
fn retired_bot_enabled_key_still_parses() {
    // Issue #117: the bot log is always on, so `log.bot.enabled`
    // was retired. An old configuration file must keep working —
    // the key is ignored (and `warn_retired_keys` logs a warning
    // naming it).
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                log:
                  bot:
                    enabled: false
            "#;
        let c = Config::from_str(s).expect("an old config must still parse");
        // The key had no effect — the other knobs keep their
        // defaults.
        assert_eq!(c.log.bot.recent, 200);
        assert_eq!(c.log.bot.capacity, 1000);
        Ok(())
    });
}

/// The referer log is always on (issue #227), so
/// `log.referer.enabled` was retired. An old configuration file
/// must keep working — the key is ignored (and `warn_retired_keys`
/// logs a warning naming it), and the side-channel keeps running.
#[test]
fn retired_referer_enabled_key_still_parses() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                log:
                  referer:
                    enabled: false
            "#;
        let c = Config::from_str(s).expect("an old config must still parse");
        // The key had no effect — the other knobs keep their
        // defaults.
        assert_eq!(c.log.referer.recent, 200);
        assert_eq!(c.log.referer.capacity, 1000);
        assert_eq!(c.log.referer.dir, PathBuf::from("./logs/referers"));
        Ok(())
    });
}

/// The shipped `ngx.yml`, parsed.
///
/// The environment layer is deliberately *not* merged here: these
/// assertions are about what the file says, and an ambient `NGX_*`
/// variable (the Makefile's `.env` step exports some) would
/// override the file's values. The file's own load through the
/// real loader is covered by `the_shipped_example_config_parses`.
fn shipped_ngx() -> Config {
    Figment::new()
        .merge(Yaml::string(include_str!("../../../../ngx.yml")))
        .extract()
        .expect("the shipped ngx.yml must parse")
}

/// The shipped `ngx.yml`, as a parsed document.
///
/// The *document*, not the text: a key the file does not carry
/// still parses — the loader fills in the default — so only the
/// document can tell "the operator was shown the knob" from "the
/// operator was not". A raw substring scan cannot: the file's
/// comments mention the keys on purpose, and a `cache :` (valid
/// YAML) would slip past one.
fn shipped_ngx_document() -> Figment {
    Figment::new().merge(Yaml::string(include_str!("../../../../ngx.yml")))
}

#[test]
fn the_shipped_example_config_parses() {
    // `ngx.yml` at the repo root lists every field explicitly, so
    // it is the schema's canary: a new key that does not parse
    // breaks the example config that every operator copies.
    //
    // The real loader — YAML plus the `NGX_*` environment layer —
    // under a cleared environment, so the developer's shell cannot
    // change what the file says.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str(include_str!("../../../../ngx.yml")).expect("ngx.yml must parse");
        // The referer block in the example carries the documented
        // defaults.
        assert_eq!(c.log.referer.recent, 200);
        assert_eq!(c.log.referer.capacity, 1000);
        assert_eq!(c.log.referer.dir, PathBuf::from("./logs/referers"));
        Ok(())
    });
}

/// The shipped `ngx.yml` must not offer the keys the gateway does
/// not implement (issue #165).
///
/// The release archive carries this file, so an operator receives
/// it as the starting point. A key that is parsed and ignored is
/// worse than a missing one: the operator sets it and expects a
/// feature that does not exist. The two tunnel TLS keys are
/// exactly that — the loader accepts them and no code path reads
/// them.
///
/// The `cache` section used to be on this list; it left it when
/// the edge cache was implemented (issue #259).
#[test]
fn the_shipped_example_config_omits_the_unimplemented_keys() {
    let document = shipped_ngx_document();

    for key in ["tunnel.tls_cert", "tunnel.tls_key"] {
        assert!(
            document.find_value(key).is_err(),
            "ngx.yml must not carry `{key}` — the gateway does not implement it, and the \
                 loader accepts the key without acting on it"
        );
    }
}

/// The shipped `ngx.yml` must carry the fields the gateway has
/// implemented since the file was last edited (issue #165).
///
/// The three ACME hooks and the two knownbots knobs and the
/// traffic switch were all implemented without the shipped file
/// mentioning them, so an operator who read only the file did not
/// know they existed.
#[test]
fn the_shipped_example_config_carries_the_newer_fields() {
    let shipped = include_str!("../../../../ngx.yml");
    let document = shipped_ngx_document();

    // The three live keys: they have to be in the document, with
    // the values the compiled-in defaults produce, so that "change
    // nothing" still means "get the documented behaviour".
    for key in [
        "log.bot.cache_dir",
        "log.bot.refresh_interval_secs",
        "log.traffic.enabled",
        // The edge cache (issue #259): every key it acts on has
        // to be in the file, or an operator who reads only the
        // file does not know the knob exists.
        "cache.enabled",
        "cache.dir",
        "cache.memory_size",
        "cache.disk_size",
        "cache.max_object_size",
        "cache.memory_max_object_size",
        "cache.ttl",
        "cache.min_uses",
        "cache.hot_half_life_secs",
        "cache.types",
    ] {
        assert!(
            document.find_value(key).is_ok(),
            "ngx.yml must carry `{key}` — the gateway implements it, so an operator who \
                 reads only the shipped file has to learn that it exists"
        );
    }
    // The three ACME hooks ship as commented-out examples — a live
    // key would mean "run this shell command on every issuance",
    // which is not what a starting point should say. The match is
    // anchored to a config line, so the header's prose (which
    // mentions the hooks) cannot satisfy it.
    for hook in ["pre_renew", "post_renew", "deploy"] {
        assert!(
            shipped.lines().any(|line| {
                let line = line.trim_start().trim_start_matches('#').trim_start();
                line.starts_with(&format!("{hook}:"))
            }),
            "ngx.yml must mention `{hook}:` as a commented-out example — the gateway \
                 implements the hook, so an operator who reads only the shipped file has to \
                 learn that it exists"
        );
    }

    // The PID file ships as a commented-out example too (issue
    // #233): without the key the path is derived from the
    // configuration file's own path, which is what a development
    // checkout wants — a live key would point a packaged
    // deployment at a directory the service user cannot write to.
    assert!(
        shipped.lines().any(|line| {
            let line = line.trim_start().trim_start_matches('#').trim_start();
            line.starts_with("pid_file:")
        }),
        "ngx.yml must mention `pid_file:` as a commented-out example — the gateway \
             implements it, so an operator who reads only the shipped file has to learn \
             that it exists"
    );

    let c = shipped_ngx();
    // The ACME hooks are unset in the shipped file.
    assert!(c.acme.pre_renew.is_none());
    assert!(c.acme.post_renew.is_none());
    assert!(c.acme.deploy.is_none());

    // The PID file is derived in the shipped file.
    assert_eq!(c.pid.pid_file, None);

    // The knownbots cache root and its refresh cadence.
    assert_eq!(c.log.bot.cache_dir, PathBuf::from("./logs/bots/cache"));
    assert_eq!(c.log.bot.refresh_interval_secs, 86_400);

    // The traffic side-channel's master switch.
    assert!(c.log.traffic.enabled);

    // The edge cache's knobs (issue #259) carry the compiled-in
    // defaults, so that "change nothing" still means "get the
    // documented behaviour".
    assert!(c.cache.enabled);
    assert_eq!(c.cache.dir, PathBuf::from("./cache"));
    assert_eq!(c.cache.memory_size, 67_108_864);
    assert_eq!(c.cache.disk_size, 1_073_741_824);
    assert_eq!(c.cache.max_object_size, 10_485_760);
    assert_eq!(c.cache.memory_max_object_size, 1_048_576);
    assert_eq!(c.cache.ttl, 3_600);
    assert_eq!(c.cache.min_uses, 2);
    assert_eq!(c.cache.hot_half_life_secs, 3_600);
    // The shipped whitelist must be the static-asset extension
    // set.  The order is not the point — the shipped file groups
    // the extensions by kind, the list itself is sorted for the
    // binary search — so the two are compared as sets.
    let mut shipped_types = c.cache.types.clone();
    shipped_types.sort();
    let mut expected_types: Vec<String> = crate::static_asset::STATIC_ASSET_EXTENSIONS
        .iter()
        .map(|extension| (*extension).to_string())
        .collect();
    expected_types.sort();
    assert_eq!(
        shipped_types, expected_types,
        "the shipped whitelist must be the static-asset extension set"
    );
}

/// The shipped `ngx.yml` must carry the listen addresses (issue
/// #165).
///
/// The addresses are the first knobs an operator changes, and the
/// file's ports have to be the compiled-in defaults so that a
/// fresh `make start-ngx` runs unprivileged. The presence check
/// is on the document: a file that dropped the `addr:` block would
/// still parse — the loader would fill in the defaults — so only
/// the document can tell the two apart.
#[test]
fn the_shipped_example_config_carries_the_listen_addresses() {
    let document = shipped_ngx_document();

    for key in ["addr.http", "addr.https", "tunnel.addr", "admin.addr"] {
        assert!(
            document.find_value(key).is_ok(),
            "ngx.yml must carry `{key}` — it is the first knob an operator changes"
        );
    }

    let c = shipped_ngx();
    assert_eq!(c.addr.http, Config::default().addr.http);
    assert_eq!(c.addr.https, Config::default().addr.https);
    assert_eq!(c.tunnel.addr, Config::default().tunnel.addr);
    assert_eq!(c.admin.addr, Config::default().admin.addr);
}

#[test]
fn log_referer_keys_parse_and_default() {
    // A config file with no `log.referer:` block must produce a
    // working referer log — the block mirrors `log.bot`'s "safe
    // default" policy.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("").unwrap();
        assert_eq!(c.log.referer.recent, 200);
        assert_eq!(c.log.referer.capacity, 1000);
        assert_eq!(c.log.referer.dir, PathBuf::from("./logs/referers"));
        Ok(())
    });

    // And operators who set them explicitly get the values they
    // asked for.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                log:
                  referer:
                    recent: 5
                    capacity: 7
                    dir: /var/log/referers
            "#;
        let c = Config::from_str(s).unwrap();
        assert_eq!(c.log.referer.recent, 5);
        assert_eq!(c.log.referer.capacity, 7);
        assert_eq!(c.log.referer.dir, PathBuf::from("/var/log/referers"));
        Ok(())
    });
}

#[test]
fn log_referer_dir_can_be_overridden_by_env() {
    // `NGX_LOG__REFERER__DIR` matches the existing
    // `NGX_LOG__BOT__DIR` convention.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        jail.set_env("NGX_LOG__REFERER__DIR", "/srv/referers");
        let c = Config::from_str("").unwrap();
        assert_eq!(c.log.referer.dir, PathBuf::from("/srv/referers"));
        Ok(())
    });
}

#[test]
fn log_traffic_enabled_parses_and_defaults() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("").unwrap();
        assert!(c.log.traffic.enabled);
        Ok(())
    });
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                log:
                  traffic:
                    enabled: false
            "#;
        let c = Config::from_str(s).unwrap();
        assert!(!c.log.traffic.enabled);
        Ok(())
    });
}

#[test]
fn log_access_log_keys_parse_and_default() {
    // Operators who pre-date issue #73 (no access_log_* keys in
    // their ngx.yml) must not see a parse error. This is the
    // hard constraint from the issue: serde defaults make the
    // new fields backwards-compatible.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("").unwrap();
        assert_eq!(c.log.access_log_recent, 100);
        assert_eq!(c.log.access_log_capacity, 1000);
        Ok(())
    });

    // And operators who set them explicitly get the values they
    // asked for.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                log:
                  level: info
                  access_log_recent: 250
                  access_log_capacity: 4000
            "#;
        let c = Config::from_str(s).unwrap();
        assert_eq!(c.log.access_log_recent, 250);
        assert_eq!(c.log.access_log_capacity, 4000);
        Ok(())
    });
}

#[test]
fn log_access_log_dir_parses_and_defaults() {
    // The access log's JSONL directory (issue #385). The default is
    // a relative path, like the bot log's and the referer log's.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("").unwrap();
        assert_eq!(c.log.access_log_dir, PathBuf::from("./logs/access"));
        Ok(())
    });

    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                log:
                  access_log_dir: /var/log/pangolin/access
            "#;
        let c = Config::from_str(s).unwrap();
        assert_eq!(
            c.log.access_log_dir,
            PathBuf::from("/var/log/pangolin/access")
        );
        Ok(())
    });
}

#[test]
fn log_access_log_dir_can_be_overridden_by_env() {
    // `NGX_LOG__ACCESS_LOG_DIR` follows the `NGX_<SECTION>__<KEY>`
    // convention the other log keys use.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        jail.set_env("NGX_LOG__ACCESS_LOG_DIR", "/srv/access");
        let c = Config::from_str("").unwrap();
        assert_eq!(c.log.access_log_dir, PathBuf::from("/srv/access"));
        Ok(())
    });
}

#[test]
fn parse_addr_overrides() {
    // Operators can override just one of the two addresses.
    // Wrap in `figment::Jail` so that an ambient `NGX_*` from the
    // shell `.env` (auto-exported by the Makefile) doesn't leak
    // into the env layer and clobber the YAML expectations.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                addr:
                  https: ":0"
            "#;
        let c = Config::from_str(s).unwrap();
        assert_eq!(c.addr.http, "0.0.0.0:8000"); // default
        assert_eq!(c.addr.https, ":0"); // disabled
        Ok(())
    });
}

#[test]
fn parse_full_yaml() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                addr:
                  http: "0.0.0.0:80"
                  https: "0.0.0.0:443"
                workers: 4

                tunnel:
                  addr: "0.0.0.0:9001"
                  ws_path: "/tunnel"

                admin:
                  username: "root"
                  password: "secret"

                cache:
                  enabled: true
                  dir: "/var/cache/pangolin"

                acme:
                  email: "ops@example.com"
                  cert_dir: "/etc/pangolin/certs"
                  acme_directory: "https://acme-staging-v02.api.letsencrypt.org/directory"
                  renew_threshold_days: 21
                  renew_check_interval_hours: 12
                  key_type: "rsa"

                log:
                  level: "debug"
                  file: "/var/log/pangolin.log"
            "#;
        let c = Config::from_str(s).unwrap();
        assert_eq!(c.workers, Some(4));
        assert_eq!(c.tunnel.addr, "0.0.0.0:9001");
        assert_eq!(c.tunnel.ws_path, "/tunnel");
        assert_eq!(c.admin.username, "root");
        assert!(c.cache.enabled);
        assert_eq!(c.acme.renew_threshold_days, 21);
        assert_eq!(c.acme.key_type, "rsa");
        assert_eq!(
            c.acme.acme_directory,
            "https://acme-staging-v02.api.letsencrypt.org/directory"
        );
        assert_eq!(c.log.level, "debug");
        Ok(())
    });
}

#[test]
fn key_type_default_ecdsa() {
    let c = Config::default();
    assert_eq!(c.acme.key_type, "ecdsa");
}

#[test]
fn key_type_explicit_rsa() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                acme:
                  key_type: rsa
            "#;
        let c = Config::from_str(s).unwrap();
        assert_eq!(c.acme.key_type, "rsa");
        Ok(())
    });
}

#[test]
fn tunnel_addr_overridable_to_loopback() {
    // Operators who want the old "tun is local-only" semantics
    // (e.g. dev or SSH-tunnel production) can override to
    // 127.0.0.1:9001.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                tunnel:
                  addr: "127.0.0.1:9001"
                  ws_path: /tunnel
            "#;
        let c = Config::from_str(s).unwrap();
        assert_eq!(c.tunnel.addr, "127.0.0.1:9001");
        assert_eq!(c.tunnel.ws_path, "/tunnel");
        Ok(())
    });
}

#[test]
fn tls_enable_h2_defaults_to_true() {
    // Backwards compat: ships with h2 on, so the default
    // `pangolin-ngx` config is unchanged for the 99% of installs
    // that don't see the upstream h2+tunnel bug. See
    // `TlsConfig` doc for the disable-h2 use case.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("").unwrap();
        assert!(c.tls.enable_h2);
        Ok(())
    });
}

#[test]
fn tls_enable_h2_explicit_false() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                tls:
                  enable_h2: false
            "#;
        let c = Config::from_str(s).unwrap();
        assert!(!c.tls.enable_h2);
        Ok(())
    });
}

#[test]
fn tls_enable_h3_defaults_to_true() {
    // The QUIC endpoint is on by default: it binds the same port
    // number as `addr.https` over UDP, and a site behind a front CDN
    // never reaches it (the provider gate refuses the handshake).
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("").unwrap();
        assert!(c.tls.enable_h3);
        Ok(())
    });
}

#[test]
fn tls_enable_h3_explicit_false() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                tls:
                  enable_h3: false
            "#;
        let c = Config::from_str(s).unwrap();
        assert!(!c.tls.enable_h3);
        Ok(())
    });
}

#[test]
fn tls_alt_svc_port_defaults_to_none() {
    // No `Alt-Svc` header unless the operator says which UDP port the
    // client reaches — the gateway cannot know it.
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("").unwrap();
        assert_eq!(c.tls.alt_svc_port, None);
        Ok(())
    });
}

#[test]
fn tls_alt_svc_port_parses_when_set() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let s = r#"
                tls:
                  alt_svc_port: 443
            "#;
        let c = Config::from_str(s).unwrap();
        assert_eq!(c.tls.alt_svc_port, Some(443));
        Ok(())
    });
}

#[test]
fn tunnel_tls_fields_default_to_none() {
    // Commit 0 schema extension: new optional TLS fields. When
    // absent, both must default to None (plaintext ws:// mode)
    // and NOT break the parse.
    let c = Config::default();
    assert!(c.tunnel.tls_cert.is_none());
    assert!(c.tunnel.tls_key.is_none());

    let parsed = Config::from_str(
        r#"
                tunnel:
                  addr: "0.0.0.0:9001"
                  ws_path: /tunnel
            "#,
    )
    .unwrap();
    assert!(parsed.tunnel.tls_cert.is_none());
    assert!(parsed.tunnel.tls_key.is_none());
}

#[test]
fn tunnel_tls_fields_parse_when_set() {
    // Both fields populated, both should round-trip through YAML.
    let s = r#"
            tunnel:
              addr: "0.0.0.0:9001"
              ws_path: /tunnel
              tls_cert: /etc/pangolin/tunnel.crt
              tls_key:  /etc/pangolin/tunnel.key
        "#;
    let c = Config::from_str(s).unwrap();
    assert_eq!(
        c.tunnel.tls_cert.as_deref(),
        Some("/etc/pangolin/tunnel.crt")
    );
    assert_eq!(
        c.tunnel.tls_key.as_deref(),
        Some("/etc/pangolin/tunnel.key")
    );
}

#[test]
fn pangolin_yml_section_headings_match_config_struct() {
    // Regression: PR #23 renamed Config::cert → Config::acme; PR #24
    // renamed the file pangolin.yml → ngx.yml. This test pins the
    // config schema so a future rename can't drift again.
    //
    // NOTE: We do NOT use include_str!("../../../../ngx.yml") here because
    // ngx.yml is the operator's local dev config and its values (e.g.
    // acme_directory pointing at staging for local testing) are not
    // constrained by the test. Instead we use a minimal inline YAML
    // that exercises just the section headings we care about.
    let yml = r#"
acme:
  email: ""
  cert_dir: /tmp
  acme_directory: "https://acme-v02.api.letsencrypt.org/directory"
"#;
    let c: Config = Figment::new()
        .merge(Yaml::string(yml))
        .extract()
        .expect("inline yml must parse");
    // The only signal that the acme section was read is the
    // acme_directory value matching what we set above.
    assert_eq!(
        c.acme.acme_directory, "https://acme-v02.api.letsencrypt.org/directory",
        "acme.acme_directory from yml should be honored"
    );
}

/// A configuration that carries no `[pid]` section parses exactly
/// as it did before the section existed (issue #233).
///
/// The section is optional, so an `ngx.yml` written for an older
/// gateway must keep working — the only thing that changes is
/// where the PID file lands.
#[test]
fn a_config_without_a_pid_section_parses_unchanged() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("addr:\n  http: \"0.0.0.0:8000\"\n")
            .expect("a config without a [pid] section must parse");
        assert_eq!(c.pid.pid_file, None);
        // The rest of the configuration is untouched.
        assert_eq!(c.addr.http, "0.0.0.0:8000");
        assert_eq!(c.addr.https, "0.0.0.0:8443");
        Ok(())
    });
}

/// Without an explicit path the PID file is derived from the
/// configuration file's own path (issue #233).
///
/// `./ngx.yml` → `./ngx.pid`: the same convention the tun uses
/// for its pin file, so the operator finds the side files of a
/// configuration next to it.
#[test]
fn the_pid_file_is_derived_from_the_config_path() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("").expect("an empty config must parse");
        assert_eq!(
            c.resolved_pid_file(Path::new("./ngx.yml")),
            PathBuf::from("./ngx.pid")
        );
        assert_eq!(
            c.resolved_pid_file(Path::new("/etc/pangolin/ngx.yml")),
            PathBuf::from("/etc/pangolin/ngx.pid")
        );
        Ok(())
    });
}

/// An explicit `pid.pid_file` wins over the derived path.
///
/// The packaged deployments need it: their configuration lives in
/// `/etc/pangolin/`, which the service user cannot write to.
#[test]
fn an_explicit_pid_file_wins_over_the_derived_path() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("pid:\n  pid_file: /var/lib/pangolin/pangolin-ngx.pid\n")
            .expect("a config with a [pid] section must parse");
        assert_eq!(
            c.pid.pid_file.as_deref(),
            Some(Path::new("/var/lib/pangolin/pangolin-ngx.pid"))
        );
        assert_eq!(
            c.resolved_pid_file(Path::new("/etc/pangolin/ngx.yml")),
            PathBuf::from("/var/lib/pangolin/pangolin-ngx.pid")
        );
        Ok(())
    });
}

/// The reload budgets have their documented defaults.
///
/// The two numbers are the budgets of a handover: how long the
/// supervisor waits for the incoming generation, and how long the
/// outgoing one may drain. They are part of the contract with
/// the systemd unit (`TimeoutStopSec=30`), so a change to them is
/// a change to the deployment.
#[test]
fn the_reload_budgets_have_their_documented_defaults() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("").expect("an empty config must parse");
        assert_eq!(c.reload.ready_timeout_secs, 30);
        assert_eq!(c.reload.drain_timeout_secs, 20);
        Ok(())
    });
}

/// A configuration that carries no `[reload]` section parses
/// exactly as it did before the section existed (issue #234).
///
/// The section is optional, so an `ngx.yml` written for an older
/// gateway must keep working — the only thing that changes is how
/// long a reload may take.
#[test]
fn a_config_without_a_reload_section_parses_unchanged() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("addr:\n  http: \"0.0.0.0:8000\"\n")
            .expect("a config without a [reload] section must parse");
        assert_eq!(c.reload, ReloadConfig::default());
        // The rest of the configuration is untouched.
        assert_eq!(c.addr.http, "0.0.0.0:8000");
        assert_eq!(c.addr.https, "0.0.0.0:8443");
        Ok(())
    });
}

/// The reload budgets can be set explicitly.
///
/// The two are separate knobs: a deployment with a slow disk may
/// want a longer ready budget without giving every shutdown a
/// longer drain.
#[test]
fn the_reload_budgets_parse_when_set() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("reload:\n  ready_timeout_secs: 45\n  drain_timeout_secs: 10\n")
            .expect("a config with a [reload] section must parse");
        assert_eq!(c.reload.ready_timeout_secs, 45);
        assert_eq!(c.reload.drain_timeout_secs, 10);
        Ok(())
    });
}

/// A worker count of zero is refused (issue #325).
///
/// The gateway would bind its listeners and accept no request at all
/// — a silent failure, so the configuration has to be refused before
/// the database is opened, in `pangolin-ngx --check` too.
#[test]
fn a_worker_count_of_zero_is_refused() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let error =
            Config::from_str("workers: 0").expect_err("a worker count of zero must be refused");
        assert!(
            error.to_string().contains("workers must be at least 1"),
            "the error has to name the bound: {error}"
        );
        Ok(())
    });
}

/// A worker count above the cap is refused.
///
/// The upstream keepalive pool is capped at 4096 connections **in
/// total** and every worker thread owns a share of it, so a thread
/// count above the cap cannot be given one connection each.
#[test]
fn a_worker_count_above_the_cap_is_refused() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let error = Config::from_str(&format!("workers: {}", MAX_WORKERS + 1))
            .expect_err("a worker count above the cap must be refused");
        assert!(
            error
                .to_string()
                .contains(&format!("workers must not exceed {MAX_WORKERS}")),
            "the error has to name the bound: {error}"
        );
        Ok(())
    });
}

/// A worker count that is within the bounds parses.
///
/// The key was accepted but ignored until issue #325; it is read now,
/// so a value that is legal has to survive the parsing.
#[test]
fn a_worker_count_within_the_bounds_parses() {
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        let c = Config::from_str("workers: 4").expect("a legal worker count must parse");
        assert_eq!(c.workers, Some(4));
        Ok(())
    });
}
