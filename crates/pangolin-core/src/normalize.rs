//! Host normalization at the request entry point.

use std::borrow::Cow;

/// Strip the port (if any) and lowercase the host.
///
/// Examples:
///   `Foo.Example.COM:8443` → `foo.example.com`
///   `foo.example.com`      → `foo.example.com`
///   `foo.example.com:443`  → `foo.example.com`
///
/// The result **borrows** the input whenever the host is already a
/// lower-case ASCII name — the case on every request that reaches the
/// routing table, where an owned copy was pure overhead (issue #338).
///
/// A host that carries an upper-case letter or a non-ASCII character
/// takes the Unicode-aware `to_lowercase` path, so the result is
/// byte-for-byte what the owned version returned for every input.
pub fn normalize_host(host: &str) -> Cow<'_, str> {
    // splitn with limit 2 handles "host:port" without allocating.
    let without_port = host.split(':').next().unwrap_or(host);
    if without_port.is_ascii() && !without_port.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Borrowed(without_port)
    } else {
        Cow::Owned(without_port.to_lowercase())
    }
}

#[cfg(test)]
mod tests;
