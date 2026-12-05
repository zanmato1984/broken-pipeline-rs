//! The `callback_resumer` primitive.

use std::any::Any;
use std::sync::{Arc, Mutex, Weak};

use broken_pipeline::Resumer;

use super::ready_counter::ReadyCounter;

type Callback = Box<dyn Fn() + Send + Sync + 'static>;

/// Resumer that runs registered callbacks once when resumed.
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

        for callback in callbacks {
            callback();
        }
        for counter in counters.iter().filter_map(Weak::upgrade) {
            counter.notify();
        }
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
}
