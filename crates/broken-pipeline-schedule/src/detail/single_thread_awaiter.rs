//! The `single_thread_awaiter` primitive.

use super::ready_counter::define_awaiter;
use super::SingleThreadResumer;

define_awaiter!(
    /// Awaiter used by [`crate::SequentialCoroScheduler`]: a blocked task is parked
    /// and re-enqueued on the single driver thread once enough resumers resumed.
    SingleThreadAwaiter,
    SingleThreadResumer
);
