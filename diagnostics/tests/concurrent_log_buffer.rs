#![cfg(feature = "test-support")]

use std::{io, sync::Arc, sync::Barrier, thread};

use yams_diagnostics::{log_failure, reason, testing::LogBuffer};

#[test]
fn concurrent_threads_without_subscribers_never_silence_log_buffer() {
    const QUIET_THREADS: usize = 4;
    const CAPTURING_THREADS: usize = 4;
    const ITERATIONS: usize = 64;

    let barrier = Arc::new(Barrier::new(QUIET_THREADS + CAPTURING_THREADS));
    let mut handles = Vec::new();

    for id in 0..QUIET_THREADS {
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            for step in 0..ITERATIONS {
                let error = io::Error::other("quiet");
                log_failure!(
                    WARN,
                    "diagnostics.concurrent_test",
                    &error,
                    reason!("test.quiet"),
                    "quiet event",
                    thread_id = id,
                    step = step
                );
            }
        }));
    }

    for id in 0..CAPTURING_THREADS {
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            let logs = LogBuffer::default();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .with_writer(logs.writer())
                .finish();
            let _guard = yams_diagnostics::testing::set_default!(subscriber);
            for step in 0..ITERATIONS {
                let error = io::Error::other("captured");
                log_failure!(
                    WARN,
                    "diagnostics.concurrent_test",
                    &error,
                    reason!("test.captured"),
                    "captured event",
                    thread_id = id,
                    step = step
                );
            }
            let output = logs.contents();
            assert_eq!(
                output.matches("captured event").count(),
                ITERATIONS,
                "thread {id} missed events: {output}"
            );
        }));
    }

    for handle in handles {
        handle.join().unwrap();
    }
}
