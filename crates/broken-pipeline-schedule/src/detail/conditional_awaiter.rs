//! The `conditional_awaiter` primitive.

use super::ready_counter::define_awaiter;
use super::CallbackResumer;

define_awaiter!(
    /// Awaiter for thread-blocking schedulers: [`ConditionalAwaiter::wait`] parks the
    /// calling thread on a condition variable until enough resumers are resumed.
    ConditionalAwaiter,
    CallbackResumer
);
