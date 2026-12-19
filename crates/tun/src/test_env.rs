//! The process environment, exclusive to one test at a time.
//!
//! A tun's configuration is the YAML file **and** the `TUN_*`
//! variables of the process: the loader merges them (see
//! [`crate::config::TunConfig::from_str`]). The environment is
//! process-wide state, and the tests of this crate run in parallel
//! threads — so a test that reads the environment while another one
//! clears it reads an environment nobody set up, and the
//! configuration comes out wrong.
//!
//! That is not a theoretical hazard: the CI run of issue #338 failed
//! with `name office should be valid`, because a `figment::Jail` in
//! another thread had wiped the environment while the name was being
//! validated. The same race can hand a test a lock file another
//! thread is holding (the instance-lock tests), because the lock
//! lives in a temporary directory and the environment decides where
//! those directories are created.
//!
//! Every test that reads or writes the environment goes through
//! [`with_clean_env`]: it takes the lock, hands the test an
//! environment with no `TUN_*` variable in it, and puts the process's
//! own environment back when it is done.

// `figment::Jail` returns `Result<(), figment::Error>` from its
// closure; the Err variant is large, but it's test-only code so we
// silence the lint.
#![allow(clippy::result_large_err)]

use std::sync::Mutex;

/// The lock that makes the environment exclusive.
static ENV: Mutex<()> = Mutex::new(());

/// Run `f` with a **known** environment: no `TUN_*` variable in it,
/// and the process's own environment back when `f` is done.
///
/// The lock is held for the whole of `f`, so two tests never read or
/// write the environment at the same time — and the environment a
/// test sees is the one it set up.
pub(crate) fn with_clean_env(f: impl FnOnce(&mut figment::Jail) -> Result<(), figment::Error>) {
    let _guard = ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    figment::Jail::expect_with(|jail| {
        jail.clear_env();
        f(jail)
    })
}
