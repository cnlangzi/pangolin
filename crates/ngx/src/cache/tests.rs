use super::*;

#[test]
fn the_whitelist_matches_the_extension_of_the_path() {
    let types = CacheTypes::new(&["css".into(), "png".into()]);
    assert!(types.allows("/a.css"));
    assert!(types.allows("/assets/logo.png"));
    assert!(types.allows("/a.css?v=3"));
    assert!(!types.allows("/index.html"));
    assert!(!types.allows("/download?file=x.css"));
}

#[test]
fn the_whitelist_ignores_the_case_and_a_leading_dot() {
    let types = CacheTypes::new(&[".PNG".into(), "Css".into()]);
    assert!(types.allows("/logo.PNG"));
    assert!(types.allows("/app.Css"));
}

#[test]
fn an_empty_whitelist_stores_nothing() {
    let types = CacheTypes::new(&[]);
    assert!(!types.allows("/a.css"));
}
