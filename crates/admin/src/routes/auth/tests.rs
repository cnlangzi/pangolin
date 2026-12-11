use super::*;
use crate::i18n::Lang;

/// The body of a rendered response.
async fn body_of(response: http::Response<Full<Buf>>) -> String {
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .expect("body")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The login page carries the language of the request in its
/// `<html lang>` attribute.
#[tokio::test]
async fn the_login_page_declares_its_language() {
    let html = body_of(render_login(None, Lang::En).await.expect("render")).await;
    assert!(html.contains(r#"<html lang="en">"#), "{html}");

    let html = body_of(render_login(None, Lang::ZhCn).await.expect("render")).await;
    assert!(html.contains(r#"<html lang="zh-CN">"#), "{html}");
}

/// The language switcher is rendered exactly when there is more
/// than one language to choose from.
///
/// The expectation is computed from the catalog, not hard-coded:
/// the day the second language lands, this test follows.
#[tokio::test]
async fn the_language_switcher_follows_the_available_languages() {
    let html = body_of(render_login(None, Lang::En).await.expect("render")).await;
    let expected = Lang::available().len() >= 2;
    assert_eq!(
        html.contains("/lang/"),
        expected,
        "the switcher must be rendered only when there is a choice: {html}"
    );
}
