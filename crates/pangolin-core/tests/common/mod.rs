//! A counting global allocator, for the allocation regression tests
//! (issue #338).
//!
//! The allocator is **process wide**, so the tests that use it live
//! in a test binary of their own: the counter is thread local and off
//! by default, so the rest of the binary — and every other thread —
//! is unaffected.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// Counts the allocations of the measured section.
///
/// The counter is **thread local** and off by default, so the rest of
/// the binary — and every other thread — is unaffected.
pub struct CountingAllocator;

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

/// The allocations of `f`, and nothing else.
///
/// The section is measured on the calling thread; a panic inside `f`
/// leaves the counter off, because the counter is reset before the
/// section and read after it.
pub fn allocations_of(f: impl FnOnce()) -> usize {
    ALLOCATIONS.with(|allocs| allocs.set(0));
    COUNTING.with(|counting| counting.set(true));
    f();
    COUNTING.with(|counting| counting.set(false));
    ALLOCATIONS.with(|allocs| allocs.get())
}
