use super::*;

/// The root of the admin crate.
///
/// The catalog gates walk the templates and the Rust sources, so they
/// need to know where the crate starts.
pub(crate) fn crate_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every file under `dir` whose extension is in `extensions`.
pub(crate) fn files_with_extension(
    dir: &std::path::Path,
    extensions: &[&str],
) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_with_extension(&path, extensions));
        } else if extensions.iter().any(|extension| {
            path.extension()
                .is_some_and(|e| e == std::ffi::OsStr::new(extension))
        }) {
            out.push(path);
        }
    }
    out
}

#[test]
fn codes_round_trip() {
    for lang in Lang::ALL {
        assert_eq!(Lang::from_code(lang.code()), Some(lang));
    }
}

#[test]
fn from_code_accepts_browser_tags() {
    assert_eq!(Lang::from_code("zh"), Some(Lang::ZhCn));
    assert_eq!(Lang::from_code("zh-CN"), Some(Lang::ZhCn));
    assert_eq!(Lang::from_code("zh-Hans"), Some(Lang::ZhCn));
    assert_eq!(Lang::from_code("zh-cn"), Some(Lang::ZhCn));
    assert_eq!(Lang::from_code("en"), Some(Lang::En));
    assert_eq!(Lang::from_code("en-US"), Some(Lang::En));
    assert_eq!(Lang::from_code("xx"), None);
    assert_eq!(Lang::from_code(""), None);
}

#[test]
fn display_names_are_native() {
    assert_eq!(Lang::En.display_name(), "English");
    assert_eq!(Lang::ZhCn.display_name(), "简体中文");
}

#[test]
fn t_renders_a_missing_marker_for_an_unknown_key() {
    // A key nobody has is a visible marker, not a panic. The key
    // is built at runtime so the catalog gate test does not read
    // it as a reference to a key that does not exist.
    let missing = format!("no.such.{}", "key");
    assert_eq!(Lang::En.t(&missing), format!("[missing:{missing}]"));
    assert_eq!(Lang::ZhCn.t(&missing), format!("[missing:{missing}]"));
}

/// The fallback chain: the target language first, English second.
///
/// The catalogs are built here instead of being read from the
/// shipped ones: the Chinese catalog covers every key by now, and
/// a test that pinned a shipped key would assert nothing. The
/// fallback is what carries a key a *later* translation has not
/// covered yet, so it has to keep its own test.
#[test]
fn the_fallback_prefers_the_target_language() {
    let english = Catalog::from([("a.b".to_string(), "English".to_string())]);
    let chinese = Catalog::from([("a.b".to_string(), "中文".to_string())]);
    // The target language wins.
    assert_eq!(lookup(&chinese, &english, "a.b"), Some("中文"));
    // A key the target language does not have falls back to English.
    assert_eq!(lookup(&Catalog::new(), &english, "a.b"), Some("English"));
    // A key neither catalog has is not found at all.
    assert_eq!(lookup(&Catalog::new(), &english, "c.d"), None);
}

/// The Chinese catalog is the one that gets rendered.
///
/// The fallback must not win over a translation that exists.
#[test]
fn the_chinese_catalog_wins_over_the_english_one() {
    for (key, text) in catalog_for(Lang::ZhCn) {
        assert_eq!(
            Lang::ZhCn.t(key).as_ref(),
            text.as_str(),
            "the Chinese catalog must be rendered for {key}"
        );
    }
}

#[test]
fn operator_labels_distinguish_the_local_overview_from_fleet_management() {
    for (key, english, chinese) in [
        ("nav.dashboard", "Overview", "概览"),
        ("settings.tab.dashboard", "Dashboard", "仪表盘"),
        ("settings.origin_guard", "Origin protection", "源站防护"),
        ("sites.form.origin_guard", "Origin protection", "源站防护"),
        (
            "sites.form.front_cdn",
            "CDN or load balancer",
            "CDN 或负载均衡器",
        ),
        ("sites.form.backend_url", "Backend", "后端地址"),
        ("nav.rate_limit", "Rate limiting", "限速"),
        ("bots.title", "Bot logs", "爬虫日志"),
        ("referers.title", "Referral logs", "来源日志"),
        ("certs.list.title", "TLS certificates", "TLS 证书"),
    ] {
        assert_eq!(Lang::En.t(key).as_ref(), english, "{key}");
        assert_eq!(Lang::ZhCn.t(key).as_ref(), chinese, "{key}");
    }
}

#[test]
fn tf_substitutes_named_placeholders() {
    // Normal substitution.
    assert_eq!(Lang::En.tf("time.seconds_ago", [("n", 5)]), "5s ago");
    // Several placeholders in one text.
    assert_eq!(
        Lang::En.tf("bots.paths_showing", [("n", 3), ("total", 12)]),
        "Showing 3 of 12 paths, by hit count."
    );
    // A placeholder without an argument keeps its literal text.
    assert_eq!(
        Lang::En.tf("bots.paths_showing", [("n", 3)]),
        "Showing 3 of {total} paths, by hit count."
    );
}

#[test]
fn lang_cookie_roundtrip() {
    let cookie = make_lang_cookie(Lang::ZhCn);
    assert_eq!(
        cookie,
        "pangolin_lang=zh-CN; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000"
    );
    assert_eq!(parse_lang_cookie(Some(&cookie)), Some(Lang::ZhCn));
    assert_eq!(
        parse_lang_cookie(Some("pangolin_session=abc; pangolin_lang=en")),
        Some(Lang::En)
    );
    // A cookie with an unknown value is ignored, not fatal.
    assert_eq!(parse_lang_cookie(Some("pangolin_lang=xx")), None);
    assert_eq!(parse_lang_cookie(None), None);
    assert_eq!(parse_lang_cookie(Some("other=1")), None);
}

#[test]
fn accept_language_picks_best_supported_tag() {
    assert_eq!(
        parse_accept_language(Some("zh-CN,zh;q=0.9,en;q=0.8")),
        Some(Lang::ZhCn)
    );
    assert_eq!(
        parse_accept_language(Some("en;q=0.5,zh-CN;q=0.9")),
        Some(Lang::ZhCn)
    );
    // Neither tag is supported.
    assert_eq!(parse_accept_language(Some("fr-FR,de")), None);
    // No header at all.
    assert_eq!(parse_accept_language(None), None);
    assert_eq!(parse_accept_language(Some("")), None);
}

#[test]
fn next_sanitizer_rejects_external_urls() {
    assert_eq!(
        sanitize_next(Some("/sites/edit?name=a")),
        "/sites/edit?name=a"
    );
    assert_eq!(sanitize_next(Some("/")), "/");
    assert_eq!(sanitize_next(Some("https://evil.com")), "/");
    assert_eq!(sanitize_next(Some("//evil.com")), "/");
    assert_eq!(sanitize_next(Some("/\\evil.com")), "/");
    assert_eq!(sanitize_next(Some("evil.com")), "/");
    assert_eq!(sanitize_next(Some("/a\nb")), "/");
    assert_eq!(sanitize_next(None), "/");
    assert_eq!(sanitize_next(Some("")), "/");
}

#[test]
fn js_dict_is_valid_json() {
    let dict = Lang::En.js_dict();
    assert!(dict.starts_with('{'));
    let parsed: serde_json::Value = serde_json::from_str(&dict).expect("js dict is valid JSON");
    let obj = parsed.as_object().expect("js dict is an object");
    assert!(obj.contains_key("js.credentials_verified"));
    assert!(obj.contains_key("js.request_failed"));
    assert!(obj.contains_key("js.empty"));
    assert!(obj.contains_key("js.backend_required"));
}

#[test]
fn js_dict_escapes_script_terminators() {
    // A value that could close the <script> element is escaped.
    let escaped = json_string("</script><b>");
    assert!(!escaped.contains('<'));
    assert!(!escaped.contains('>'));
    assert!(!escaped.contains('&'));
}
