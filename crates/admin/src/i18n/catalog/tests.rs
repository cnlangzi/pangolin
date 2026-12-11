use super::*;

#[test]
fn key_shape_is_enforced() {
    assert!(is_valid_key("nav.sites"));
    assert!(is_valid_key("sites.delete.confirm"));
    assert!(is_valid_key("time.seconds_ago"));
    assert!(is_valid_key("a.b"));
    // A single segment is not a key.
    assert!(!is_valid_key("nav"));
    assert!(!is_valid_key(""));
    // The first segment must start with a letter.
    assert!(!is_valid_key("_nav.sites"));
    assert!(!is_valid_key("1nav.sites"));
    // Upper case, spaces and dashes are not allowed.
    assert!(!is_valid_key("Nav.sites"));
    assert!(!is_valid_key("nav.my key"));
    assert!(!is_valid_key("nav.my-key"));
    // An empty segment is not a key.
    assert!(!is_valid_key("nav..sites"));
    assert!(!is_valid_key("nav."));
}

#[test]
fn catalogs_parse() {
    // Both files are embedded at compile time; an empty JSON
    // object is a valid catalog.
    assert!(en().contains_key("nav.sites"));
    // The Chinese catalog has text: the areas issue #179
    // translated are in it, and the switcher only shows the
    // language when its catalog is not empty.
    assert!(zh_cn().contains_key("nav.sites"));
}

#[test]
fn english_catalog_keys_are_well_formed() {
    for key in en().keys() {
        assert!(is_valid_key(key), "key {key} does not match the key shape");
        assert!(
            AREAS.contains(&area_of(key)),
            "key {key} names an area that is not declared"
        );
    }
}

/// Whether a value looks like it carries an HTML tag.
///
/// A `<` followed by a letter or a slash — not a comparison
/// operator, not a stray arrow.
fn contains_html_tag(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes
        .windows(2)
        .any(|w| w[0] == b'<' && (w[1].is_ascii_alphabetic() || w[1] == b'/'))
}

/// A catalog value is plain text — it carries no HTML.
///
/// askama escapes `{{ }}`, so a tag in a value is *shown* to the
/// operator as text instead of doing what it looks like it does.
/// The domains form's DNS hint once smuggled a closing `</a>` into
/// the English value to compensate for a tag the template forgot:
/// the tag in the value did nothing (it was escaped) and the
/// operator read a literal "</a>." on the page.
#[test]
fn no_catalog_value_carries_html() {
    for (lang, catalog) in [(Lang::En, en()), (Lang::ZhCn, zh_cn())] {
        for (key, value) in catalog {
            assert!(
                !contains_html_tag(value),
                "the {} catalog carries HTML in {key}: {value:?}",
                lang.code()
            );
        }
    }
    // The predicate itself: a tag is a tag, a comparison is not.
    assert!(contains_html_tag("</a>"));
    assert!(contains_html_tag("<b>bold</b>"));
    assert!(!contains_html_tag("a < b"));
    assert!(!contains_html_tag("<= 5"));
}
