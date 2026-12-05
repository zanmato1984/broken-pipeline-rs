//! A minimal fixed-size worker pool (std only).

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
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
        let pool = Self {
            shared: Arc::clone(&shared),
            threads,
        };
        for index in 0..threads {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name(format!("{name}-{index}"))
                .spawn(move || worker_loop(&shared))
                .map_err(|error| ScheduleError::ThreadSpawnFailed {
                    reason: error.to_string(),
                })?;
        }
        Ok(pool)
    }

    pub(crate) fn threads(&self) -> usize {
        self.threads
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
            // Jobs submitted by this crate never unwind (task panics are caught where
            // the task runs); this only keeps the worker alive if one does anyway.
            Some(job) => {
                let _ = catch_unwind(AssertUnwindSafe(job));
            }
            None => return,
        }
    }
}
