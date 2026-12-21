use anyhow::Result;
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;

/// Write `data` to `path` through a same-directory temp file and a rename.
///
/// Every file this module touches is a user-authored config (`.mcp.json`, `CLAUDE.md`,
/// `~/.codex/config.toml`, ...). A direct `fs::write` that was interrupted -- crash, full
/// disk, power loss -- left a truncated file behind, and a truncated config is worse than
/// a missing one: the client reads it, fails, and the user has no backup of what was
/// there. The rename makes the swap atomic: the destination holds either the old bytes or
/// the new ones, never half of either.
fn write_atomically(path: &Path, data: &str) -> Result<()> {
    let dir = path.parent().ok_or_else(|| {
        anyhow::anyhow!(
            "cannot write {}: the path has no parent directory",
            path.display()
        )
    })?;
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let tmp = dir.join(format!(".{stem}.local-ace-tmp.{}", std::process::id()));
    // Preserve the destination's permissions before any content is written: `File::create`
    // uses the process umask (typically 0644), so replacing a 0600 config through a temp
    // file widened it and exposed its contents to other local users.
    let existing_perms = std::fs::metadata(path).ok().map(|m| m.permissions());
    let mut f = std::fs::File::create(&tmp)?;
    if let Some(perms) = existing_perms {
        if let Err(e) = std::fs::set_permissions(&tmp, perms) {
            drop(f);
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
    }
    if let Err(e) = f.write_all(data.as_bytes()).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    drop(f);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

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
        if config_overrides_embedding(&raw) {
            eprintln!(
                "warning: {} sets [embedding] keys that override {}",
                shadow.display(),
                path.display()
            );
        }
    }
    Ok(())
}

/// Whether a workspace-level config file sets any `[embedding]` key, i.e. shadows the global
/// config written by [`configure_semantic`].
///
/// `as_table()` only matches a `[embedding]` header; an inline `embedding = { provider = ... }`
/// is a `Value::InlineTable` and was silently treated as "no override", so the warning the
/// doc comment promises never printed for that spelling.
fn config_overrides_embedding(raw: &str) -> bool {
    raw.parse::<toml_edit::DocumentMut>()
        .ok()
        .and_then(|doc| {
            doc.get("embedding")
                .and_then(|v| v.as_table_like())
                .map(|tbl| tbl.contains_key("provider") || tbl.contains_key("model"))
        })
        .unwrap_or(false)
}

/// Return `doc[key]` as a table, creating it when absent, or an error naming the file.
///
/// Direct indexing (`doc[key][subkey] = ...`) panicked with `index not found` when a
/// hand-edited config held a scalar or array under `key` -- `embedding = "disabled"` or
/// `mcp_servers = "nope"` crashed `setup` instead of refusing the file.
fn table_entry<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    key: &str,
    path: &Path,
) -> Result<&'a mut dyn toml_edit::TableLike> {
    if !doc.contains_key(key) {
        doc[key] = toml_edit::table();
    }
    doc.get_mut(key)
        .and_then(|item| item.as_table_like_mut())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{}: `{key}` is not a TOML table; refusing to overwrite it.",
                path.display()
            )
        })
}

/// Merge the embedding settings into the config at `path`.
///
/// A file that exists but does not parse is an error, not an empty document: falling back to
/// an empty one silently rewrote a hand-edited config down to the two keys written here, which
/// loses every unrelated setting the user had. Refusing to touch it is the only safe answer.
fn write_semantic_config(path: &Path, enable: bool) -> Result<()> {
    // A file that exists but cannot be decoded is the same data-loss case as one that cannot
    // be parsed: `unwrap_or_default()` here used to yield an empty document that was rewritten
    // with only our keys. Refuse and leave the bytes alone. Only a genuinely missing file is
    // an empty document.
    let raw = if path.exists() {
        std::fs::read_to_string(path).map_err(|e| {
            anyhow::anyhow!(
                "refusing to rewrite {}: it cannot be read ({e}). Fix or remove it first.",
                path.display()
            )
        })?
    } else {
        String::new()
    };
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
    {
        let embedding = table_entry(&mut doc, "embedding", path)?;
        if enable {
            embedding.insert("provider", toml_edit::value("local"));
            embedding.insert("model", toml_edit::value(SEMANTIC_MODEL));
        } else {
            embedding.insert("provider", toml_edit::value("disabled"));
        }
    }
    if enable {
        // Measured ceiling; see RetrievalConfig::max_semantic_weight.
        let retrieval = table_entry(&mut doc, "retrieval", path)?;
        retrieval.insert("max_semantic_weight", toml_edit::value(0.2));
    }
    write_atomically(path, &doc.to_string())?;
    Ok(())
}

pub fn run_setup(
    workspace_root: &Path,
    client: &str,
    enforce_tools: bool,
    uninstall: bool,
) -> Result<()> {
    // An unknown value matched none of the branches below, wrote nothing, and still printed
    // "setup completed", so a typo like `--client claud` looked like a successful install.
    if !matches!(client, "all" | "claude" | "cursor" | "codex" | "windsurf") {
        anyhow::bail!("--client expects all, claude, cursor, codex or windsurf, got {client:?}");
    }
    let target_claude = matches!(client, "all" | "claude");
    let target_cursor = matches!(client, "all" | "cursor");
    let target_codex = matches!(client, "all" | "codex");
    let target_windsurf = matches!(client, "all" | "windsurf");
    let exe_path = std::env::current_exe()?.to_string_lossy().into_owned();

    if target_claude {
        update_mcp_json(
            &workspace_root.join(".mcp.json"),
            &exe_path,
            workspace_root,
            uninstall,
        )?;
        let claude_md = workspace_root.join("CLAUDE.md");
        // Refuse an existing file we cannot decode instead of treating it as empty and
        // replacing it with just the rule block -- that silently destroyed hand-written docs.
        let existing = if claude_md.exists() {
            std::fs::read_to_string(&claude_md).map_err(|e| {
                anyhow::anyhow!(
                    "refusing to rewrite {}: it cannot be read ({e}). Fix or remove it first.",
                    claude_md.display()
                )
            })?
        } else {
            String::new()
        };
        let stripped = strip_rule_block(&existing);
        if uninstall {
            if claude_md.exists() {
                write_atomically(&claude_md, &stripped)?;
            }
        } else {
            let updated = if stripped.trim().is_empty() {
                format!("{}\n", RULE_BLOCK)
            } else {
                format!("{}\n\n{}\n", stripped.trim_end(), RULE_BLOCK)
            };
            write_atomically(&claude_md, &updated)?;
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
        if !uninstall {
            std::fs::create_dir_all(&cursor_dir)?;
        }
        update_mcp_json(
            &cursor_dir.join("mcp.json"),
            &exe_path,
            workspace_root,
            uninstall,
        )?;
    }

    if target_codex {
        if let Some(home) = dirs::home_dir() {
            update_codex_toml(
                &home.join(".codex").join("config.toml"),
                &exe_path,
                workspace_root,
                uninstall,
            )?;
        }
    }

    if target_windsurf {
        // Windsurf keeps a single global MCP config at ~/.codeium/windsurf/mcp_config.json;
        // it has no per-workspace file, so the workspace root is pinned in `args` instead.
        if let Some(home) = dirs::home_dir() {
            let cfg_dir = home.join(".codeium").join("windsurf");
            if !uninstall {
                std::fs::create_dir_all(&cfg_dir)?;
            }
            update_mcp_json(
                &cfg_dir.join("mcp_config.json"),
                &exe_path,
                workspace_root,
                uninstall,
            )?;
        }
    }

    eprintln!(
        "local-ace setup {} (client={}) for {}",
        if uninstall {
            "uninstalled"
        } else {
            "completed"
        },
        client,
        workspace_root.display()
    );
    Ok(())
}

fn update_mcp_json(
    path: &Path,
    exe_path: &str,
    workspace_root: &Path,
    uninstall: bool,
) -> Result<()> {
    // Uninstall must not create the file it is removing an entry from: `.mcp.json`,
    // `.cursor/mcp.json` and the Windsurf config are all paths this function used to touch
    // unconditionally, leaving an empty `{}` behind in a client the user never installed.
    if uninstall && !path.exists() {
        return Ok(());
    }
    // `unwrap_or_else(|_| json!({}))` here meant one trailing comma in a hand-edited
    // `.mcp.json` replaced every other MCP server the user had configured. See `read_settings`.
    let mut val: Value = if path.exists() {
        let raw = std::fs::read_to_string(path)?;
        serde_json::from_str(&raw).map_err(|e| {
            anyhow::anyhow!(
                "{} is not valid JSON ({}). Fix or remove it, then re-run `local-ace setup`.",
                path.display(),
                e
            )
        })?
    } else {
        json!({})
    };
    if uninstall {
        let removed = val
            .get_mut("mcpServers")
            .and_then(|v| v.as_object_mut())
            .map(|servers| servers.remove("local-ace").is_some())
            .unwrap_or(false);
        // Rewriting a file we did not change only reformats the user's JSON.
        if !removed {
            return Ok(());
        }
    } else {
        let root = root_object(&mut val, path)?;
        let servers = root.entry("mcpServers").or_insert_with(|| json!({}));
        let servers = servers.as_object_mut().ok_or_else(|| {
            anyhow::anyhow!(
                "{}: `mcpServers` is not a JSON object; refusing to overwrite it.",
                path.display()
            )
        })?;
        servers.insert(
            "local-ace".to_string(),
            json!({
                "command": exe_path,
                "args": ["serve", "--root", workspace_root.to_string_lossy()]
            }),
        );
    }
    write_atomically(path, &serde_json::to_string_pretty(&val)?)?;
    Ok(())
}

/// Registers (or removes) `local-ace` in Codex's `~/.codex/config.toml`.
///
/// Same three rules as [`update_mcp_json`], and this branch used to break all of them: the
/// read was `unwrap_or_default()` and the write was `let _ =`, so a `config.toml` that could
/// not be read came back as an empty string, parsed as an empty document, and was rewritten
/// with nothing in it but our entry -- every other Codex setting the user had was gone, with
/// no message and no error. A file that exists but does not parse now fails loudly and is
/// left byte-for-byte alone.
fn update_codex_toml(
    path: &Path,
    exe_path: &str,
    workspace_root: &Path,
    uninstall: bool,
) -> Result<()> {
    if uninstall && !path.exists() {
        return Ok(());
    }
    let mut doc = if path.exists() {
        let raw = std::fs::read_to_string(path)?;
        raw.parse::<toml_edit::DocumentMut>().map_err(|e| {
            anyhow::anyhow!(
                "{} is not valid TOML ({}). Fix or remove it, then re-run `local-ace setup`.",
                path.display(),
                e
            )
        })?
    } else {
        toml_edit::DocumentMut::new()
    };
    if uninstall {
        let removed = doc
            .get_mut("mcp_servers")
            .and_then(|v| v.as_table_like_mut())
            .map(|tbl| tbl.remove("local-ace").is_some())
            .unwrap_or(false);
        // Rewriting a file we did not change only reformats the user's TOML.
        if !removed {
            return Ok(());
        }
    } else {
        // An inline `mcp_servers = { ... }` can only hold inline values, and `InlineTable`'s
        // `TableLike::insert` unwraps `Item::into_value()`, so inserting `Item::Table` there
        // would panic.
        let parent_is_inline = doc
            .get("mcp_servers")
            .map(|item| item.is_value())
            .unwrap_or(false);
        let mcp_servers = table_entry(&mut doc, "mcp_servers", path)?;
        if !mcp_servers.contains_key("local-ace") {
            let fresh = if parent_is_inline {
                toml_edit::value(toml_edit::InlineTable::new())
            } else {
                toml_edit::table()
            };
            mcp_servers.insert("local-ace", fresh);
        }
        let entry = mcp_servers
            .get_mut("local-ace")
            .and_then(|item| item.as_table_like_mut())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{}: `mcp_servers.local-ace` is not a TOML table; refusing to overwrite it.",
                    path.display()
                )
            })?;
        entry.insert("command", toml_edit::value(exe_path));
        let mut arr = toml_edit::Array::new();
        arr.push("serve");
        arr.push("--root");
        arr.push(workspace_root.to_string_lossy().as_ref());
        entry.insert("args", toml_edit::value(arr));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_atomically(path, &doc.to_string())?;
    Ok(())
}

fn strip_rule_block(content: &str) -> String {
    const START: &str = "<!-- local-ace:start -->";
    const END: &str = "<!-- local-ace:end -->";
    if let (Some(start), Some(end)) = (content.find(START), content.find(END)) {
        // An end marker before the start marker would make `content[after..]` re-emit the text
        // between them a second time. Leave a document in that state alone rather than
        // duplicating it.
        if end < start {
            return content.to_string();
        }
        let after = end + END.len();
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
    // A settings file that does not parse means we cannot tell, so report "not installed":
    // this is a status probe and must not turn `doctor` into an error.
    let Ok(settings) = read_settings(&workspace_root.join(".claude").join("settings.json")) else {
        return false;
    };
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

/// Read a JSON settings file, refusing one that does not parse.
///
/// This used to be `...ok().unwrap_or_else(|| json!({}))`, which turned a trailing comma -- or
/// a `//` comment, both common in hand-edited JSON -- into an empty object that the caller then
/// wrote back over the original. Every other MCP server and every other hook in that file
/// disappeared, and `setup` reported success. Same rule as the TOML layer (invariant #4):
/// report the file, leave its bytes alone.
fn read_settings(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(json!({}));
    }
    let raw = std::fs::read_to_string(path)?;
    serde_json::from_str(&raw).map_err(|e| {
        anyhow::anyhow!(
            "{} is not valid JSON ({}). Fix or remove it, then re-run `local-ace setup`.",
            path.display(),
            e
        )
    })
}

/// The JSON object at the root of `path`, or an error naming the file.
fn root_object<'a>(
    val: &'a mut Value,
    path: &Path,
) -> Result<&'a mut serde_json::Map<String, Value>> {
    val.as_object_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "{} does not hold a JSON object at its root; refusing to overwrite it.",
            path.display()
        )
    })
}

/// Add the Grep hook without disturbing hooks the user already configured.
fn install_pregrep_hook(path: &Path, exe_path: &str) -> Result<()> {
    let mut settings = read_settings(path)?;
    let root = root_object(&mut settings, path)?;
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    let hooks = hooks.as_object_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "{}: `hooks` is not a JSON object; refusing to overwrite it.",
            path.display()
        )
    })?;
    let pre = hooks.entry("PreToolUse").or_insert_with(|| json!([]));
    let arr = pre.as_array_mut().ok_or_else(|| {
        anyhow::anyhow!(
            "{}: `hooks.PreToolUse` is not a JSON array; refusing to overwrite it.",
            path.display()
        )
    })?;
    // Idempotent: drop any previous local-ace entry before adding the current one.
    arr.retain(|e| !is_local_ace_hook(e));
    arr.push(hook_entry(exe_path));
    write_atomically(path, &serde_json::to_string_pretty(&settings)?)?;
    Ok(())
}

fn remove_pregrep_hook(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut settings = read_settings(path)?;
    if !settings.is_object() {
        return Ok(());
    }
    let mut removed = false;
    {
        let Some(hooks) = settings.get_mut("hooks").and_then(|h| h.as_object_mut()) else {
            return Ok(());
        };
        let mut empty = false;
        if let Some(pre) = hooks.get_mut("PreToolUse").and_then(|v| v.as_array_mut()) {
            let before = pre.len();
            pre.retain(|e| !is_local_ace_hook(e));
            removed = pre.len() != before;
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
        root_object(&mut settings, path)?.remove("hooks");
    }
    // Nothing of ours was in the file: rewriting it would only reformat the user's JSON.
    if !removed {
        return Ok(());
    }
    write_atomically(path, &serde_json::to_string_pretty(&settings)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `write_atomically` must land the new bytes and clean up its temp file: a leftover
    /// `.mcp.json.local-ace-tmp.<pid>` would itself become junk the next client reads.
    #[test]
    fn test_write_atomically_replaces_content_and_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!(
            "ace_atomic_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mcp.json");
        std::fs::write(&path, "{\"old\":true}").unwrap();

        write_atomically(&path, "{\"new\":true}").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"new\":true}");
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("local-ace-tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "the temp file must be renamed away, found {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--client` accepts exactly the values the PRD lists. An unknown value used to match
    /// no branch, write nothing, and still print "setup completed", so a typo looked like a
    /// successful install.
    #[test]
    fn test_an_unknown_client_is_refused_instead_of_silently_doing_nothing() {
        let dir = std::env::temp_dir().join(format!(
            "ace_setup_unknown_client_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let err = run_setup(&dir, "claud", false, false)
            .expect_err("an unknown --client value must be rejected");
        assert!(
            err.to_string().contains("claud"),
            "error must name the bad value: {err}"
        );
        assert!(!dir.join(".mcp.json").exists(), "nothing may be written");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Replacing a config through a fresh temp file must not change its permissions: a
    /// 0600 config holding tokens used to come back as the temp file's default 0644.
    #[cfg(unix)]
    #[test]
    fn test_write_atomically_preserves_the_destination_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "ace_atomic_perms_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\"old\":true}").unwrap();
        // A mode no typical umask produces, so the assertion distinguishes "preserved"
        // from "coincidentally equal to the temp file's default".
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o604)).unwrap();

        write_atomically(&path, "{\"new\":true}").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o604,
            "atomic replace must preserve the existing file's permissions"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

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
            .unwrap()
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
        let settings = read_settings(&path).unwrap();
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
        assert_eq!(
            doc["retrieval"]["max_semantic_weight"].as_float(),
            Some(0.2)
        );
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
        assert_eq!(
            doc["embedding"]["model"].as_str(),
            Some("x"),
            "unrelated key must survive"
        );
        assert_eq!(
            doc["retrieval"]["default_top_k"].as_integer(),
            Some(7),
            "unrelated section must survive"
        );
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
    /// `read_to_string().unwrap_or_default()` turned an existing config whose bytes are not
    /// UTF-8 into an empty document, which was then rewritten with only our keys -- the same
    /// data loss as the unparseable case, just at the read step instead of the parse step.
    #[test]
    fn test_an_unreadable_config_is_refused_not_overwritten() {
        let path = tmp_cfg("non_utf8");
        let original = [0x5b, 0xff, 0xfe, 0x5d]; // `[` + invalid bytes + `]`
        std::fs::write(&path, original).unwrap();

        let err = write_semantic_config(&path, false).unwrap_err().to_string();
        assert!(
            err.contains("cannot be read") || err.contains("read"),
            "got {err}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "the file must be left byte-identical when it cannot be read"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The CLAUDE.md branch had the same `unwrap_or_default()` read: a file that exists but
    /// cannot be decoded as UTF-8 came back empty and was replaced by the rule block alone,
    /// destroying the user's whole document.
    #[test]
    fn test_an_unreadable_claude_md_is_refused_not_overwritten() {
        let dir = std::env::temp_dir().join(format!(
            "ace_setup_claude_md_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("CLAUDE.md");
        let original = [b'#', b' ', 0xff, 0xfe, b'\n'];
        std::fs::write(&path, original).unwrap();

        let err = run_setup(&dir, "claude", false, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("CLAUDE.md"), "got {err}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "the file must be left byte-identical when it cannot be read"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hand-edited `.mcp.json` with a trailing comma used to be replaced by `{}` plus our
    /// entry, deleting every other MCP server the user had configured -- and `setup` printed
    /// success. Same rule as the TOML layer: refuse, and leave the bytes alone.
    #[test]
    fn test_mcp_json_that_does_not_parse_is_refused_not_replaced() {
        let path = tmp_settings("mcp_broken");
        let original = "{\n  \"mcpServers\": {\n    \"other\": { \"command\": \"x\" },\n  }\n}\n";
        std::fs::write(&path, original).unwrap();

        let err = update_mcp_json(&path, "/bin/local-ace", Path::new("/ws"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not valid JSON"), "got {err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "the file must be byte-identical after a refused write"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// `val.as_object_mut().unwrap()` panicked on a root that is not an object. A panic in the
    /// installer is worse than an error message, and the message can name the file.
    #[test]
    fn test_mcp_json_with_a_non_object_root_errors_instead_of_panicking() {
        let path = tmp_settings("mcp_array");
        let original = "[1, 2, 3]";
        std::fs::write(&path, original).unwrap();

        let err = update_mcp_json(&path, "/bin/local-ace", Path::new("/ws"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not hold a JSON object"), "got {err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// `mcpServers` being a string rather than an object hit the same `unwrap()`.
    #[test]
    fn test_mcp_json_with_a_non_object_mcpservers_errors_instead_of_panicking() {
        let path = tmp_settings("mcp_servers_str");
        let original = "{\"mcpServers\": \"nope\"}";
        std::fs::write(&path, original).unwrap();

        let err = update_mcp_json(&path, "/bin/local-ace", Path::new("/ws"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("mcpServers"), "got {err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Uninstall used to create `.cursor/mcp.json` (and the Windsurf config) in environments
    /// where that client was never installed, leaving an empty `{}` behind.
    #[test]
    fn test_uninstall_does_not_create_a_client_config_that_was_never_there() {
        let path = tmp_settings("mcp_absent");
        assert!(!path.exists());

        update_mcp_json(&path, "/bin/local-ace", Path::new("/ws"), true).unwrap();

        assert!(
            !path.exists(),
            "uninstall must not create the file it removes from"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// An end marker before the start marker made `content[after..]` re-emit the text between
    /// them, duplicating the document instead of stripping a block.
    #[test]
    fn test_strip_rule_block_leaves_reversed_markers_alone() {
        let reversed = "<!-- local-ace:end -->\nkeep me\n<!-- local-ace:start -->\n";
        assert_eq!(strip_rule_block(reversed), reversed);

        let normal = "before\n<!-- local-ace:start -->\nours\n<!-- local-ace:end -->\nafter";
        assert_eq!(strip_rule_block(normal), "before\nafter");
    }

    /// The hook installer shared the same swallow-the-parse-error path, so a `.claude/settings.json`
    /// with a `//` comment lost every other hook the user had.
    #[test]
    fn test_hook_install_refuses_a_settings_file_that_does_not_parse() {
        let path = tmp_settings("hook_broken");
        let original = "{\n  // my notes\n  \"hooks\": {}\n}\n";
        std::fs::write(&path, original).unwrap();

        let err = install_pregrep_hook(&path, "/bin/local-ace")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not valid JSON"), "got {err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn tmp_codex(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ace_codex_{}_{}_{}",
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

    /// The Codex branch used `unwrap_or_default()` on the read: an unreadable or unparseable
    /// `~/.codex/config.toml` became an empty document and was rewritten with only our entry,
    /// silently deleting every other Codex setting the user had.
    #[test]
    fn test_an_unparseable_codex_config_is_refused_not_overwritten() {
        let path = tmp_codex("refuse");
        let original = "[model]\nname = \"o3\"\nthis is not toml at all\n";
        std::fs::write(&path, original).unwrap();

        let err = update_codex_toml(&path, "/bin/local-ace", Path::new("/tmp/ws"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not valid TOML"), "got {err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "the file must be left byte-for-byte alone"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Installing must add our entry and leave the rest of the user's TOML untouched.
    #[test]
    fn test_codex_install_keeps_the_rest_of_the_file() {
        let path = tmp_codex("install");
        std::fs::write(&path, "[model]\nname = \"o3\"\n").unwrap();

        update_codex_toml(&path, "/bin/local-ace", Path::new("/tmp/ws"), false).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("name = \"o3\""), "got {written}");
        assert!(written.contains("local-ace"), "got {written}");
        assert!(written.contains("/bin/local-ace"), "got {written}");
        assert!(written.contains("/tmp/ws"), "got {written}");

        update_codex_toml(&path, "/bin/local-ace", Path::new("/tmp/ws"), true).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(!after.contains("local-ace"), "got {after}");
        assert!(
            after.contains("name = \"o3\""),
            "uninstall must not touch other settings: {after}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Uninstalling must not create the file it is removing an entry from.
    #[test]
    fn test_codex_uninstall_does_not_create_the_file() {
        let path = tmp_codex("absent");
        update_codex_toml(&path, "/bin/local-ace", Path::new("/tmp/ws"), true).unwrap();
        assert!(!path.exists(), "uninstall created {}", path.display());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// `doc["embedding"]["provider"] = ...` panicked with `index not found` when a hand-edited
    /// config had a scalar where a table was expected (`embedding = "disabled"`,
    /// `retrieval = 1`), crashing `setup` instead of naming the file and leaving it alone.
    #[test]
    fn test_semantic_config_with_a_non_table_section_errors_instead_of_panicking() {
        for (name, original, enable) in [
            ("embedding_scalar", "embedding = \"disabled\"\n", false),
            (
                "retrieval_scalar",
                "retrieval = 1\n[embedding]\nprovider = \"local\"\n",
                true,
            ),
        ] {
            let path = tmp_cfg(name);
            std::fs::write(&path, original).unwrap();

            let err = write_semantic_config(&path, enable)
                .unwrap_err()
                .to_string();
            assert!(err.contains("not a TOML table"), "got {err}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                original,
                "the file must be left byte-identical after a refused write"
            );
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// Uninstall used `as_table_mut()`, which only matches a `[mcp_servers]` header: an inline
    /// `mcp_servers = { local-ace = { ... } }` was left in place while setup reported it
    /// removed. Installing into an inline table must not panic on `Item::into_value()` either.
    #[test]
    fn test_codex_install_and_uninstall_round_trip_an_inline_mcp_servers_table() {
        let path = tmp_codex("inline_roundtrip");
        let original = "mcp_servers = { other = { command = \"x\" } }\n";
        std::fs::write(&path, original).unwrap();

        update_codex_toml(&path, "/bin/local-ace", Path::new("/tmp/ws"), false).unwrap();
        let installed = std::fs::read_to_string(&path).unwrap();
        assert!(installed.contains("local-ace"), "got {installed}");
        assert!(installed.contains("other"), "got {installed}");

        update_codex_toml(&path, "/bin/local-ace", Path::new("/tmp/ws"), true).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(!after.contains("local-ace"), "got {after}");
        assert!(after.contains("other"), "got {after}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The Codex branch indexed `doc["mcp_servers"]["local-ace"]["command"]` directly: a scalar
    /// `mcp_servers = "nope"` or an inline `local-ace = "oops"` panicked with `index not found`
    /// instead of naming the file.
    #[test]
    fn test_codex_config_with_a_non_table_entry_errors_instead_of_panicking() {
        for (name, original) in [
            ("mcp_servers_scalar", "mcp_servers = \"nope\"\n"),
            ("entry_scalar", "mcp_servers = { local-ace = \"oops\" }\n"),
        ] {
            let path = tmp_codex(name);
            std::fs::write(&path, original).unwrap();

            let err = update_codex_toml(&path, "/bin/local-ace", Path::new("/tmp/ws"), false)
                .unwrap_err()
                .to_string();
            assert!(err.contains("not a TOML table"), "got {err}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                original,
                "the file must be left byte-identical after a refused write"
            );
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// A workspace-level config that spells the override as an inline table
    /// (`embedding = { provider = "disabled" }`) shadows the global config exactly like a
    /// `[embedding]` header does. `as_table()` only matches the header form, so the shadow
    /// warning was silently skipped and the user was never told why `setup --semantic on`
    /// had no effect.
    #[test]
    fn test_an_inline_embedding_table_counts_as_an_override() {
        assert!(
            config_overrides_embedding("embedding = { provider = \"disabled\" }\n"),
            "an inline embedding table sets provider and must be reported"
        );
        assert!(
            config_overrides_embedding("embedding = { model = \"other\" }\n"),
            "an inline embedding table sets model and must be reported"
        );
        assert!(
            config_overrides_embedding("[embedding]\nmodel = \"other\"\n"),
            "a table header must keep being reported"
        );
        assert!(
            !config_overrides_embedding("embedding = \"disabled\"\n"),
            "a scalar is not an embedding override table"
        );
        assert!(
            !config_overrides_embedding("[retrieval]\ndefault_top_k = 3\n"),
            "unrelated sections are not embedding overrides"
        );
    }
}
