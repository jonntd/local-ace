use serde::Deserialize;
use std::io::Read;
use std::path::Path;

#[derive(Deserialize, Default)]
struct HookInput {
    #[serde(default)]
    tool_input: ToolInput,
}

#[derive(Deserialize, Default)]
struct ToolInput {
    path: Option<String>,
    pattern: Option<String>,
}

/// Minimum query length we consider worth blocking.
///
/// Counted in `char`s, not bytes: `"索引"` is two characters but six bytes, and a
/// byte-based threshold would have let a single Chinese character through as if it
/// were a three-character query.
const MIN_BLOCKABLE_PATTERN_CHARS: usize = 3;

/// A path counts as "broad" when the caller did not narrow the search at all.
///
/// The relative spellings alone were not enough: a client that sends the workspace root as an
/// absolute path (`/Users/me/repo`) got an unblocked broad Grep, which is the one thing this
/// hook exists to prevent. The hook's working directory is the client's, so comparing the
/// canonicalised argument against it recognises the same request written differently.
fn is_workspace_wide(target_path: &str) -> bool {
    is_workspace_wide_against(target_path, std::env::current_dir().ok().as_deref())
}

/// The cwd is a parameter so the absolute-path branch can be tested without changing the
/// process working directory, which is global state shared by every test in the binary.
fn is_workspace_wide_against(target_path: &str, cwd: Option<&Path>) -> bool {
    if matches!(target_path, "" | "." | "./" | ".\\") {
        return true;
    }
    let Some(cwd) = cwd else { return false };
    let p = Path::new(target_path);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    let (Ok(arg), Ok(cwd)) = (candidate.canonicalize(), cwd.canonicalize()) else {
        return false;
    };
    arg == cwd
}

fn block_reason(pattern: &str) -> String {
    format!(
        "Blocked broad workspace Grep('{}'). Call ace_codebase_search(query=\"{}\", detail=\"peek\") first (<600 tokens), or pass a specific file path to Grep.",
        pattern, pattern
    )
}

pub fn evaluate_pre_grep(raw_json: &str) -> (i32, Option<String>) {
    let parsed: HookInput = match serde_json::from_str(raw_json) {
        Ok(v) => v,
        Err(_) => return (0, None),
    };
    let target_path = parsed.tool_input.path.unwrap_or_default();
    let pattern = parsed.tool_input.pattern.unwrap_or_default();

    // An explicit file is a narrow search -- the engine cannot beat it on a single file.
    if !target_path.is_empty() && Path::new(&target_path).is_file() {
        return (0, None);
    }
    if is_workspace_wide(&target_path) && pattern.chars().count() >= MIN_BLOCKABLE_PATTERN_CHARS {
        return (2, Some(block_reason(&pattern)));
    }
    (0, None)
}

pub fn run_pre_grep_hook() -> i32 {
    let mut buf = String::new();
    let _ = std::io::stdin().read_to_string(&mut buf);
    let (code, msg) = evaluate_pre_grep(&buf);
    if let Some(m) = msg {
        eprintln!("{}", m);
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_blocks_broad_grep() {
        let (code, msg) = evaluate_pre_grep(r#"{"tool_input":{"pattern":"hybrid_search"}}"#);
        assert_eq!(code, 2);
        assert!(msg.unwrap().contains("ace_codebase_search"));
    }

    #[test]
    fn test_allows_malformed_json() {
        let (code, _) = evaluate_pre_grep("not-json");
        assert_eq!(code, 0);
    }

    #[test]
    fn test_allows_grep_scoped_to_a_real_file() {
        // The file only has to exist; the hook never opens it.
        let path = std::env::current_exe().unwrap();
        let raw = format!(
            r#"{{"tool_input":{{"path":"{}","pattern":"hybrid_search"}}}}"#,
            path.display().to_string().replace('\\', "\\\\")
        );
        let (code, msg) = evaluate_pre_grep(&raw);
        assert_eq!(code, 0, "a single-file Grep must pass through");
        assert!(msg.is_none());
    }

    #[test]
    fn test_allows_grep_scoped_to_a_directory() {
        let raw = r#"{"tool_input":{"path":"crates/ace-engine","pattern":"hybrid_search"}}"#;
        let (code, _) = evaluate_pre_grep(raw);
        assert_eq!(
            code, 0,
            "a narrowed directory is not a workspace-wide search"
        );
    }

    #[test]
    fn test_short_patterns_are_not_blocked() {
        // Two characters match too much to be a real query but too little to justify
        // a hard block -- the user is probably probing.
        let (code, _) = evaluate_pre_grep(r#"{"tool_input":{"pattern":"fn"}}"#);
        assert_eq!(code, 0);
    }

    #[test]
    fn test_a_single_cjk_character_is_not_a_query() {
        // Three bytes, one character: a byte-based length check would have blocked this.
        let (code, _) = evaluate_pre_grep(r#"{"tool_input":{"pattern":"库"}}"#);
        assert_eq!(code, 0);
    }

    #[test]
    fn test_a_real_cjk_query_is_blocked() {
        let (code, msg) = evaluate_pre_grep(r#"{"tool_input":{"pattern":"索引构建"}}"#);
        assert_eq!(code, 2);
        assert!(msg.unwrap().contains("ace_codebase_search"));
    }

    #[test]
    fn test_explicit_dot_path_is_still_workspace_wide() {
        for path in [".", "./", ".\\"] {
            let raw = format!(
                r#"{{"tool_input":{{"path":"{}","pattern":"hybrid_search"}}}}"#,
                path.replace('\\', "\\\\")
            );
            assert_eq!(
                evaluate_pre_grep(&raw).0,
                2,
                "path {:?} means the whole tree",
                path
            );
        }
    }

    #[test]
    fn test_missing_tool_input_is_not_a_block() {
        assert_eq!(evaluate_pre_grep(r#"{}"#).0, 0);
        assert_eq!(evaluate_pre_grep(r#"{"tool_input":{}}"#).0, 0);
    }
    /// The relative spellings were the only ones recognised, so a client sending the workspace
    /// root as an absolute path got an unblocked broad Grep -- the one case this hook exists
    /// to stop.
    #[test]
    fn test_an_absolute_path_to_the_workspace_root_is_also_broad() {
        let dir = std::env::temp_dir().join(format!("ace_hook_abs_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let abs = dir.to_string_lossy().to_string();

        assert!(is_workspace_wide_against(&abs, Some(&dir)));
        assert!(is_workspace_wide_against(&format!("{}/.", abs), Some(&dir)));

        std::fs::create_dir_all(dir.join("src")).unwrap();
        assert!(
            !is_workspace_wide_against(&format!("{}/src", abs), Some(&dir)),
            "a subdirectory is a narrowed search and must not be blocked"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_relative_spellings_of_workspace_root_are_broad() {
        let dir = std::env::temp_dir().join(format!("ace_hook_rel_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        assert!(is_workspace_wide_against("./.", Some(&dir)));
        assert!(is_workspace_wide_against("src/..", Some(&dir)));
        assert!(!is_workspace_wide_against("src", Some(&dir)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
