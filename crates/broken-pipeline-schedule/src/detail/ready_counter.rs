//! Shared readiness bookkeeping behind every awaiter in this crate.

use std::any::Any;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::{Condvar, Mutex};

use broken_pipeline::SharedResumer;

use crate::traits::ScheduleError;

/// Callback run once an awaiter becomes ready.
pub type ReadyCallback = Box<dyn FnOnce() + Send + 'static>;

/// Runs calls of which none may be skipped, such as those that wake parked tasks, even
/// if some panic: a panic is held back until [`CallEach::finish`], which raises the
/// first one again, on the thread that made the calls.
#[derive(Default)]
pub(crate) struct CallEach {
    panic: Option<Box<dyn Any + Send>>,
}

impl CallEach {
    pub(crate) fn call(&mut self, call: impl FnOnce()) {
        if let Err(panic) = catch_unwind(AssertUnwindSafe(call)) {
            self.panic.get_or_insert(panic);
        }
    }

    pub(crate) fn finish(self) {
        if let Some(panic) = self.panic {
            resume_unwind(panic);
        }
    }
}

/// Counts resumed resumers and wakes waiters once `num_readies` of them resumed.
///
/// Supports both blocking waits ([`ReadyCounter::wait`]) and event-driven
/// continuations ([`ReadyCounter::on_ready`]), so schedulers never need to poll.
pub(crate) struct ReadyCounter {
    num_readies: usize,
    state: Mutex<CounterState>,
    ready: Condvar,
}

struct CounterState {
    count: usize,
    callbacks: Vec<ReadyCallback>,
}

impl ReadyCounter {
    pub(crate) fn new(num_readies: usize) -> Self {
        Self {
            num_readies,
            state: Mutex::new(CounterState {
                count: 0,
                callbacks: Vec::new(),
            }),
            ready: Condvar::new(),
        }
    }

    pub(crate) fn notify(&self) {
        let callbacks = {
            let mut state = self.state.lock().expect("ready counter mutex poisoned");
            state.count += 1;
            if state.count < self.num_readies {
                return;
            }
            self.ready.notify_all();
            std::mem::take(&mut state.callbacks)
        };
        // A callback registered on the awaiter before the scheduler's (by the task
        // that returned it) may panic; the scheduler's must still wake the task.
        let mut calls = CallEach::default();
        for callback in callbacks {
            calls.call(callback);
        }
        calls.finish();
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.state
            .lock()
            .expect("ready counter mutex poisoned")
            .count
            >= self.num_readies
    }

    pub(crate) fn wait(&self) {
        let mut state = self.state.lock().expect("ready counter mutex poisoned");
        while state.count < self.num_readies {
            state = self
                .ready
                .wait(state)
                .expect("ready counter mutex poisoned");
        }
    }

    pub(crate) fn on_ready(&self, callback: ReadyCallback) {
        {
            let mut state = self.state.lock().expect("ready counter mutex poisoned");
            if state.count < self.num_readies {
                state.callbacks.push(callback);
                return;
            }
        }
        callback();
    }
}

/// Crate-internal view of an awaiter type that schedulers can wait on.
pub(crate) trait NotifyingAwaiter: std::any::Any {
    const NAME: &'static str;
    fn register(&self, callback: ReadyCallback);
}

/// Downcasts `awaiter` to `A`, reporting a typed error if the task used an awaiter from
/// another scheduler.
pub(crate) fn downcast<A: NotifyingAwaiter>(
    awaiter: &broken_pipeline::SharedAwaiter,
) -> Result<&A, ScheduleError> {
    awaiter
        .as_any()
        .downcast_ref::<A>()
        .ok_or(ScheduleError::UnexpectedAwaiterType { expected: A::NAME })
}

/// Validates awaiter arguments shared by every awaiter type.
pub(crate) fn validate(
    awaiter: &'static str,
    num_readies: usize,
    resumers: &[SharedResumer],
) -> Result<(), ScheduleError> {
    if resumers.is_empty() {
        return Err(ScheduleError::EmptyResumers { awaiter });
    }
    if num_readies == 0 || num_readies > resumers.len() {
        return Err(ScheduleError::InvalidReadyCount {
            awaiter,
            num_readies,
            num_resumers: resumers.len(),
        });
    }
    let mut seen = std::collections::HashSet::with_capacity(resumers.len());
    if !resumers
        .iter()
        .all(|resumer| seen.insert(std::sync::Arc::as_ptr(resumer) as *const () as usize))
    {
        return Err(ScheduleError::DuplicateResumer { awaiter });
    }
    Ok(())
}

/// Defines an awaiter type that only accepts one concrete resumer type.
macro_rules! define_awaiter {
    ($(#[$meta:meta])* $name:ident, $resumer:ty) => {
        $(#[$meta])*
        pub struct $name {
            resumers: Vec<broken_pipeline::SharedResumer>,
            // Resumers watch the counter through a `Weak`: they never keep the awaiter
            // alive, and forget it once the awaiter is gone.
            counter: std::sync::Arc<$crate::detail::ready_counter::ReadyCounter>,
        }

        impl $name {
            /// Creates an awaiter that becomes ready once `num_readies` of `resumers`
            /// have been resumed.
            ///
            /// Fails if `resumers` is empty or lists a resumer twice, if `num_readies`
            /// is not in `1..=resumers.len()`, or if a resumer is not a
            #[doc = concat!("[`", stringify!($resumer), "`].")]
            pub fn new(
                num_readies: usize,
                resumers: Vec<broken_pipeline::SharedResumer>,
            ) -> Result<std::sync::Arc<Self>, $crate::traits::ScheduleError> {
                $crate::detail::ready_counter::validate(stringify!($name), num_readies, &resumers)?;
                for resumer in &resumers {
                    if resumer.as_any().downcast_ref::<$resumer>().is_none() {
                        return Err($crate::traits::ScheduleError::UnexpectedResumerType {
                            awaiter: stringify!($name),
                            expected: stringify!($resumer),
                        });
                    }
                }

                let awaiter = std::sync::Arc::new(Self {
                    resumers,
                    counter: std::sync::Arc::new(
                        $crate::detail::ready_counter::ReadyCounter::new(num_readies),
                    ),
                });
                for resumer in &awaiter.resumers {
                    resumer
                        .as_any()
                        .downcast_ref::<$resumer>()
                        .expect("resumer type checked above")
                        .watch(&awaiter.counter);
                }
                Ok(awaiter)
            }

            /// Blocks the calling thread until the awaiter is ready.
            pub fn wait(&self) {
                self.counter.wait();
            }

            /// Returns whether enough resumers have been resumed.
            pub fn is_ready(&self) -> bool {
                self.counter.is_ready()
            }

            /// Runs `callback` once the awaiter is ready (immediately if it already
            /// is). The callback runs on the thread that resumes the last required
            /// resumer, so it should only hand work off (for example, enqueue a task).
            /// If it panics, the other callbacks (the scheduler's among them) still
            /// run; then the panic reaches the thread that resumed.
            pub fn on_ready<F>(&self, callback: F)
            where
                F: FnOnce() + Send + 'static,
            {
                self.counter.on_ready(Box::new(callback));
            }

            /// The resumers this awaiter waits on.
            pub fn resumers(&self) -> &[broken_pipeline::SharedResumer] {
                &self.resumers
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("ready", &self.is_ready())
                    .field("resumers", &self.resumers.len())
                    .finish_non_exhaustive()
            }
        }

        impl broken_pipeline::Awaiter for $name {
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        impl $crate::detail::ready_counter::NotifyingAwaiter for $name {
            const NAME: &'static str = stringify!($name);

            fn register(&self, callback: $crate::detail::ReadyCallback) {
                self.counter.on_ready(callback);
            }
        }
    };
}

pub(crate) use define_awaiter;
