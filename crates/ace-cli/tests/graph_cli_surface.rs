use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_local-ace")
}

fn temp_repo(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "local_ace_graph_cli_{}_{}_{}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    fs::create_dir_all(dir.join("tests")).expect("mkdir tests");
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .expect("write Cargo.toml");
    fs::write(dir.join("src/c.py"), "def leaf():\n    return 1\n").expect("write c.py");
    fs::write(
        dir.join("src/b.py"),
        "from c import leaf\ndef middle():\n    return leaf()\n",
    )
    .expect("write b.py");
    fs::write(
        dir.join("src/a.py"),
        "from b import middle\ndef entry():\n    return middle()\n",
    )
    .expect("write a.py");
    fs::write(
        dir.join("tests/test_a.py"),
        "from a import entry\ndef test_entry():\n    assert entry() == 1\n",
    )
    .expect("write test_a.py");
    dir
}

#[test]
fn test_graph_commands_fail_actionably_when_index_is_missing() {
    let ws = temp_repo("missing");
    for args in [
        vec!["impact", "--symbol", "leaf", "--root"],
        vec!["path", "entry", "leaf", "--root"],
        vec!["report", "--root"],
    ] {
        let out = Command::new(bin())
            .args(&args)
            .arg(&ws)
            .output()
            .expect("run cli");
        assert!(!out.status.success(), "expected failure for {:?}", args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("ERR_INDEX_MISSING") && stderr.contains("local-ace index"),
            "unexpected stderr for {:?}: {}",
            args,
            stderr
        );
        assert!(
            !ws.join(".local-ace").exists(),
            "read-only command created .local-ace for {:?}",
            args
        );
    }
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_impact_path_and_report_work_end_to_end_as_json() {
    let ws = temp_repo("e2e");
    let idx = Command::new(bin())
        .args(["index", "--root"])
        .arg(&ws)
        .arg("--no-embed")
        .output()
        .expect("run index");
    assert!(
        idx.status.success(),
        "index failed: {}",
        String::from_utf8_lossy(&idx.stderr)
    );

    let impact = Command::new(bin())
        .args(["impact", "--root"])
        .arg(&ws)
        .args(["--symbol", "leaf", "--depth", "3", "--json"])
        .output()
        .expect("run impact");
    assert!(
        impact.status.success(),
        "impact failed: {}",
        String::from_utf8_lossy(&impact.stderr)
    );
    let impact_json: serde_json::Value =
        serde_json::from_slice(&impact.stdout).expect("parse impact json");
    let code_files = impact_json["affected_code_files"]
        .as_array()
        .expect("affected_code_files array");
    let test_files = impact_json["affected_test_files"]
        .as_array()
        .expect("affected_test_files array");
    assert!(code_files.iter().any(|v| v.as_str() == Some("src/b.py")));
    assert!(test_files
        .iter()
        .any(|v| v.as_str() == Some("tests/test_a.py")));

    let path = Command::new(bin())
        .args(["path", "entry", "leaf", "--root"])
        .arg(&ws)
        .args(["--depth", "4", "--json"])
        .output()
        .expect("run path");
    assert!(
        path.status.success(),
        "path failed: {}",
        String::from_utf8_lossy(&path.stderr)
    );
    let path_json: serde_json::Value =
        serde_json::from_slice(&path.stdout).expect("parse path json");
    assert_eq!(path_json["found"], true);
    assert_eq!(path_json["steps"].as_array().map(|a| a.len()), Some(2));
    assert!(path_json["weakest_confidence"].is_number());

    let report = Command::new(bin())
        .args(["report", "--root"])
        .arg(&ws)
        .args(["--top", "5", "--json"])
        .output()
        .expect("run report");
    assert!(
        report.status.success(),
        "report failed: {}",
        String::from_utf8_lossy(&report.stderr)
    );
    let report_json: serde_json::Value =
        serde_json::from_slice(&report.stdout).expect("parse report json");
    assert_eq!(report_json["total_files"], 5);
    assert!(report_json["hub_files"]
        .as_array()
        .is_some_and(|a| !a.is_empty()));

    let _ = fs::remove_dir_all(&ws);
}
