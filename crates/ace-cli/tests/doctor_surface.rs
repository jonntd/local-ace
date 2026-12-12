//! Black-box tests for the `doctor` subcommand.
//!
//! `doctor` is the command a user runs when something is already wrong, so its own failure
//! modes are the worst kind: it used to open the index read-write, which created an empty
//! database (and a `.local-ace` directory) on a repository that had never been indexed, and
//! needed write permission on a file it only ever reads. A diagnostic that mutates the tree it
//! was asked to inspect is not a diagnostic.

use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ace_doctor_{}_{}_{}",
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

fn doctor(root: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_local-ace"))
        .args(["doctor", "--root"])
        .arg(root)
        .output()
        .expect("doctor must run");
    assert!(
        out.status.success(),
        "doctor exited with {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn test_doctor_does_not_create_an_index_it_was_asked_to_inspect() {
    let dir = workspace("readonly");
    let text = doctor(&dir);

    assert!(
        text.contains("not built"),
        "an unindexed repo must be reported as such, got:\n{text}"
    );
    assert!(
        !dir.join(".local-ace").exists(),
        "doctor created .local-ace on an unindexed repository"
    );
    // The writability probe answers "could an index be written here?" without writing one.
    assert!(text.contains("Directory writable: ok"), "got:\n{text}");
    // And it must not print an edge-resolution line for a database that does not exist.
    assert!(!text.contains("Edge resolution"), "got:\n{text}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_doctor_reports_a_built_index() {
    let dir = workspace("built");
    let out = Command::new(env!("CARGO_BIN_EXE_local-ace"))
        .args(["index", "--root"])
        .arg(&dir)
        .arg("--no-embed")
        .output()
        .unwrap();
    assert!(out.status.success());

    let text = doctor(&dir);
    assert!(text.contains("SQLite integrity: ok"), "got:\n{text}");
    assert!(text.contains("Edge resolution:"), "got:\n{text}");
    // The read-only connection still produces the full stats block.
    assert!(text.contains("\"total_files\": 2"), "got:\n{text}");

    let _ = std::fs::remove_dir_all(&dir);
}
