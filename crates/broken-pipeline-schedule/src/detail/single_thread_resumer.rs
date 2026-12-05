//! The `single_thread_resumer` primitive.

use std::any::Any;

use broken_pipeline::Resumer;

use super::CallbackResumer;

/// Resumer used by [`crate::SequentialCoroScheduler`] (paired with
/// [`super::SingleThreadAwaiter`]).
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
