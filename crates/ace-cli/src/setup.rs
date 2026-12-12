use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;

const RULE_BLOCK: &str = r#"<!-- local-ace:start -->
## Codebase Navigation (local-ace)
- For conceptual queries or unknown file locations, call `ace_codebase_search(detail="peek")` first, then fetch exact bodies via `ace_symbol_outline(symbol_ids=[...])`.
- Before modifying shared functions/types, call `ace_find_references` and `ace_related_files` to inspect callers and blast radius.
- When you already know the exact file path and line range, use native `Read` directly.
<!-- local-ace:end -->"#;

/// The model this project's retrieval quality was measured with.
///
/// `bench recall` on this repository scores Hit@5 0.879 with it against 0.793 for
/// lexical-only. Kept as a constant so the guidance printed here, the config written here and
/// the numbers in the docs cannot drift apart.
const SEMANTIC_MODEL: &str = "onnx-community/F2LLM-v2-0.6B-ONNX";

/// Write the embedding configuration into the *global* config file.
///
/// Global rather than per-repository because the index is the only per-repository artifact;
/// pointing every workspace at the same model is what lets one download serve all of them.
/// The trade-off is that a repository-level `local-ace.toml` shadows this file entirely, so
/// that case is reported instead of silently ignored.
pub fn configure_semantic(workspace_root: &Path, mode: &str) -> Result<()> {
    let enable = match mode {
        "on" | "local" => true,
        "off" | "disabled" => false,
        other => anyhow::bail!("--semantic expects `on` or `off`, got {other:?}"),
    };

    let Some(cfg_dir) = dirs::config_dir() else {
        anyhow::bail!("this platform reports no config directory; set the model via LOCAL_ACE_EMBEDDING_* instead");
    };
    let path = cfg_dir.join("local-ace").join("config.toml");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    write_semantic_config(&path, enable)?;

    if enable {
        eprintln!(
            "Semantic search enabled: provider=local, model={} -> {}\n  \
             The first `local-ace index` downloads the model (~600 MB) and embeds every chunk;\n  \
             measured on this repository that is ~4 min for 900 chunks, then ~55 ms per query.",
            SEMANTIC_MODEL,
            path.display()
        );
    } else {
        eprintln!(
            "Semantic search disabled (lexical + symbol graph only) -> {}",
            path.display()
        );
    }

    for shadow in [
        workspace_root.join("local-ace.toml"),
        workspace_root.join(".local-ace").join("config.toml"),
    ] {
        let Ok(raw) = std::fs::read_to_string(&shadow) else {
            continue;
        };
        let overrides_embedding = raw
            .parse::<toml_edit::DocumentMut>()
            .ok()
            .and_then(|doc| doc.get("embedding").and_then(|v| v.as_table()).cloned())
            .map(|tbl| tbl.contains_key("provider") || tbl.contains_key("model"))
            .unwrap_or(false);
        if overrides_embedding {
            eprintln!(
                "warning: {} sets [embedding] keys that override {}",
                shadow.display(),
                path.display()
            );
        }
    }
    Ok(())
}

/// Merge the embedding settings into the config at `path`.
///
/// A file that exists but does not parse is an error, not an empty document: falling back to
/// an empty one silently rewrote a hand-edited config down to the two keys written here, which
/// loses every unrelated setting the user had. Refusing to touch it is the only safe answer.
fn write_semantic_config(path: &Path, enable: bool) -> Result<()> {
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    let mut doc = if raw.trim().is_empty() {
        toml_edit::DocumentMut::new()
    } else {
        raw.parse::<toml_edit::DocumentMut>().map_err(|e| {
            anyhow::anyhow!(
                "refusing to rewrite {}: it does not parse ({e}). Fix or remove it first.",
                path.display()
            )
        })?
    };
    if !doc.contains_key("embedding") {
        doc["embedding"] = toml_edit::table();
    }
    if enable {
        doc["embedding"]["provider"] = toml_edit::value("local");
        doc["embedding"]["model"] = toml_edit::value(SEMANTIC_MODEL);
        if !doc.contains_key("retrieval") {
            doc["retrieval"] = toml_edit::table();
        }
        // Measured ceiling; see RetrievalConfig::max_semantic_weight.
        doc["retrieval"]["max_semantic_weight"] = toml_edit::value(0.2);
    } else {
        doc["embedding"]["provider"] = toml_edit::value("disabled");
    }
    std::fs::write(path, doc.to_string())?;
    Ok(())
}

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

    fn tmp_cfg(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ace_setup_cfg_{}_{}_{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    fn read_doc(path: &std::path::Path) -> toml_edit::DocumentMut {
        std::fs::read_to_string(path).unwrap().parse().unwrap()
    }

    #[test]
    fn test_semantic_on_writes_the_measured_model_and_ceiling() {
        let path = tmp_cfg("on");
        write_semantic_config(&path, true).unwrap();

        let doc = read_doc(&path);
        assert_eq!(doc["embedding"]["provider"].as_str(), Some("local"));
        assert_eq!(doc["embedding"]["model"].as_str(), Some(SEMANTIC_MODEL));
        assert_eq!(doc["retrieval"]["max_semantic_weight"].as_float(), Some(0.2));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn test_semantic_off_keeps_unrelated_settings() {
        let path = tmp_cfg("merge");
        std::fs::write(
            &path,
            "[retrieval]\ndefault_top_k = 7\n\n[embedding]\nprovider = \"local\"\nmodel = \"x\"\n",
        )
        .unwrap();

        write_semantic_config(&path, false).unwrap();

        let doc = read_doc(&path);
        assert_eq!(doc["embedding"]["provider"].as_str(), Some("disabled"));
        assert_eq!(doc["embedding"]["model"].as_str(), Some("x"), "unrelated key must survive");
        assert_eq!(doc["retrieval"]["default_top_k"].as_integer(), Some(7), "unrelated section must survive");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The first implementation parsed a broken file into an empty document and wrote that
    /// back, silently reducing a hand-edited config to the two keys it manages.
    #[test]
    fn test_unparseable_config_is_refused_not_overwritten() {
        let path = tmp_cfg("broken");
        let original = "[retrieval]\ndefault_top_k = 7\n[retrieval]\ndefault_top_k = 9\n";
        std::fs::write(&path, original).unwrap();

        let err = write_semantic_config(&path, false).unwrap_err().to_string();

        assert!(err.contains("does not parse"), "got {err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "the file must be left byte-identical when it cannot be parsed"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
