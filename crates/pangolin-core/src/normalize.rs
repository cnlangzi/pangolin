//! Host normalization at the request entry point.

/// Strip the port (if any) and lowercase the host.
///
/// Examples:
///   `Foo.Example.COM:8443` → `foo.example.com`
///   `foo.example.com`      → `foo.example.com`
///   `foo.example.com:443`  → `foo.example.com`
pub fn normalize_host(host: &str) -> String {
    // splitn with limit 2 handles "host:port" without allocating.
    let without_port = host.split(':').next().unwrap_or(host);
    without_port.to_lowercase()
}

#[cfg(test)]
mod tests;
