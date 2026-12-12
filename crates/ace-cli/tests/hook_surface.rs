//! End-to-end test for the `hook pre-grep` contract.
//!
//! Claude Code's `PreToolUse` wiring only looks at two things: the exit code and stderr.
//! A unit test on `evaluate_pre_grep` proves the decision logic, but it cannot prove that
//! the decision survives `std::process::exit`, a piped stdin, and a Windows console -- and
//! an exit code that silently degrades to 0 turns a guard rail into a no-op. So this drives
//! the real binary the way the hook harness does.

use std::io::Write;
use std::process::{Command, Stdio};

/// Feeds `payload` to `local-ace hook pre-grep` and returns `(exit_code, stderr)`.
fn run_hook(payload: &str) -> (i32, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_local-ace"))
        .args(["hook", "pre-grep"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("hook binary must start");

    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    // Dropping stdin is what signals EOF; the hook blocks on read_to_string until then.
    drop(child.stdin.take());

    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn test_broad_grep_exits_two_and_explains_itself_on_stderr() {
    let (code, stderr) = run_hook(r#"{"tool_input":{"pattern":"hybrid_search"}}"#);
    assert_eq!(code, 2, "a hard block must be exit 2, not 1");
    assert!(
        stderr.contains("ace_codebase_search"),
        "the block must name the tool to use instead, got {stderr:?}"
    );
    assert!(
        stderr.contains("hybrid_search"),
        "the block must echo the pattern so the user knows what was stopped"
    );
}

#[test]
fn test_scoped_grep_exits_zero_with_no_output() {
    let (code, stderr) = run_hook(
        r#"{"tool_input":{"path":"crates/ace-engine","pattern":"hybrid_search"}}"#,
    );
    assert_eq!(code, 0);
    assert!(
        stderr.trim().is_empty(),
        "a pass must be silent, got {stderr:?}"
    );
}

#[test]
fn test_garbage_stdin_never_blocks() {
    // A hook that fails closed on a parse error would wedge every Grep in the session.
    let (code, stderr) = run_hook("this is not json");
    assert_eq!(code, 0);
    assert!(stderr.trim().is_empty());
}

#[test]
fn test_empty_stdin_never_blocks() {
    let (code, stderr) = run_hook("");
    assert_eq!(code, 0);
    assert!(stderr.trim().is_empty());
}
