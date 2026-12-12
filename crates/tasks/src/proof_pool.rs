//! Persistent blocking threads for per-block proof workers.

use reth_concurrency::sync::{channel, parking_lot::Mutex, thread, OnceLock};
use std::{
    any::Any,
    mem,
    panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
    sync::Arc,
};

/// A fixed-size pool for workers that block on a job queue for the lifetime of a block.
///
/// Unlike a Rayon broadcast, a partial broadcast wakes only the selected threads. A worker
/// cannot steal another worker's receive loop while waiting for nested computation.
#[derive(Debug)]
pub struct ProofWorkerPool {
    num_threads: usize,
    prefix: &'static str,
    workers: OnceLock<Mutex<Workers>>,
}

impl ProofWorkerPool {
    pub(crate) const fn new(num_threads: usize, prefix: &'static str) -> Self {
        Self { num_threads, prefix, workers: OnceLock::new() }
    }

    /// Returns the configured capacity without starting any threads.
    pub const fn num_threads(&self) -> usize {
        self.num_threads
    }

    /// Returns whether the worker threads have started.
    pub fn is_initialized(&self) -> bool {
        self.workers.get().is_some()
    }

    /// Starts the threads if needed and returns the size of the pool.
    pub fn current_num_threads(&self) -> usize {
        self.workers();
        self.num_threads
    }

    fn workers(&self) -> &Mutex<Workers> {
        self.workers.get_or_init(|| Mutex::new(Workers::new(self.num_threads, self.prefix)))
    }

    /// Runs `run` once on each of the first `count` threads, passing its zero-based index.
    ///
    /// Broadcasts on a pool are serialized. Do not broadcast recursively on the same pool.
    /// The caller waits for all invocations before returning or resuming the first panic.
    ///
    /// # Panics
    ///
    /// Panics if `count` exceeds the pool's capacity, a thread fails to start or a worker panics.
    pub fn broadcast(&self, count: usize, run: impl Fn(usize) + Send + Sync + 'static) {
        assert!(count <= self.num_threads);
        let span = tracing::Span::current();
        let run = Arc::new(move |id| {
            let _entered = span.enter();
            run(id);
        });
        // A broadcast owns its completion channel. Only panics send a message; normally
        // dropping the last sender wakes the caller once, after every worker has returned.
        let (panics, finished) = channel::bounded(1);
        let workers = self.workers().lock();
        for tx in &workers.jobs[..count] {
            let job = Job { run: run.clone(), panics: panics.clone() };
            assert!(tx.send(job).is_ok(), "proof worker exited before broadcast");
        }
        drop(panics);
        if let Ok(panic) = finished.recv() {
            // Drain the group before unwinding. A secondary payload can itself panic on drop.
            for secondary in finished {
                mem::forget(secondary);
            }
            resume_unwind(panic);
        }
    }
}

struct Job {
    run: Arc<dyn Fn(usize) + Send + Sync>,
    panics: channel::Sender<Box<dyn Any + Send>>,
}

#[derive(Debug)]
struct Workers {
    jobs: Vec<channel::Sender<Job>>,
    handles: Vec<thread::JoinHandle<()>>,
}

impl Workers {
    fn new(count: usize, prefix: &str) -> Self {
        // Construct the owner first so a spawn failure also joins the threads already started.
        let mut workers =
            Self { jobs: Vec::with_capacity(count), handles: Vec::with_capacity(count) };
        for id in 0..count {
            let (tx, rx) = channel::bounded::<Job>(1);
            let handle = thread::Builder::new()
                .name(format!("{prefix}-{id:02}"))
                .spawn(move || {
                    while let Ok(Job { run, panics }) = rx.recv() {
                        if let Err(panic) = catch_unwind(AssertUnwindSafe(move || run(id))) &&
                            let Err(err) = panics.send(panic)
                        {
                            // The caller is already unwinding; never drop a secondary payload here.
                            mem::forget(err);
                        }
                    }
                })
                .unwrap_or_else(|err| panic!("failed to spawn {prefix} worker: {err}"));
            workers.jobs.push(tx);
            workers.handles.push(handle);
        }
        workers
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.jobs.clear();
        for handle in self.handles.drain(..) {
            if let Err(err) = handle.join() {
                tracing::error!(?err, "Proof worker thread panicked");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Runtime;
    use reth_concurrency::sync::{rayon, time::Duration};

    #[reth_concurrency::test]
    fn selected_workers_are_distinct_and_reused() {
        let pool = ProofWorkerPool::new(4, "test");
        assert!(!pool.is_initialized());
        let run = |count| {
            let (tx, rx) = channel::bounded(4);
            pool.broadcast(count, move |id| {
                assert_eq!(rayon::current_thread_index(), None);
                tx.send((id, thread::current().id())).unwrap();
            });
            let mut calls = rx.into_iter().collect::<Vec<_>>();
            calls.sort_unstable_by_key(|(id, _)| *id);
            assert_eq!(calls.len(), count);
            for (i, (id, thread)) in calls.iter().enumerate() {
                assert_eq!(*id, i);
                assert!(calls[..i].iter().all(|(_, other)| other != thread));
            }
            calls
        };
        let all = run(4);
        assert!(run(0).is_empty());
        assert_eq!(run(1), all[..1]);
        assert_eq!(run(2), all[..2]);
        assert_eq!(run(4), all);
    }

    #[reth_concurrency::test]
    fn broadcast_drains_panics_and_reuses_threads() {
        let pool = ProofWorkerPool::new(3, "test");
        let (tx, rx) = channel::bounded(1);
        let panic = catch_unwind(AssertUnwindSafe(|| {
            pool.broadcast(3, move |id| {
                if id < 2 {
                    panic!("worker panic");
                }
                tx.send(id).unwrap();
            });
        }))
        .unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"worker panic"));
        assert_eq!(rx.try_recv(), Ok(2));
        let (tx, rx) = channel::bounded(3);
        pool.broadcast(3, move |id| tx.send(id).unwrap());
        assert_eq!(rx.len(), 3);
    }

    /// The first block needs both pools before it can release either for the next block.
    #[reth_concurrency::test]
    fn concurrent_submissions_keep_both_pools_in_order() {
        let runtime = Runtime::test();
        let (started_tx, started_rx) = channel::bounded(4);
        thread::scope(|scope| {
            for block in 0..2 {
                let runtime = runtime.clone();
                let started = started_tx.clone();
                scope.spawn(move || {
                    let serve = move |pool: &ProofWorkerPool| {
                        pool.broadcast(block + 1, move |id| {
                            if id != 0 {
                                return;
                            }
                            let (release, wait) = channel::bounded(1);
                            started.send((block, release)).unwrap();
                            wait.recv_timeout(Duration::from_secs(30)).unwrap();
                        });
                    };
                    runtime.spawn_proof_workers(serve.clone(), serve);
                });
            }
        });

        drop(started_tx);
        let next = || started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let release_block = || {
            let (first, release_first) = next();
            let (second, release_second) = next();
            assert_eq!(first, second);
            release_first.send(()).unwrap();
            release_second.send(()).unwrap();
            first
        };
        assert_ne!(release_block(), release_block());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(30)).unwrap_err(),
            channel::RecvTimeoutError::Disconnected
        );
    }
}
