use super::*;

/// A pair is warned once — the second ask is answered "no".
#[test]
fn a_pair_is_warned_once() {
    let w = WarnOnce::new();
    assert!(w.should_warn("site-a", "origin-guard/empty-allowlist"));
    assert!(!w.should_warn("site-a", "origin-guard/empty-allowlist"));
    assert!(!w.should_warn("site-a", "origin-guard/empty-allowlist"));
}

/// The same key with a **different** reason is a different warning:
/// a site can be wrong in more than one way.
#[test]
fn another_reason_of_the_same_key_is_warned() {
    let w = WarnOnce::new();
    assert!(w.should_warn("site-a", "sse-on-file-backend"));
    assert!(w.should_warn("site-a", "ws-upgrade-on-file-backend"));
    assert!(!w.should_warn("site-a", "sse-on-file-backend"));
}

/// The same reason under a **different** key is a different warning:
/// two sites are two configurations, and each of them is named once.
#[test]
fn another_key_with_the_same_reason_is_warned() {
    let w = WarnOnce::new();
    assert!(w.should_warn("site-a", "origin-guard/empty-allowlist"));
    assert!(w.should_warn("site-b", "origin-guard/empty-allowlist"));
    assert!(!w.should_warn("site-a", "origin-guard/empty-allowlist"));
}

/// A new routing revision re-arms the warnings: the configuration
/// they describe may have changed, and a warning the operator has
/// already seen would not be written again.
#[test]
fn a_new_revision_re_arms_the_warnings() {
    let w = WarnOnce::new();
    assert!(w.should_warn("site-a", "origin-guard/empty-allowlist"));
    w.clear();
    assert!(w.should_warn("site-a", "origin-guard/empty-allowlist"));
}

/// Another **target** of the same reason is a different warning: one
/// tunnel can reach several backends, and a backend that refuses the
/// connection is named per target.
#[test]
fn another_target_of_the_same_reason_is_warned() {
    let w = WarnOnce::new();
    assert!(w.should_warn_for("office", "backend-refused", "10.0.0.7:8080"));
    assert!(w.should_warn_for("office", "backend-refused", "10.0.0.8:8080"));
    assert!(!w.should_warn_for("office", "backend-refused", "10.0.0.7:8080"));
}

/// Another **reason** of the same key and target is a different
/// warning: a stream can break and a backend can refuse.
#[test]
fn another_reason_of_the_same_key_and_target_is_warned() {
    let w = WarnOnce::new();
    assert!(w.should_warn_for("office", "backend-refused", "10.0.0.7:8080"));
    assert!(w.should_warn_for("office", "stream-failed", "10.0.0.7:8080"));
    assert!(!w.should_warn_for("office", "backend-refused", "10.0.0.7:8080"));
}
