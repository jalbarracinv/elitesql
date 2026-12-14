//! Fault injection for tests.
//!
//! Every open database owns one `Faults` registry. Engine code marks the
//! points where a failure, a panic or a pause must be injectable with
//! `shared.faults.fail("name")`, `shared.faults.panic_point("name")` or
//! `shared.faults.pause_point("name")`. Unit tests arm points directly; tests
//! that drive another process (crash kills, the sidecar) arm them through the
//! environment variable `ELITESQL_FAULT`, read when the database is opened:
//!
//! ```text
//! ELITESQL_FAULT=wal_sync            # fail the next hit, once
//! ELITESQL_FAULT=wal_sync:always     # fail every hit
//! ELITESQL_FAULT=checkpoint_job:panic
//! ELITESQL_FAULT=checkpoint_before_wal_swap:sleep=500,old_wal_sync
//! ```
//!
//! The registry exists only in test builds and with the `fault-injection`
//! feature. In a normal build every point is an inlined no-op, and published
//! binaries never read `ELITESQL_FAULT`.

#[cfg(any(test, feature = "fault-injection"))]
mod imp {
    use std::collections::HashMap;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Clone)]
    enum Action {
        FailOnce,
        FailAlways,
        Panic,
        Sleep(Duration),
        Pause(Arc<Gate>),
    }

    #[derive(Default)]
    struct Gate {
        state: Mutex<GateState>,
        changed: Condvar,
    }

    #[derive(Default)]
    struct GateState {
        reached: u64,
        released: bool,
    }

    /// The handle a test uses to observe and release an armed pause point.
    /// Dropping it releases the point, so a test that fails between arming
    /// and releasing never leaves a worker blocked (which would hang
    /// `Db::drop`). Share it across threads with `Arc`.
    pub struct Pause {
        gate: Arc<Gate>,
    }

    impl Pause {
        /// Waits until some thread is blocked at the point. Returns false on
        /// timeout.
        pub fn wait_reached(&self, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let mut state = self.gate.state.lock().unwrap();
            while state.reached == 0 {
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                state = self
                    .gate
                    .changed
                    .wait_timeout(state, deadline - now)
                    .unwrap()
                    .0;
            }
            true
        }

        /// Lets every current and future arrival pass.
        pub fn release(&self) {
            self.gate.state.lock().unwrap().released = true;
            self.gate.changed.notify_all();
        }
    }

    impl Drop for Pause {
        fn drop(&mut self) {
            self.release();
        }
    }

    /// Per-database registry of armed fault points.
    #[derive(Default)]
    pub struct Faults {
        armed: Mutex<HashMap<String, Action>>,
        hits: Mutex<HashMap<String, u64>>,
    }

    impl Faults {
        pub(crate) fn from_env() -> Self {
            let faults = Self::default();
            if let Ok(spec) = std::env::var("ELITESQL_FAULT") {
                faults.arm_spec(&spec);
            }
            faults
        }

        /// Arms points from the `ELITESQL_FAULT` syntax.
        pub fn arm_spec(&self, spec: &str) {
            for item in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let (name, mode) = item.split_once(':').unwrap_or((item, "once"));
                let action = match mode {
                    "once" => Action::FailOnce,
                    "always" => Action::FailAlways,
                    "panic" => Action::Panic,
                    other => match other.strip_prefix("sleep=").map(str::parse::<u64>) {
                        Some(Ok(ms)) => Action::Sleep(Duration::from_millis(ms)),
                        _ => panic!("ELITESQL_FAULT: unknown mode {other:?} for {name}"),
                    },
                };
                self.armed.lock().unwrap().insert(name.to_owned(), action);
            }
        }

        /// The next `fail(name)` returns true, once.
        pub fn fail_once(&self, name: &str) {
            self.arm(name, Action::FailOnce);
        }

        /// Every `fail(name)` returns true until disarmed.
        pub fn fail_always(&self, name: &str) {
            self.arm(name, Action::FailAlways);
        }

        /// The next `panic_point(name)` panics.
        pub fn panic_once(&self, name: &str) {
            self.arm(name, Action::Panic);
        }

        /// Arrivals at `pause_point(name)` block until the handle releases
        /// them.
        pub fn pause(&self, name: &str) -> Pause {
            let gate = Arc::new(Gate::default());
            self.arm(name, Action::Pause(gate.clone()));
            Pause { gate }
        }

        pub fn disarm(&self, name: &str) {
            self.armed.lock().unwrap().remove(name);
        }

        /// How many times the named point was reached, armed or not.
        pub fn hits(&self, name: &str) -> u64 {
            self.hits.lock().unwrap().get(name).copied().unwrap_or(0)
        }

        fn arm(&self, name: &str, action: Action) {
            self.armed.lock().unwrap().insert(name.to_owned(), action);
        }

        fn take(&self, name: &str) -> Option<Action> {
            *self
                .hits
                .lock()
                .unwrap()
                .entry(name.to_owned())
                .or_default() += 1;
            let mut armed = self.armed.lock().unwrap();
            match armed.get(name)? {
                Action::FailOnce | Action::Panic => armed.remove(name),
                other => Some(other.clone()),
            }
        }

        pub(crate) fn fail(&self, name: &str) -> bool {
            match self.take(name) {
                Some(Action::FailOnce | Action::FailAlways) => true,
                Some(Action::Panic) => panic!("injected panic at {name}"),
                Some(Action::Sleep(duration)) => {
                    std::thread::sleep(duration);
                    false
                }
                Some(Action::Pause(gate)) => {
                    wait_gate(&gate);
                    false
                }
                None => false,
            }
        }

        pub(crate) fn panic_point(&self, name: &str) {
            let _ = self.fail(name);
        }

        pub(crate) fn pause_point(&self, name: &str) {
            let _ = self.fail(name);
        }
    }

    fn wait_gate(gate: &Gate) {
        let mut state = gate.state.lock().unwrap();
        state.reached += 1;
        gate.changed.notify_all();
        while !state.released {
            state = gate.changed.wait(state).unwrap();
        }
    }
}

#[cfg(any(test, feature = "fault-injection"))]
pub use imp::{Faults, Pause};

/// Process-wide fault points for code that has no database handle (the WAL
/// writer), armed from `ELITESQL_FAULT` once per process.
#[cfg(any(test, feature = "fault-injection"))]
pub(crate) fn process() -> &'static Faults {
    static PROCESS: std::sync::OnceLock<Faults> = std::sync::OnceLock::new();
    PROCESS.get_or_init(|| {
        if cfg!(test) {
            // Unit tests share one process; they arm per-handle faults.
            Faults::default()
        } else {
            Faults::from_env()
        }
    })
}

#[cfg(not(any(test, feature = "fault-injection")))]
#[inline(always)]
pub(crate) fn process() -> &'static Faults {
    &Faults
}

#[cfg(not(any(test, feature = "fault-injection")))]
mod imp {
    /// No-op registry: fault points compile away in normal builds.
    #[derive(Default)]
    pub struct Faults;

    impl Faults {
        #[inline(always)]
        pub(crate) fn from_env() -> Self {
            Faults
        }
        #[inline(always)]
        pub(crate) fn fail(&self, _name: &str) -> bool {
            false
        }
        #[inline(always)]
        pub(crate) fn panic_point(&self, _name: &str) {}
        #[inline(always)]
        pub(crate) fn pause_point(&self, _name: &str) {}
    }
}

#[cfg(not(any(test, feature = "fault-injection")))]
pub(crate) use imp::Faults;
