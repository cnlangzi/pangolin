//! The freshness of a cached response.
//!
//! Two things decide it (issue #259): what the **origin** asked for
//! and what the operator's `cache.ttl` allows.
//!
//! * `Cache-Control: no-store` or `private` — the response is not
//!   cacheable at all.
//! * `Cache-Control: no-cache` — the response *is* stored, but it is
//!   stale from the moment it lands: the next read revalidates it
//!   against the origin.
//! * `s-maxage` / `max-age` — the origin's freshness, capped by
//!   `cache.ttl`.
//! * no directive at all — `cache.ttl`.
//!
//! `stale-while-revalidate` and `stale-if-error` are the origin's
//! tolerance windows and are carried into the metadata as they are:
//! they say how long the origin is willing to be wrong, which is not
//! the gateway's call to shorten.

use std::time::{Duration, SystemTime};

use pingora::cache::cache_control::CacheControl;

/// The freshness a stored response gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Freshness {
    /// When the response stops being fresh.
    pub fresh_until: SystemTime,
    /// How long the response may be served stale while it is
    /// revalidated in the background.
    pub stale_while_revalidate_sec: u32,
    /// How long the response may be served stale when the origin
    /// fails.
    pub stale_if_error_sec: u32,
}

/// The freshness a response gets, given the origin's directives and
/// the gateway's default TTL.
///
/// `ttl` is the cap: an origin may not make a response live longer
/// than the operator allows.
pub fn resolve(now: SystemTime, cache_control: Option<&CacheControl>, ttl: Duration) -> Freshness {
    let stale_while_revalidate_sec = cache_control
        .and_then(|cc| cc.stale_while_revalidate().ok().flatten())
        .unwrap_or(0);
    let stale_if_error_sec = cache_control
        .and_then(|cc| cc.stale_if_error().ok().flatten())
        .unwrap_or(0);

    let fresh_until = match cache_control {
        // `no-cache` means "store it, but always ask again". The
        // entry is already stale when it lands: the freshness is
        // anchored one second in the past, so the next read finds it
        // stale and revalidates it.
        Some(cc) if cc.no_cache() => now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
        // The origin's own freshness, capped by the operator's TTL.
        Some(cc) => match cc
            .s_maxage()
            .ok()
            .flatten()
            .or_else(|| cc.max_age().ok().flatten())
        {
            Some(seconds) => now + Duration::from_secs((seconds as u64).min(ttl.as_secs())),
            None => now + ttl,
        },
        None => now + ttl,
    };

    Freshness {
        fresh_until,
        stale_while_revalidate_sec,
        stale_if_error_sec,
    }
}

#[cfg(test)]
mod tests;
