use std::sync::Arc;
use std::thread;
use std::time::Duration;

use broken_pipeline::SharedResumer;
use broken_pipeline_schedule::detail::{CallbackResumer, FutureAwaiter};

#[test]
fn future_awaiter_wait_first() {
    let resumer: SharedResumer = Arc::new(CallbackResumer::default());
    let awaiter = FutureAwaiter::new(1, vec![Arc::clone(&resumer)]).unwrap();
    let resume_handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        resumer.resume();
    });

    awaiter.wait();
    assert!(awaiter.is_ready());
    resume_handle.join().unwrap();
}

#[test]
fn future_awaiter_resume_first() {
    let resumer: SharedResumer = Arc::new(CallbackResumer::default());
    resumer.resume();
    let awaiter = FutureAwaiter::new(1, vec![resumer]).unwrap();
    awaiter.wait();
    assert!(awaiter.is_ready());
}

#[test]
fn future_awaiter_rejects_arguments_it_could_never_satisfy() {
    use broken_pipeline_schedule::ScheduleError;

    let first: SharedResumer = Arc::new(CallbackResumer::default());
    let second: SharedResumer = Arc::new(CallbackResumer::default());

    // More readies than resumers: could never become ready.
    assert_eq!(
        FutureAwaiter::new(3, vec![Arc::clone(&first), Arc::clone(&second)]).err(),
        Some(ScheduleError::InvalidReadyCount {
            awaiter: "FutureAwaiter",
            num_readies: 3,
            num_resumers: 2,
        })
    );
    // The same resumer twice: resuming it once would count twice.
    assert_eq!(
        FutureAwaiter::new(2, vec![Arc::clone(&first), Arc::clone(&first), second]).err(),
        Some(ScheduleError::DuplicateResumer {
            awaiter: "FutureAwaiter"
        })
    );
}
