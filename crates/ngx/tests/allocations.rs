//! The upstream rewrite does not copy what it can borrow (issue
//! #338).
//!
//! The tests live in an integration-test binary of their own because
//! they install a counting global allocator: the allocator is process
//! wide, and a binary of its own keeps it away from every other test.

mod common;

use common::CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

use pangolin_core::types::HostMode;
use pangolin_core::{HeaderPolicy, ProxyCtx, Scheme};

/// The proxy context the policy rules read.
fn policy_ctx() -> ProxyCtx<'static> {
    ProxyCtx {
        original_host: "public.example.com",
        original_scheme: Scheme::Http,
        host_mode: HostMode::Backend,
        host_custom: None,
        peer_ip: Some("203.0.113.9"),
    }
}

/// The header policy **borrows** the values it wants to write: the
/// backend's authority, the host the client sent and the peer
/// address are all values the request path already holds.
///
/// The policy used to build a `String` for each of them — four
/// allocations per request, for values that are already there.
#[test]
fn the_header_policy_borries_its_values() {
    let ctx = policy_ctx();
    let allocations = common::allocations_of(|| {
        let policy = HeaderPolicy::for_request(&ctx, Some("backend.internal:8080"), None);
        std::hint::black_box(policy);
    });
    assert_eq!(
        allocations, 0,
        "the policy must not copy the values it borrows"
    );
}

/// The request state starts **empty**, and starting empty costs
/// nothing.
///
/// The state carries an empty backend label and an empty tunnel name
/// until the routing tells it otherwise, and a client IP that is only
/// resolved later. A fresh `Arc<str>` or an owned `"unknown"` for
/// either of them was an allocation per request — for a value the
/// routed path overwrites without ever reading it.
#[test]
fn the_request_state_starts_without_allocating() {
    // The shared empty label is built **once**, by the first request
    // that needs it; the requests after it pay nothing.
    let _ = ngx::proxy::RequestState::default();
    let allocations = common::allocations_of(|| {
        let _ = ngx::proxy::RequestState::default();
    });
    assert_eq!(allocations, 0, "the empty request state must not allocate");
}

/// The `X-Forwarded-For` chain the client sent has to be **extended**,
/// so that one value is built — and only that one.
#[test]
fn the_forwarded_for_chain_costs_one_allocation() {
    let ctx = policy_ctx();
    let allocations = common::allocations_of(|| {
        let policy =
            HeaderPolicy::for_request(&ctx, Some("backend.internal:8080"), Some("198.51.100.7"));
        std::hint::black_box(policy);
    });
    assert_eq!(
        allocations, 1,
        "the extended chain is the one value the policy has to build"
    );
}
