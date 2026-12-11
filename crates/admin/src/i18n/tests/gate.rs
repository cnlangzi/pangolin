use super::Lang;
use super::catalog::{AREAS, COMPLETED_AREAS, area_of, catalog_for, is_valid_key};
use super::tests::{crate_root, files_with_extension};
use std::collections::BTreeSet;

/// Whether `c` can be part of an identifier.
fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// The keys the code references.
///
/// A reference is a call to `t("…")` or `tf("…")` with a string
/// argument. The scan is hand-written rather than a regular
/// expression: the admin crate does not depend on a regex engine,
/// and the shape of the call is simple enough to read by hand.
fn referenced_keys() -> BTreeSet<String> {
    let root = crate_root();
    let mut keys = BTreeSet::new();
    let mut sources = files_with_extension(&root.join("templates"), &["html"]);
    sources.extend(files_with_extension(&root.join("src"), &["rs"]));
    for path in sources {
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        // The whole file is scanned, not line by line: a call may
        // wrap, with the key on the next line.
        {
            let line = body.as_str();
            let bytes = line.as_bytes();
            for index in 0..bytes.len() {
                if bytes[index] != b't' {
                    continue;
                }
                if index > 0 && is_ident(bytes[index - 1]) {
                    continue;
                }
                let mut cursor = index + 1;
                if cursor < bytes.len() && bytes[cursor] == b'f' {
                    cursor += 1;
                }
                if cursor >= bytes.len() || bytes[cursor] != b'(' {
                    continue;
                }
                cursor += 1;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if cursor >= bytes.len() || bytes[cursor] != b'"' {
                    continue;
                }
                let rest = &line[cursor + 1..];
                let Some(end) = rest.find('"') else {
                    continue;
                };
                let key = &rest[..end];
                if is_valid_key(key) {
                    keys.insert(key.to_string());
                }
            }
        }
    }
    keys
}

#[test]
fn catalog_keys_match_code_references() {
    let catalog = catalog_for(Lang::En);
    let referenced = referenced_keys();

    let missing: Vec<&String> = referenced
        .iter()
        .filter(|key| !catalog.contains_key(*key))
        .collect();
    assert!(
        missing.is_empty(),
        "the code references keys that are not in the catalog: {missing:?}"
    );

    let unused: Vec<&String> = catalog
        .keys()
        .filter(|key| !referenced.contains(*key))
        .collect();
    assert!(
        unused.is_empty(),
        "the catalog has keys that nothing references: {unused:?}"
    );
}

#[test]
fn catalog_completeness() {
    let english = catalog_for(Lang::En);
    let chinese = catalog_for(Lang::ZhCn);

    // The two catalogs carry the same keys: a key only one of them
    // has is either a string nobody translated (the Chinese
    // catalog falls back to English) or a key nobody renders (the
    // English catalog is the fallback for every language).
    let english_keys: BTreeSet<&String> = english.keys().collect();
    let chinese_keys: BTreeSet<&String> = chinese.keys().collect();

    let missing: Vec<&&String> = english_keys.difference(&chinese_keys).collect();
    assert!(
        missing.is_empty(),
        "the zh-CN catalog does not have these keys the English catalog has: \
             {missing:?}"
    );

    let extra: Vec<&&String> = chinese_keys.difference(&english_keys).collect();
    assert!(
        extra.is_empty(),
        "the zh-CN catalog has keys the English catalog does not: {extra:?}"
    );

    // Every area is translated, so every area is declared
    // complete: an area that is not in the list would be a gap
    // the completeness assertion above cannot see.
    let undeclared: Vec<&&str> = AREAS
        .iter()
        .filter(|area| !COMPLETED_AREAS.contains(area))
        .collect();
    assert!(
        undeclared.is_empty(),
        "these areas are not declared complete: {undeclared:?}"
    );

    // And the list names no area that does not exist — a typo
    // there would leave a real area undeclared without saying so.
    let unknown: Vec<&&str> = COMPLETED_AREAS
        .iter()
        .filter(|area| !AREAS.contains(area))
        .collect();
    assert!(
        unknown.is_empty(),
        "these completed areas are not declared areas: {unknown:?}"
    );
}

#[test]
fn every_catalog_key_is_well_formed() {
    for (lang, catalog) in [
        (Lang::En, catalog_for(Lang::En)),
        (Lang::ZhCn, catalog_for(Lang::ZhCn)),
    ] {
        for key in catalog.keys() {
            assert!(
                is_valid_key(key),
                "the {} catalog has a malformed key: {key}",
                lang.code()
            );
            assert!(
                AREAS.contains(&area_of(key)),
                "the {} catalog has a key in an undeclared area: {key}",
                lang.code()
            );
        }
    }
}
