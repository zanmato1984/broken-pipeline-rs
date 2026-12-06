//! The `callback_resumer` primitive.

use std::any::Any;
use std::sync::{Arc, Mutex, Weak};

use broken_pipeline::Resumer;

use super::ready_counter::{CallEach, ReadyCounter};

type Callback = Box<dyn Fn() + Send + Sync + 'static>;

/// Resumer that runs registered callbacks once when resumed.
///
/// Resuming it first tells the awaiters waiting on it (which wakes their tasks), then
/// runs the callbacks. A callback that panics keeps neither the wake-ups nor the other
/// callbacks from happening; once they did, its panic reaches the thread that resumed.
///
/// Used by [`crate::NaiveParallelScheduler`] and [`crate::AsyncDualPoolScheduler`].
#[derive(Default)]
pub struct CallbackResumer {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    resumed: bool,
    callbacks: Vec<Callback>,
    /// Counters of the awaiters waiting on this resumer.
    counters: Vec<Weak<ReadyCounter>>,
}

impl CallbackResumer {
    /// Registers `callback`; runs it immediately if already resumed.
    pub fn add_callback<F>(&self, callback: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        let callback: Callback = Box::new(callback);
        let maybe_callback = {
            let mut state = self.state.lock().expect("callback resumer mutex poisoned");
            if state.resumed {
                Some(callback)
            } else {
                state.callbacks.push(callback);
                None
            }
        };

        if let Some(callback) = maybe_callback {
            callback();
        }
    }

    /// Notifies `counter` when resumed (immediately if already resumed).
    ///
    /// Counters whose awaiter is gone are dropped here, so a resumer that stays
    /// unresumed while many awaiters come and go (a channel that stays blocked while
    /// its siblings block and resume) does not accumulate them.
    pub(crate) fn watch(&self, counter: &Arc<ReadyCounter>) {
        {
            let mut state = self.state.lock().expect("callback resumer mutex poisoned");
            if !state.resumed {
                state.counters.retain(|counter| counter.strong_count() > 0);
                state.counters.push(Arc::downgrade(counter));
                return;
            }
        }
        counter.notify();
    }

    /// How many awaiters this resumer still tracks.
    #[cfg(test)]
    pub(crate) fn num_watched(&self) -> usize {
        self.state
            .lock()
            .expect("callback resumer mutex poisoned")
            .counters
            .len()
    }
}

impl Resumer for CallbackResumer {
    fn resume(&self) {
        let (callbacks, counters) = {
            let mut state = self.state.lock().expect("callback resumer mutex poisoned");
            if state.resumed {
                return;
            }
            state.resumed = true;
            (
                std::mem::take(&mut state.callbacks),
                std::mem::take(&mut state.counters),
            )
        };

        // The awaiters first: their wake-ups are what the schedulers rely on, so they
        // must neither wait for the callbacks (user code, maybe slow) nor be lost to
        // one that panics. Every call is made even if an earlier one panics.
        let mut calls = CallEach::default();
        for counter in counters.iter().filter_map(Weak::upgrade) {
            calls.call(|| counter.notify());
        }
        for callback in callbacks {
            calls.call(callback);
        }
        calls.finish();
    }

    fn is_resumed(&self) -> bool {
        self.state
            .lock()
            .expect("callback resumer mutex poisoned")
            .resumed
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl std::fmt::Debug for CallbackResumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallbackResumer")
            .field("resumed", &broken_pipeline::Resumer::is_resumed(self))
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::panic::AssertUnwindSafe;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use broken_pipeline::SharedResumer;

    use super::CallbackResumer;
    use crate::detail::FutureAwaiter;

    #[test]
    fn forgets_dropped_awaiters_and_still_notifies_live_ones() {
        let resumer: SharedResumer = Arc::new(CallbackResumer::default());
        for _ in 0..100 {
            drop(FutureAwaiter::new(1, vec![Arc::clone(&resumer)]).unwrap());
        }
        let watched = |resumer: &SharedResumer| {
            let resumer = resumer.as_any().downcast_ref::<CallbackResumer>().unwrap();
            resumer.state.lock().unwrap().counters.len()
        };
        assert_eq!(watched(&resumer), 1);

        let awaiter = FutureAwaiter::new(1, vec![Arc::clone(&resumer)]).unwrap();
        assert_eq!(watched(&resumer), 1);
        resumer.resume();
        assert!(awaiter.is_ready());
        assert_eq!(watched(&resumer), 0);
    }

    /// Resumes `resumer` and returns the panic message it raised, if any.
    fn resume_catching(resumer: &SharedResumer) -> Option<String> {
        std::panic::catch_unwind(AssertUnwindSafe(|| resumer.resume()))
            .err()
            .map(|panic| *panic.downcast::<&str>().unwrap())
            .map(str::to_string)
    }

    #[test]
    fn a_panicking_callback_loses_no_wake_up_and_no_other_callback() {
        let resumer: SharedResumer = Arc::new(CallbackResumer::default());
        let callback_resumer = resumer.as_any().downcast_ref::<CallbackResumer>().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let awaiter = FutureAwaiter::new(1, vec![Arc::clone(&resumer)]).unwrap();
        let woken = Arc::new(AtomicBool::new(false));
        awaiter.on_ready({
            let woken = Arc::clone(&woken);
            move || woken.store(true, Ordering::SeqCst)
        });
        for _ in 0..2 {
            let (ran, awaiter) = (Arc::clone(&ran), Arc::clone(&awaiter));
            callback_resumer.add_callback(move || {
                // The awaiters are told before any callback runs.
                assert!(awaiter.is_ready());
                ran.fetch_add(1, Ordering::SeqCst);
                panic!("callback panicked");
            });
        }

        assert_eq!(
            resume_catching(&resumer).as_deref(),
            Some("callback panicked")
        );
        assert!(woken.load(Ordering::SeqCst));
        assert_eq!(ran.load(Ordering::SeqCst), 2);
        // Resumed once: resuming again does nothing.
        assert_eq!(resume_catching(&resumer), None);
        assert_eq!(ran.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_panicking_awaiter_callback_keeps_no_other_from_running() {
        let resumer: SharedResumer = Arc::new(CallbackResumer::default());
        let awaiters = [(); 2].map(|_| FutureAwaiter::new(1, vec![Arc::clone(&resumer)]).unwrap());
        let woken = Arc::new(AtomicUsize::new(0));
        for awaiter in &awaiters {
            awaiter.on_ready(|| panic!("awaiter callback panicked"));
            let woken = Arc::clone(&woken);
            awaiter.on_ready(move || {
                woken.fetch_add(1, Ordering::SeqCst);
            });
        }

        assert_eq!(
            resume_catching(&resumer).as_deref(),
            Some("awaiter callback panicked")
        );
        assert_eq!(woken.load(Ordering::SeqCst), 2);
    }
}
