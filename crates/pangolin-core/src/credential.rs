//! The rules the dashboard channel's credentials have to satisfy.
//!
//! Two of them, and both are shared: the admin UI checks them when
//! the operator saves the settings, and the outbound client checks
//! them again before it dials — the database can be edited by hand,
//! and a channel that dials an address it must not is worse than no
//! channel at all.

/// Whether a token may be sent in an `Authorization` header.
///
/// The header value must be **visible ASCII**: no space (it would end
/// the credential), no control character and nothing outside ASCII.
/// A token that fails this check cannot go on the wire — the channel
/// would die on the first request — so it is refused when it is
/// saved.
pub fn is_valid_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| (0x21..=0x7E).contains(&b))
}

/// Whether the address puts the channel on the wire in clear text.
///
/// A loopback address is not a risk: nothing else can be on the link.
/// Every **other** plain-HTTP address is — the node key, the access
/// token and the command stream all travel in clear text there, so a
/// third party on the path can read them and act as the dashboard.
///
/// The address itself is the operator's to fill in (issue #366); this
/// is what the settings page warns them about.
pub fn is_plaintext_remote(dash_api: &str) -> bool {
    let Ok(url) = url::Url::parse(dash_api) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    !is_loopback(host)
}

/// Whether a host names the loopback interface.
fn is_loopback(host: &str) -> bool {
    // `Url::host_str` keeps the brackets of an IPv6 literal.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost" || host == "127.0.0.1" || host == "::1"
}

/// Why a dash API address was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashApiError {
    /// The value is not a URL at all.
    NotAUrl,
    /// The URL carries no host.
    NoHost,
    /// The scheme is neither `http` nor `https`.
    UnsupportedScheme,
}

/// Check a dash API address.
///
/// The address must be an absolute URL with a scheme and a host, and
/// the scheme must be `http` or `https`.
///
/// The protocol does not decide whether the address is **secure**:
/// the address is the operator's to fill in, and a self-hosted
/// deployment — or a test environment — often has no certificate at
/// all. The cost of a plain-HTTP address is written down in
/// `docs/apis/dash.md`: the node key and the access token travel in
/// clear text on such a link.
///
/// The error is a **reason**, not a message: the settings page turns
/// it into the operator's language.
pub fn validate_dash_api(value: &str) -> Result<(), DashApiError> {
    let Ok(url) = url::Url::parse(value) else {
        return Err(DashApiError::NotAUrl);
    };
    if url.host_str().is_none() {
        return Err(DashApiError::NoHost);
    }
    match url.scheme() {
        "http" | "https" => Ok(()),
        _ => Err(DashApiError::UnsupportedScheme),
    }
}

#[cfg(test)]
mod tests;
