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
                            if !s.starts_with(".local-ace/") && !s.starts_with(".git/") && !s.starts_with("target/") {
                                dirty.mark_dirty(s);
                                touched = true;
                            }
                        }
                    }
                    if touched {
                        let cutoff = Instant::now();
                        if let Ok(mut store) = SqliteStore::open(&db_path) {
                            if let Ok(rep) = reconcile_workspace(&mut store, &workspace_root, &cfg) {
                                if rep.added_or_updated > 0 || rep.deleted > 0 {
                                    dirty.bump_revision();
                                }
                            }
                        }
                        dirty.clear_all_older_than(cutoff);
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
