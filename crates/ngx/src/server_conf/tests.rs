use super::*;

/// The number of CPUs this process may use — the same question the
/// plan asks when the configuration does not name a worker count.
fn host_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(MAX_WORKERS)
}

/// An explicit worker count becomes the pingora thread count.
///
/// Before issue #325 the gateway always ran on pingora's default of
/// **one** thread, whatever the configuration said: the `workers` key
/// was parsed and dropped. The key is read now, and this pins the
/// mapping.
#[test]
fn server_conf_threads_follow_workers_or_cpu_count() {
    let config = Config {
        workers: Some(3),
        ..Default::default()
    };

    let plan = worker_plan(&config).expect("a valid configuration");
    assert_eq!(plan.threads, 3, "the configured worker count wins");
    assert_eq!(
        plan.listener_tasks_per_fd, 3,
        "the accept tasks follow the workers, up to the cap"
    );

    // The same function builds the pingora configuration, so the
    // thread count pingora runs with is the one the plan names.
    let gateway = server_conf(&config).expect("a valid configuration");
    assert_eq!(gateway.conf.threads, 3);
    assert_eq!(gateway.conf.listener_tasks_per_fd, 3);
}

/// Without a worker count the gateway uses the CPUs it may use.
///
/// `available_parallelism` honours the cgroup CPU quota, so a
/// container with two CPUs' worth of quota gets two threads on a
/// sixteen-core host.
#[test]
fn server_conf_threads_default_to_the_available_parallelism() {
    let config = Config::default();
    assert_eq!(config.workers, None, "the default is no worker count");

    let plan = worker_plan(&config).expect("a valid configuration");
    assert_eq!(plan.threads, host_parallelism());
    assert!(plan.threads >= 1, "there is always at least one thread");
}

/// The accept tasks are capped: more than four do not help, and each
/// one is another task on the service's runtime, competing with the
/// workers for the same threads.
#[test]
fn server_conf_caps_the_accept_tasks_at_four() {
    for workers in [1usize, 4, 8, 64] {
        let config = Config {
            workers: Some(workers),
            ..Default::default()
        };

        let plan = worker_plan(&config).expect("a valid configuration");
        assert_eq!(
            plan.listener_tasks_per_fd,
            workers.min(4),
            "the accept tasks are min(workers, 4)"
        );
    }
}

/// The keepalive pool is folded into a **global** target.
///
/// pingora multiplies the configured value by the thread count
/// (`ConnectorOptions::from_server_conf`), so the configured value is
/// a per-thread share. The global pool is the largest multiple of the
/// worker count that does not exceed `min(workers * 256, 4096)` — so
/// it never exceeds the cap (a worker count that does not divide it
/// lands just below it).
#[test]
fn server_conf_folds_the_keepalive_pool_into_a_global_target() {
    for (workers, per_thread, total) in [
        (1usize, 256usize, 256usize),
        (2, 256, 512),
        (8, 256, 2048),
        (16, 256, 4096),
        // Above 16 workers the cap binds and the share is folded down.
        (17, 240, 4080),
        (64, 64, 4096),
        // The highest worker count the configuration accepts: the
        // pool's global cap is reached with a share of four.
        (MAX_WORKERS, 4, 4096),
    ] {
        let config = Config {
            workers: Some(workers),
            ..Default::default()
        };

        let plan = worker_plan(&config).expect("a valid configuration");
        assert_eq!(
            plan.keepalive_pool_per_thread, per_thread,
            "the per-thread share of {workers} workers"
        );
        assert_eq!(
            plan.keepalive_pool_total, total,
            "the global pool of {workers} workers"
        );
        assert!(
            plan.keepalive_pool_total <= KEEPALIVE_GLOBAL_CAP,
            "the global pool never exceeds the cap"
        );
    }
}

/// The share pingora is given is the one that lands on the target.
///
/// The runtime multiplies the configured value by the thread count, so
/// the two have to agree — a configuration that asked for
/// `workers * 256` per thread would have asked for `workers² * 256`
/// connections.
#[test]
fn server_conf_configures_the_share_pingora_multiplies() {
    let config = Config {
        workers: Some(8),
        ..Default::default()
    };

    let gateway = server_conf(&config).expect("a valid configuration");
    assert_eq!(gateway.conf.upstream_keepalive_pool_size, 256);
    assert_eq!(
        gateway.conf.upstream_keepalive_pool_size * gateway.conf.threads,
        gateway.plan.keepalive_pool_total,
        "the configured share times the threads is the global pool"
    );
}

/// A worker count of zero is refused — the gateway would accept no
/// request at all.
#[test]
fn server_conf_refuses_a_worker_count_of_zero() {
    let config = Config {
        workers: Some(0),
        ..Default::default()
    };

    let error = worker_plan(&config).expect_err("zero workers is refused");
    assert!(
        error.to_string().contains("workers must be at least 1"),
        "the error has to name the bound: {error}"
    );
}

/// The startup line carries the four numbers the operator needs.
///
/// The line is the only place the effective values are visible, so it
/// has to name the thread count, the accept tasks, the per-thread
/// share and the global pool.
#[test]
fn the_worker_plan_prints_its_four_numbers() {
    let config = Config {
        workers: Some(2),
        ..Default::default()
    };

    let plan = worker_plan(&config).expect("a valid configuration");
    let line = plan.to_string();

    assert!(
        line.contains("workers=2"),
        "the line names the worker count: {line}"
    );
    assert!(
        line.contains("listener_tasks_per_fd=2"),
        "the line names the accept tasks: {line}"
    );
    assert!(
        line.contains("upstream_keepalive_pool=512"),
        "the line names the global pool: {line}"
    );
    assert!(
        line.contains("256 per thread"),
        "the line names the per-thread share: {line}"
    );
}
