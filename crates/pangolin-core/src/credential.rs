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
