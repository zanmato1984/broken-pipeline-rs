//! The `single_thread_resumer` primitive.

use std::any::Any;

use broken_pipeline::Resumer;

use super::CallbackResumer;

/// Resumer used by [`crate::SequentialCoroScheduler`] (paired with
/// [`super::SingleThreadAwaiter`]).
///
/// It resumes like a [`CallbackResumer`]: awaiters first, then callbacks.
#[derive(Default)]
pub struct SingleThreadResumer {
    inner: CallbackResumer,
}

impl SingleThreadResumer {
    /// Registers `callback`; runs it immediately if already resumed.
    pub fn add_callback<F>(&self, callback: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.inner.add_callback(callback);
    }

    pub(crate) fn watch(&self, counter: &std::sync::Arc<super::ready_counter::ReadyCounter>) {
        self.inner.watch(counter);
    }

    #[cfg(test)]
    pub(crate) fn num_watched(&self) -> usize {
        self.inner.num_watched()
    }
}

impl Resumer for SingleThreadResumer {
    fn resume(&self) {
        self.inner.resume();
    }

    fn is_resumed(&self) -> bool {
        self.inner.is_resumed()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl std::fmt::Debug for SingleThreadResumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingleThreadResumer")
            .field("resumed", &broken_pipeline::Resumer::is_resumed(self))
            .finish_non_exhaustive()
    }
}
