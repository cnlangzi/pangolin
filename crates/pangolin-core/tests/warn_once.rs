//! The warning registry does not allocate on the repeat path
//! (issue #327).
//!
//! The registry sits on the **flooding** path: a site whose
//! allowlist is empty produces a warning on every request that
//! reaches it. The point of the registry is that only the **first**
//! request allocates — the rest are answered from the map.
//!
//! The test lives in its own integration-test binary because it
//! installs a counting global allocator: the allocator is process
//! wide, and a binary of its own keeps it away from every other
//! test.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use pangolin_core::warnings::WarnOnce;

/// Counts the allocations of the measured section.
///
/// The counter is **thread local** and off by default, so the rest of
/// the binary — and every other thread — is unaffected.
struct CountingAllocator;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn count_one() {
    let _ = COUNTING.try_with(|counting| {
        if counting.get() {
            ALLOCATIONS.with(|allocs| allocs.set(allocs.get() + 1));
        }
    });
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_one();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_one();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_one();
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// The allocations of `f`, and nothing else.
fn allocations_of(f: impl FnOnce()) -> usize {
    ALLOCATIONS.with(|allocs| allocs.set(0));
    COUNTING.with(|counting| counting.set(true));
    f();
    COUNTING.with(|counting| counting.set(false));
    ALLOCATIONS.with(|allocs| allocs.get())
}

/// The second and the following asks allocate nothing.
///
/// The registry answers a repeat from the map: the key is borrowed
/// (`String: Borrow<str>`) and the reason is looked up in the set
/// without being copied, so only the **first** sighting of a pair
/// allocates.
#[test]
fn the_repeat_path_does_not_allocate() {
    let w = WarnOnce::new();

    // The first sighting pays for the entry.
    assert!(w.should_warn("site-a", "origin-guard/empty-allowlist"));

    let allocations = allocations_of(|| {
        for _ in 0..64 {
            assert!(!w.should_warn("site-a", "origin-guard/empty-allowlist"));
        }
    });
    assert_eq!(
        allocations, 0,
        "a suppressed warning must not touch the allocator"
    );
}

/// A **new** pair allocates — the entry has to be created.
#[test]
fn a_new_pair_allocates() {
    let w = WarnOnce::new();
    let allocations = allocations_of(|| {
        assert!(w.should_warn("site-a", "origin-guard/empty-allowlist"));
    });
    assert!(
        allocations > 0,
        "the first sighting of a pair has to store it"
    );
}
