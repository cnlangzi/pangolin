//! Pangolin tunnel node (tun) library.
//!
//! Re-exports the public API: `TunConfig`, the `config` module
//! (loaded from `tun.yml`), the `instance_lock` module (the
//! per-name single-instance lock, issue #290) and the transport
//! selector the configuration uses.
//!
//! The tunnel's wire protocol and the client itself live in the
//! published `pangolin-tun` crate (issue #159); this crate is the
//! configuration and the binary that ships it.

pub mod config;
pub mod instance_lock;

pub use config::TunConfig;
pub use pangolin_tun::TransportSelector;
