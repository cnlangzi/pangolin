//! `parse_backend` + tun_name / domain validation.
//!
//! backend format: `[tun_name:]url`
//!   - `office:http://x:y:z` → tun_name='office', url='http://x:y:z'
//!   - `http://127.0.0.1:8080` → no prefix, direct
//!   - `file:///var/www/static` → no prefix, direct (static file)
//!
//! **Cut the FIRST colon, not the last.** This is the only sensible rule
//! because the URL after the prefix may itself contain `:` (port numbers,
//! `://` scheme, `mailto:`, etc.).

use std::fmt;

/// Maximum length of a tun_name (per README constraint).
pub const TUN_NAME_MAX: usize = 32;

/// Returns true if `s` matches `^[a-z0-9_-]+$` and is 1..=TUN_NAME_MAX long.
/// This is the syntactic check only — caller separately enforces "not all
/// digits" (see `is_valid_tun_name`).
pub fn matches_tun_name_charset(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= TUN_NAME_MAX
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Returns true if `s` is all ASCII digits (and non-empty).
fn is_all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// tun_name is valid iff:
///   - matches `^[a-z0-9_-]+$`
///   - 1..=32 chars
///   - **not all digits** (legacy tunid artefact; the new contract is text)
pub fn is_valid_tun_name(s: &str) -> bool {
    matches_tun_name_charset(s) && !is_all_digits(s)
}

/// Domain validity:
///   - `*.example.com` ✓ (single-layer wildcard)
///   - `app.example.com` ✓ (exact)
///   - `*.*.example.com` ✗ (multi-layer)
///   - `app.*.com` ✗ (`*` not at start)
///   - empty string ✗
pub fn is_valid_domain(domain: &str) -> bool {
    if domain.is_empty() {
        return false;
    }
    if let Some(rest) = domain.strip_prefix("*.") {
        // Wildcard: must have non-empty suffix and no other `*` in suffix.
        !rest.is_empty() && !rest.contains('*')
    } else {
        // Plain domain: no `*` at all.
        !domain.contains('*')
    }
}

/// Supported URL schemes for backend URLs. `parse_backend` rejects others
/// at startup (fail-fast).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendScheme {
    Http,
    Https,
    File,
}

impl fmt::Display for BackendScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            BackendScheme::Http => "http",
            BackendScheme::Https => "https",
            BackendScheme::File => "file",
        })
    }
}

/// Extract scheme from a URL. Returns None if scheme is unsupported.
pub fn detect_scheme(url: &str) -> Option<BackendScheme> {
    if let Some(rest) = url.strip_prefix("https://") {
        // Verify it's actually a https:// URL (not https:/foo)
        if rest.starts_with('/') {
            return None;
        }
        Some(BackendScheme::Https)
    } else if let Some(rest) = url.strip_prefix("http://") {
        if rest.starts_with('/') {
            return None;
        }
        Some(BackendScheme::Http)
    } else if url.starts_with("file:///") {
        Some(BackendScheme::File)
    } else {
        None
    }
}

/// Extract local filesystem path from a `file:///` URL.
/// e.g. `file:///var/www/static` → `/var/www/static`
pub fn file_url_to_path(url: &str) -> Option<&str> {
    url.strip_prefix("file://")
}

/// Parse a backend string. Returns `(tun_name, url)` where `tun_name == ""`
/// means "direct path".
///
/// Rules (per README):
///   1. Find FIRST `:` (cut here, not last).
///   2. If no `:` → empty tun_name, whole string is url (direct).
///   3. If `:` exists:
///      - candidate (left half) must be a valid tun_name (charset + non-digit)
///      - right half must be a supported scheme (http/https/file)
///   4. Otherwise: error.
///
/// Examples (these are the ones in the README):
///   `http://127.0.0.1:8080`              → ("", "http://127.0.0.1:8080")
///   `office:http://192.168.1.x`         → ("office", "http://192.168.1.x")
///   `home:https://10.0.0.5:443`         → ("home", "https://10.0.0.5:443")
///   `office:file:///home/user/docs`      → ("office", "file:///home/user/docs")
///   `office:mailto:foo@bar.com`          → Err (mailto is unsupported scheme)
pub fn parse_backend(s: &str) -> Result<(String, String), ParseError> {
    if s.is_empty() {
        return Err(ParseError::Empty);
    }
    // If the string itself starts with a known URL scheme (http://, https://,
    // file:///), there is no tun_name prefix — the whole thing is a direct URL.
    // This avoids the trap of splitting on the first `:` (which would split
    // inside the scheme itself: `http://x` → candidate="http", url="//x").
    if detect_scheme(s).is_some() {
        return Ok((String::new(), s.to_string()));
    }
    match s.find(':') {
        None => {
            // No `:` at all. Treat as direct URL; require supported scheme.
            detect_scheme(s).ok_or(ParseError::UnsupportedScheme(s.to_string()))?;
            Ok((String::new(), s.to_string()))
        }
        Some(idx) => {
            let candidate = &s[..idx];
            let url = &s[idx + 1..];
            if !is_valid_tun_name(candidate) {
                return Err(ParseError::InvalidTunName(candidate.to_string()));
            }
            detect_scheme(url).ok_or(ParseError::UnsupportedScheme(url.to_string()))?;
            Ok((candidate.to_string(), url.to_string()))
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("backend is empty")]
    Empty,
    #[error("invalid tun_name in backend: {0:?}")]
    InvalidTunName(String),
    #[error("unsupported URL scheme: {0:?}")]
    UnsupportedScheme(String),
}

#[cfg(test)]
mod tests;
