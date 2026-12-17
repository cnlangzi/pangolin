//! The pingora configuration the gateway runs with (issue #325).
//!
//! The gateway's data plane is pingora, and pingora's defaults are
//! sized for a **single** worker thread: one thread per service and a
//! keepalive pool of 128 connections for the whole process. A gateway
//! that inherits both runs every forwarded request, every TLS
//! handshake and every tunnel splice on one core, and rebuilds its
//! upstream connections under load — a direct backend pays a TCP (and
//! TLS) handshake per request, a tun backend a new tunnel stream and
//! a pair of loopback sockets.
//!
//! This module owns the mapping from the configuration to the
//! [`ServerConf`], and the numbers it derives:
//!
//! | Setting | Where it comes from |
//! |---|---|
//! | `threads` | `workers` from the configuration, else the CPUs the process may use |
//! | `listener_tasks_per_fd` | `min(threads, 4)` — accept is not the bottleneck |
//! | `upstream_keepalive_pool_size` | the pool's global target, folded into a per-thread share |
//!
//! ## Why the pool is folded
//!
//! pingora's pool is a **global** LRU: the configured value is a
//! per-thread *share* that the runtime multiplies by the thread count
//! (`ConnectorOptions::from_server_conf`). Writing `workers * 256`
//! into the configuration would therefore ask for `workers² * 256`
//! connections. The gateway wants a **global** capacity — a target of
//! `min(threads * 256, 4096)` idle upstream connections — so it
//! configures the share that lands on that target.
//!
//! ## The threads
//!
//! `workers` is the count of **pingora** threads. The host runtime
//! (the ACME service, the tunnel listeners, the admin UI) has its own
//! two threads on top of them; see `crates/ngx/src/runtime.rs`.

use pangolin_core::config::{Config, MAX_WORKERS};
use pingora::server::configuration::ServerConf;

/// The upstream keepalive pool's target capacity **per worker thread**
/// before the global cap applies.
const KEEPALIVE_PER_THREAD_TARGET: usize = 256;

/// The cap on the upstream keepalive pool's **global** size.
///
/// The pool holds idle upstream connections for reuse. The cap is its
/// own constant: every worker thread owns a share of the pool, and a
/// share is never below one connection — so a worker count above the
/// cap could not be given one.
const KEEPALIVE_GLOBAL_CAP: usize = 4096;

/// The number of parallel accept tasks per listening socket.
///
/// Accepting is not the gateway's bottleneck — the forwarding is — and
/// every extra accept task is another task on the service's runtime,
/// competing with the workers for the same threads. Four is enough
/// for the accept rate of a saturated listener, so the count is
/// capped there.
const LISTENER_TASKS_CAP: usize = 4;

/// The effective process model of the gateway.
///
/// The numbers are derived from the configuration once, at startup, and
/// the startup log prints them: an operator who wonders why the
/// gateway uses four threads has to be able to see the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerPlan {
    /// The number of pingora worker threads.
    pub threads: usize,
    /// The number of parallel accept tasks per listening socket.
    pub listener_tasks_per_fd: usize,
    /// The upstream keepalive pool's **per-thread** share — the value
    /// pingora multiplies by the thread count.
    pub keepalive_pool_per_thread: usize,
    /// The pool's global size: the share times the thread count.
    pub keepalive_pool_total: usize,
}

impl std::fmt::Display for WorkerPlan {
    /// The one-line summary the startup log prints.
    ///
    /// The format is a contract with the operator (and with the e2e
    /// suite, which reads the line back): the four numbers are
    /// `key=value` pairs, so the line can be grepped and parsed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "workers={}, listener_tasks_per_fd={}, upstream_keepalive_pool={} ({} per thread)",
            self.threads,
            self.listener_tasks_per_fd,
            self.keepalive_pool_total,
            self.keepalive_pool_per_thread,
        )
    }
}

/// The pingora configuration **and** the numbers it was derived from.
///
/// The plan travels with the configuration so the startup log can
/// print the *effective* values — the operator has to see the folding
/// (the configured pool size is a per-thread share), not only the
/// number they wrote in the file.
#[derive(Debug)]
pub struct GatewayServerConf {
    /// The configuration pingora runs with.
    pub conf: ServerConf,
    /// The numbers the configuration was derived from.
    pub plan: WorkerPlan,
}

/// The number of CPUs this process may use.
///
/// `available_parallelism` honours the cgroup CPU quota, so a
/// container that is allowed two CPUs' worth of time gets two threads
/// even on a sixteen-core host. A platform that cannot answer falls
/// back to 1: one thread is slow, zero threads serve nothing.
fn available_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Derive the process model from the configuration.
///
/// `workers` decides the thread count: a number is taken as it is, an
/// absent one means "as many as the CPUs allow". The configuration is
/// validated on the way — a `Config` that was built in code (not
/// parsed from a file) has to be refused the same way a file is.
pub fn worker_plan(config: &Config) -> anyhow::Result<WorkerPlan> {
    config.validate()?;

    let threads = match config.workers {
        // Validated above: 1..=MAX_WORKERS.
        Some(n) => n,
        // The CPUs the process may use, capped at the worker count's
        // own limit — the same bound a configured count has to
        // satisfy.
        None => available_parallelism().min(MAX_WORKERS),
    };
    // `validate` refuses 0, so the division below is safe.
    let target = threads
        .saturating_mul(KEEPALIVE_PER_THREAD_TARGET)
        .min(KEEPALIVE_GLOBAL_CAP);
    // The share is never below one connection: a thread with no
    // connection of its own would rebuild one per request, which is
    // the very thing the larger pool is there to avoid.
    //
    // The share is rounded **down**, so the global size is the
    // largest multiple of the thread count that does not exceed the
    // target — the pool never exceeds its cap.
    let per_thread = (target / threads).max(1);

    Ok(WorkerPlan {
        threads,
        listener_tasks_per_fd: threads.min(LISTENER_TASKS_CAP),
        keepalive_pool_per_thread: per_thread,
        keepalive_pool_total: per_thread.saturating_mul(threads),
    })
}

/// Build the pingora configuration the gateway runs with.
///
/// The plan is derived from the configuration here, so the numbers the
/// startup log prints and the numbers pingora runs with cannot drift
/// apart.
pub fn server_conf(config: &Config) -> anyhow::Result<GatewayServerConf> {
    let plan = worker_plan(config)?;

    // pingora's default `grace_period_seconds` is 300s (5 minutes) —
    // far too long for a Ctrl-C exit. It is the **drain budget** of
    // the configuration (issue #234): the generation waits this long
    // for the in-flight requests before pingora shuts its runtimes
    // down. The per-runtime shutdown timeout stays at 5s, so the
    // whole drain is the budget plus five seconds.
    //
    // The budget has to stay below the `TimeoutStopSec` of the
    // systemd unit (30 seconds), or systemd kills the generation in
    // the middle of its drain.
    let conf = ServerConf {
        threads: plan.threads,
        listener_tasks_per_fd: plan.listener_tasks_per_fd,
        upstream_keepalive_pool_size: plan.keepalive_pool_per_thread,
        grace_period_seconds: Some(config.reload.drain_timeout_secs),
        graceful_shutdown_timeout_seconds: Some(5),
        ..Default::default()
    };

    Ok(GatewayServerConf { conf, plan })
}

#[cfg(test)]
mod tests;
