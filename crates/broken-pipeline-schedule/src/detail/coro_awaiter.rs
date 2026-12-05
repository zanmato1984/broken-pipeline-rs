//! The `coro_awaiter` primitive.

use super::ready_counter::define_awaiter;
use super::CoroResumer;

define_awaiter!(
    /// Awaiter used by [`crate::ParallelCoroScheduler`]: a blocked task is parked and
    /// re-enqueued on the group's ready queue once enough resumers resumed.
    CoroAwaiter,
    CoroResumer
);
