use crate::sync::reconcile::ReconcileReport;
use ace_core::config::AceConfig;
use dashmap::DashMap;
use notify::RecursiveMode;
use notify_debouncer_mini::{new_debouncer, DebounceEventResult};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct DirtyTracker {
    dirty: Arc<DashMap<String, Instant>>,
    revision: Arc<AtomicU64>,
}

impl DirtyTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub fn mark_dirty(&self, rel_path: String) {
        self.dirty.insert(rel_path, Instant::now());
    }

    pub fn clear_all_older_than(&self, cutoff: Instant) {
        self.dirty.retain(|_, ts| *ts > cutoff);
    }

    pub fn len(&self) -> usize {
        self.dirty.len()
    }

    pub fn is_empty(&self) -> bool {
        self.dirty.is_empty()
    }

    pub fn staleness_banner(&self, hit_paths: &[String], grace: Duration) -> Option<String> {
        let now = Instant::now();
        let mut stale_msgs = Vec::new();
        for p in hit_paths {
            if let Some(ts) = self.dirty.get(p) {
                let age = now.saturating_duration_since(*ts);
                // `grace` absorbs the debounce-and-reconcile window: a change that just
                // arrived is being processed right now, so warning about it is noise. A
                // dirty entry *older* than the grace is a change the watcher has not
                // managed to reconcile -- the genuinely stale case this banner exists for.
                // The comparison used to be inverted: it warned about in-flight changes
                // and stayed silent about the ones stuck in `dirty` for minutes.
                if age > grace {
                    stale_msgs.push(format!("{} (modified {:.1}s ago)", p, age.as_secs_f32()));
                }
            }
        }
        if stale_msgs.is_empty() {
            None
        } else {
            Some(format!(
                "[STALE WARNING: {} re-indexing; read file directly for latest edits]",
                stale_msgs.join(", ")
            ))
        }
    }
}

/// Everything the worker and its callers need to talk to each other.
///
/// The worker must wake for two unrelated reasons -- a file changed, or the session is shutting
/// down -- and `mpsc::recv_timeout` can only be woken by one of them. The old code faked the
/// second by polling every 200 ms, which meant a session that closed 1 ms after spawning a
/// watcher still paid the full interval in `WatcherHandle::stop`.
///
/// A condition variable makes both wake-ups immediate. It also removes a class of bug that a
/// bare `AtomicBool` cannot: the stop flag and the pending queue live behind the *same* mutex,
/// so a signal can never land in the window between the worker's predicate check and its wait.
/// Setting the flag outside the lock would leave exactly that window open.
struct Shared {
    state: Mutex<State>,
    ready: Condvar,
}

#[derive(Default)]
struct State {
    /// Relative paths of changed files that have not been reconciled yet. Filled by the
    /// debouncer's callback thread, drained by the worker.
    pending: Vec<String>,
    stopping: bool,
}

pub struct WatcherHandle {
    shared: Arc<Shared>,
    join: Option<std::thread::JoinHandle<()>>,
    healthy: Arc<AtomicBool>,
}

impl WatcherHandle {
    /// False when the platform watcher could not be created or could not watch the
    /// workspace. In that state the worker exits and no further file events will be
    /// reconciled until the session restarts, so callers must not report "fresh".
    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    /// Synchronous shutdown: signal, then wait for the worker to actually exit. Use this when the
    /// caller needs the thread gone before continuing (e.g. before replacing the index file).
    /// Plain `drop` is the cheap path and deliberately does not wait.
    ///
    /// Because the worker is woken by the signal rather than by a timer, an idle join completes
    /// in microseconds. The only thing that can make it slow is a reconcile already in flight.
    pub fn stop(mut self) {
        self.signal_stop();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }

    /// Sets the flag and notifies while holding the lock.
    ///
    /// The order matters: the worker tests `stopping` and releases the mutex inside `wait` as a
    /// single atomic step, so a stop that acquires the lock first is observed before the worker
    /// ever sleeps.
    fn signal_stop(&self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.stopping = true;
        self.shared.ready.notify_all();
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.signal_stop();
        // Deliberately no `join`. The worker may be in the middle of a reconcile, and joining
        // would hand that latency to whoever dropped the handle. Detaching is safe: the stop
        // flag is checked before the reconcile is dispatched, so a worker that has not started
        // reconciling will never write. What used to make this costly was the 200 ms poll
        // interval -- the detached thread would spin on it before noticing the flag. Now the
        // notification lands immediately and it exits on the same wake-up.
        self.join.take();
    }
}

/// Where the watcher sends its reconciles.
///
/// The watcher no longer owns a write connection. Production hands in the
/// session's single-writer queue (PRD §4.1), so a background reconcile and a
/// tool-call write can never race for the SQLite lock from two connections in
/// one process. `Err` keeps the affected paths dirty: the stale banner stays
/// truthful and the next event retries the change.
pub trait ReconcileRunner: Send + Sync + 'static {
    fn run(&self) -> Result<ReconcileReport, String>;
}

/// Backoff schedule when a background reconcile fails (e.g. another process
/// holds the SQLite write lock). Idle/healthy sessions never use a timeout
/// (invariant §8-11); the timer only activates while a failed batch is waiting
/// to be retried, and `signal_stop` still interrupts it immediately.
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);

pub fn spawn_background_watcher(
    workspace_root: PathBuf,
    cfg: AceConfig,
    dirty: DirtyTracker,
    runner: Arc<dyn ReconcileRunner>,
) -> WatcherHandle {
    let full_stat_interval = Duration::from_secs(cfg.sync.full_stat_reconcile_secs);
    spawn_background_watcher_with_backoff(
        workspace_root,
        cfg,
        dirty,
        runner,
        INITIAL_RETRY_BACKOFF,
        MAX_RETRY_BACKOFF,
        full_stat_interval,
    )
}

fn spawn_background_watcher_with_backoff(
    workspace_root: PathBuf,
    cfg: AceConfig,
    dirty: DirtyTracker,
    runner: Arc<dyn ReconcileRunner>,
    initial_retry_backoff: Duration,
    max_retry_backoff: Duration,
    full_stat_interval: Duration,
) -> WatcherHandle {
    let shared = Arc::new(Shared {
        state: Mutex::new(State::default()),
        ready: Condvar::new(),
    });
    let worker = shared.clone();
    let healthy = Arc::new(AtomicBool::new(true));
    let worker_healthy = healthy.clone();
    let panic_healthy = worker_healthy.clone();
    let join = std::thread::spawn(move || {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            worker_main(
                workspace_root,
                cfg,
                dirty,
                runner,
                worker,
                worker_healthy,
                initial_retry_backoff,
                max_retry_backoff,
                full_stat_interval,
            );
        }));
        if outcome.is_err() {
            eprintln!("[ERR_WATCHER] the watcher worker panicked; incremental updates stopped");
            panic_healthy.store(false, Ordering::Release);
        }
    });
    WatcherHandle {
        shared,
        join: Some(join),
        healthy,
    }
}

#[allow(clippy::too_many_arguments)]
fn worker_main(
    workspace_root: PathBuf,
    cfg: AceConfig,
    dirty: DirtyTracker,
    runner: Arc<dyn ReconcileRunner>,
    worker: Arc<Shared>,
    worker_healthy: Arc<AtomicBool>,
    initial_retry_backoff: Duration,
    max_retry_backoff: Duration,
    full_stat_interval: Duration,
) {
    let raw_debounce = Duration::from_millis(cfg.sync.debounce_ms.max(300));
    // `notify-debouncer-mini` computes `event.update + timeout`; an unreachable timeout
    // overflows `Instant` and panics its thread, which would silently stop event delivery
    // while `is_healthy()` stayed true. Fall back to the default debounce instead.
    let debounce = if Instant::now().checked_add(raw_debounce).is_some() {
        raw_debounce
    } else {
        eprintln!(
            "[WARN_WATCHER] sync.debounce_ms={} is unreachable on this clock; using 1800 ms",
            cfg.sync.debounce_ms
        );
        Duration::from_millis(1800)
    };
    let producer = worker.clone();
    let cb_root = workspace_root.clone();
    // The platform watcher reports *resolved* paths, so any symlink in the workspace path
    // makes `strip_prefix` fail and the event disappears. On macOS this is the normal case,
    // not an edge one: `std::env::temp_dir()` is `/var/folders/...`, which is really
    // `/private/var/folders/...`, so a workspace under `$TMPDIR` got no incremental updates
    // at all -- every event was silently dropped, and the 200 ms poll that this replaced
    // never noticed because it only ever looked at the channel. Resolving the prefix once,
    // here, costs one syscall per session; resolving `ev.path` instead would cost one per
    // event.
    let cb_root_resolved = cb_root.canonicalize().unwrap_or_else(|_| cb_root.clone());
    // The callback outlives the setup branches below, so it needs its own handle on the
    // health flag rather than borrowing the one `worker_healthy` still owns.
    let cb_healthy = worker_healthy.clone();
    // Filtering happens on the debouncer's thread, not the worker's: the paths arrive
    // anyway, and doing it here keeps the worker's critical section down to a move.
    let Ok(mut debouncer) = new_debouncer(debounce, move |res: DebounceEventResult| {
        let events = match res {
            Ok(events) => events,
            Err(err) => {
                // The platform backend died mid-session (as opposed to failing at
                // creation, which the branches below handle). Dropping the error made
                // the watcher look alive while delivering nothing, and the only
                // symptom was the revision counter never moving again. Erring on the
                // conservative side: one transient error also trips the flag, which
                // over-warns but never misses a real death.
                eprintln!("[ERR_WATCHER] the platform event backend stopped delivering: {err}");
                cb_healthy.store(false, Ordering::Release);
                return;
            }
        };
        let mut arrived = Vec::new();
        for ev in events {
            if let Ok(rel) = ev
                .path
                .strip_prefix(&cb_root)
                .or_else(|_| ev.path.strip_prefix(&cb_root_resolved))
            {
                let s = rel.to_string_lossy().replace('\\', "/");
                // Component match, not a `.local-ace/` prefix test: an event on the
                // directory itself carries no trailing slash, so writing the WAL (which
                // bumps `.local-ace`'s mtime) used to look like a source change and
                // re-trigger this branch.
                if !s.is_empty() && !crate::sync::reconcile::is_ignored_rel_path(&s) {
                    arrived.push(s);
                }
            }
        }
        if arrived.is_empty() {
            return;
        }
        let mut st = producer.state.lock().unwrap_or_else(|e| e.into_inner());
        st.pending.extend(arrived);
        // Notify under the lock. The worker's `is_empty`/`stopping` test and its `wait`
        // release are the same critical section, so a push that lands first is seen rather
        // than lost -- which is the failure mode that would silently delay a reconcile
        // until the watchdog fired.
        producer.ready.notify_one();
    }) else {
        eprintln!("[ERR_WATCHER] could not create the file debouncer");
        worker_healthy.store(false, Ordering::Release);
        return;
    };
    if let Err(e) = debouncer
        .watcher()
        .watch(&workspace_root, RecursiveMode::Recursive)
    {
        eprintln!(
            "[ERR_WATCHER] could not watch {}: {e}",
            workspace_root.display()
        );
        worker_healthy.store(false, Ordering::Release);
        return;
    }
    let mut retry_backoff: Option<Duration> = None;
    let mut retry_at: Option<Instant> = None;
    // Full stat-reconcile cadence: a watcher backend can be healthy and still deliver
    // nothing (the platform silently drops the queue). The periodic pass re-runs the
    // reconcile -- a no-change reconcile writes nothing (invariant §8-10) -- so a
    // dropped event is caught within one cadence instead of surfacing only as a
    // revision that never moves. Reset after every run so back-to-back events do not
    // shorten the interval; `Duration::ZERO` disables it.
    let mut full_at: Option<Instant> = if full_stat_interval.is_zero() {
        None
    } else {
        // A huge configured interval (e.g. u64::MAX seconds) overflows `Instant` and
        // panics the worker; an unreachable deadline is equivalent to no periodic pass.
        Instant::now().checked_add(full_stat_interval)
    };
    loop {
        let batch = {
            // Plain `wait` with no timeout whenever no deadline is scheduled (invariant
            // §8-11). Only a failed reconcile (`retry_at`) or a due full pass
            // (`full_at`) bounds the sleep, and both still wake immediately on new
            // events or `signal_stop` under the same mutex.
            let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
            while st.pending.is_empty() && !st.stopping {
                let deadline = retry_at.into_iter().chain(full_at).min();
                match deadline {
                    None => {
                        st = worker.ready.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    Some(deadline) => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        let (guard, timeout) = worker
                            .ready
                            .wait_timeout(st, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        st = guard;
                        if timeout.timed_out() {
                            break;
                        }
                    }
                }
            }
            if st.stopping {
                break;
            }
            std::mem::take(&mut st.pending)
        };
        for rel in batch {
            dirty.mark_dirty(rel);
        }
        // Re-checked after the batch is taken and without holding the lock, so a stop that
        // arrives while the paths are being marked still skips the reconcile. Without this
        // the flag would only be honoured between iterations.
        {
            let st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.stopping {
                break;
            }
        }
        let cutoff = Instant::now();
        // A failed reconcile must not clear the dirty set. Clearing it drops the stale
        // banner, lets the search cache memoise answers computed from the pre-failure index,
        // and -- because the paths were already marked clean -- never retries the change. A
        // transient failure (another process holding the write lock during `local-ace
        // index`) is scheduled for exponential-backoff retry so it recovers automatically
        // even if no further file events arrive.
        let committed = match runner.run() {
            Ok(rep) => {
                if rep.added_or_updated > 0 || rep.deleted > 0 {
                    dirty.bump_revision();
                }
                true
            }
            Err(e) => {
                eprintln!("[ERR_RECONCILE] watcher reconcile failed: {}", e);
                false
            }
        };
        if committed {
            dirty.clear_all_older_than(cutoff);
            retry_backoff = None;
            retry_at = None;
        } else {
            let next_delay = match retry_backoff {
                None => initial_retry_backoff.min(max_retry_backoff),
                Some(prev) => prev.saturating_mul(2).min(max_retry_backoff),
            };
            retry_backoff = Some(next_delay);
            retry_at = Instant::now().checked_add(next_delay);
        }
        // Every run -- committed or failed -- just walked the workspace, so the next
        // periodic pass starts a full cadence from now instead of firing right after
        // a burst of events.
        if !full_stat_interval.is_zero() {
            full_at = Instant::now().checked_add(full_stat_interval);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sqlite::SqliteStore;
    use crate::sync::reconcile::reconcile_workspace;
    use std::sync::atomic::AtomicUsize;
    use std::time::SystemTime;

    fn temp_workspace(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ace_watcher_{}_{}_{}",
            name,
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join(".local-ace")).unwrap();
        dir
    }

    /// Test-only runner that reopens the store per pass. The production runner
    /// is the session's single-writer queue, which lives in the CLI crate.
    struct DirectRunner {
        db_path: PathBuf,
        root: PathBuf,
    }

    impl ReconcileRunner for DirectRunner {
        fn run(&self) -> Result<ReconcileReport, String> {
            let mut store = SqliteStore::open(&self.db_path).map_err(|e| format!("{:#}", e))?;
            reconcile_workspace(&mut store, &self.root, &AceConfig::default())
                .map_err(|e| format!("{:#}", e))
        }
    }

    /// Runner that fails `fail_times` times before succeeding, used to pin
    /// automatic retry without any follow-up filesystem event.
    struct FlakyRunner {
        attempts: Arc<AtomicUsize>,
        fail_times: usize,
    }

    impl ReconcileRunner for FlakyRunner {
        fn run(&self) -> Result<ReconcileReport, String> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.fail_times {
                Err(format!("transient lock failure #{}", n + 1))
            } else {
                Ok(ReconcileReport {
                    added_or_updated: 1,
                    deleted: 0,
                    unchanged: 0,
                    total_chunks: 1,
                })
            }
        }
    }

    /// Runner that only counts invocations: the periodic-pass tests care about *when*
    /// the reconcile fires, not what it does.
    struct CountingRunner {
        runs: Arc<AtomicUsize>,
    }

    impl ReconcileRunner for CountingRunner {
        fn run(&self) -> Result<ReconcileReport, String> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(ReconcileReport {
                added_or_updated: 0,
                deleted: 0,
                unchanged: 0,
                total_chunks: 0,
            })
        }
    }

    fn spawn_for(dir: &std::path::Path, dirty: DirtyTracker) -> WatcherHandle {
        let root = dir.to_path_buf();
        let runner = DirectRunner {
            db_path: dir.join(".local-ace").join("index.db"),
            root: root.clone(),
        };
        spawn_background_watcher(root, AceConfig::default(), dirty, Arc::new(runner))
    }

    /// The worker used to wake on a 200 ms timer, so `stop()` paid up to a full interval of dead
    /// time even when there was nothing to do -- 92% of a short `serve` round trip. It now wakes
    /// on the signal itself.
    ///
    /// The sleep is the part that makes this a test rather than a coin flip: the worker enters
    /// `recv_timeout`/`wait` within a few ms of spawning, so by t=30 ms the old code had roughly
    /// 170 ms of timer left, which no amount of scheduling luck gets under the 100 ms bound.
    #[test]
    fn test_stop_does_not_wait_for_a_poll_interval() {
        let dir = temp_workspace("stop_fast");
        let handle = spawn_for(&dir, DirtyTracker::new());
        std::thread::sleep(Duration::from_millis(30));

        let t = Instant::now();
        handle.stop();
        let elapsed = t.elapsed();

        assert!(
            elapsed < Duration::from_millis(100),
            "stop() took {:?}; the worker is still waking on a timer",
            elapsed
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The other half: a change that arrives while the worker is *asleep* has to wake it through
    /// the condition variable. A lost notification would not be caught by the watchdog inside
    /// this test's budget -- the watchdog is 5 s -- so a missed `notify` fails here as a timeout
    /// rather than passing as a slow-but-correct index.
    #[test]
    fn test_a_change_wakes_a_waiting_worker() {
        let dir = temp_workspace("wake");
        let dirty = DirtyTracker::new();
        let handle = spawn_for(&dir, dirty.clone());
        // The change must land while the worker is parked, not before it starts.
        std::thread::sleep(Duration::from_millis(100));

        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while dirty.revision() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let revision = dirty.revision();
        handle.stop();

        assert!(
            revision > 0,
            "the written file never reached the index: the worker was not woken"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Previously, a failed reconcile left `dirty` set and went straight back
    /// into an unbounded `Condvar::wait`, so if no further file edits arrived
    /// the workspace stayed stale forever. Backoff retry must recover on its own.
    #[test]
    fn test_a_failed_reconcile_retries_with_backoff_without_new_events() {
        let dir = temp_workspace("retry_backoff");
        let dirty = DirtyTracker::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let runner = Arc::new(FlakyRunner {
            attempts: attempts.clone(),
            fail_times: 2,
        });
        let handle = spawn_background_watcher_with_backoff(
            dir.clone(),
            AceConfig::default(),
            dirty.clone(),
            runner,
            Duration::from_millis(20),
            Duration::from_millis(100),
            Duration::ZERO,
        );
        std::thread::sleep(Duration::from_millis(100));

        // Single write: must trigger attempt 1 (Err), then auto-retry 2 (Err) and 3 (Ok).
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while (dirty.revision() == 0 || !dirty.is_empty()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let rev = dirty.revision();
        let still_dirty = !dirty.is_empty();
        let total_attempts = attempts.load(Ordering::SeqCst);
        handle.stop();

        assert!(
            total_attempts >= 3,
            "expected at least 3 attempts (2 failures + 1 success), got {}",
            total_attempts
        );
        assert!(rev > 0, "revision must bump once retry succeeds");
        assert!(!still_dirty, "dirty set must clear once retry succeeds");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `stop()` must still interrupt a worker parked inside a long retry backoff
    /// immediately (invariant §8-11).
    #[test]
    fn test_stop_wakes_immediately_during_retry_backoff() {
        let dir = temp_workspace("stop_in_backoff");
        let dirty = DirtyTracker::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let runner = Arc::new(FlakyRunner {
            attempts: attempts.clone(),
            fail_times: 100,
        });
        let handle = spawn_background_watcher_with_backoff(
            dir.clone(),
            AceConfig::default(),
            dirty,
            runner,
            Duration::from_secs(30),
            Duration::from_secs(30),
            Duration::ZERO,
        );
        std::thread::sleep(Duration::from_millis(100));

        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while attempts.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            attempts.load(Ordering::SeqCst) >= 1,
            "first attempt must have run"
        );

        let t = Instant::now();
        handle.stop();
        let elapsed = t.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "stop() took {:?}; backoff wait was not interrupted promptly",
            elapsed
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A watcher backend can be alive yet deliver nothing at all -- the platform
    /// silently drops the queue and `is_healthy` stays true. The periodic full stat
    /// pass must run the reconcile on its own cadence, with no file event ever
    /// arriving; this is the only path that catches the silent-loss case.
    #[test]
    fn test_a_full_stat_reconcile_runs_without_any_file_event() {
        let dir = temp_workspace("full_stat");
        let runs = Arc::new(AtomicUsize::new(0));
        let runner = Arc::new(CountingRunner { runs: runs.clone() });
        let handle = spawn_background_watcher_with_backoff(
            dir.clone(),
            AceConfig::default(),
            DirtyTracker::new(),
            runner,
            INITIAL_RETRY_BACKOFF,
            MAX_RETRY_BACKOFF,
            Duration::from_millis(150),
        );
        // Two cadences must elapse with zero events delivered.
        std::thread::sleep(Duration::from_millis(700));
        let t = Instant::now();
        handle.stop();
        let stop_elapsed = t.elapsed();
        let total = runs.load(Ordering::SeqCst);
        assert!(
            total >= 2,
            "expected >= 2 periodic passes without any file event, got {total}"
        );
        assert!(
            stop_elapsed < Duration::from_millis(500),
            "stop() took {stop_elapsed:?}; the periodic timer made shutdown slow"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `full_stat_reconcile_secs = 0` must disable the periodic pass outright: the
    /// worker parks on the un-timed wait and no reconcile happens without an event.
    #[test]
    fn test_a_zero_full_stat_interval_never_reconciles_on_its_own() {
        let dir = temp_workspace("full_stat_off");
        let runs = Arc::new(AtomicUsize::new(0));
        let runner = Arc::new(CountingRunner { runs: runs.clone() });
        let handle = spawn_background_watcher_with_backoff(
            dir.clone(),
            AceConfig::default(),
            DirtyTracker::new(),
            runner,
            INITIAL_RETRY_BACKOFF,
            MAX_RETRY_BACKOFF,
            Duration::ZERO,
        );
        std::thread::sleep(Duration::from_millis(500));
        handle.stop();
        assert_eq!(
            runs.load(Ordering::SeqCst),
            0,
            "no reconcile may run with the periodic pass disabled and no events"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_a_watcher_that_cannot_watch_reports_unhealthy() {
        let dir = temp_workspace("unhealthy");
        let missing = dir.join("does_not_exist");
        let runner: Arc<dyn ReconcileRunner> = Arc::new(DirectRunner {
            db_path: dir.join(".local-ace").join("index.db"),
            root: dir.clone(),
        });
        let handle =
            spawn_background_watcher(missing, AceConfig::default(), DirtyTracker::new(), runner);
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.is_healthy() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !handle.is_healthy(),
            "a watch registration failure must be visible, not a silent dead worker"
        );
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_a_healthy_watcher_reports_healthy() {
        let dir = temp_workspace("healthy");
        let runner: Arc<dyn ReconcileRunner> = Arc::new(DirectRunner {
            db_path: dir.join(".local-ace").join("index.db"),
            root: dir.clone(),
        });
        let handle = spawn_background_watcher(
            dir.clone(),
            AceConfig::default(),
            DirtyTracker::new(),
            runner,
        );
        assert!(handle.is_healthy(), "a new watcher must start healthy");
        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runner that panics inside `run`, simulating an unexpected panic in the worker thread.
    struct PanickingRunner;

    impl ReconcileRunner for PanickingRunner {
        fn run(&self) -> Result<ReconcileReport, String> {
            panic!("simulated reconcile panic");
        }
    }

    /// A huge `full_stat_reconcile_secs` overflows `Instant + Duration`. The worker used to
    /// panic before it ever waited for events, while `is_healthy()` still reported true.
    #[test]
    fn test_an_overflowing_full_stat_interval_does_not_kill_the_worker() {
        let dir = temp_workspace("full_stat_overflow");
        let runs = Arc::new(AtomicUsize::new(0));
        let runner = Arc::new(CountingRunner { runs: runs.clone() });
        let handle = spawn_background_watcher_with_backoff(
            dir.clone(),
            AceConfig::default(),
            DirtyTracker::new(),
            runner,
            INITIAL_RETRY_BACKOFF,
            MAX_RETRY_BACKOFF,
            Duration::from_secs(u64::MAX),
        );
        std::thread::sleep(Duration::from_millis(100));

        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while runs.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let total = runs.load(Ordering::SeqCst);
        handle.stop();

        assert!(
            total >= 1,
            "the worker must survive an unreachable periodic deadline and still process events"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// If the worker thread panics it stops reconciling for good, so `is_healthy()` must turn
    /// false instead of leaving the session believing incremental updates are still running.
    #[test]
    fn test_a_panicking_reconcile_marks_the_watcher_unhealthy() {
        let dir = temp_workspace("panic_unhealthy");
        let handle = spawn_background_watcher_with_backoff(
            dir.clone(),
            AceConfig::default(),
            DirtyTracker::new(),
            Arc::new(PanickingRunner),
            INITIAL_RETRY_BACKOFF,
            MAX_RETRY_BACKOFF,
            Duration::ZERO,
        );
        std::thread::sleep(Duration::from_millis(100));

        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.is_healthy() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let healthy = handle.is_healthy();
        handle.stop();

        assert!(
            !healthy,
            "a worker that panicked is no longer reconciling and must not report healthy"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The grace window exists to absorb the debounce-and-reconcile pass that is still in
    /// flight, not to hide entries stuck in `dirty`. The comparison used to be inverted:
    /// the banner fired for fresh changes and never for the stale ones it was built for.
    #[test]
    fn test_a_stale_banner_reports_only_changes_older_than_the_grace_window() {
        let dirty = DirtyTracker::new();
        dirty.mark_dirty("src/lib.rs".to_string());
        // A change younger than the grace window is being processed right now: no warning.
        assert!(
            dirty
                .staleness_banner(&["src/lib.rs".to_string()], Duration::from_secs(3600))
                .is_none(),
            "a change inside the grace window is in-flight, not stale"
        );
        // The same entry with no grace window is stale news and must be reported. The sleep
        // guarantees a strictly positive age even on coarse monotonic clocks.
        std::thread::sleep(Duration::from_millis(2));
        assert!(
            dirty
                .staleness_banner(&["src/lib.rs".to_string()], Duration::ZERO)
                .is_some(),
            "a dirty entry older than the grace window must raise the banner"
        );
    }
}
