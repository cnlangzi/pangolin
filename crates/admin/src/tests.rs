//! The crate root's own tests.
//!
//! The helpers that live at the crate root — the response builders and
//! the placeholder substitutions — are tested here, so the modules
//! beside them stay about their own behaviour.

use super::*;

/// The CSRF token is substituted where a template puts one.
///
/// The hidden field of a form and the `hx-vals` of a button are the
/// two places the templates carry the token.
#[test]
fn the_csrf_placeholder_is_substituted_where_a_token_belongs() {
    let html = r#"<form><input type="hidden" name="_csrf" value="__CSRF__"></form>
<button hx-vals='{"_csrf": "__CSRF__"}'>one</button>
<button hx-vals='{"_csrf":"__CSRF__"}'>two</button>"#;
    let html = render_with_csrf(html.to_string(), "abc123");
    assert!(!html.contains("__CSRF__"), "{html}");
    assert_eq!(html.matches("abc123").count(), 3, "{html}");
}

/// The token is not written into the data a page renders.
///
/// The cache catalog renders the paths the clients asked for, and any
/// client may ask for a path that carries the literal `__CSRF__`. The
/// substitution must not put the session's token into it — into the
/// page, and into the URL the row's button posts to (issue #418).
#[test]
fn the_csrf_token_is_not_written_into_the_data_a_page_renders() {
    let html = r#"<span>/__CSRF__/app.css</span><span data-cache-path="__CSRF__"></span>"#;
    let html = render_with_csrf(html.to_string(), "abc123");
    assert!(html.contains("__CSRF__"), "{html}");
    assert!(!html.contains("abc123"), "{html}");
}

/// The token is stripped of everything but alphanumerics.
///
/// The token is embedded in an HTML attribute and in a JSON string: a
/// quote in it would break out of both.
#[test]
fn the_csrf_token_is_stripped_of_anything_that_would_break_out() {
    let html = render_with_csrf(
        r#"<input type="hidden" name="_csrf" value="__CSRF__">"#.to_string(),
        "ab\"c<script>",
    );
    assert!(html.contains(r#"value="abcscript""#), "{html}");
}
