//! Resumer and awaiter primitives used by the schedulers in this crate.
//!
//! Every awaiter only accepts its matching resumer type, mirroring the C++ schedule
//! runtime. Awaiters hold their resumers strongly while resumers only refer back to
//! their awaiters weakly, so an awaiter nobody else holds is freed even if its
//! resumers are never resumed. (A scheduler keeps the awaiter of a blocked task alive
//! until the task is woken or its group is cancelled.)

pub mod callback_resumer;
#[cfg(test)]
mod churn_tests;
pub mod conditional_awaiter;
pub mod coro_awaiter;
pub mod coro_resumer;
pub mod future_awaiter;
pub(crate) mod ready_counter;
pub mod single_thread_awaiter;
pub mod single_thread_resumer;

pub use callback_resumer::CallbackResumer;
pub use conditional_awaiter::ConditionalAwaiter;
pub use coro_awaiter::CoroAwaiter;
pub use coro_resumer::CoroResumer;
pub use future_awaiter::FutureAwaiter;
pub use ready_counter::ReadyCallback;
pub use single_thread_awaiter::SingleThreadAwaiter;
pub use single_thread_resumer::SingleThreadResumer;
