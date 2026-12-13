use crate::sync::reconcile::ReconcileReport;
use ace_core::config::AceConfig;
use dashmap::DashMap;
use notify::RecursiveMode;
use notify_debouncer_mini::{new_debouncer, DebounceEventResult};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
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
                if age <= grace {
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
}

impl WatcherHandle {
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

pub fn spawn_background_watcher(
    workspace_root: PathBuf,
    cfg: AceConfig,
    dirty: DirtyTracker,
    runner: Arc<dyn ReconcileRunner>,
) -> WatcherHandle {
    let shared = Arc::new(Shared {
        state: Mutex::new(State::default()),
        ready: Condvar::new(),
    });
    let worker = shared.clone();
    let join = std::thread::spawn(move || {
        let debounce = Duration::from_millis(cfg.sync.debounce_ms.max(300));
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
        let cb_root_resolved = cb_root
            .canonicalize()
            .unwrap_or_else(|_| cb_root.clone());
        // Filtering happens on the debouncer's thread, not the worker's: the paths arrive
        // anyway, and doing it here keeps the worker's critical section down to a move.
        let Ok(mut debouncer) = new_debouncer(debounce, move |res: DebounceEventResult| {
            let Ok(events) = res else { return };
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
            return;
        };
        if debouncer
            .watcher()
            .watch(&workspace_root, RecursiveMode::Recursive)
            .is_err()
        {
            return;
        }
        loop {
            let batch = {
                // Plain `wait`, no timeout. Both wake sources -- the debouncer's callback and
                // `signal_stop` -- take this same mutex before notifying, so the predicate below
                // cannot become true in the window between testing it and releasing the lock.
                // A timeout here would put the poll interval back under a different name, and
                // would hide a lost notification instead of surfacing it as a hang.
                let mut st = worker.state.lock().unwrap_or_else(|e| e.into_inner());
                while st.pending.is_empty() && !st.stopping {
                    st = worker
                        .ready
                        .wait(st)
                        .unwrap_or_else(|e| e.into_inner());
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
            // index`) is exactly the case worth retrying, so the failure is logged and the
            // paths stay dirty.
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
            }
        }
    });
    WatcherHandle {
        shared,
        join: Some(join),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sqlite::SqliteStore;
    use crate::sync::reconcile::reconcile_workspace;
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
}
