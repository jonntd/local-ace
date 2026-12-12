use crate::storage::sqlite::SqliteStore;
use ace_core::config::GitConfig;
use ace_core::error::{AceError, AceResult};
use rusqlite::params;
use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Default)]
pub struct GitScanReport {
    pub commits_scanned: usize,
    pub decisions_recorded: usize,
    pub cochange_pairs: usize,
}

/// Upper bound on paths collected for one commit. A commit touching more than this is a
/// mass reformat or a vendored drop; its co-change pairs would be noise anyway.
const MAX_PATHS_PER_COMMIT: usize = 512;

pub fn classify_decision(subject: &str) -> Option<&'static str> {
    let lower = subject.to_ascii_lowercase();
    if lower.starts_with("revert") || lower.contains("revert \"") {
        Some("revert")
    } else if lower.contains("breaking") || lower.contains("!:") {
        Some("breaking")
    } else if lower.starts_with("fix") || lower.contains("hotfix") || lower.contains("bugfix") {
        Some("fix")
    } else if lower.starts_with("refactor") || lower.starts_with("perf") {
        Some("refactor")
    } else {
        None
    }
}

/// Opens the repository without spawning `git`.
///
/// The PRD requires a pure-Rust implementation with no subprocess; shelling out to `git`
/// also made the scanner fail on machines without a git binary on `PATH`.
fn open_repo(workspace_root: &Path) -> Option<gix::Repository> {
    if !workspace_root.join(".git").exists() {
        return None;
    }
    gix::open(workspace_root).ok()
}

pub fn scan_git_history(
    store: &mut SqliteStore,
    workspace_root: &Path,
    cfg: &GitConfig,
) -> AceResult<GitScanReport> {
    if !cfg.enabled {
        return Ok(GitScanReport::default());
    }
    let Some(repo) = open_repo(workspace_root) else {
        return Ok(GitScanReport::default());
    };
    let Ok(head) = repo.head_id() else {
        // Unborn HEAD: a freshly initialised repository with no commits.
        return Ok(GitScanReport::default());
    };

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as f64;
    let half_life_secs = (cfg.cochange_half_life_days.max(1.0)) * 86400.0;

    let mut report = GitScanReport::default();
    let mut cochange: HashMap<(String, String), (usize, f64)> = HashMap::new();

    let tx = store
        .conn_mut()
        .transaction()
        .map_err(|e| AceError::Storage(e.to_string()))?;
    tx.execute("DELETE FROM git_cochange", [])
        .map_err(|e| AceError::Storage(e.to_string()))?;

    let walk = repo
        .rev_walk([head.detach()])
        .all()
        .map_err(|e| AceError::Internal(format!("git revwalk failed: {e}")))?;

    for info in walk.take(cfg.max_commits_scan) {
        let Ok(info) = info else { continue };
        let Ok(commit) = info.object() else { continue };
        // Mirrors `git log --no-merges`.
        if commit.parent_ids().count() > 1 {
            continue;
        }

        let hash = commit.id().to_string();
        let ts = commit.time().map(|t| t.seconds).unwrap_or(0);
        let subject = commit
            .message_raw()
            .map(|m| {
                let text = String::from_utf8_lossy(m);
                text.lines().next().unwrap_or_default().trim().to_string()
            })
            .unwrap_or_default();

        let Ok(new_tree) = commit.tree() else { continue };
        let old_tree = commit
            .parent_ids()
            .next()
            .and_then(|pid| repo.find_commit(pid).ok())
            .and_then(|parent| parent.tree().ok());

        let mut files: Vec<String> = Vec::new();
        let mut overflow = false;
        if let Err(e) = walk_tree(&repo, old_tree.as_ref(), &new_tree, "", &mut files, &mut overflow)
        {
            tracing::warn!("tree diff failed for {}: {}", hash, e);
            continue;
        }
        if overflow {
            // Too large to be a meaningful co-change signal; still usable for decisions.
            files.clear();
        }

        report.commits_scanned += 1;

        if let Some(dtype) = classify_decision(&subject) {
            tx.execute(
                "INSERT OR REPLACE INTO git_decisions(commit_hash, author_time, decision_type, subject, body_excerpt)
                 VALUES (?1, ?2, ?3, ?4, '')",
                params![hash, ts, dtype, subject],
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
            for f in &files {
                tx.execute(
                    "INSERT OR IGNORE INTO git_decision_files(commit_hash, rel_path) VALUES (?1, ?2)",
                    params![hash, f],
                )
                .map_err(|e| AceError::Storage(e.to_string()))?;
            }
            report.decisions_recorded += 1;
        }

        if files.len() >= 2 && files.len() <= cfg.max_files_per_cochange_commit {
            let age_secs = (now_secs - ts as f64).max(0.0);
            let decay = 0.5f64.powf(age_secs / half_life_secs);
            for i in 0..files.len() {
                for j in (i + 1)..files.len() {
                    let (a, b) = if files[i] < files[j] {
                        (files[i].clone(), files[j].clone())
                    } else {
                        (files[j].clone(), files[i].clone())
                    };
                    let entry = cochange.entry((a, b)).or_insert((0, 0.0));
                    entry.0 += 1;
                    entry.1 += decay;
                }
            }
        }
    }

    for ((a, b), (cnt, w)) in cochange {
        if w >= 0.05 {
            tx.execute(
                "INSERT INTO git_cochange(file_a, file_b, cochange_count, weight) VALUES (?1, ?2, ?3, ?4)",
                params![a, b, cnt as i64, w],
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
            report.cochange_pairs += 1;
        }
    }

    tx.commit().map_err(|e| AceError::Storage(e.to_string()))?;
    Ok(report)
}

/// Collects repo-relative paths that differ between two trees.
///
/// Recursing manually instead of using `gix`'s diff machinery keeps the dependency surface
/// small and gives exactly what the scanner needs: a path list, no hunks.
fn collect_tree_files(
    repo: &gix::Repository,
    tree: &gix::Tree,
    prefix: &str,
    out: &mut Vec<String>,
    overflow: &mut bool,
) -> AceResult<()> {
    for entry in tree.iter() {
        let Ok(entry) = entry else { continue };
        if out.len() >= MAX_PATHS_PER_COMMIT {
            *overflow = true;
            return Ok(());
        }
        let path = format!("{}{}", prefix, String::from_utf8_lossy(entry.filename()));
        if entry.mode().is_tree() {
            if let Ok(sub) = repo.find_tree(entry.oid().to_owned()) {
                collect_tree_files(repo, &sub, &format!("{}/", path), out, overflow)?;
            }
        } else {
            out.push(path);
        }
    }
    Ok(())
}

fn walk_tree(
    repo: &gix::Repository,
    old: Option<&gix::Tree>,
    new: &gix::Tree,
    prefix: &str,
    out: &mut Vec<String>,
    overflow: &mut bool,
) -> AceResult<()> {
    let mut old_entries: HashMap<Vec<u8>, (gix::ObjectId, bool)> = HashMap::new();
    if let Some(old_tree) = old {
        for entry in old_tree.iter() {
            let Ok(entry) = entry else { continue };
            old_entries.insert(
                entry.filename().to_vec(),
                (entry.oid().to_owned(), entry.mode().is_tree()),
            );
        }
    }

    for entry in new.iter() {
        let Ok(entry) = entry else { continue };
        if out.len() >= MAX_PATHS_PER_COMMIT {
            *overflow = true;
            return Ok(());
        }
        let name = entry.filename().to_vec();
        let oid = entry.oid().to_owned();
        let old_entry = old_entries.remove(&name);
        let old_oid = old_entry.map(|(o, _)| o);
        let old_was_tree = old_entry.is_some_and(|(_, is_tree)| is_tree);
        let changed = old_oid.as_ref() != Some(&oid);
        let path = format!("{}{}", prefix, String::from_utf8_lossy(&name));

        if entry.mode().is_tree() {
            if changed {
                let new_sub = repo
                    .find_tree(oid)
                    .map_err(|e| AceError::Internal(format!("git tree lookup failed: {e}")))?;
                let old_sub = if old_was_tree {
                    old_oid.and_then(|o| repo.find_tree(o).ok())
                } else {
                    None
                };
                walk_tree(
                    repo,
                    old_sub.as_ref(),
                    &new_sub,
                    &format!("{}/", path),
                    out,
                    overflow,
                )?;
            }
        } else if changed {
            if old_was_tree {
                if let Some(old_sub) = old_oid.and_then(|o| repo.find_tree(o).ok()) {
                    collect_tree_files(repo, &old_sub, &format!("{}/", path), out, overflow)?;
                }
            }
            if out.len() >= MAX_PATHS_PER_COMMIT {
                *overflow = true;
                return Ok(());
            }
            out.push(path);
        }
    }

    // Anything left in the old tree no longer exists in the new one.
    for (name, (oid, is_tree)) in old_entries {
        if out.len() >= MAX_PATHS_PER_COMMIT {
            *overflow = true;
            return Ok(());
        }
        let path = format!("{}{}", prefix, String::from_utf8_lossy(&name));
        if is_tree {
            if let Ok(old_sub) = repo.find_tree(oid) {
                collect_tree_files(repo, &old_sub, &format!("{}/", path), out, overflow)?;
            }
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// Current `HEAD` commit, or `None` outside a git repository.
///
/// `scan_git_history` rebuilds `git_cochange` from scratch, so callers use this to skip
/// the rescan when the history has not moved since the last index.
pub fn current_head(workspace_root: &Path) -> Option<String> {
    let repo = open_repo(workspace_root)?;
    let id = repo.head_id().ok()?;
    Some(id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_decision() {
        assert_eq!(classify_decision("fix(auth): handle expired jwt"), Some("fix"));
        assert_eq!(classify_decision("Revert \"broken migration\""), Some("revert"));
        assert_eq!(classify_decision("feat!: drop legacy v1 api"), Some("breaking"));
        assert_eq!(classify_decision("refactor: split pagerank module"), Some("refactor"));
        assert_eq!(classify_decision("docs: update readme"), None);
    }

    #[test]
    fn test_current_head_is_none_outside_a_repo() {
        let dir = std::env::temp_dir().join(format!(
            "ace_no_git_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(current_head(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The fixture repository is built with the `git` CLI. That is fine here: the ban on
    /// subprocesses applies to the shipped library, and using git itself keeps the fixture
    /// honest (a `gix`-built repo could share a bug with the `gix`-based reader).
    fn git_repo(name: &str) -> Option<std::path::PathBuf> {
        let dir = std::env::temp_dir().join(format!(
            "ace_git_{}_{}_{}",
            name,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).ok()?;
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .output()
                .ok()
                .filter(|o| o.status.success())
        };
        git(&["init", "-q"])?;
        git(&["config", "user.email", "t@example.com"])?;
        git(&["config", "user.name", "t"])?;
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").ok()?;
        std::fs::write(dir.join("src/b.rs"), "pub fn beta() {}\n").ok()?;
        git(&["add", "-A"])?;
        git(&["commit", "-q", "-m", "feat: initial"])?;
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() { }\n").ok()?;
        std::fs::write(dir.join("src/b.rs"), "pub fn beta() { }\n").ok()?;
        git(&["add", "-A"])?;
        git(&["commit", "-q", "-m", "fix: adjust bodies"])?;
        Some(dir)
    }

    #[test]
    fn test_scan_reads_history_without_a_git_subprocess() {
        let Some(dir) = git_repo("scan") else {
            eprintln!("git unavailable, skipping");
            return;
        };
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        let report = scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();

        assert!(report.commits_scanned >= 2, "got {}", report.commits_scanned);
        assert_eq!(report.decisions_recorded, 1, "only `fix:` is a decision");
        assert!(report.cochange_pairs >= 1, "a/b change together twice");

        let decision: (String, String) = store
            .conn()
            .query_row(
                "SELECT decision_type, subject FROM git_decisions LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(decision.0, "fix");
        assert_eq!(decision.1, "fix: adjust bodies");

        let files: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM git_decision_files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(files, 2, "the diff must name both changed files");

        assert!(current_head(&dir).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_scan_records_files_inside_deleted_directory() {
        let Some(dir) = git_repo("del_dir") else {
            eprintln!("git unavailable, skipping");
            return;
        };
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .output()
                .expect("git command failed")
        };
        std::fs::create_dir_all(dir.join("src/legacy/sub")).unwrap();
        std::fs::write(dir.join("src/legacy/x.rs"), "pub fn x() {}
").unwrap();
        std::fs::write(dir.join("src/legacy/sub/y.rs"), "pub fn y() {}
").unwrap();
        assert!(git(&["add", "-A"]).status.success());
        assert!(git(&["commit", "-q", "-m", "feat: add legacy dir"]).status.success());

        assert!(git(&["rm", "-rq", "src/legacy"]).status.success());
        assert!(git(&["commit", "-q", "-m", "refactor: drop legacy dir"]).status.success());

        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();

        let mut stmt = store
            .conn()
            .prepare(
                "SELECT df.rel_path FROM git_decision_files df
                 JOIN git_decisions d ON d.commit_hash = df.commit_hash
                 WHERE d.subject = 'refactor: drop legacy dir'
                 ORDER BY df.rel_path",
            )
            .unwrap();
        let files: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(
            files,
            vec!["src/legacy/sub/y.rs".to_string(), "src/legacy/x.rs".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
