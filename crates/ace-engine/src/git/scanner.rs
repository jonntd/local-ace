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
    /// The stored history was already up to date, so no commit was walked. Counts below are
    /// then the totals already in the database, not work done by this call.
    pub skipped: bool,
}

/// Upper bound on paths collected for one commit. A commit touching more than this is a
/// mass reformat or a vendored drop; its co-change pairs would be noise anyway.
const MAX_PATHS_PER_COMMIT: usize = 512;

/// Pairs whose decayed weight falls below this are dropped: they contributed nothing to the
/// coupling graph but would still occupy a row.
const MIN_COCHANGE_WEIGHT: f64 = 0.05;

/// Below this share of remaining weight the rewrite is not worth its own write transaction.
/// With the default 30-day half-life it tolerates roughly an hour between refreshes, which keeps
/// a `serve` start from touching the WAL every time while the stored values stay within 0.01% of
/// a fresh rescan.
const WEIGHT_REFRESH_FLOOR: f64 = 0.9999;

/// `meta_state` keys that together describe a completed scan.
const GIT_HEAD_KEY: &str = "git_head";
const GIT_FINGERPRINT_KEY: &str = "git_scan_fingerprint";
const GIT_SCANNED_AT_KEY: &str = "git_scanned_at";

/// Identifies the scan *rules*, not the repository.
///
/// A scan is skipped only when HEAD and this fingerprint both match, because the stored
/// co-change weights depend on the half-life and the table's contents depend on the two
/// commit/path caps. Bump the leading version whenever `classify_decision` or the
/// subject/body excerpt rules change, or previously stored decisions would keep
/// classifications and excerpts the new rules would no longer produce.
fn scan_fingerprint(cfg: &GitConfig) -> String {
    format!(
        "v2|{:.6}|{}|{}",
        cfg.cochange_half_life_days, cfg.max_commits_scan, cfg.max_files_per_cochange_commit
    )
}

/// PRD §5.27: six decision types, spelled out instead of collapsed. `perf` used to fold into
/// `refactor` (indistinguishable in the lineage), `security` had no rule at all, and
/// `hotfix`/`workaround` mapped to nothing. Both of the latter stay `fix` -- that is the
/// class the PRD groups them under.
pub fn classify_decision(subject: &str) -> Option<&'static str> {
    let lower = subject.to_ascii_lowercase();
    if lower.starts_with("revert") || lower.contains("revert \"") {
        Some("revert")
    } else if lower.contains("breaking") || lower.contains("!:") {
        Some("breaking")
    } else if lower.contains("security") {
        Some("security")
    } else if lower.starts_with("perf") {
        Some("perf")
    } else if lower.starts_with("fix")
        || lower.contains("hotfix")
        || lower.contains("bugfix")
        || lower.contains("workaround")
    {
        Some("fix")
    } else if lower.starts_with("refactor") {
        Some("refactor")
    } else {
        None
    }
}

/// PRD §5.28: subjects are capped at 160 characters, body excerpts at 300.
const SUBJECT_MAX_CHARS: usize = 160;
const BODY_EXCERPT_MAX_CHARS: usize = 300;

/// Cap by characters, not bytes: a 160-byte cut lands mid-character in a CJK subject and
/// stores half a grapheme cluster as if it were the commit's title.
fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Split a raw commit message into the capped subject and a folded body excerpt.
///
/// The excerpt drops leading/trailing blank lines and collapses runs of blanks to a single
/// paragraph break, so `@note` rendering spends its 300 characters on prose. `body_excerpt`
/// used to be hard-coded to `''`, which made "why was this changed" permanently unanswerable
/// from the database.
fn split_subject_and_body(message: &str) -> (String, String) {
    let mut lines = message.lines();
    let subject = truncate_chars(lines.next().unwrap_or_default().trim(), SUBJECT_MAX_CHARS);
    let body = fold_body_excerpt(lines);
    (subject, body)
}

fn fold_body_excerpt<'a>(body_lines: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    let mut pending_blank = false;
    for line in body_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !out.is_empty() {
                pending_blank = true;
            }
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
            if pending_blank {
                out.push('\n');
                pending_blank = false;
            }
        }
        out.push_str(trimmed);
    }
    truncate_chars(out.trim(), BODY_EXCERPT_MAX_CHARS)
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

/// Returns a report when the stored history already matches `head_hex` *and* the rules that
/// produced it, so the caller can skip the walk entirely.
///
/// The weights are not simply left alone: they decay with wall-clock time, so a skipped scan
/// multiplies every stored weight by the elapsed decay. That factor is exact rather than an
/// approximation -- `sum(0.5^((now-ts_i)/hl)) == 0.5^((now-last)/hl) * sum(0.5^((last-ts_i)/hl))`
/// -- because every pair ages by the same interval, so ranking is preserved and the values stay
/// comparable to what a full rescan would have produced. Pairs that fall under the threshold are
/// pruned for the same reason: a rescan would not have stored them.
fn skip_if_history_unchanged(
    store: &mut SqliteStore,
    head_hex: &str,
    fingerprint: &str,
    now_secs: f64,
    half_life_secs: f64,
) -> AceResult<Option<GitScanReport>> {
    if store.get_meta(GIT_HEAD_KEY)?.as_deref() != Some(head_hex) {
        return Ok(None);
    }
    if store.get_meta(GIT_FINGERPRINT_KEY)?.as_deref() != Some(fingerprint) {
        return Ok(None);
    }
    let Some(scanned_at) = store
        .get_meta(GIT_SCANNED_AT_KEY)?
        .and_then(|v| v.parse::<f64>().ok())
    else {
        // A head recorded without its timestamp is an older database: rescanning is the only
        // way to learn when the weights were computed.
        return Ok(None);
    };

    let elapsed = (now_secs - scanned_at).max(0.0);
    let factor = 0.5f64.powf(elapsed / half_life_secs);

    let counts = |store: &SqliteStore| -> AceResult<(usize, usize)> {
        let d: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM git_decisions", [], |r| r.get(0))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        let p: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM git_cochange", [], |r| r.get(0))
            .map_err(|e| AceError::Storage(e.to_string()))?;
        Ok((d as usize, p as usize))
    };

    if factor >= WEIGHT_REFRESH_FLOOR {
        // A no-op skip must not open a write transaction at all: `serve` calls this on every
        // start, and rewriting 53 rows per start would churn the WAL for a change no query can
        // observe. The stored timestamp is left alone on purpose -- it keeps accumulating
        // elapsed time until the refresh is actually worth a commit.
        let (decisions, pairs) = counts(store)?;
        return Ok(Some(GitScanReport {
            commits_scanned: 0,
            decisions_recorded: decisions,
            cochange_pairs: pairs,
            skipped: true,
        }));
    }

    let tx = store
        .conn_mut()
        .transaction()
        .map_err(|e| AceError::Storage(e.to_string()))?;
    tx.execute(
        "UPDATE git_cochange SET weight = weight * ?1",
        params![factor],
    )
    .map_err(|e| AceError::Storage(e.to_string()))?;
    tx.execute(
        "DELETE FROM git_cochange WHERE weight < ?1",
        params![MIN_COCHANGE_WEIGHT],
    )
    .map_err(|e| AceError::Storage(e.to_string()))?;
    tx.execute(
        "INSERT INTO meta_state(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![GIT_SCANNED_AT_KEY, format!("{:.0}", now_secs)],
    )
    .map_err(|e| AceError::Storage(e.to_string()))?;
    tx.commit().map_err(|e| AceError::Storage(e.to_string()))?;

    let (decisions, pairs) = counts(store)?;

    Ok(Some(GitScanReport {
        commits_scanned: 0,
        decisions_recorded: decisions,
        cochange_pairs: pairs,
        skipped: true,
    }))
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
    let head_id = head.detach();
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as f64;
    let half_life_secs = (cfg.cochange_half_life_days.max(1.0)) * 86400.0;
    let fingerprint = scan_fingerprint(cfg);

    // Every caller used to decide this for itself: `serve` compared HEAD against
    // `meta_state.git_head` and skipped, while `index` rebuilt the whole table unconditionally.
    // The decision lives here now so both paths agree by construction.
    if let Some(report) = skip_if_history_unchanged(
        store,
        &head_id.to_string(),
        &fingerprint,
        now_secs,
        half_life_secs,
    )? {
        return Ok(report);
    }

    let mut report = GitScanReport::default();
    let mut cochange: HashMap<(String, String), (usize, f64)> = HashMap::new();

    let tx = store
        .conn_mut()
        .transaction()
        .map_err(|e| AceError::Storage(e.to_string()))?;
    tx.execute("DELETE FROM git_cochange", [])
        .map_err(|e| AceError::Storage(e.to_string()))?;
    // Decisions are rebuilt from scratch alongside co-change. Only commits still reachable
    // from HEAD and inside `max_commits_scan` are re-inserted below; without this delete,
    // rows from rewritten history (amend/rebase/reset) or from a previously larger scan
    // window stayed forever, even though the fingerprint comment promises a rule change
    // re-derives every stored decision. The link table is cleared first so the result does
    // not depend on `PRAGMA foreign_keys` being on for this connection.
    tx.execute("DELETE FROM git_decision_files", [])
        .map_err(|e| AceError::Storage(e.to_string()))?;
    tx.execute("DELETE FROM git_decisions", [])
        .map_err(|e| AceError::Storage(e.to_string()))?;

    let walk = repo
        .rev_walk([head_id])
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
        let (subject, body_excerpt) = commit
            .message_raw()
            .map(|m| split_subject_and_body(&String::from_utf8_lossy(m)))
            .unwrap_or_default();

        let Ok(new_tree) = commit.tree() else {
            continue;
        };
        // Distinguish a true root commit (no parents) from a shallow-clone boundary whose
        // parent object is absent. Diffing the boundary against an empty tree would treat
        // every file in the repository as touched by that commit.
        let old_tree = match commit.parent_ids().next() {
            None => None,
            Some(pid) => {
                let Ok(parent) = repo.find_commit(pid) else {
                    continue;
                };
                let Ok(tree) = parent.tree() else {
                    continue;
                };
                Some(tree)
            }
        };

        let mut files: Vec<String> = Vec::new();
        let mut overflow = false;
        if let Err(e) = walk_tree(
            &repo,
            old_tree.as_ref(),
            &new_tree,
            "",
            &mut files,
            &mut overflow,
        ) {
            tracing::warn!("tree diff failed for {}: {}", hash, e);
            continue;
        }
        // `overflow` only suppresses the co-change pairs below: the commit is too large to be
        // a meaningful co-change signal, but its decision still belongs to the paths
        // collected so far and must stay linked in `git_decision_files`.
        // Deduplicate paths (non-UTF-8 names can collapse under `from_utf8_lossy`) so we never
        // emit `(a, a)` self-cochange pairs.
        files.sort();
        files.dedup();
        report.commits_scanned += 1;

        if let Some(dtype) = classify_decision(&subject) {
            tx.execute(
                "INSERT OR REPLACE INTO git_decisions(commit_hash, author_time, decision_type, subject, body_excerpt)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![hash, ts, dtype, subject, body_excerpt],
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

        if !overflow && files.len() >= 2 && files.len() <= cfg.max_files_per_cochange_commit {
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
        if w >= MIN_COCHANGE_WEIGHT {
            tx.execute(
                "INSERT INTO git_cochange(file_a, file_b, cochange_count, weight) VALUES (?1, ?2, ?3, ?4)",
                params![a, b, cnt as i64, w],
            )
            .map_err(|e| AceError::Storage(e.to_string()))?;
            report.cochange_pairs += 1;
        }
    }

    // Record the scanned HEAD in the same transaction as the data it produced.
    //
    // Callers skip the rescan by comparing HEAD against this key, so it must only be written
    // once the scan has actually committed. Recording it outside the transaction -- or on a
    // failed scan -- would mark history as scanned that never was, and the next run would
    // skip the work permanently. `main.rs` swallows scan errors with `unwrap_or_default()`,
    // which makes an unconditional write here doubly dangerous.
    tx.execute(
        "INSERT INTO meta_state(key, value) VALUES ('git_head', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![head_id.to_string()],
    )
    .map_err(|e| AceError::Storage(e.to_string()))?;
    // Written with the head, in the same transaction: a head recorded without these would be
    // skipped on the next run even though the weights were computed under different rules.
    tx.execute(
        "INSERT INTO meta_state(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![GIT_FINGERPRINT_KEY, fingerprint],
    )
    .map_err(|e| AceError::Storage(e.to_string()))?;
    tx.execute(
        "INSERT INTO meta_state(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![GIT_SCANNED_AT_KEY, format!("{:.0}", now_secs)],
    )
    .map_err(|e| AceError::Storage(e.to_string()))?;

    tx.commit().map_err(|e| AceError::Storage(e.to_string()))?;
    Ok(report)
}

/// A tree nested deeper than this is pathological (git itself refuses paths over 4096
/// bytes), and the recursive walkers below would grow one stack frame per level. Cap
/// the depth and treat the commit like the other overflow case: decisions stay usable,
/// the co-change signal is dropped.
const MAX_TREE_DEPTH: usize = 512;

/// Collects repo-relative paths that differ between two trees.
///
/// Recursing manually instead of using `gix`'s diff machinery keeps the dependency surface
/// small and gives exactly what the scanner needs: a path list, no hunks.
fn collect_tree_files_depth(
    repo: &gix::Repository,
    tree: &gix::Tree,
    prefix: &str,
    out: &mut Vec<String>,
    overflow: &mut bool,
    depth: usize,
) -> AceResult<()> {
    if depth > MAX_TREE_DEPTH {
        *overflow = true;
        return Ok(());
    }
    for entry in tree.iter() {
        let Ok(entry) = entry else { continue };
        if out.len() >= MAX_PATHS_PER_COMMIT {
            *overflow = true;
            return Ok(());
        }
        let path = format!("{}{}", prefix, String::from_utf8_lossy(entry.filename()));
        if entry.mode().is_commit() {
            // A gitlink names a commit in another repository; it is not a file in this
            // one and never has content to co-change.
            continue;
        }
        if entry.mode().is_tree() {
            if let Ok(sub) = repo.find_tree(entry.oid().to_owned()) {
                collect_tree_files_depth(
                    repo,
                    &sub,
                    &format!("{}/", path),
                    out,
                    overflow,
                    depth + 1,
                )?;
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
    walk_tree_depth(repo, old, new, prefix, out, overflow, 0)
}

fn walk_tree_depth(
    repo: &gix::Repository,
    old: Option<&gix::Tree>,
    new: &gix::Tree,
    prefix: &str,
    out: &mut Vec<String>,
    overflow: &mut bool,
    depth: usize,
) -> AceResult<()> {
    if depth > MAX_TREE_DEPTH {
        *overflow = true;
        return Ok(());
    }
    let mut old_entries: HashMap<Vec<u8>, (gix::ObjectId, gix::objs::tree::EntryMode)> =
        HashMap::new();
    if let Some(old_tree) = old {
        for entry in old_tree.iter() {
            let Ok(entry) = entry else { continue };
            if entry.mode().is_commit() {
                continue;
            }
            old_entries.insert(
                entry.filename().to_vec(),
                (entry.oid().to_owned(), entry.mode()),
            );
        }
    }

    for entry in new.iter() {
        let Ok(entry) = entry else { continue };
        if out.len() >= MAX_PATHS_PER_COMMIT {
            *overflow = true;
            return Ok(());
        }
        if entry.mode().is_commit() {
            // Submodule pointer, not a file: recording it made a submodule path show up
            // as a co-change "file" pair member and in `git_decision_files`.
            continue;
        }
        let name = entry.filename().to_vec();
        let oid = entry.oid().to_owned();
        let old_entry = old_entries.remove(&name);
        let old_oid = old_entry.map(|(o, _)| o);
        let old_was_tree = old_entry.is_some_and(|(_, mode)| mode.is_tree());
        let changed = old_oid.as_ref() != Some(&oid);
        let path = format!("{}{}", prefix, String::from_utf8_lossy(&name));

        if entry.mode().is_tree() {
            if changed {
                // A path that used to be a file and is now a directory: the old file was
                // deleted, so record it before descending into the new subtree.
                if old_oid.is_some() && !old_was_tree {
                    if out.len() >= MAX_PATHS_PER_COMMIT {
                        *overflow = true;
                        return Ok(());
                    }
                    out.push(path.clone());
                }
                let new_sub = repo
                    .find_tree(oid)
                    .map_err(|e| AceError::Internal(format!("git tree lookup failed: {e}")))?;
                let old_sub = if old_was_tree {
                    old_oid.and_then(|o| repo.find_tree(o).ok())
                } else {
                    None
                };
                walk_tree_depth(
                    repo,
                    old_sub.as_ref(),
                    &new_sub,
                    &format!("{}/", path),
                    out,
                    overflow,
                    depth + 1,
                )?;
            }
        } else if changed {
            if old_was_tree {
                if let Some(old_sub) = old_oid.and_then(|o| repo.find_tree(o).ok()) {
                    collect_tree_files_depth(
                        repo,
                        &old_sub,
                        &format!("{}/", path),
                        out,
                        overflow,
                        depth + 1,
                    )?;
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
    for (name, (oid, mode)) in old_entries {
        if out.len() >= MAX_PATHS_PER_COMMIT {
            *overflow = true;
            return Ok(());
        }
        let path = format!("{}{}", prefix, String::from_utf8_lossy(&name));
        if mode.is_tree() {
            if let Ok(old_sub) = repo.find_tree(oid) {
                collect_tree_files_depth(
                    repo,
                    &old_sub,
                    &format!("{}/", path),
                    out,
                    overflow,
                    depth + 1,
                )?;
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
        assert_eq!(
            classify_decision("fix(auth): handle expired jwt"),
            Some("fix")
        );
        assert_eq!(
            classify_decision("Revert \"broken migration\""),
            Some("revert")
        );
        assert_eq!(
            classify_decision("feat!: drop legacy v1 api"),
            Some("breaking")
        );
        assert_eq!(
            classify_decision("refactor: split pagerank module"),
            Some("refactor")
        );
        assert_eq!(classify_decision("docs: update readme"), None);
        // The three classes that used to be missing or folded away.
        assert_eq!(classify_decision("perf: cut FTS rescans"), Some("perf"));
        assert_eq!(
            classify_decision("security: patch jwt bypass"),
            Some("security")
        );
        assert_eq!(
            classify_decision("hotfix: stop crash on start"),
            Some("fix")
        );
        assert_eq!(
            classify_decision("workaround: disable http2 pool"),
            Some("fix")
        );
        // The prefix wins over a later keyword, so a fix that mentions perf stays a fix.
        assert_eq!(
            classify_decision("fix: perf regression in scan"),
            Some("fix")
        );
    }

    /// PRD §5.28: 160/300 are character caps. A byte cap cuts a CJK subject mid-character and
    /// the stored "title" ends in half a grapheme cluster.
    #[test]
    fn test_subject_and_body_excerpts_are_capped_by_characters() {
        let long: String = "修".repeat(400);
        let (subject, body) = split_subject_and_body(&format!("fix: {}\n\n{}", long, long));
        assert_eq!(
            subject.chars().count(),
            160,
            "subject cap is 160 characters"
        );
        assert!(subject.starts_with("fix: "));
        assert!(
            subject["fix: ".len()..].chars().all(|c| c == '修'),
            "the cut must keep whole characters"
        );
        assert_eq!(body.chars().count(), 300, "body cap is 300 characters");

        let (_, folded) =
            split_subject_and_body("subj\n\n\n\nfirst paragraph\n\n\n\n\nsecond paragraph\n\n");
        assert_eq!(folded, "first paragraph\n\nsecond paragraph");
        assert_eq!(split_subject_and_body("no body").1, "");
    }

    /// The database used to store `''` for every `body_excerpt`; the "why" behind a decision
    /// was unreachable from the tools that quote it.
    #[test]
    fn test_a_decision_with_a_body_persists_a_folded_excerpt() {
        let Some(dir) = git_repo("body_excerpt") else {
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
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {  }\n").unwrap();
        assert!(git(&["add", "-A"]).status.success());
        // Two paragraphs separated by a run of blank lines; the excerpt keeps one break.
        let msg = "fix: deadlock in watcher\n\nThe worker held the state lock\nwhile reconciling.\n\n\n\nAlso tightened the wakeups.\n";
        assert!(git(&["commit", "-q", "-m", msg]).status.success());

        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();

        let (subject, body): (String, String) = store
            .conn()
            .query_row(
                "SELECT subject, body_excerpt FROM git_decisions WHERE subject LIKE 'fix: deadlock%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(subject, "fix: deadlock in watcher");
        assert_eq!(
            body,
            "The worker held the state lock\nwhile reconciling.\n\nAlso tightened the wakeups."
        );
        let _ = std::fs::remove_dir_all(&dir);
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

    /// A commit touching more paths than MAX_PATHS_PER_COMMIT drops co-change pairs (noise),
    /// but its decision still belongs to the files it touched; clearing `files` wholesale
    /// left `git_decision_files` empty so no reader could surface that decision.
    #[test]
    fn test_an_overflowing_commit_keeps_its_decision_file_links() {
        let dir = std::env::temp_dir().join(format!(
            "ace_git_overflow_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .output()
                .ok()
                .filter(|o| o.status.success())
        };
        let built = (|| {
            git(&["init", "-q"])?;
            git(&["config", "user.email", "t@example.com"])?;
            git(&["config", "user.name", "t"])?;
            for i in 0..(MAX_PATHS_PER_COMMIT + 1) {
                std::fs::write(dir.join(format!("src/f{i:04}.rs")), "pub fn x() {}\n").ok()?;
            }
            git(&["add", "-A"])?;
            git(&["commit", "-q", "-m", "fix: mass change"])?;
            Some(())
        })();
        if built.is_none() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        let rep = scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();
        assert!(rep.decisions_recorded >= 1, "the commit must be classified");
        let linked: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM git_decision_files df
                   JOIN git_decisions d ON d.commit_hash = df.commit_hash
                  WHERE d.subject = 'fix: mass change'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            linked, MAX_PATHS_PER_COMMIT as i64,
            "an overflowed commit must still link its collected paths to the decision"
        );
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

        assert!(
            report.commits_scanned >= 2,
            "got {}",
            report.commits_scanned
        );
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

    /// A rescan rebuilds the derived history tables, just like `git_cochange`. Decisions
    /// whose commits are no longer reachable from HEAD (amend, rebase, `reset --hard`) or
    /// that fell out of `max_commits_scan` must not linger forever, and their
    /// `git_decision_files` links must go with them.
    #[test]
    fn test_a_rescan_drops_decisions_from_commits_no_longer_in_history() {
        let Some(dir) = git_repo("stale_decisions") else {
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
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();
        let before: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM git_decisions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, 1, "the `fix:` commit must be recorded");

        // Drop the `fix:` commit from the branch history; HEAD moves, so the next scan runs.
        assert!(git(&["reset", "--hard", "HEAD~1"]).status.success());
        let report = scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();
        assert!(!report.skipped, "a moved HEAD must trigger a rescan");

        let after: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM git_decisions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            after, 0,
            "decisions from commits no longer in history must be dropped"
        );
        let links: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM git_decision_files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(links, 0, "their file links must be dropped too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Callers skip the rescan by comparing HEAD against `meta_state.git_head`, and only
    /// `serve` used to write it -- `index` scanned history and recorded nothing. A workspace
    /// driven by `index` alone therefore rescanned on every `serve` start. The key now belongs
    /// to the scanner, written in the same transaction as the data it describes.
    #[test]
    fn test_a_successful_scan_records_the_head_it_scanned() {
        let Some(dir) = git_repo("head_key") else {
            eprintln!("git unavailable, skipping");
            return;
        };
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        assert_eq!(
            store.get_meta("git_head").unwrap(),
            None,
            "nothing has been scanned yet"
        );

        scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();

        assert_eq!(
            store.get_meta("git_head").unwrap(),
            current_head(&dir),
            "the recorded head must be the one that was walked"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scan that did no work must not claim to have scanned anything. `current_head` is
    /// `None` here, so a caller comparing the two must still see "never scanned" rather than
    /// an empty-string marker that would suppress the first real scan.
    #[test]
    fn test_a_scan_with_nothing_to_do_records_no_head() {
        let dir = std::env::temp_dir().join(format!(
            "ace_no_git_scan_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();

        let report = scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();
        assert_eq!(report.commits_scanned, 0);
        assert_eq!(
            store.get_meta("git_head").unwrap(),
            None,
            "no repository means no head to record"
        );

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
        std::fs::write(
            dir.join("src/legacy/x.rs"),
            "pub fn x() {}
",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/legacy/sub/y.rs"),
            "pub fn y() {}
",
        )
        .unwrap();
        assert!(git(&["add", "-A"]).status.success());
        assert!(git(&["commit", "-q", "-m", "feat: add legacy dir"])
            .status
            .success());

        assert!(git(&["rm", "-rq", "src/legacy"]).status.success());
        assert!(git(&["commit", "-q", "-m", "refactor: drop legacy dir"])
            .status
            .success());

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
            vec![
                "src/legacy/sub/y.rs".to_string(),
                "src/legacy/x.rs".to_string()
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A path that was a file and becomes a directory in the same commit must still be
    /// reported as changed: the old file path was deleted, and omitting it dropped it from
    /// `git_decision_files` and from every co-change pair of that commit.
    #[test]
    fn test_a_file_replaced_by_a_directory_keeps_the_old_file_path() {
        let Some(dir) = git_repo("file_to_dir") else {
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
        std::fs::write(dir.join("src/legacy"), "pub fn old() {}\n").unwrap();
        assert!(git(&["add", "-A"]).status.success());
        assert!(git(&["commit", "-q", "-m", "feat: add legacy file"])
            .status
            .success());

        assert!(std::fs::remove_file(dir.join("src/legacy")).is_ok());
        std::fs::create_dir_all(dir.join("src/legacy")).unwrap();
        std::fs::write(dir.join("src/legacy/child.rs"), "pub fn child() {}\n").unwrap();
        assert!(git(&["add", "-A"]).status.success());
        assert!(git(&["commit", "-q", "-m", "fix: turn legacy into dir"])
            .status
            .success());

        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();

        let mut stmt = store
            .conn()
            .prepare(
                "SELECT df.rel_path FROM git_decision_files df
                 JOIN git_decisions d ON d.commit_hash = df.commit_hash
                 WHERE d.subject = 'fix: turn legacy into dir'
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
            vec!["src/legacy".to_string(), "src/legacy/child.rs".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn cochange_weight(store: &SqliteStore) -> f64 {
        store
            .conn()
            .query_row(
                "SELECT weight FROM git_cochange WHERE file_a = 'src/a.rs' AND file_b = 'src/b.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn pretend_scanned_at(store: &SqliteStore, secs: f64) {
        store
            .set_meta(GIT_SCANNED_AT_KEY, &format!("{:.0}", secs))
            .unwrap();
    }

    fn now_secs() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as f64
    }

    /// A second run over an unchanged history must not walk anything, must report the totals it
    /// found instead of zeros (callers print them), and must not perturb what is stored.
    #[test]
    fn test_a_second_scan_with_an_unchanged_head_is_skipped() {
        let Some(dir) = git_repo("skip_same") else {
            eprintln!("git unavailable, skipping");
            return;
        };
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();

        let first = scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();
        assert!(!first.skipped);
        assert_eq!(first.commits_scanned, 2);
        let weight_before = cochange_weight(&store);

        let second = scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();
        assert!(second.skipped, "unchanged history must not be walked again");
        assert_eq!(second.commits_scanned, 0);
        assert_eq!(second.cochange_pairs, first.cochange_pairs);
        assert_eq!(
            second.decisions_recorded, first.decisions_recorded,
            "skipping must not make the counts look empty"
        );
        assert!(
            (cochange_weight(&store) - weight_before).abs() < 1e-9,
            "a scan seconds later must not age the weights"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_a_new_commit_forces_a_rescan() {
        let Some(dir) = git_repo("skip_moved") else {
            eprintln!("git unavailable, skipping");
            return;
        };
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();

        std::fs::write(dir.join("src/c.rs"), "pub fn gamma() {}\n").unwrap();
        let out = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["add", "-A"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let out = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["commit", "-q", "-m", "feat: add c"])
            .output()
            .unwrap();
        assert!(out.status.success());

        let again = scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();
        assert!(!again.skipped, "a moved HEAD must be walked");
        assert_eq!(again.commits_scanned, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Weights are half-life dependent, so a rule change has to invalidate the stored table even
    /// though HEAD never moved.
    #[test]
    fn test_changed_scan_rules_force_a_rescan() {
        let Some(dir) = git_repo("skip_rules") else {
            eprintln!("git unavailable, skipping");
            return;
        };
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();

        let cfg = GitConfig {
            cochange_half_life_days: 7.0,
            ..GitConfig::default()
        };
        let again = scan_git_history(&mut store, &dir, &cfg).unwrap();
        assert!(
            !again.skipped,
            "weights computed under another half-life are not reusable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Skipping still has to reproduce the passage of time, otherwise the coupling graph would
    /// slowly become stronger than a fresh scan would compute.
    #[test]
    fn test_a_skipped_scan_applies_the_elapsed_decay_to_stored_weights() {
        let Some(dir) = git_repo("skip_age") else {
            eprintln!("git unavailable, skipping");
            return;
        };
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        let cfg = GitConfig::default();
        let first = scan_git_history(&mut store, &dir, &cfg).unwrap();
        assert!(!first.skipped);
        let before = cochange_weight(&store);

        // As if the last scan had happened exactly one half-life ago.
        pretend_scanned_at(&store, now_secs() - cfg.cochange_half_life_days * 86400.0);

        let again = scan_git_history(&mut store, &dir, &cfg).unwrap();
        assert!(again.skipped);
        let ratio = cochange_weight(&store) / before;
        assert!(
            (ratio - 0.5).abs() < 1e-3,
            "one half-life must halve the stored weight, got {ratio}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The head, its fingerprint and its timestamp are one unit. Writing only some of them would
    /// let the next run skip a table it cannot vouch for.
    #[test]
    fn test_a_scan_records_the_head_its_rules_and_when_it_ran() {
        let Some(dir) = git_repo("skip_keys") else {
            eprintln!("git unavailable, skipping");
            return;
        };
        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();

        for key in [GIT_HEAD_KEY, GIT_FINGERPRINT_KEY, GIT_SCANNED_AT_KEY] {
            assert!(
                store.get_meta(key).unwrap().is_some(),
                "{key} must be recorded with the scan"
            );
        }
        assert_eq!(
            store.get_meta(GIT_FINGERPRINT_KEY).unwrap().as_deref(),
            Some(scan_fingerprint(&GitConfig::default()).as_str())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A gitlink (submodule pointer) names a commit in another repository; it is not a
    /// file in this one. Recording it made `vendor/lib` show up as a decision file and
    /// as a member of co-change pairs.
    #[test]
    fn test_a_gitlink_is_never_recorded_as_a_file_or_a_cochange_member() {
        let Some(dir) = git_repo("gitlink") else {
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
        // Bump the submodule pointer alongside two real changes, so a naive walker
        // would see three "files" and pair the gitlink with both of them.
        let head = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        assert!(git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},vendor/lib"),
        ])
        .status
        .success());
        std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
        std::fs::write(dir.join("src/b.rs"), "pub fn beta() {}\n").unwrap();
        assert!(git(&["add", "src/a.rs", "src/b.rs"]).status.success());
        assert!(git(&["commit", "-q", "-m", "fix: bump vendor"])
            .status
            .success());

        let mut store = SqliteStore::open(&dir.join(".local-ace").join("index.db")).unwrap();
        scan_git_history(&mut store, &dir, &GitConfig::default()).unwrap();

        let mut stmt = store
            .conn()
            .prepare(
                "SELECT rel_path FROM git_decision_files
                 WHERE commit_hash = (SELECT commit_hash FROM git_decisions
                                      WHERE subject = 'fix: bump vendor')
                 ORDER BY rel_path",
            )
            .unwrap();
        let files: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(
            files,
            vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
            "the gitlink must not be recorded as a file"
        );

        let pairs: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM git_cochange
                 WHERE file_a = 'vendor/lib' OR file_b = 'vendor/lib'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pairs, 0, "a path that is not a file must never pair");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tree nested past the recursion cap must trip the overflow flag instead of
    /// growing one stack frame per level. The chain is written bottom-up as loose
    /// objects: materialising 600 directories on disk would exceed PATH_MAX long
    /// before the cap, and the fixture stays instant.
    #[test]
    fn test_a_tree_deeper_than_the_recursion_cap_overflows_instead_of_recursing() {
        let Some(dir) = git_repo("deep_tree") else {
            eprintln!("git unavailable, skipping");
            return;
        };
        let repo = gix::open(&dir).unwrap();

        let build_chain = |levels: usize| -> gix::ObjectId {
            let blob = repo.write_blob("pub fn deep() {}\n").unwrap().detach();
            let mut oid = repo
                .write_object(gix::objs::Tree {
                    entries: vec![gix::objs::tree::Entry {
                        mode: gix::objs::tree::EntryKind::Blob.into(),
                        filename: "f.rs".into(),
                        oid: blob,
                    }],
                })
                .unwrap()
                .detach();
            for _ in 0..levels {
                oid = repo
                    .write_object(gix::objs::Tree {
                        entries: vec![gix::objs::tree::Entry {
                            mode: gix::objs::tree::EntryKind::Tree.into(),
                            filename: "d".into(),
                            oid,
                        }],
                    })
                    .unwrap()
                    .detach();
            }
            oid
        };

        // Well under the cap: the file is reachable and nothing overflows.
        let shallow = repo.find_tree(build_chain(100)).unwrap();
        let mut files = Vec::new();
        let mut overflow = false;
        walk_tree(&repo, None, &shallow, "", &mut files, &mut overflow).unwrap();
        assert!(!overflow);
        assert_eq!(files, vec![format!("{}f.rs", "d/".repeat(100))]);

        // Past the cap: overflow is flagged and no partial path list is returned.
        let deep = repo.find_tree(build_chain(600)).unwrap();
        let mut files = Vec::new();
        let mut overflow = false;
        walk_tree(&repo, None, &deep, "", &mut files, &mut overflow).unwrap();
        assert!(overflow, "the deep chain must trip the cap, not the stack");
        assert!(files.is_empty(), "got {files:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
