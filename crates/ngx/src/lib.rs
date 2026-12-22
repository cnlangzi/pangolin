//! ngx library — exposes ACME types for integration testing.

#![allow(dead_code)]

pub mod acme;
pub mod backend_resolver;
pub mod badbots_feed;
pub mod cache;
pub mod cert_cache;
pub mod cert_provider;
pub mod dashboard_cert;
pub mod dashboard_client;
pub mod dns;
pub mod http3;
pub mod http_client;
pub mod provider_ip;
pub mod proxy;
pub mod reuseport;
pub mod runtime;
pub mod serve;
pub mod sse;
pub mod sse_client;
pub mod tls;
pub mod tunnel;

// Re-export shared types so they are accessible as `crate::App` etc.
pub use pangolin_core::{App, CertManager, TunnelMessage};

// Re-export the external admin UI crate as `crate::admin` for serve.rs.
pub use ::admin;
