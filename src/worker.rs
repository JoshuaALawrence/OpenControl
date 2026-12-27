//! The single automation thread (COM apartment, UI Automation cache, input).
//!
//! Every job runs under `catch_unwind` and a deadline. A job that outlives its
//! deadline keeps its thread, because a blocked system call cannot be cancelled,
//! and a replacement thread takes over the shared queue.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// Time a job may run before its caller gets an error.
pub const DEFAULT_LIMIT: Duration = Duration::from_secs(45);

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Queued,
    Running { epoch: u64, since: Instant },
    Finished,
    Cancelled,
}

struct JobCtl {
    phase: Mutex<Phase>,
    finished: Condvar,
    abandoned: AtomicBool,
}

impl JobCtl {
    fn new() -> Self {
        JobCtl {
            phase: Mutex::new(Phase::Queued),
            finished: Condvar::new(),
            abandoned: AtomicBool::new(false),
        }
    }

    /// Claim the job for execution. False if its caller has already given up.
    fn begin(&self, epoch: u64) -> bool {
        let mut phase = lock(&self.phase);
        if *phase != Phase::Queued {
            return false;
        }
        *phase = Phase::Running {
            epoch,
            since: Instant::now(),
        };
        true
    }

    fn finish(&self) {
        *lock(&self.phase) = Phase::Finished;
        self.finished.notify_all();
    }

    /// Give up on the job. Returns the phase it was in; a queued job will never run.
    fn abandon(&self) -> Phase {
        let mut phase = lock(&self.phase);
        self.abandoned.store(true, Ordering::SeqCst);
        let was = *phase;
        if was == Phase::Queued {
            *phase = Phase::Cancelled;
        }
        was
    }

    /// Wait up to `timeout` for a running job to end; true if it did.
    fn wait_finished(&self, timeout: Duration) -> bool {
        let (phase, _) = self
            .finished
            .wait_timeout_while(lock(&self.phase), timeout, |p| {
                matches!(p, Phase::Running { .. })
            })
            .unwrap_or_else(|e| e.into_inner());
        !matches!(*phase, Phase::Running { .. })
    }
}

struct Job {
    body: Box<dyn FnOnce() + Send>,
    started: oneshot::Sender<u64>,
    ctl: Arc<JobCtl>,
}

struct Queue {
    jobs: VecDeque<Job>,
    /// Only the thread holding the current epoch may take jobs.
    epoch: u64,
    has_thread: bool,
    closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<JobCtl>>> = const { RefCell::new(None) };
}

/// True inside a job whose caller has already received a timeout or was cancelled.
/// Long jobs and input loops must stop as soon as this turns true. Always false
/// outside a worker job.
pub fn abandoned() -> bool {
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|ctl| ctl.abandoned.load(Ordering::SeqCst))
    })
}

/// Make the process per-monitor DPI aware. Must happen before the process creates
/// its first window, so every thread that creates one calls this first.
pub fn init_dpi() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    static DPI: Once = Once::new();
    DPI.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}

impl Shared {
    /// Make sure a thread serves the queue. The caller holds the queue lock.
    fn ensure_thread(self: &Arc<Self>, queue: &mut Queue) -> Result<(), String> {
        if queue.has_thread {
            return Ok(());
        }
        let shared = self.clone();
        let epoch = queue.epoch;
        std::thread::Builder::new()
            .name("cu-automation".into())
            .spawn(move || shared.serve(epoch))
            .map_err(|e| format!("could not start the automation thread: {e}"))?;
        queue.has_thread = true;
        Ok(())
    }

    fn serve(&self, epoch: u64) {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        init_dpi();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        loop {
            let job = {
                let mut queue = lock(&self.queue);
                loop {
                    if queue.epoch != epoch {
                        drop(queue);
                        // This thread was replaced. It may still own COM objects in
                        // thread-locals whose release order at thread exit is not
                        // under our control, so it parks instead of exiting.
                        loop {
                            std::thread::park();
                        }
                    }
                    if let Some(job) = queue.jobs.pop_front() {
                        break job;
                    }
                    if queue.closed {
                        return;
                    }
                    queue = self.wake.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
            };
            if !job.ctl.begin(epoch) {
                continue;
            }
            let _ = job.started.send(epoch);
            CURRENT.with(|c| *c.borrow_mut() = Some(job.ctl.clone()));
            // The body already catches panics of the job itself; this one covers a
            // panicking destructor of its result.
            let _ = catch_unwind(AssertUnwindSafe(job.body));
            CURRENT.with(|c| *c.borrow_mut() = None);
            job.ctl.finish();
        }
    }

    /// Replace the thread of `epoch` if it is still the current one.
    fn retire(self: &Arc<Self>, epoch: u64) {
        let mut queue = lock(&self.queue);
        if queue.epoch != epoch {
            return;
        }
        queue.epoch += 1;
        queue.has_thread = false;
        if let Err(e) = self.ensure_thread(&mut queue) {
            // The next submitted job tries again.
            eprintln!("opencontrol: {e}");
        }
    }
}

/// Handles a caller whose future is dropped (cancelled request) mid-call.
struct CallerGuard {
    shared: Arc<Shared>,
    ctl: Arc<JobCtl>,
    limit: Duration,
    armed: bool,
}

impl Drop for CallerGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Phase::Running { epoch, since } = self.ctl.abandon() {
            let (shared, ctl) = (self.shared.clone(), self.ctl.clone());
            let left = self.limit.saturating_sub(since.elapsed());
            let watch = std::thread::Builder::new()
                .name("cu-watch".into())
                .spawn(move || {
                    if !ctl.wait_finished(left) {
                        shared.retire(epoch);
                    }
                });
            if watch.is_err() {
                self.shared.retire(epoch);
            }
        }
    }
}

struct Handle(Arc<Shared>);

impl Drop for Handle {
    fn drop(&mut self) {
        lock(&self.0.queue).closed = true;
        self.0.wake.notify_all();
    }
}

#[derive(Clone)]
pub struct Worker {
    handle: Arc<Handle>,
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

impl Worker {
    pub fn new() -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                epoch: 0,
                has_thread: false,
                closed: false,
            }),
            wake: Condvar::new(),
        });
        if let Err(e) = shared.ensure_thread(&mut lock(&shared.queue)) {
            eprintln!("opencontrol: {e}");
        }
        Worker {
            handle: Arc::new(Handle(shared)),
        }
    }

    /// Run a blocking closure on the automation thread with the default deadline.
    pub async fn run<R, F>(&self, f: F) -> Result<R, String>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.run_for(DEFAULT_LIMIT, f).await
    }

    /// Like [`run`](Self::run) for closures that can fail, with both errors merged.
    pub async fn try_run<R, F>(&self, f: F) -> Result<R, String>
    where
        F: FnOnce() -> Result<R, String> + Send + 'static,
        R: Send + 'static,
    {
        self.run(f).await?
    }

    /// Run a blocking closure on the automation thread.
    ///
    /// `limit` bounds the execution. Waiting for earlier jobs is bounded separately
    /// by `limit` plus 10 %, so a job queued right behind one that hangs for the
    /// same limit still gets its turn on the replacement thread.
    pub async fn run_for<R, F>(&self, limit: Duration, f: F) -> Result<R, String>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let shared = &self.handle.0;
        let ctl = Arc::new(JobCtl::new());
        let (started_tx, started_rx) = oneshot::channel();
        let (result_tx, result_rx) = oneshot::channel();
        let body = Box::new(move || {
            let result = catch_unwind(AssertUnwindSafe(f)).map_err(|p| panic_text(&*p).to_string());
            let _ = result_tx.send(result);
        });
        let mut guard = CallerGuard {
            shared: shared.clone(),
            ctl: ctl.clone(),
            limit,
            armed: true,
        };
        {
            let mut queue = lock(&shared.queue);
            shared.ensure_thread(&mut queue)?;
            queue.jobs.push_back(Job {
                body,
                started: started_tx,
                ctl: ctl.clone(),
            });
        }
        shared.wake.notify_all();

        let patience = limit.saturating_add(limit / 10);
        if tokio::time::timeout(patience, started_rx).await.is_err()
            && ctl.abandon() == Phase::Queued
        {
            guard.armed = false;
            return Err(format!(
                "OpenControl was still busy with an earlier call after {:.1} s, so this call \
                 was NOT performed. Try again.",
                patience.as_secs_f64()
            ));
        }
        match tokio::time::timeout(limit, result_rx).await {
            Ok(result) => {
                guard.armed = false;
                match result {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(panic)) => Err(format!(
                        "internal error in OpenControl: {panic}. The action may be incomplete; \
                         later calls still work."
                    )),
                    Err(_) => Err("internal error: the automation job was lost".into()),
                }
            }
            Err(_) => {
                guard.armed = false;
                if let Phase::Running { epoch, .. } = ctl.abandon() {
                    shared.retire(epoch);
                }
                Err(format!(
                    "the call did not finish within {:.1} s and was abandoned; the target \
                     application is probably not responding. The action may have partly \
                     happened, so look at the screen before repeating it. Later calls still \
                     work, but element indexes from earlier calls may be gone.",
                    limit.as_secs_f64()
                ))
            }
        }
    }
}

impl Default for Worker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    const SHORT: Duration = Duration::from_millis(200);
    const LONG: Duration = Duration::from_secs(20);

    #[tokio::test]
    async fn panic_becomes_an_error_and_the_thread_survives() {
        let w = Worker::new();
        let before = w.run(|| std::thread::current().id()).await.unwrap();
        let err = w.run(|| -> i32 { panic!("boom {}", 7) }).await.unwrap_err();
        assert!(err.contains("boom 7"), "{err}");
        let after = w.run(|| std::thread::current().id()).await.unwrap();
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn panicking_result_destructor_does_not_kill_the_thread() {
        struct Bomb;
        impl Drop for Bomb {
            fn drop(&mut self) {
                if std::thread::current().name() == Some("cu-automation") {
                    panic!("drop bomb");
                }
            }
        }
        let w = Worker::new();
        let err = w
            .run_for(SHORT, || {
                std::thread::sleep(SHORT * 3);
                Bomb
            })
            .await;
        assert!(err.is_err());
        assert_eq!(w.run(|| 5).await, Ok(5));
    }

    #[tokio::test]
    async fn deadline_frees_the_caller_and_later_calls_work() {
        let w = Worker::new();
        let (release, hang) = mpsc::channel::<()>();
        let begun = Instant::now();
        let err = w
            .run_for(SHORT, move || {
                let _ = hang.recv();
            })
            .await
            .unwrap_err();
        assert!(err.contains("abandoned"), "{err}");
        assert!(begun.elapsed() < Duration::from_secs(5));
        assert_eq!(w.run_for(LONG, || 1).await, Ok(1));
        drop(release);
        assert_eq!(w.run_for(LONG, || 2).await, Ok(2));
    }

    #[tokio::test]
    async fn queued_jobs_survive_a_hang_and_run_exactly_once_in_order() {
        let w = Worker::new();
        let (release, hang) = mpsc::channel::<()>();
        let stuck = {
            let w = w.clone();
            tokio::spawn(async move {
                w.run_for(SHORT, move || {
                    let _ = hang.recv();
                })
                .await
            })
        };
        tokio::time::sleep(SHORT / 4).await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut queued = Vec::new();
        for i in 0..5 {
            let (w, order) = (w.clone(), order.clone());
            queued.push(tokio::spawn(async move {
                w.run_for(LONG, move || order.lock().unwrap().push(i)).await
            }));
            tokio::task::yield_now().await;
        }
        assert!(stuck.await.unwrap().is_err());
        for q in queued {
            q.await.unwrap().unwrap();
        }
        drop(release);
        tokio::time::sleep(SHORT).await;
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn expired_queued_job_never_runs() {
        let w = Worker::new();
        let ran = Arc::new(AtomicUsize::new(0));
        let (release, busy) = mpsc::channel::<()>();
        let blocker = {
            let w = w.clone();
            tokio::spawn(async move {
                w.run_for(LONG, move || {
                    let _ = busy.recv();
                })
                .await
            })
        };
        tokio::time::sleep(SHORT / 4).await;
        let counter = ran.clone();
        let err = w
            .run_for(SHORT, move || counter.fetch_add(1, Ordering::SeqCst))
            .await
            .unwrap_err();
        assert!(err.contains("NOT performed"), "{err}");
        release.send(()).unwrap();
        blocker.await.unwrap().unwrap();
        w.run_for(LONG, || ()).await.unwrap();
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn job_sees_that_its_caller_gave_up() {
        assert!(!abandoned());
        let w = Worker::new();
        let (tx, rx) = mpsc::channel();
        let err = w
            .run_for(SHORT, move || {
                let at_start = abandoned();
                let begun = Instant::now();
                while !abandoned() && begun.elapsed() < LONG {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let _ = tx.send((at_start, abandoned()));
            })
            .await;
        assert!(err.is_err());
        assert_eq!(rx.recv_timeout(LONG), Ok((false, true)));
        assert_eq!(w.run_for(LONG, abandoned).await, Ok(false));
    }

    #[tokio::test]
    async fn dropped_caller_abandons_the_job_and_a_hang_is_still_replaced() {
        let w = Worker::new();
        let (release, hang) = mpsc::channel::<()>();
        let (seen_tx, seen_rx) = mpsc::channel();
        let call = {
            let w = w.clone();
            tokio::spawn(async move {
                w.run_for(SHORT * 2, move || {
                    std::thread::sleep(SHORT);
                    let _ = seen_tx.send(abandoned());
                    let _ = hang.recv();
                })
                .await
            })
        };
        tokio::time::sleep(SHORT / 2).await;
        call.abort();
        assert_eq!(w.run_for(LONG, || 3).await, Ok(3));
        assert_eq!(seen_rx.recv_timeout(LONG), Ok(true));
        drop(release);
    }

    #[tokio::test]
    async fn try_run_merges_errors() {
        let w = Worker::new();
        let r: Result<(), String> = w.try_run(|| Err("inner".to_string())).await;
        assert_eq!(r, Err("inner".to_string()));
        assert_eq!(w.try_run(|| Ok(4)).await, Ok(4));
    }
}
