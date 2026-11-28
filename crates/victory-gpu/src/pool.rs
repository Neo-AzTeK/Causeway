//! A few threads that share one step of the submitting thread: the pieces
//! of a refresh, a heap sync or a copy-back are independent, and the
//! submitting thread waits for all of them before it goes on.
//!
//! [`for_each`] runs `f(0..n)` on the pool and the calling thread, and
//! returns once every call has. One step at a time uses the pool; a second
//! caller meanwhile runs its own calls alone. `VICTORY_POOL_THREADS`: how
//! many threads besides the caller (0: none, everything on the caller);
//! by default a quarter of the logical processors, 1 to 4.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// One [`for_each`] call: the closure (its lifetime erased: the caller
/// waits until every index has run, and no index past `n` is run).
struct Job {
    f: *const (dyn Fn(usize) + Sync),
    n: usize,
    next: AtomicUsize,
    done: AtomicUsize,
    panicked: AtomicBool,
}

// SAFETY: `f` is `Sync` and outlives every use (see `Job`).
unsafe impl Send for Job {}
// SAFETY: as above.
unsafe impl Sync for Job {}

impl Job {
    /// Runs indices until none is left; true if it ran the last one.
    fn work(&self) -> bool {
        let mut last = false;
        loop {
            let i = self.next.fetch_add(1, Ordering::Relaxed);
            if i >= self.n {
                return last;
            }
            // SAFETY: `i < n`: the caller is still waiting, `f` is alive.
            let f = unsafe { &*self.f };
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(i))).is_err() {
                self.panicked.store(true, Ordering::Relaxed);
            }
            last = self.done.fetch_add(1, Ordering::AcqRel) + 1 == self.n;
        }
    }
}

struct Pool {
    /// The job being run, and how many have been posted (so a thread runs
    /// each at most once).
    job: Mutex<(Option<Arc<Job>>, u64)>,
    posted: Condvar,
    /// Signalled when a job's last index has run.
    finished: (Mutex<()>, Condvar),
    /// Held by the caller using the pool.
    caller: Mutex<()>,
    threads: usize,
}

/// How many threads the pool has besides the caller.
pub(crate) fn threads() -> usize {
    pool().map_or(0, |p| p.threads)
}

fn pool() -> Option<&'static Pool> {
    static POOL: OnceLock<Option<&'static Pool>> = OnceLock::new();
    *POOL.get_or_init(|| {
        let threads = std::env::var("VICTORY_POOL_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| {
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
            (cores / 4).clamp(1, 4)
        });
        if threads == 0 {
            return None;
        }
        let pool: &'static Pool = Box::leak(Box::new(Pool {
            job: Mutex::new((None, 0)),
            posted: Condvar::new(),
            finished: (Mutex::new(()), Condvar::new()),
            caller: Mutex::new(()),
            threads,
        }));
        for i in 0..threads {
            let spawned = std::thread::Builder::new().name(format!("victory pool {i}")).spawn(move || worker(pool));
            if spawned.is_err() {
                return None;
            }
        }
        Some(pool)
    })
}

fn worker(pool: &'static Pool) {
    let mut seen = 0;
    loop {
        let job = {
            let mut held = pool.job.lock().unwrap_or_else(|e| e.into_inner());
            while held.1 == seen {
                held = pool.posted.wait(held).unwrap_or_else(|e| e.into_inner());
            }
            seen = held.1;
            held.0.clone()
        };
        if let Some(job) = job
            && job.work()
        {
            let _held = pool.finished.0.lock().unwrap_or_else(|e| e.into_inner());
            pool.finished.1.notify_all();
        }
    }
}

/// Runs `f(i)` for every `i` in `0..n`, spread over the pool and this
/// thread, and returns when all have run. Panics if one of them did.
pub(crate) fn for_each(n: usize, f: &(dyn Fn(usize) + Sync)) {
    let alone = || (0..n).for_each(f);
    let Some(pool) = pool().filter(|_| n > 1) else {
        return alone();
    };
    // Another step is using the pool (a second submitting thread): alone.
    let Ok(_caller) = pool.caller.try_lock() else {
        return alone();
    };
    // SAFETY: lifetime erased only; this call waits until every index ran.
    let f: *const (dyn Fn(usize) + Sync) = unsafe { std::mem::transmute(f) };
    let job = Arc::new(Job { f, n, next: AtomicUsize::new(0), done: AtomicUsize::new(0), panicked: AtomicBool::new(false) });
    {
        let mut held = pool.job.lock().unwrap_or_else(|e| e.into_inner());
        *held = (Some(job.clone()), held.1 + 1);
        pool.posted.notify_all();
    }
    job.work();
    let mut held = pool.finished.0.lock().unwrap_or_else(|e| e.into_inner());
    while job.done.load(Ordering::Acquire) < n {
        held = pool.finished.1.wait(held).unwrap_or_else(|e| e.into_inner());
    }
    drop(held);
    // Threads that wake late find the job's indices used up.
    pool.job.lock().unwrap_or_else(|e| e.into_inner()).0 = None;
    assert!(!job.panicked.load(Ordering::Relaxed), "a pool call panicked");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_index_runs_once() {
        for n in [0usize, 1, 2, 7, 1000] {
            let hits: Vec<AtomicUsize> = (0..n).map(|_| AtomicUsize::new(0)).collect();
            for_each(n, &|i| {
                hits[i].fetch_add(1, Ordering::Relaxed);
            });
            assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1), "n {n}");
        }
    }

    /// Calls from several threads at once: each still runs all its indices.
    #[test]
    fn callers_at_once_each_finish() {
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..200 {
                        let sum = AtomicUsize::new(0);
                        for_each(50, &|i| {
                            sum.fetch_add(i, Ordering::Relaxed);
                        });
                        assert_eq!(sum.load(Ordering::Relaxed), 50 * 49 / 2);
                    }
                });
            }
        });
    }
}
