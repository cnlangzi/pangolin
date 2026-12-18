//! The warnings this process has already written.
//!
//! ## Why a registry and not a rate limit
//!
//! The request path warns about **static configuration errors**: a
//! site whose allowlist is empty, a `file://` backend behind a
//! tunnel, a tunnel whose backend refuses the connection. One such
//! error is worth a line — a thousand are a flood that costs a
//! `write(2)` and a global lock on every request and buries the
//! other lines.
//!
//! The repository knows three other cadences for the request path's
//! warnings, and this module implements the fourth:
//!
//!   - **"the first, then every Nth"** — the rate limiter's
//!     rejection log and the origin guard's rejection log. The count
//!     grows with the traffic, so the operator keeps seeing a
//!     problem that is still happening.
//!   - **"the first at `error`, the following at `warn`"** — a failed
//!     provider-range refresh.
//!   - **"debug level"** — the per-request trace of a tun request,
//!     which the tun log and the access log carry.
//!   - **"once per routing revision"** — what this module
//!     implements. The warning names a *configuration* error, and a
//!     configuration error is fixed by changing the configuration.
//!     The warning therefore re-arms when the new revision is
//!     published, and stays quiet until then.
//!
//! The last cadence is the right one for a static error: "the first,
//! then every 1000th" still writes a line every ten seconds on a
//! 100 rps site — 8.6k lines a day for a condition one line already
//! described. The cadences and their criteria are described in
//! `docs/design/provider.md`.

use std::collections::{HashMap, HashSet};

/// The warnings this process has already written.
///
/// One entry per (key, reason): the key names **what** the warning
/// is about (a site, a tunnel), the reason says **which** condition
/// produced it. A pair is warned once; the registry is cleared when a
/// new routing revision is published, so the warnings re-arm exactly
/// when the configuration they describe changed.
#[derive(Debug, Default)]
pub struct WarnOnce {
    entries: parking_lot::Mutex<HashMap<String, HashSet<String>>>,
}

impl WarnOnce {
    /// A registry that has warned about nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the warning for (`key`, `reason`) still has to be
    /// written: `true` the first time the pair is seen, `false`
    /// after.
    ///
    /// The caller confirms the condition **before** asking, so the
    /// lock is not on the path of a request that is fine — only on
    /// the path of a request that is already producing a warning.
    ///
    /// The repeat path allocates nothing: the outer lookup borrows
    /// the key (`String: Borrow<str>`) and the inner one borrows the
    /// reason (`String: Borrow<str>`), so only the **first** sighting
    /// of a pair allocates. See `the_repeat_path_does_not_allocate`
    /// in `crates/pangolin-core/tests/warn_once.rs`.
    pub fn should_warn(&self, key: &str, reason: &str) -> bool {
        let mut entries = self.entries.lock();
        match entries.get_mut(key) {
            Some(reasons) => {
                if reasons.contains(reason) {
                    false
                } else {
                    reasons.insert(reason.to_string());
                    true
                }
            }
            None => {
                let mut reasons = HashSet::with_capacity(1);
                reasons.insert(reason.to_string());
                entries.insert(key.to_string(), reasons);
                true
            }
        }
    }

    /// Forget every warning — a new routing revision is in force.
    pub fn clear(&self) {
        self.entries.lock().clear();
    }
}

#[cfg(test)]
mod tests;
