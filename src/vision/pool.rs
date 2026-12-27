//! Worker threads that stay parked between calls, so a search or an OCR pass does not pay
//! for starting threads.
use std::any::Any;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

/// A worker without work for this long gives the search buffers back.
const REST: Duration = Duration::from_secs(5);

type Work = dyn Fn() + Sync;

struct Job {
    work: *const Work,
    state: Mutex<State>,
    idle: Condvar,
}

struct State {
    /// How many more workers may join.
    open: usize,
    active: usize,
    finished: usize,
    panic: Option<Box<dyn Any + Send>>,
}

// SAFETY: `work` points to a `Sync` closure, and `run` does not return while a worker that
// joined the job is still inside it.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

struct Pool {
    jobs: Mutex<VecDeque<Arc<Job>>>,
    wake: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn threads() -> usize {
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

static POOL: Pool = Pool {
    jobs: Mutex::new(VecDeque::new()),
    wake: Condvar::new(),
};

/// Start the workers on first use; returns how many there are.
fn workers() -> usize {
    static WORKERS: OnceLock<usize> = OnceLock::new();
    *WORKERS.get_or_init(|| {
        (0..threads())
            .filter(|i| {
                std::thread::Builder::new()
                    .name(format!("vision-{i}"))
                    .spawn(worker)
                    .is_ok()
            })
            .count()
    })
}

fn worker() {
    let mut jobs = lock(&POOL.jobs);
    let mut rested = true;
    loop {
        let job = jobs.iter().find(|job| job.join()).cloned();
        let Some(job) = job else {
            if rested {
                jobs = POOL.wake.wait(jobs).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let wait = POOL.wake.wait_timeout(jobs, REST);
            let (guard, timeout) = wait.unwrap_or_else(PoisonError::into_inner);
            jobs = guard;
            if timeout.timed_out() {
                super::ncc::release();
                super::coarse::release();
                rested = super::ocr::release();
            }
            continue;
        };
        drop(jobs);
        job.enter();
        rested = false;
        jobs = lock(&POOL.jobs);
    }
}

impl Job {
    fn join(&self) -> bool {
        let mut s = lock(&self.state);
        let free = s.open > 0;
        if free {
            s.open -= 1;
            s.active += 1;
        }
        free
    }

    /// Run the work once; the caller must have joined.
    fn enter(&self) {
        // SAFETY: `run` waits for `active` to drop to zero before the closure goes away.
        let result = catch_unwind(AssertUnwindSafe(|| unsafe { (*self.work)() }));
        let mut s = lock(&self.state);
        s.active -= 1;
        s.finished += 1;
        // Work is handed out until none is left, so nobody new is needed after this.
        s.open = 0;
        if let Err(panic) = result {
            s.panic.get_or_insert(panic);
        }
        if s.active == 0 {
            self.idle.notify_all();
        }
    }
}

/// Call `work` on up to `limit` threads at once and wait for all of them. `work` must take
/// its tasks from a shared counter and return when none is left. With `help` the calling
/// thread is one of them; without, it only waits, and the result is an error if there is
/// no worker to do the job.
pub fn run(limit: usize, help: bool, work: &(dyn Fn() + Sync)) -> Result<(), String> {
    let workers = workers();
    if workers == 0 && !help {
        return Err("no worker thread could be started".into());
    }
    let joined = usize::from(help);
    let open = limit.max(1).saturating_sub(joined).min(workers);
    // SAFETY: only the lifetime changes; see `enter`.
    let work: *const Work =
        unsafe { std::mem::transmute::<&(dyn Fn() + Sync), &'static Work>(work) };
    let job = Arc::new(Job {
        work,
        state: Mutex::new(State {
            open,
            active: joined,
            finished: 0,
            panic: None,
        }),
        idle: Condvar::new(),
    });
    if open > 0 {
        lock(&POOL.jobs).push_back(job.clone());
        for _ in 0..open {
            POOL.wake.notify_one();
        }
    }
    if help {
        job.enter();
    }
    let mut s = lock(&job.state);
    while s.active > 0 || s.finished == 0 {
        s = job.idle.wait(s).unwrap_or_else(PoisonError::into_inner);
    }
    let panic = s.panic.take();
    drop(s);
    if open > 0 {
        lock(&POOL.jobs).retain(|j| !Arc::ptr_eq(j, &job));
    }
    match panic {
        Some(panic) => resume_unwind(panic),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn count(limit: usize, help: bool, tasks: usize) -> usize {
        let (next, done) = (AtomicUsize::new(0), AtomicUsize::new(0));
        run(limit, help, &|| {
            while next.fetch_add(1, Ordering::Relaxed) < tasks {
                done.fetch_add(1, Ordering::Relaxed);
            }
        })
        .unwrap();
        done.into_inner()
    }

    #[test]
    fn every_task_runs_before_return_even_with_several_callers() {
        std::thread::scope(|s| {
            for caller in 0..4 {
                s.spawn(move || {
                    for round in 0..200 {
                        let tasks = round % 37;
                        assert_eq!(count(1 + round % 9, caller % 2 == 0, tasks), tasks);
                    }
                });
            }
        });
    }

    #[test]
    fn a_panic_reaches_the_caller_and_the_pool_survives() {
        for help in [true, false] {
            let caught = catch_unwind(|| run(3, help, &|| panic!("boom")));
            assert_eq!(*caught.unwrap_err().downcast::<&str>().unwrap(), "boom");
            assert_eq!(count(4, help, 100), 100);
        }
    }

    #[test]
    fn work_may_start_more_work() {
        let total = AtomicUsize::new(0);
        let next = AtomicUsize::new(0);
        run(4, true, &|| {
            while next.fetch_add(1, Ordering::Relaxed) < 8 {
                total.fetch_add(count(4, true, 10), Ordering::Relaxed);
            }
        })
        .unwrap();
        assert_eq!(total.into_inner(), 80);
    }
}
