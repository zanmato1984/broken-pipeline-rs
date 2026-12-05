//! The `future_awaiter` primitive.

use super::ready_counter::define_awaiter;
use super::CallbackResumer;

define_awaiter!(
    /// Awaiter for event-driven schedulers: [`FutureAwaiter::on_ready`] registers a
    /// continuation that re-submits the blocked task once enough resumers resumed.
    FutureAwaiter,
    CallbackResumer
);
