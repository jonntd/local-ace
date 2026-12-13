//! End-to-end test for the embedding outbox's lifetime across a provider switch.
//!
//! `reconcile` refuses to queue work when no provider is configured, but nothing used to
//! revisit rows that were already queued. Switching a provider off therefore left its queue
//! behind: both drain paths require a live client, so the rows survived forever and
//! `outbox_pending` -- which `doctor` and `ace_workspace_status` report -- counted work that
//! could never happen. Measured on this repo: 78 rows outlived a provider switch, 70 of them
//! already carrying a cached vector.
//!
//! This drives the real binary because the fix lives where the provider is resolved, not in
//! `reconcile`: only a process that knows whether a provider is configured can decide that
//! the queue has nowhere to drain to.

use std::path::PathBuf;
use std::process::Command;

fn workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ace_outbox_{}_{}_{}",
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

fn index(dir: &PathBuf, provider: Option<&str>) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_local-ace"));
    cmd.args(["index", "--root"]).arg(dir).arg("--no-embed");
    if let Some(p) = provider {
        cmd.env("LOCAL_ACE_EMBEDDING_PROVIDER", p);
    } else {
        cmd.env_remove("LOCAL_ACE_EMBEDDING_PROVIDER");
    }
    let out = cmd.output().expect("index must run");
    assert!(
        out.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `doctor` prints the stats block as JSON; pull one integer out of it.
fn outbox_pending(dir: &PathBuf) -> i64 {
    let out = Command::new(env!("CARGO_BIN_EXE_local-ace"))
        .args(["doctor", "--root"])
        .arg(dir)
        .output()
        .expect("doctor must run");
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find(|l| l.contains("\"outbox_pending\""))
        .unwrap_or_else(|| panic!("no outbox_pending in doctor output:\n{text}"));
    line.split(':')
        .nth(1)
        .and_then(|v| v.trim().trim_end_matches(',').parse().ok())
        .unwrap_or_else(|| panic!("could not parse {line:?}"))
}

#[test]
fn test_switching_the_provider_off_drops_the_queue_it_left_behind() {
    let dir = workspace("switch_off");

    // A provider is configured, so `reconcile` queues the fixture's chunks. `--no-embed`
    // keeps this hermetic: no network, no model, and the rows stay queued.
    index(&dir, Some("openai_compat"));
    let queued = outbox_pending(&dir);
    assert!(
        queued > 0,
        "an enabled provider must queue the fixture's chunks, got {queued}"
    );

    // The provider goes away. Nothing can drain the queue now, so it must be emptied rather
    // than reported as pending work forever.
    index(&dir, None);
    assert_eq!(
        outbox_pending(&dir),
        0,
        "a queue no provider can drain must not be reported as pending"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `--no-embed` skips the embedding work but leaves a configured provider in place, so `serve`
/// can still drain the queue afterwards. Clearing here would strand those chunks without a
/// vector, because nothing else would ever embed them.
#[test]
fn test_no_embed_keeps_the_queue_when_a_provider_is_still_configured() {
    let dir = workspace("no_embed_keeps");

    index(&dir, Some("openai_compat"));
    let queued = outbox_pending(&dir);
    assert!(queued > 0, "the first run must queue work, got {queued}");

    // Same provider, still `--no-embed`: the rows are resumable work, not garbage.
    index(&dir, Some("openai_compat"));
    assert_eq!(
        outbox_pending(&dir),
        queued,
        "resumable work must survive a run that merely skipped embedding"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
