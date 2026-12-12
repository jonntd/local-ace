use crate::storage::sqlite::SqliteStore;
use crate::sync::reconcile::reconcile_workspace;
use ace_core::config::AceConfig;
use dashmap::DashMap;
use notify::RecursiveMode;
use notify_debouncer_mini::new_debouncer;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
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

pub struct WatcherHandle {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl WatcherHandle {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

pub fn spawn_background_watcher(
    workspace_root: PathBuf,
    db_path: PathBuf,
    cfg: AceConfig,
    dirty: DirtyTracker,
) -> WatcherHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let join = std::thread::spawn(move || {
        let (tx, rx) = std::sync::mpsc::channel();
        let debounce = Duration::from_millis(cfg.sync.debounce_ms.max(300));
        let Ok(mut debouncer) = new_debouncer(debounce, tx) else {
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
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Ok(events)) => {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let mut touched = false;
                    for ev in events {
                        if let Ok(rel) = ev.path.strip_prefix(&workspace_root) {
                            let s = rel.to_string_lossy().replace('\\', "/");
                            // Component match, not a `.local-ace/` prefix test: an event on the
                            // directory itself carries no trailing slash, so writing the WAL
                            // (which bumps `.local-ace`'s mtime) used to look like a source
                            // change and re-trigger this branch.
                            if !s.is_empty() && !crate::sync::reconcile::is_ignored_rel_path(&s) {
                                dirty.mark_dirty(s);
                                touched = true;
                            }
                        }
                    }
                    if touched {
                        let cutoff = Instant::now();
                        // A failed reconcile must not clear the dirty set. Clearing it drops the
                        // stale banner, lets the search cache memoise answers computed from the
                        // pre-failure index, and -- because the paths were already marked clean
                        // -- never retries the change. A contended write (SQLITE_BUSY while
                        // `local-ace index` holds the lock) is exactly the transient case worth
                        // retrying, so the failure is logged and the paths stay dirty.
                        let committed = match SqliteStore::open(&db_path) {
                            Ok(mut store) => match reconcile_workspace(&mut store, &workspace_root, &cfg) {
                                Ok(rep) => {
                                    if rep.added_or_updated > 0 || rep.deleted > 0 {
                                        dirty.bump_revision();
                                    }
                                    true
                                }
                                Err(e) => {
                                    eprintln!("[ERR_RECONCILE] watcher reconcile failed: {:#}", e);
                                    false
                                }
                            },
                            Err(e) => {
                                eprintln!("[ERR_RECONCILE] watcher could not open the index: {:#}", e);
                                false
                            }
                        };
                        if committed {
                            dirty.clear_all_older_than(cutoff);
                        }
                    }
                }
                Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    WatcherHandle {
        stop,
        join: Some(join),
    }
}
