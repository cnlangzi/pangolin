//! Test-only helpers for the process runtime.
//!
//! The module is `pub(crate)` so a test in another module can reach the
//! helper; it only exists in the test build.

use std::sync::atomic::Ordering;

use super::DRAINING;

/// Set or clear the drain flag.
///
/// The flag is process-global, and a test that exercises the draining
/// behaviour would otherwise decide the outcome of every test that
/// runs after it: the tunnel path reads the flag to decide whether a
/// tun that goes offline may be written as "offline" (issue #285).
/// The tests that care take the same lock, so they cannot overlap.
pub(crate) fn set_draining(draining: bool) {
    DRAINING.store(draining, Ordering::Release);
}
