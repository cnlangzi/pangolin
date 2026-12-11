use super::{STATIC_ASSET_EXTENSIONS, is_static_asset_target, lower_extension};

#[test]
fn an_image_extension_is_a_static_asset() {
    assert!(is_static_asset_target("/img/1.png"));
    assert!(is_static_asset_target("/assets/logo.svg"));
    assert!(is_static_asset_target("/favicon.ico"));
}

#[test]
fn every_listed_category_is_a_static_asset() {
    for target in [
        "/a.png", "/a.js", "/a.css", "/a.woff2", "/a.mp4", "/a.m3u8", "/a.zip",
    ] {
        assert!(is_static_asset_target(target), "{target} must be static");
    }
}

#[test]
fn the_extension_is_read_from_the_path_and_not_the_query() {
    assert!(is_static_asset_target("/app.css?v=3"));
    assert!(
        !is_static_asset_target("/download?file=x.js"),
        "an extension in the query string is not the path's extension"
    );
}

#[test]
fn a_dot_in_a_directory_name_is_not_an_extension() {
    assert!(!is_static_asset_target("/v1.2/page"));
}

#[test]
fn the_extension_match_is_case_insensitive() {
    assert!(is_static_asset_target("/logo.PNG"));
    assert!(is_static_asset_target("/app.Css"));
}

#[test]
fn a_content_extension_is_not_a_static_asset() {
    for target in [
        "/index.html",
        "/index.htm",
        "/index.php",
        "/data.json",
        "/data.xml",
        "/notes.txt",
        "/paper.pdf",
        "/readme.md",
    ] {
        assert!(!is_static_asset_target(target), "{target} must be a page");
    }
}

#[test]
fn a_path_without_an_extension_is_not_a_static_asset() {
    assert!(!is_static_asset_target("/media/12345"));
    assert!(!is_static_asset_target("/assets/"));
    assert!(!is_static_asset_target("/"));
}

#[test]
fn an_empty_or_overlong_extension_is_not_a_static_asset() {
    assert!(!is_static_asset_target("/file."));
    assert!(!is_static_asset_target("/file.abcdefghi"));
}

/// The binary search over [`STATIC_ASSET_EXTENSIONS`] only finds an
/// entry when the list is sorted. An unsorted list would make the
/// predicate silently miss extensions — and the edge cache's
/// `cache.types` default would stop matching the limiter's
/// classification.
#[test]
fn the_extension_list_is_sorted() {
    let mut sorted = STATIC_ASSET_EXTENSIONS.to_vec();
    sorted.sort_unstable();
    assert_eq!(
        sorted, STATIC_ASSET_EXTENSIONS,
        "STATIC_ASSET_EXTENSIONS must stay sorted"
    );
}

/// Every extension the list names is a static asset, and the
/// predicate accepts nothing outside it — the two readers of the
/// list (the limiter and the cache) cannot drift apart.
#[test]
fn every_listed_extension_is_a_static_asset() {
    for extension in STATIC_ASSET_EXTENSIONS {
        let target = format!("/asset.{extension}");
        assert!(
            is_static_asset_target(&target),
            "{target} must be a static asset"
        );
        assert_eq!(
            lower_extension(&target).map(|e| e.as_str().to_string()),
            Some((*extension).to_string()),
            "the extension reader must agree with the predicate"
        );
    }
}

#[test]
fn the_extension_reader_returns_the_lower_cased_extension() {
    assert_eq!(
        lower_extension("/a/Logo.PNG").map(|e| e.as_str().to_string()),
        Some("png".to_string())
    );
    assert_eq!(
        lower_extension("/app.css?v=3").map(|e| e.as_str().to_string()),
        Some("css".to_string())
    );
    assert!(lower_extension("/download?file=x.js").is_none());
    assert!(lower_extension("/v1.2/page").is_none());
    assert!(lower_extension("/file.").is_none());
}
