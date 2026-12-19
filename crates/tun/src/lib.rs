//! Pangolin tunnel node (tun) library.
//!
//! Re-exports the public API: `TunConfig`, the `config` module
//! (loaded from `tun.yml`), the `instance_lock` module (the
//! per-node single-instance lock, issue #290) and the transport
//! selector the configuration uses.
//!
//! The tunnel's wire protocol and the client itself live in the
//! published `pangolin-tun` crate (issue #159); this crate is the
//! configuration, the single-instance lock the binary takes at
//! startup, and the binary that ships them.

pub mod config;
pub mod instance_lock;

#[cfg(test)]
mod test_env;

pub use config::{GatewayEntry, TunConfig};
pub use pangolin_tun::TransportSelector;
