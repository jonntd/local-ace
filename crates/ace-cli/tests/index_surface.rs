//! PRD §6.5: `index` must degrade to lexical + symbol graph when the embedding run
//! fails, instead of aborting. The structural index (files/symbols/chunks/edges) is
//! complete by the time embedding starts, and the outbox keeps every unembedded chunk
//! queued, so failing the whole command on a dead embedder threw away a finished
//! structural index and trained users to ignore the exit code. The query side already
//! degraded (PRD 6.5); this pins the indexing side to the same contract.
//!
//! Drives the real binary because the degrade decision spans the config layer
//! (provider resolution), the embed client, and the command's exit code.

use std::path::PathBuf;
use std::process::Command;

fn workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ace_index_surface_{}_{}_{}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"probe\"\n").unwrap();
    std::fs::write(dir.join("src/a.rs"), "pub fn alpha() {}\n").unwrap();
    dir
}

/// `doctor` prints the stats block as JSON; pull one integer out of it.
fn stat_int(dir: &PathBuf, key: &str) -> i64 {
    let out = Command::new(env!("CARGO_BIN_EXE_local-ace"))
        .args(["doctor", "--root"])
        .arg(dir)
        .output()
        .expect("doctor must run");
    assert!(
        out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find(|l| l.contains(&format!("\"{key}\"")))
        .unwrap_or_else(|| panic!("doctor stats have no \"{key}\" key:\n{text}"));
    line.split(':')
        .nth(1)
        .and_then(|v| v.trim().trim_end_matches(',').parse::<i64>().ok())
        .unwrap_or_else(|| panic!("cannot parse \"{key}\" from doctor line: {line}"))
}

#[test]
fn test_index_degrades_to_lexical_when_the_embedding_run_fails() {
    let dir = workspace("embed_degrade");
    // Port 9 (discard) accepts nothing and refuses the connection immediately, so the
    // run measures the degrade path, not a timeout.
    let out = Command::new(env!("CARGO_BIN_EXE_local-ace"))
        .args(["index", "--root"])
        .arg(&dir)
        .env("LOCAL_ACE_EMBEDDING_PROVIDER", "openai_compat")
        .env("LOCAL_ACE_EMBEDDING_BASE_URL", "http://127.0.0.1:9")
        .env_remove("LOCAL_ACE_API_KEY")
        .output()
        .expect("index must run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "index must not fail when only the embedder does; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("[WARN_EMBED]"),
        "the degrade must be visible on stderr, got:\n{stderr}"
    );
    // The structural index is complete...
    assert!(
        stat_int(&dir, "total_chunks") > 0,
        "the structural index must be complete despite the embedder failure"
    );
    // ...and the outbox keeps the unembedded chunks queued for the next run.
    assert!(
        stat_int(&dir, "outbox_pending") > 0,
        "unembedded chunks must stay queued in the outbox after a degraded run"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
