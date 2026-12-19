//! Test-only helpers for the process runtime.
//!
//! The module is `pub(crate)` so a test in another module can reach the
//! helper; it only exists in the test build.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use super::{DRAINING, Service, ServiceContext, build_tunnel_runtime, spawn_service_on};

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

/// The tunnel's services run on a runtime of their own — not on the
/// host runtime (issue #347).
///
/// The tunnel's traffic is what a request waits for, and it used to
/// share the host runtime's **two** worker threads with the admin UI,
/// the ACME service and the dashboard channel. The test pins the
/// structural fact: the service runs on a runtime whose id is not the
/// host runtime's, and on a thread of the tunnel runtime's own pool.
///
/// The handle the service is spawned with is awaited **on the host
/// runtime** — that is the cross-runtime await the drain relies on.
///
/// The test is not an `async` one on purpose: a runtime cannot be
/// dropped inside an asynchronous context, and the tunnel runtime has
/// to go away when the test ends.
#[test]
fn the_tunnel_services_run_on_their_own_runtime() {
    // The host runtime — the one the rest of the gateway's services
    // run on.
    let host = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the host runtime");
    let host_id = host.handle().id();

    // The tunnel runtime — a runtime of its own.
    let tunnel = build_tunnel_runtime(2);

    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("test.db");
    let app = Arc::new(
        pangolin_core::App::new(
            db_path.to_str().expect("utf8"),
            pangolin_core::config::Config::default(),
            pangolin_core::CertManager::default(),
        )
        .expect("App::new"),
    );

    let seen = Arc::new(Mutex::new(None));
    let handle = spawn_service_on(
        tunnel.handle(),
        Box::new(RuntimeReporter { seen: seen.clone() }),
        ServiceContext::new(app, tokio_util::sync::CancellationToken::new()),
    );

    // The join handle is awaited across the runtime boundary: the
    // task lives on the tunnel runtime, the wait happens on the host.
    host.block_on(async {
        handle
            .await
            .expect("the service finished")
            .expect("the service did not fail");
    });

    let reported = seen.lock().expect("the slot").clone();
    let (tunnel_id, thread) = reported.expect("the service reported");
    assert_ne!(
        tunnel_id, host_id,
        "the tunnel service must not run on the host runtime"
    );
    assert_eq!(
        thread.as_deref(),
        Some("pangolin-tunnel"),
        "the tunnel service must run on a thread of the tunnel runtime's pool"
    );
}

/// What a reporter saw: the runtime and the thread it ran on.
type Report = (tokio::runtime::Id, Option<String>);

/// A service that reports the runtime and the thread it ran on.
struct RuntimeReporter {
    seen: Arc<Mutex<Option<Report>>>,
}

#[async_trait::async_trait]
impl Service for RuntimeReporter {
    fn name(&self) -> &'static str {
        "runtime-reporter"
    }

    async fn run(&self, _ctx: ServiceContext) -> anyhow::Result<()> {
        *self.seen.lock().expect("the slot") = Some((
            tokio::runtime::Handle::current().id(),
            std::thread::current().name().map(str::to_string),
        ));
        Ok(())
    }
}
