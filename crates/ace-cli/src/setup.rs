use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;

const RULE_BLOCK: &str = r#"<!-- local-ace:start -->
## Codebase Navigation (local-ace)
- For conceptual queries or unknown file locations, call `ace_codebase_search(detail="peek")` first, then fetch exact bodies via `ace_symbol_outline(symbol_ids=[...])`.
- Before modifying shared functions/types, call `ace_find_references` and `ace_related_files` to inspect callers and blast radius.
- When you already know the exact file path and line range, use native `Read` directly.
<!-- local-ace:end -->"#;

pub fn run_setup(workspace_root: &Path, client: &str, enforce_tools: bool, uninstall: bool) -> Result<()> {
    let target_claude = matches!(client, "all" | "claude");
    let target_cursor = matches!(client, "all" | "cursor");
    let target_codex = matches!(client, "all" | "codex");
    let target_windsurf = matches!(client, "all" | "windsurf");
    let exe_path = std::env::current_exe()?.to_string_lossy().into_owned();

    if target_claude {
        update_mcp_json(&workspace_root.join(".mcp.json"), &exe_path, workspace_root, uninstall)?;
        let claude_md = workspace_root.join("CLAUDE.md");
        let existing = std::fs::read_to_string(&claude_md).unwrap_or_default();
        let stripped = strip_rule_block(&existing);
        if uninstall {
            if claude_md.exists() {
                std::fs::write(&claude_md, stripped)?;
            }
        } else {
            let updated = if stripped.trim().is_empty() {
                format!("{}\n", RULE_BLOCK)
            } else {
                format!("{}\n\n{}\n", stripped.trim_end(), RULE_BLOCK)
            };
            std::fs::write(&claude_md, updated)?;
        }
        let settings_dir = workspace_root.join(".claude");
        let settings_path = settings_dir.join("settings.json");
        if uninstall {
            // Cleanup must happen regardless of --enforce-tools: leaving a hook behind that
            // points at an uninstalled server would block every Grep in the workspace.
            remove_pregrep_hook(&settings_path)?;
        } else if enforce_tools {
            std::fs::create_dir_all(&settings_dir)?;
            install_pregrep_hook(&settings_path, &exe_path)?;
        }
    }

    if target_cursor {
        let cursor_dir = workspace_root.join(".cursor");
        std::fs::create_dir_all(&cursor_dir)?;
        update_mcp_json(&cursor_dir.join("mcp.json"), &exe_path, workspace_root, uninstall)?;
    }

    if target_codex {
        if let Some(home) = dirs::home_dir() {
            let codex_dir = home.join(".codex");
            let _ = std::fs::create_dir_all(&codex_dir);
            let cfg_path = codex_dir.join("config.toml");
            let raw = std::fs::read_to_string(&cfg_path).unwrap_or_default();
            if let Ok(mut doc) = raw.parse::<toml_edit::DocumentMut>() {
                if uninstall {
                    if let Some(tbl) = doc.get_mut("mcp_servers").and_then(|v| v.as_table_mut()) {
                        tbl.remove("local-ace");
                    }
                } else {
                    if !doc.contains_key("mcp_servers") {
                        doc["mcp_servers"] = toml_edit::table();
                    }
                    doc["mcp_servers"]["local-ace"]["command"] = toml_edit::value(&exe_path);
                    let mut arr = toml_edit::Array::new();
                    arr.push("serve");
                    arr.push("--root");
                    arr.push(workspace_root.to_string_lossy().as_ref());
                    doc["mcp_servers"]["local-ace"]["args"] = toml_edit::value(arr);
                }
                let _ = std::fs::write(&cfg_path, doc.to_string());
            }
        }
    }

    if target_windsurf {
        // Windsurf keeps a single global MCP config at ~/.codeium/windsurf/mcp_config.json;
        // it has no per-workspace file, so the workspace root is pinned in `args` instead.
        if let Some(home) = dirs::home_dir() {
            let cfg_dir = home.join(".codeium").join("windsurf");
            let _ = std::fs::create_dir_all(&cfg_dir);
            update_mcp_json(&cfg_dir.join("mcp_config.json"), &exe_path, workspace_root, uninstall)?;
        }
    }

    eprintln!(
        "local-ace setup {} (client={}) for {}",
        if uninstall { "uninstalled" } else { "completed" },
        client,
        workspace_root.display()
    );
    Ok(())
}

fn update_mcp_json(path: &Path, exe_path: &str, workspace_root: &Path, uninstall: bool) -> Result<()> {
    let mut val: Value = if path.exists() {
        serde_json::from_str(&std::fs::read_to_string(path)?).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if uninstall {
        if let Some(servers) = val.get_mut("mcpServers").and_then(|v| v.as_object_mut()) {
            servers.remove("local-ace");
        }
    } else {
        let servers = val
            .as_object_mut()
            .unwrap()
            .entry("mcpServers")
            .or_insert_with(|| json!({}));
        servers.as_object_mut().unwrap().insert(
            "local-ace".to_string(),
            json!({
                "command": exe_path,
                "args": ["serve", "--root", workspace_root.to_string_lossy()]
            }),
        );
    }
    std::fs::write(path, serde_json::to_string_pretty(&val)?)?;
    Ok(())
}

fn strip_rule_block(content: &str) -> String {
    if let (Some(start), Some(end)) = (
        content.find("<!-- local-ace:start -->"),
        content.find("<!-- local-ace:end -->"),
    ) {
        let after = end + "<!-- local-ace:end -->".len();
        format!("{}{}", content[..start].trim_end(), &content[after..])
    } else {
        content.to_string()
    }
}

/// Substring that identifies our hook regardless of where the binary lives, so uninstall
/// works even when run from a different build.
const HOOK_MARKER: &str = "hook pre-grep";

fn hook_entry(exe_path: &str) -> Value {
    json!({
        "matcher": "Grep",
        "hooks": [
            { "type": "command", "command": format!("\"{}\" hook pre-grep", exe_path) }
        ]
    })
}

/// Whether the `PreToolUse` Grep hook is currently installed for this workspace.
pub fn is_pregrep_hook_installed(workspace_root: &Path) -> bool {
    let settings = read_settings(&workspace_root.join(".claude").join("settings.json"));
    settings
        .get("hooks")
        .and_then(|h| h.get("PreToolUse"))
        .and_then(|v| v.as_array())
        .map(|entries| entries.iter().any(is_local_ace_hook))
        .unwrap_or(false)
}

fn is_local_ace_hook(entry: &Value) -> bool {
    entry
        .get("hooks")
        .and_then(|h| h.as_array())
        .map(|hooks| {
            hooks.iter().any(|h| {
                h.get("command")
                    .and_then(|c| c.as_str())
                    .map(|c| c.contains(HOOK_MARKER))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

fn read_settings(path: &Path) -> Value {
    if path.exists() {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    }
}

/// Add the Grep hook without disturbing hooks the user already configured.
fn install_pregrep_hook(path: &Path, exe_path: &str) -> Result<()> {
    let mut settings = read_settings(path);
    if !settings.is_object() {
        settings = json!({});
    }
    let root = settings.as_object_mut().unwrap();
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    let pre = hooks
        .as_object_mut()
        .unwrap()
        .entry("PreToolUse")
        .or_insert_with(|| json!([]));
    if !pre.is_array() {
        *pre = json!([]);
    }
    let arr = pre.as_array_mut().unwrap();
    // Idempotent: drop any previous local-ace entry before adding the current one.
    arr.retain(|e| !is_local_ace_hook(e));
    arr.push(hook_entry(exe_path));
    std::fs::write(path, serde_json::to_string_pretty(&settings)?)?;
    Ok(())
}

fn remove_pregrep_hook(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut settings = read_settings(path);
    if !settings.is_object() {
        return Ok(());
    }
    {
        let Some(hooks) = settings.get_mut("hooks").and_then(|h| h.as_object_mut()) else {
            return Ok(());
        };
        let mut empty = false;
        if let Some(pre) = hooks.get_mut("PreToolUse").and_then(|v| v.as_array_mut()) {
            pre.retain(|e| !is_local_ace_hook(e));
            empty = pre.is_empty();
        }
        if empty {
            hooks.remove("PreToolUse");
        }
    }
    let drop_hooks = settings
        .get("hooks")
        .and_then(|h| h.as_object())
        .map(|h| h.is_empty())
        .unwrap_or(false);
    if drop_hooks {
        settings.as_object_mut().unwrap().remove("hooks");
    }
    std::fs::write(path, serde_json::to_string_pretty(&settings)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_settings(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ace_setup_{}_{}_{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("settings.json")
    }

    fn pre_tool_use(path: &Path) -> Vec<Value> {
        read_settings(path)
            .get("hooks")
            .and_then(|h| h.get("PreToolUse"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn test_install_preserves_existing_hooks() {
        let path = tmp_settings("preserve");
        let user_hook = json!({
            "matcher": "Bash",
            "hooks": [{ "type": "command", "command": "my-linter" }]
        });
        std::fs::write(
            &path,
            serde_json::to_string(&json!({ "hooks": { "PreToolUse": [user_hook] } })).unwrap(),
        )
        .unwrap();

        install_pregrep_hook(&path, "C:/bin/local-ace.exe").unwrap();
        let entries = pre_tool_use(&path);
        assert_eq!(entries.len(), 2, "user hook must survive: {:?}", entries);
        assert!(entries.iter().any(|e| e["matcher"] == "Bash"));
        assert_eq!(entries.iter().filter(|e| is_local_ace_hook(e)).count(), 1);
    }

    #[test]
    fn test_install_is_idempotent() {
        let path = tmp_settings("idempotent");
        install_pregrep_hook(&path, "a.exe").unwrap();
        install_pregrep_hook(&path, "b.exe").unwrap();
        let entries = pre_tool_use(&path);
        assert_eq!(entries.iter().filter(|e| is_local_ace_hook(e)).count(), 1);
        assert!(entries[0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("b.exe"));
    }

    #[test]
    fn test_uninstall_removes_only_our_hook() {
        let path = tmp_settings("uninstall");
        let user_hook = json!({
            "matcher": "Bash",
            "hooks": [{ "type": "command", "command": "my-linter" }]
        });
        std::fs::write(
            &path,
            serde_json::to_string(&json!({ "hooks": { "PreToolUse": [user_hook] } })).unwrap(),
        )
        .unwrap();
        install_pregrep_hook(&path, "a.exe").unwrap();
        remove_pregrep_hook(&path).unwrap();

        let entries = pre_tool_use(&path);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["matcher"], "Bash");
    }

    #[test]
    fn test_uninstall_drops_empty_hooks_section() {
        let path = tmp_settings("empty");
        install_pregrep_hook(&path, "a.exe").unwrap();
        remove_pregrep_hook(&path).unwrap();
        let settings = read_settings(&path);
        assert!(settings.get("hooks").is_none(), "got {:?}", settings);
    }

    #[test]
    fn test_uninstall_on_missing_file_is_noop() {
        let path = tmp_settings("missing");
        assert!(remove_pregrep_hook(&path).is_ok());
        assert!(!path.exists());
    }
}
