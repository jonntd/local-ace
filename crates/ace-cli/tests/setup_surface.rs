//! Black-box tests for the `setup` subcommand's root handling.
//!
//! `setup` writes into the workspace root (`.mcp.json`, `CLAUDE.md`, client configs), so
//! it owes the root the same validation indexing pays: the command used to `canonicalize`
//! and proceed, accepting `--root /tmp` and scattering config files into system
//! directories that nothing would ever clean up.

// Only the #[cfg(unix)] tests below use these; ungated, Windows clippy flags them.
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::process::Command;

/// A forbidden root must be refused before anything is written. `/tmp` doubles as the
/// macOS symlink case: `canonicalize` resolves it to `/private/tmp`, which the literal
/// blacklist never matched, so the refusal has to survive the symlink (and does, on
/// Linux, by matching the literal).
#[test]
#[cfg(unix)]
fn test_setup_refuses_a_forbidden_root_without_writing_to_it() {
    let out = Command::new(env!("CARGO_BIN_EXE_local-ace"))
        .args(["setup", "--client", "claude", "--root"])
        .arg("/tmp")
        .output()
        .expect("setup must run");

    assert!(
        !out.status.success(),
        "setup --root /tmp must be refused, but it exited successfully"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("ERR_FORBIDDEN_ROOT"),
        "the refusal must be identified, got: {stderr}"
    );
    assert!(
        !Path::new("/tmp/.mcp.json").exists(),
        "nothing may be written into the refused root"
    );
    assert!(
        !Path::new("/tmp/CLAUDE.md").exists(),
        "nothing may be written into the refused root"
    );
}
