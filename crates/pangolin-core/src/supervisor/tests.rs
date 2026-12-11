use super::*;
use std::sync::atomic::AtomicUsize;

/// Wait until `check` holds, or give up after roughly a second.
///
/// The supervisor runs as a task of its own, so the state it
/// publishes lands a scheduling tick after the call that caused
/// it — a test that asserted right away would be racing.
async fn wait_for(check: impl Fn() -> bool) -> bool {
    for _ in 0..200 {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    check()
}

/// A config whose timings are short enough for a unit test.
fn fast_config(max_restarts: u32) -> SupervisorConfig {
    SupervisorConfig {
        max_restarts,
        stable_run: Duration::from_secs(60),
        backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(5),
    }
}

/// A task that panics on its first run and returns cleanly on the
/// second one.
#[tokio::test]
async fn supervisor_restarts_a_task_that_panicked() {
    let state = SupervisedTask::new();
    let runs = Arc::new(AtomicUsize::new(0));

    let runs_for_task = runs.clone();
    let supervisor = tokio::spawn(supervise(
        state.clone(),
        "test",
        fast_config(5),
        move || {
            let runs = runs_for_task.clone();
            async move {
                if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("the writer task panicked");
                }
            }
        },
    ));

    assert!(
        wait_for(|| state.restart_count() == 1).await,
        "the supervisor must restart the task that panicked: \
             restarts = {}, alive = {}, gave_up = {}",
        state.restart_count(),
        state.is_alive(),
        state.gave_up()
    );
    assert!(
        !state.gave_up(),
        "one restart must not spend the whole budget"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 2, "the task must run twice");

    // The second run returned cleanly, so the supervisor is done.
    supervisor.await.expect("supervisor joins");
    assert!(!state.is_alive(), "the task is gone once it returned");
}

/// A task that always panics spends the restart budget and then
/// leaves the side channel dead.
#[tokio::test]
async fn supervisor_gives_up_after_five_restarts() {
    let state = SupervisedTask::new();
    let runs = Arc::new(AtomicUsize::new(0));

    let runs_for_task = runs.clone();
    let supervisor = tokio::spawn(supervise(
        state.clone(),
        "test",
        fast_config(5),
        move || {
            let runs = runs_for_task.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
                panic!("the writer task panicked");
            }
        },
    ));

    supervisor.await.expect("supervisor joins");
    assert!(state.gave_up(), "the budget must be spent");
    assert!(!state.is_alive(), "a dead side channel is not alive");
    assert_eq!(
        state.restart_count(),
        5,
        "five restarts were performed before the supervisor gave up"
    );
    assert_eq!(
        state.window_restart_count(),
        5,
        "the window holds the failed repair attempts the panel quotes"
    );
    assert_eq!(
        runs.load(Ordering::SeqCst),
        6,
        "the task ran once and was restarted five times"
    );
}

/// A task that survives long enough is considered healthy again:
/// its next panic starts a new window.
#[tokio::test]
async fn supervisor_resets_the_budget_after_a_stable_run() {
    let state = SupervisedTask::new();
    let runs = Arc::new(AtomicUsize::new(0));
    let config = SupervisorConfig {
        // One restart per window: without the reset, the second
        // panic would spend the budget and the supervisor would
        // give up instead of running the task a third time.
        max_restarts: 1,
        // Milliseconds, so the test does not have to wait a minute.
        stable_run: Duration::from_millis(50),
        backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(5),
    };

    let runs_for_task = runs.clone();
    let supervisor = tokio::spawn(supervise(state.clone(), "test", config, move || {
        let runs = runs_for_task.clone();
        async move {
            let run = runs.fetch_add(1, Ordering::SeqCst);
            if run == 1 {
                // The second run is the stable one: it survives
                // past `stable_run` and then panics.
                tokio::time::sleep(Duration::from_millis(150)).await;
                panic!("the writer task panicked after a stable run");
            }
            if run == 0 {
                panic!("the writer task panicked");
            }
        }
    }));

    // The stable run in between resets the window, so the third
    // run still happens and the supervisor did not give up.
    assert!(
        wait_for(|| runs.load(Ordering::SeqCst) == 3).await,
        "the task must run three times: panic, stable run, panic; runs = {}",
        runs.load(Ordering::SeqCst)
    );
    assert_eq!(
        state.restart_count(),
        2,
        "both panics must trigger a restart"
    );
    assert!(
        !state.gave_up(),
        "the stable run must have reset the budget"
    );
    state.begin_shutdown();
    let _ = supervisor.await;
}

/// A shutdown that arrives before the panic stops the supervisor
/// from resurrecting the task.
#[tokio::test]
async fn supervisor_does_not_restart_after_shutdown() {
    let state = SupervisedTask::new();
    let runs = Arc::new(AtomicUsize::new(0));

    let runs_for_task = runs.clone();
    let state_for_task = state.clone();
    let supervisor = tokio::spawn(supervise(
        state.clone(),
        "test",
        fast_config(5),
        move || {
            let runs = runs_for_task.clone();
            let state = state_for_task.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
                // The panic lands only after the shutdown was
                // requested — a fixed sleep would race the test
                // on a loaded machine.
                while !state.is_shutting_down() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                panic!("the writer task panicked");
            }
        },
    ));

    // The shutdown has to arrive while the task is running, so
    // that the panic really does race with it.
    assert!(
        wait_for(|| runs.load(Ordering::SeqCst) == 1).await,
        "the task must be running before the shutdown is requested"
    );
    state.begin_shutdown();
    supervisor.await.expect("supervisor joins");
    assert_eq!(
        state.restart_count(),
        0,
        "a shutdown must stop the supervisor from restarting"
    );
    assert!(!state.is_alive());
    assert!(!state.gave_up(), "a shutdown is not a failure");
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the task ran once");
}

/// A task that exits cleanly is not restarted — that is what a
/// graceful shutdown looks like from the supervisor's side.
#[tokio::test]
async fn supervisor_does_not_restart_a_task_that_exited_cleanly() {
    let state = SupervisedTask::new();
    let runs = Arc::new(AtomicUsize::new(0));

    let runs_for_task = runs.clone();
    let supervisor = tokio::spawn(supervise(
        state.clone(),
        "test",
        fast_config(5),
        move || {
            let runs = runs_for_task.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
            }
        },
    ));

    supervisor.await.expect("supervisor joins");
    assert_eq!(state.restart_count(), 0);
    assert!(!state.is_alive());
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

/// A writer must not outlive its supervisor: a task that kept
/// writing with nobody left to restart it would be a hole the
/// panel cannot describe. So an aborted supervisor takes the
/// writer with it, and the `alive` flag follows.
#[tokio::test]
async fn an_aborted_supervisor_stops_the_writer_task() {
    let state = SupervisedTask::new();
    let writes = Arc::new(AtomicUsize::new(0));

    let writes_for_task = writes.clone();
    let supervisor = tokio::spawn(supervise(
        state.clone(),
        "test",
        fast_config(5),
        move || {
            let writes = writes_for_task.clone();
            async move {
                // A writer that would keep going forever.
                loop {
                    writes.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        },
    ));

    assert!(
        wait_for(|| state.is_alive()).await,
        "the writer task must be running"
    );
    supervisor.abort();
    let _ = supervisor.await;
    assert!(
        wait_for(|| !state.is_alive()).await,
        "an aborted supervisor must not leave the writer looking alive"
    );
    // The writer was stopped with it: the counter stops moving.
    let after_abort = writes.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        writes.load(Ordering::SeqCst),
        after_abort,
        "the writer task must not outlive its supervisor"
    );
}
