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

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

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

/// A configured provider whose backend fails to load (here: `local` pointed at a directory with
/// no `tokenizer.json`) must not be mistaken for "no provider". `index` used to swallow the
/// `EmbeddingClient::new` error and then `clear_outbox()` the chunks reconcile had just queued --
/// work that is never re-queued because reconcile only enqueues *new* chunks. The rows must
/// survive for a later run with a working provider, and the failure must be reported.
#[test]
fn test_a_broken_embedder_preserves_the_queue_and_reports_the_error() {
    let dir = workspace("broken_embedder");

    // A working provider queues the fixture's chunks (resumable work).
    index(&dir, Some("openai_compat"));
    let queued = outbox_pending(&dir);
    assert!(
        queued > 0,
        "an enabled provider must queue work, got {queued}"
    );

    // Point `local` at an empty directory: `LocalEmbedder::load` fails fast without network.
    let empty_model_dir = dir.join("not-a-model");
    std::fs::create_dir_all(&empty_model_dir).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_local-ace"))
        .args(["index", "--root"])
        .arg(&dir)
        .arg("--no-embed")
        .env("LOCAL_ACE_EMBEDDING_PROVIDER", "local")
        .env("LOCAL_ACE_EMBEDDING_MODEL", &empty_model_dir)
        .output()
        .expect("index must run");
    assert!(
        out.status.success(),
        "a broken embedder must not fail the index: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("[ERR_EMBED]"),
        "the embedder failure must be reported, not swallowed: {stderr}"
    );

    assert_eq!(
        outbox_pending(&dir),
        queued,
        "a configured-but-broken provider must not wipe resumable embedding work"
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

/// Runs `serve` against `dir` for exactly one status call, then closes stdin so the loop ends.
///
/// A single exchange is enough: the queue handling happens during `WorkspaceSession::open`,
/// before any tool call is dispatched.
fn serve_once(dir: &PathBuf, envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_local-ace"));
    cmd.args(["serve", "--root"])
        .arg(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("LOCAL_ACE_EMBEDDING_PROVIDER")
        .env_remove("LOCAL_ACE_EMBEDDING_MODEL");
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().expect("serve must start");
    {
        let stdin = child.stdin.as_mut().expect("stdin is piped");
        for line in [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ace_workspace_status","arguments":{}}}"#,
        ] {
            writeln!(stdin, "{line}").expect("serve must accept stdin");
        }
        stdin.flush().expect("flush to serve");
    }
    // EOF on stdin is what ends the read loop; every response is flushed before the next read.
    drop(child.stdin.take());
    child.wait_with_output().expect("serve must exit")
}

/// `serve` empties the queue whenever it has no embedding client -- but "no client" covers two
/// unrelated states. A *disabled* provider genuinely has nowhere to drain to. A provider that is
/// configured and merely failed to construct does not: the work is still wanted, just not yet
/// possible. `drain_outbox` reads `outbox_events` and nothing in `serve` re-queues unchanged
/// files, so clearing on a broken provider stranded every pending chunk permanently -- and
/// `outbox_pending` reported zero, which made it look like there was nothing to resume. `index`
/// already separates the two states with `provider_configured`; `serve` now agrees with it.
#[test]
fn test_serve_keeps_the_queue_when_the_provider_fails_to_construct() {
    let dir = workspace("serve_broken_embedder");

    index(&dir, Some("openai_compat"));
    let queued = outbox_pending(&dir);
    assert!(
        queued > 0,
        "an enabled provider must queue work, got {queued}"
    );

    // `local` pointed at an empty directory fails `LocalEmbedder::load` fast, no network.
    let empty_model_dir = dir.join("not-a-model");
    std::fs::create_dir_all(&empty_model_dir).unwrap();
    let out = serve_once(
        &dir,
        &[
            ("LOCAL_ACE_EMBEDDING_PROVIDER", "local"),
            (
                "LOCAL_ACE_EMBEDDING_MODEL",
                empty_model_dir.to_str().expect("temp path is UTF-8"),
            ),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("[ERR_EMBED]"),
        "serve must report the broken embedder instead of hiding it: {stderr}"
    );

    assert_eq!(
        outbox_pending(&dir),
        queued,
        "a configured-but-broken provider must not wipe work serve could not embed yet"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The other half of the distinction: with no provider configured at all, `serve` still has to
/// drop the queue. Otherwise the rows are reported as pending work forever, which is the state
/// this whole file exists to prevent.
#[test]
fn test_serve_drops_the_queue_when_no_provider_is_configured() {
    let dir = workspace("serve_no_provider");

    index(&dir, Some("openai_compat"));
    let queued = outbox_pending(&dir);
    assert!(
        queued > 0,
        "an enabled provider must queue work, got {queued}"
    );

    let out = serve_once(&dir, &[]);
    assert!(
        out.status.success(),
        "serve must exit cleanly: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        outbox_pending(&dir),
        0,
        "a queue no provider can drain must not be reported as pending"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
