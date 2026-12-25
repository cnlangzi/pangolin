//! The request path does not allocate what it does not have to
//! (issue #338), and the warning registry does not allocate on the
//! repeat path (issue #327).
//!
//! The tests live in an integration-test binary of their own because
//! they install a counting global allocator: the allocator is process
//! wide, and a binary of its own keeps it away from every other test.
//!
//! One binary per package carries one global allocator: the warning
//! registry tests had a binary of their own — and a copy of the
//! allocator with it — and they are merged in here.  The counter is
//! thread local and off by default, so the tests of one file cannot
//! pollute the counts of another.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

use pangolin_core::index::site_of_host;
use pangolin_core::normalize::normalize_host;
use pangolin_core::provider::{GuardRejectionCounter, ProviderKey};
use pangolin_core::ratelimit::{
    DEFAULT_403_PAGE_BYTES, ErrorPages, RateLimitPolicy, default_429_page_bytes,
};
use pangolin_core::types::Site;
use pangolin_core::warnings::WarnOnce;

/// A host that is already lower-case ASCII is **borrowed**: the
/// request path normalizes the host of every request, and a copy of
/// the name was an allocation per request.
#[test]
fn host_normalize_lowercase_input_does_not_allocate() {
    let allocations = common::allocations_of(|| {
        let _ = normalize_host("foo.example.com");
    });
    assert_eq!(
        allocations, 0,
        "a lower-case host must be borrowed, not copied"
    );
}

/// A host that carries an upper-case letter is copied — the result
/// differs from the input, so it has to be its own string.
#[test]
fn host_normalize_uppercase_input_allocates_once() {
    let allocations = common::allocations_of(|| {
        let _ = normalize_host("Foo.Example.COM");
    });
    assert_eq!(
        allocations, 1,
        "a host that has to be lower-cased is copied once"
    );
}

/// The wildcard walk writes its candidates into **one** buffer: a
/// host with many labels used to allocate one string per label.
#[test]
fn the_wildcard_walk_allocates_at_most_one_buffer() {
    let mut domain: HashMap<String, Arc<Site>> = HashMap::new();
    domain.insert("*.example.com".to_string(), Arc::new(site("example")));

    let allocations = common::allocations_of(|| {
        let _ = site_of_host(&domain, "a.b.c.d.example.com");
    });
    assert!(
        allocations <= 1,
        "the wildcard walk must reuse one buffer, it took {allocations} allocations"
    );
}

/// The guard's rejection counter is an array of atomics: counting a
/// rejection must not take a lock or touch a map.
#[test]
fn the_guard_counter_does_not_allocate() {
    let counter = GuardRejectionCounter::new();
    let allocations = common::allocations_of(|| {
        for _ in 0..16 {
            counter.record(ProviderKey::Cloudflare);
        }
    });
    assert_eq!(allocations, 0, "counting a rejection must not allocate");
}

/// A rejected request is served the site's own page **as it is**:
/// the page was built with the routing revision, so serving it is a
/// reference count and not a copy of up to 64 KiB.
///
/// The **first** clone of a page promotes its buffer to a shared one
/// — that is the one allocation, and it happens once for the whole
/// lifetime of the page, not once per rejection.
#[test]
fn rejected_request_reuses_prebuilt_page_bytes() {
    let policy = RateLimitPolicy {
        custom_429_body: Some("<html>too many requests</html>".to_string()),
        ..Default::default()
    };
    let pages = ErrorPages::build(&policy);
    let custom = pages.custom_429.expect("the custom page is built");
    // The promotion happens once; the rejections that follow are free.
    std::hint::black_box(custom.clone());
    let allocations = common::allocations_of(|| {
        let served = custom.clone();
        std::hint::black_box(served);
    });
    assert_eq!(
        allocations, 0,
        "the prebuilt page must be served without a copy"
    );
}

/// The built-in `403` page is a constant: it is served without an
/// allocation too.
#[test]
fn the_default_403_page_is_served_without_an_allocation() {
    let allocations = common::allocations_of(|| {
        let served = DEFAULT_403_PAGE_BYTES.clone();
        std::hint::black_box(served);
    });
    assert_eq!(
        allocations, 0,
        "the default page must be served without a copy"
    );
}

/// The built-in `429` page carries the retry delay, so it is built
/// once per rejection — and it costs exactly one allocation.
#[test]
fn the_default_429_page_costs_one_allocation() {
    let allocations = common::allocations_of(|| {
        let page = default_429_page_bytes(42);
        std::hint::black_box(page);
    });
    assert_eq!(
        allocations, 1,
        "the default page is built once per rejection"
    );
}

/// The registry sits on the **flooding** path: a site whose allowlist
/// is empty produces a warning on every request that reaches it. The
/// point of the registry is that only the **first** request allocates
/// — the rest are answered from the map.
#[test]
fn the_repeat_path_does_not_allocate() {
    let w = WarnOnce::new();

    // The first sighting pays for the entry.
    assert!(w.should_warn("site-a", "origin-guard/empty-allowlist"));

    let allocations = common::allocations_of(|| {
        for _ in 0..64 {
            assert!(!w.should_warn("site-a", "origin-guard/empty-allowlist"));
        }
    });
    assert_eq!(
        allocations, 0,
        "a suppressed warning must not touch the allocator"
    );
}

/// The same holds for a warning that names a **target** — the tunnel's
/// two warnings are of that shape, and the target is a separate
/// argument so that the caller does not have to assemble it into the
/// reason on every call.
#[test]
fn the_repeat_path_does_not_allocate_with_a_target() {
    let w = WarnOnce::new();
    let target = String::from("10.0.0.7:8080");

    // The first sighting pays for the entry.
    assert!(w.should_warn_for("office", "backend-refused", &target));

    let allocations = common::allocations_of(|| {
        for _ in 0..64 {
            assert!(!w.should_warn_for("office", "backend-refused", &target));
        }
    });
    assert_eq!(
        allocations, 0,
        "a suppressed warning must not touch the allocator"
    );
}

/// A **new** triple allocates — the entry has to be created.
#[test]
fn a_new_triple_allocates() {
    let w = WarnOnce::new();
    let allocations = common::allocations_of(|| {
        assert!(w.should_warn("site-a", "origin-guard/empty-allowlist"));
    });
    assert!(
        allocations > 0,
        "the first sighting of a pair has to store it"
    );
}

/// A site, for the lookup tests.
fn site(name: &str) -> Site {
    Site {
        name: name.to_string(),
        backend: "http://127.0.0.1:8080".to_string(),
        enabled: true,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        host_mode: pangolin_core::types::HostMode::Passthrough,
        host_custom: None,
        domain_count: 0,
    }
}
