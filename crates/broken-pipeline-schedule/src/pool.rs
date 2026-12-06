//! A minimal fixed-size worker pool (std only).

use std::cell::Cell;
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::traits::ScheduleError;

pub(crate) type Job = Box<dyn FnOnce() + Send + 'static>;

/// Fixed-size FIFO worker pool.
///
/// Dropping the pool asks its workers to exit once the queue is drained; it does not
/// join them, so the last handle may safely be dropped from inside a worker.
pub(crate) struct WorkerPool {
    shared: Arc<PoolShared>,
    threads: usize,
    id: usize,
}

/// Source of pool ids; 0 means "not a pool worker".
static NEXT_POOL_ID: AtomicUsize = AtomicUsize::new(1);

thread_local! {
    /// The id of the pool whose worker this thread is, or 0.
    static WORKER_OF: Cell<usize> = const { Cell::new(0) };
}

/// The id of the pool whose worker the calling thread is, if any.
pub(crate) fn current_pool() -> Option<usize> {
    let id = WORKER_OF.with(Cell::get);
    (id != 0).then_some(id)
}

struct PoolShared {
    queue: Mutex<PoolQueue>,
    available: Condvar,
}

struct PoolQueue {
    jobs: VecDeque<Job>,
    shutdown: bool,
}

impl WorkerPool {
    pub(crate) fn new(name: &str, threads: usize) -> Result<Self, ScheduleError> {
        let threads = threads.max(1);
        let shared = Arc::new(PoolShared {
            queue: Mutex::new(PoolQueue {
                jobs: VecDeque::new(),
                shutdown: false,
            }),
            available: Condvar::new(),
        });
        let id = NEXT_POOL_ID.fetch_add(1, Ordering::Relaxed);
        let pool = Self {
            shared: Arc::clone(&shared),
            threads,
            id,
        };
        for index in 0..threads {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name(format!("{name}-{index}"))
                .spawn(move || {
                    WORKER_OF.with(|worker_of| worker_of.set(id));
                    worker_loop(&shared)
                })
                .map_err(|error| ScheduleError::ThreadSpawnFailed {
                    reason: error.to_string(),
                })?;
        }
        Ok(pool)
    }

    pub(crate) fn threads(&self) -> usize {
        self.threads
    }

    /// Whether the calling thread is one of this pool's workers.
    pub(crate) fn is_current(&self) -> bool {
        current_pool() == Some(self.id)
    }

    pub(crate) fn submit(&self, job: Job) {
        let mut queue = self
            .shared
            .queue
            .lock()
            .expect("worker pool mutex poisoned");
        queue.jobs.push_back(job);
        self.shared.available.notify_one();
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        let mut queue = self
            .shared
            .queue
            .lock()
            .expect("worker pool mutex poisoned");
        queue.shutdown = true;
        self.shared.available.notify_all();
    }
}

fn worker_loop(shared: &PoolShared) {
    loop {
        let job = {
            let mut queue = shared.queue.lock().expect("worker pool mutex poisoned");
            loop {
                if let Some(job) = queue.jobs.pop_front() {
                    break Some(job);
                }
                if queue.shutdown {
                    break None;
                }
                queue = shared
                    .available
                    .wait(queue)
                    .expect("worker pool mutex poisoned");
            }
        };
        match job {
            // A job that drives a group fails the group if a panic escapes it (see
            // `GroupCore::guard`), and only unwinds if failing it panics too: this
            // keeps the worker alive then.
            Some(job) => {
                let _ = catch_unwind(AssertUnwindSafe(job));
            }
            None => return,
        }
    }
}
