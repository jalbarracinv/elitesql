//! Helpers shared by integration tests. Each test binary includes this with
//! `mod common;` and uses only part of it.
#![allow(dead_code)]

use std::sync::mpsc;
use std::time::Duration;

/// Generous default for deadlock watchdogs: long enough that a slow CI
/// machine never trips it, short enough that a hang fails the run.
pub const DEADLOCK_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs `f` on its own thread and fails the test if it has not finished
/// within `timeout`: the signature of a deadlock, which would otherwise hang
/// the whole test binary. A panic inside `f` is propagated.
pub fn run_with_deadline<T, F>(timeout: Duration, what: &str, f: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name(format!("deadline:{what}"))
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
            let _ = tx.send(result);
        })
        .expect("spawn watchdog thread");
    match rx.recv_timeout(timeout) {
        Ok(Ok(value)) => {
            let _ = handle.join();
            value
        }
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => panic!("possible deadlock: {what} did not finish within {timeout:?}"),
    }
}

/// Runs `f` on a thread with a stack of `bytes`, as small as the threads of
/// a Python worker (512 KiB on macOS) or smaller. A stack overflow aborts
/// the test binary, which the test runner reports as a failure.
pub fn run_on_small_stack<T, F>(bytes: usize, f: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    std::thread::Builder::new()
        .name("small-stack".into())
        .stack_size(bytes)
        .spawn(f)
        .expect("spawn small-stack thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Problem sizes: `ELITESQL_SCALE=large` (nightly) or the default `small`,
/// which keeps every test in the regular suite within seconds.
pub fn scale(small: usize, large: usize) -> usize {
    match std::env::var("ELITESQL_SCALE").as_deref() {
        Ok("large") => large,
        _ => small,
    }
}
