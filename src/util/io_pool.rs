//! Threads for file system work that async code has to wait for.

use std::sync::{LazyLock, Mutex, mpsc};
use std::thread;

use futures::channel::oneshot;

type Task = Box<dyn FnOnce() + Send>;

/// Creating many small files is mostly waiting, for example for a virus scanner, but more
/// threads than this don't help.
const MAX_THREADS: usize = 16;

static QUEUE: LazyLock<Mutex<mpsc::Sender<Task>>> = LazyLock::new(|| {
    let (sender, receiver) = mpsc::channel::<Task>();
    let receiver = std::sync::Arc::new(Mutex::new(receiver));
    let threads = thread::available_parallelism().map_or(1, |n| n.get());
    for _ in 0..threads.min(MAX_THREADS) {
        let receiver = std::sync::Arc::clone(&receiver);
        thread::spawn(move || {
            loop {
                let task = receiver.lock().unwrap().recv();
                match task {
                    Ok(task) => task(),
                    Err(mpsc::RecvError) => break,
                }
            }
        });
    }
    Mutex::new(sender)
});

/// Runs `f` on another thread.
///
/// If the returned future is dropped, then that waits until `f` is done. So `f` never outlives
/// a lock that the caller holds.
pub async fn run<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (result_sender, result) = oneshot::channel();
    let (done_sender, done) = mpsc::channel::<()>();
    let _wait = WaitOnDrop(done);
    let task = Box::new(move || {
        // Dropped at the very end, also if `f` panics.
        let _done = done_sender;
        // A panic must not end the thread, as others are waiting for it.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        let _ = result_sender.send(result);
    });
    QUEUE.lock().unwrap().send(task).expect("threads don't end");
    match result.await.expect("the task always sends a result") {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

struct WaitOnDrop(mpsc::Receiver<()>);

impl Drop for WaitOnDrop {
    fn drop(&mut self) {
        // Nothing is ever sent, this returns when the sender is dropped.
        let _ = self.0.recv();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn returns_results() {
        let all = futures::future::join_all((0..100).map(|i| run(move || i * 2)));
        let expected = (0..100).map(|i| i * 2).collect::<Vec<_>>();
        assert_eq!(futures::executor::block_on(all), expected);
    }

    #[test]
    fn dropping_waits() {
        let finished = Arc::new(AtomicUsize::new(0));
        let mut tasks = (0..50)
            .map(|_| {
                let finished = Arc::clone(&finished);
                Box::pin(run(move || {
                    thread::sleep(Duration::from_millis(1));
                    finished.fetch_add(1, Ordering::SeqCst);
                }))
            })
            .collect::<Vec<_>>();
        futures::executor::block_on(async {
            for task in &mut tasks {
                let _ = futures::poll!(task);
            }
        });
        drop(tasks);
        assert_eq!(finished.load(Ordering::SeqCst), 50);
    }

    #[test]
    fn panics_are_forwarded() {
        let result = std::panic::catch_unwind(|| {
            futures::executor::block_on(run(|| panic!("expected in this test")))
        });
        assert!(result.is_err());
        assert_eq!(futures::executor::block_on(run(|| 1)), 1);
    }
}
