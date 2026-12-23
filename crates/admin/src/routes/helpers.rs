//! Shared helpers for route handlers.
//!
//! These wrap a few small patterns that were duplicated across every route
//! file before the xun-style resource split. They live in `routes/` (not in
//! `lib.rs`) because they are route-internal; only handlers and the dispatch
//! should call them.

use std::collections::HashMap;

use bytes::Bytes;
use http::{Response, StatusCode};
use http_body_util::Full;

use crate::i18n::Lang;

/// The tab a form page opens (issue #386).
///
/// A form page is a set of panels and a tab strip; the server picks the
/// panel from the `?tab=` query parameter. An unknown or missing value
/// falls back to the first tab: the page has to render something, and
/// the first tab is the one an operator opens the page for.
///
/// The list is the page's own set of tabs, in the order the strip shows
/// them — the first entry is the fallback.
pub fn tab_of(raw: Option<&str>, tabs: &'static [&'static str]) -> &'static str {
    let Some(first) = tabs.first() else {
        return "";
    };
    match raw {
        Some(value) => tabs
            .iter()
            .copied()
            .find(|tab| *tab == value)
            .unwrap_or(first),
        None => first,
    }
}

/// Parse an `application/x-www-form-urlencoded` body into a map.
///
/// The `+` rule of that content type is honoured: `+` in the body
/// means a space, and a literal plus arrives percent-encoded (`%2B`)
/// and decodes back to `+`. This matters for free-text fields (the
/// custom 429 page, a rule note) — without it every space of an HTML
/// document would be stored as a `+`.
///
/// The per-resource `parse_form` copies that predate this helper
/// keep `+` literal; they only ever read space-free fields (names,
/// hosts, tokens).
pub fn parse_form(body: &[u8]) -> HashMap<String, String> {
    let body_str = std::str::from_utf8(body).unwrap_or("");
    let mut params = HashMap::new();
    for pair in body_str.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let k = k.trim().to_string();
            let v = v.replace('+', " ");
            let v = urlencoding::decode(&v).unwrap_or_default().to_string();
            params.insert(k, v);
        }
    }
    params
}

/// Build a 200 OK HTML response with the given body. The `Content-Type` is
/// always `text/html; charset=utf-8`.
///
/// Replaces the `ok_html(...)` helper that used to be defined in every
/// resource module.
pub fn ok_html(body: String) -> http::Result<Response<Full<Bytes>>> {
    html_response(StatusCode::OK, body, &[])
}

/// Build a 200 OK HTML response that the browser must not reuse.
///
/// Same body contract as [`ok_html`] — `Content-Type: text/html;
/// charset=utf-8` — plus `Cache-Control: no-store`.
///
/// For the fragments an HTMX poll pulls: they carry a *snapshot* of
/// live counters, so a cached response is a stale aggregate. At a
/// 30-second polling cadence a cache hit would be visibly wrong, and
/// `no-store` says so to the browser and to any proxy in between.
pub fn ok_html_no_store(body: String) -> http::Result<Response<Full<Bytes>>> {
    html_response(StatusCode::OK, body, &[("Cache-Control", "no-store")])
}

/// Build a 500 response for a render that failed server-side.
///
/// An HTMX fragment must **not** answer a failed render with an empty
/// 200: htmx swaps a 200 body unconditionally, so an empty one would
/// blank the region the operator is reading. htmx leaves the DOM
/// alone on a 5xx, so the last good markup survives and the next
/// poll can fix it.
pub fn internal_error_html(message: &str) -> http::Result<Response<Full<Bytes>>> {
    let body = format!(
        r#"<div class="p-6 max-w-md mx-auto"><div class="bg-red-50 border border-red-200 rounded-lg p-4"><h2 class="text-red-800 font-semibold mb-1">500 Internal Server Error</h2><p class="text-red-700 text-sm">{}</p></div></div>"#,
        html_escape(message)
    );
    html_response(StatusCode::INTERNAL_SERVER_ERROR, body, &[])
}

/// The one place that builds an HTML response: the status, the
/// content type and the extra headers live here, so the callers
/// cannot drift apart.
fn html_response(
    status: StatusCode,
    body: String,
    headers: &[(&str, &str)],
) -> http::Result<Response<Full<Bytes>>> {
    let mut builder = Response::builder()
        .status(status)
        .header("Content-Type", "text/html; charset=utf-8");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let resp = builder
        .body(Full::new(Bytes::from(body)))
        .expect("HTML response builder should not fail");
    Ok(resp)
}

/// Return a 302 Found redirect to the given path. Used after a successful
/// POST/PUT/DELETE to send the user back to the index/list page.
///
/// Equivalent to `crate::redirect_response`; this is the routes-local alias
/// that handlers in the resource sub-modules reach for.
pub fn redirect(location: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::FOUND)
        .header(http::header::LOCATION, location)
        .body(Full::new(Bytes::new()))
        .expect("302 Found response builder should not fail")
}

/// The 400 page: the operator gets a sentence and a link back to the
/// list they came from.
///
/// The wording comes from the catalog, so the page speaks the
/// operator's language. The arrow before the link is decoration and
/// stays as it is.
pub fn bad_request_page(
    lang: Lang,
    message: &str,
    back_href: &str,
    back_label: &str,
) -> Response<Full<Bytes>> {
    let body = format!(
        r#"<div class="p-6 max-w-md mx-auto"><div class="bg-red-50 border border-red-200 rounded-lg p-4"><h2 class="text-red-800 font-semibold mb-1">{}</h2><p class="text-red-700 text-sm">{}</p><a href="{}" class="text-sm text-red-700 underline mt-2 inline-block">← {}</a></div></div>"#,
        lang.t("common.bad_request"),
        message,
        back_href,
        back_label,
    );
    let mut resp = Response::new(Full::new(Bytes::from(body)));
    *resp.status_mut() = StatusCode::BAD_REQUEST;
    resp
}

/// Pull a required form-field value out of a form-encoded body.
///
/// Returns `Some(value)` when the key is present and non-empty. Returns
/// `None` when the key is missing or has an empty value. Handlers can use
/// this to short-circuit to a 400 with a clear error message.
pub fn require_param(body: &[u8], key: &str) -> Option<String> {
    form_param(body, key, /* plus_as_space */ false)
}

/// A form field's value, with the three cases a caller has to tell
/// apart.
///
/// `Absent` and `Value("")` look alike to [`require_param`], but a
/// handler that writes a credential has to tell them apart: an absent
/// field means "keep what is stored", an empty one may mean "clear it".
/// `Undecodable` is the third case — the field is there but its value
/// is not valid percent-encoding, so there is no value to read at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormField {
    /// The body does not carry the field.
    Absent,
    /// The field is there, but its value does not decode.
    Undecodable,
    /// The field's value. May be the empty string.
    Value(String),
}

/// Read a form field, keeping the three cases of [`FormField`] apart.
///
/// A body may carry the same key more than once — a malformed form,
/// or a client that appends an empty duplicate. The **first
/// occurrence that carries a value** decides, exactly as
/// [`require_param`] has always done; an occurrence that carries
/// nothing is remembered only as "the field was there and empty".
///
/// `plus_as_space` selects the `application/x-www-form-urlencoded`
/// rule for `+` (see [`require_form_param`] for why only some fields
/// want it).
pub fn form_field(body: &[u8], key: &str, plus_as_space: bool) -> FormField {
    let Ok(body_str) = std::str::from_utf8(body) else {
        return FormField::Absent;
    };
    let mut seen_empty = false;
    for pair in body_str.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k != key {
            continue;
        }
        let raw = if plus_as_space {
            v.replace('+', " ")
        } else {
            v.to_string()
        };
        return match urlencoding::decode(&raw) {
            Ok(decoded) => {
                let decoded = decoded.into_owned();
                if decoded.is_empty() {
                    // An empty occurrence does not end the scan: the
                    // body may carry a value further along.
                    seen_empty = true;
                    continue;
                }
                FormField::Value(decoded)
            }
            Err(_) => FormField::Undecodable,
        };
    }
    if seen_empty {
        FormField::Value(String::new())
    } else {
        FormField::Absent
    }
}

/// Shared body of [`require_param`] and [`require_form_param`].
///
/// `plus_as_space` selects the `application/x-www-form-urlencoded`
/// rule for `+` (see [`require_form_param`] for why only some
/// fields want it).
fn form_param(body: &[u8], key: &str, plus_as_space: bool) -> Option<String> {
    match form_field(body, key, plus_as_space) {
        FormField::Value(value) if !value.is_empty() => Some(value),
        _ => None,
    }
}

/// Pull a form-field value out of a form-encoded body, decoding
/// `+` as a space.
///
/// `application/x-www-form-urlencoded` encodes a space as `+` (see
/// RFC 3986 §"application/x-www-form-urlencoded"). The shared
/// [`require_param`] keeps `+` literal because other fields carry
/// values where `+` is meaningful (base64, JSON); the first-level
/// header keys use this variant because a header name can never
/// contain a space — `bad header` has to be rejected, not silently
/// accepted as the (perfectly valid!) token `bad+header`.
pub fn require_form_param(body: &[u8], key: &str) -> Option<String> {
    form_param(body, key, /* plus_as_space */ true)
}

/// Read a boolean form field.
///
/// An HTML checkbox only submits when it is checked, so the settings
/// form pairs every checkbox with a hidden `false` field carrying the
/// same name. The value is therefore true when **any** occurrence of
/// the key carries a truthy value, and false when the key is present
/// but carries no truthy value. A key that is absent entirely falls
/// back to `default` — that keeps an API POST that does not mention
/// the field on the documented default instead of silently flipping
/// it.
pub fn param_bool(body: &[u8], key: &str, default: bool) -> bool {
    let Ok(body_str) = std::str::from_utf8(body) else {
        return default;
    };
    let mut present = false;
    let mut truthy = false;
    for pair in body_str.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            present = true;
            let decoded = urlencoding::decode(v).unwrap_or_default();
            let normalized = decoded.trim().to_ascii_lowercase();
            if matches!(normalized.as_str(), "1" | "true" | "on" | "yes") {
                truthy = true;
            }
        }
    }
    if present { truthy } else { default }
}

/// Whether a form field is present at all, regardless of its value.
///
/// [`param_bool`] falls back to a default for an absent key; this
/// tells the caller whether the key was there at all, so a handler
/// can keep the stored value instead of writing the default over it.
pub fn form_has_param(body: &[u8], key: &str) -> bool {
    let Ok(body_str) = std::str::from_utf8(body) else {
        return false;
    };
    body_str
        .split('&')
        .any(|pair| pair.split_once('=').map(|(k, _)| k == key).unwrap_or(false))
}

/// Render a small "flash error" page used to bounce back to the form with
/// an error message. Kept as HTML for symmetry with the rest of the admin
/// UI, but the body is plain enough that it can be lifted into a
/// `_error_alert.html` component later if desired.
///
/// Returns a 200 OK response so the browser doesn't break the user's
/// back button.
pub fn flash_error(message: &str) -> http::Result<Response<Full<Bytes>>> {
    let body = format!(
        r#"<div class="p-6 max-w-md mx-auto"><div class="bg-red-50 border border-red-200 rounded-lg p-4"><h2 class="text-red-800 font-semibold mb-1">Error</h2><p class="text-red-700 text-sm">{}</p><a href="javascript:history.back()" class="text-sm text-red-700 underline mt-2 inline-block">← Back</a></div></div>"#,
        html_escape(message)
    );
    ok_html(body)
}

/// Minimal HTML attribute / text escape. Only escapes the four characters
/// that can break out of a `<div>` text node. For attributes we apply
/// quote-escape as well, but `flash_error` is text-only.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests;
