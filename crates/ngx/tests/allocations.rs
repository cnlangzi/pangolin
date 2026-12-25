//! The upstream rewrite does not copy what it can borrow (issue
//! #338), and it does not scale with the number of headers (issue
//! #253).
//!
//! The tests live in an integration-test binary of their own because
//! they install a counting global allocator: the allocator is process
//! wide, and a binary of its own keeps it away from every other test.
//!
//! One binary per package carries one global allocator: the header
//! rewrite tests had a binary of their own, and they are merged in
//! here.  The counter is thread local and off by default, so the
//! tests of one file cannot pollute the counts of another.

mod common;

use common::CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

use pangolin_core::types::HostMode;
use pangolin_core::{HeaderPolicy, ProxyCtx, Scheme};
use pingora::http::RequestHeader;

use ngx::proxy::rewrite_upstream_headers;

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

/// A request header with `count` filler headers on top of the ones
/// every request carries.
fn header_with(count: usize) -> RequestHeader {
    let mut header = RequestHeader::build("GET", b"/", None).unwrap();
    header.insert_header("Host", "public.example.com").unwrap();
    header.insert_header("Cookie", "session=abc").unwrap();
    for i in 0..count {
        header
            .insert_header(format!("X-Filler-{i}"), "value")
            .unwrap();
    }
    header
}

/// The rewrite does not allocate per header.
///
/// A request with eight headers and a request with five hundred are
/// rewritten with the same number of allocations: the rewrite touches
/// the `Host` header and the `X-Forwarded-*` family, and nothing
/// else. The rewrite used to copy every header into an owned vector
/// first, so the allocations grew with the header count (issue #253).
#[test]
fn the_rewrite_does_not_allocate_per_header() {
    let ctx = policy_ctx();

    let mut few = header_with(8);
    let few_allocations = common::allocations_of(|| {
        rewrite_upstream_headers(&mut few, &ctx, Some("backend.internal:8080"));
    });

    let mut many = header_with(500);
    let many_allocations = common::allocations_of(|| {
        rewrite_upstream_headers(&mut many, &ctx, Some("backend.internal:8080"));
    });

    assert!(
        many_allocations <= few_allocations + 8,
        "500 headers took {many_allocations} allocations, 8 headers took \
         {few_allocations} — the rewrite still scales with the header count"
    );
}

/// The rewrite still does its job on a request with many headers.
#[test]
fn the_rewrite_applies_the_policy_on_a_request_with_many_headers() {
    let mut header = header_with(500);
    rewrite_upstream_headers(&mut header, &policy_ctx(), Some("backend.internal:8080"));

    assert_eq!(
        header.headers.get("host").unwrap(),
        "backend.internal:8080",
        "the Host header is the backend's authority"
    );
    assert_eq!(
        header.headers.get("x-forwarded-for").unwrap(),
        "203.0.113.9",
        "the hop path is the peer address"
    );
    assert_eq!(
        header.headers.get("cookie").unwrap(),
        "session=abc",
        "the client's own header is untouched"
    );
    assert_eq!(
        header.headers.get_all("x-filler-499").iter().count(),
        1,
        "every filler header survives"
    );
}
