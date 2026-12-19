//! The id this node is known by — the machine's own name.
//!
//! The node id used to be a random value generated on the first boot
//! and stored in the `api_config` table (issue #364). It is now the
//! **hostname** of the machine the gateway runs on, read at runtime:
//!
//! * it says something an operator recognises — the name of the box
//!   in the rack, not a hex string;
//! * it needs no state — a renamed host reports its new name;
//! * it needs no write path — the node id is derived, not stored.
//!
//! The cleaning rule is the tunnel's own
//! ([`pangolin_tun::sanitize_hostname`]): only `[A-Za-z0-9._-]`
//! survives and the result is cut at 64 characters. The tun reports
//! its hostname with the very same function, so a node and its tun
//! spell a host the same way — one rule, not two.
//!
//! A host that cannot name itself — the name is empty once it is
//! cleaned — has no id. The channel still works (the dashboard knows
//! the node by its bearer token), so the fallback is a constant
//! rather than an error.

use std::sync::OnceLock;

use pangolin_tun::sanitize_hostname;

/// The id a node falls back to when its hostname is unusable.
///
/// The dashboard identifies the node by the bearer token, so the
/// fallback only has to be *stable* — two nodes on the same network
/// that both fail to name themselves would share it, which is why the
/// warning below is loud.
pub const FALLBACK_NODE_ID: &str = "unknown";

/// The warning about the unusable hostname, written once per process.
static WARNED: OnceLock<()> = OnceLock::new();

/// The id this node is known by: its hostname, cleaned.
///
/// The value is read on every call — a host that is renamed while the
/// gateway runs reports its new name, and nothing has to be written
/// to the database for that.
pub fn node_id() -> String {
    // `gethostname` cannot fail: the getter returns the name the
    // kernel holds, and a name it cannot spell as UTF-8 comes back
    // with the offending bytes replaced — the cleaning below drops
    // them anyway.
    let raw = gethostname::gethostname();
    node_id_from(&raw.to_string_lossy())
}

/// The node id of a raw hostname.
///
/// The cleaning is the tun's rule; an empty result means the host
/// has no usable name.
fn node_id_from(raw: &str) -> String {
    match sanitize_hostname(raw) {
        Some(cleaned) => cleaned,
        None => {
            warn_unusable_hostname();
            FALLBACK_NODE_ID.to_string()
        }
    }
}

/// Warn once per process that the hostname is unusable.
///
/// The node id is read on every request that asks for it, so an
/// unconditional warning would be a line per request — the flood
/// [`crate::warnings::WarnOnce`] exists to avoid.
fn warn_unusable_hostname() {
    if WARNED.set(()).is_ok() {
        log::warn!(
            "node id: the hostname is empty once it is cleaned — the node reports \
             itself as `{FALLBACK_NODE_ID}` until the host can name itself"
        );
    }
}

#[cfg(test)]
mod tests;
