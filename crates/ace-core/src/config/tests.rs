use super::*;

/// Environment variables are process-global, so every test that sets one holds this lock.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn with_env<T>(vars: &[(&str, &str)], f: impl FnOnce() -> T) -> T {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for (k, v) in vars {
        std::env::set_var(k, v);
    }
    let out = f();
    for (k, _) in vars {
        std::env::remove_var(k);
    }
    out
}

/// `NaN` and `inf` parse cleanly as `f64`, and `clamp` does not remove them:
/// `f64::NAN.clamp(0.0, 1.0)` is `NaN`. One bad env var therefore turned every fusion
/// weight and every score into `NaN`. A negative `rrf_k` divides by zero at the rank that
/// cancels it out.
#[test]
fn test_non_finite_and_out_of_range_numbers_are_rejected() {
    with_env(
        &[
            ("LOCAL_ACE_RETRIEVAL_RRF_K", "NaN"),
            ("LOCAL_ACE_RETRIEVAL_MAX_SEMANTIC_WEIGHT", "inf"),
            ("LOCAL_ACE_GIT_COCHANGE_HALF_LIFE_DAYS", "-3"),
            ("LOCAL_ACE_EMBEDDING_SLIDING_WINDOW_OVERLAP_RATIO", "1.5"),
        ],
        || {
            let dir = temp_dir("nonfinite");
            let cfg = load_config(&dir);
            let d = AceConfig::default();
            assert_eq!(
                cfg.retrieval.rrf_k, d.retrieval.rrf_k,
                "NaN rrf_k must fall back"
            );
            assert_eq!(
                cfg.retrieval.max_semantic_weight, d.retrieval.max_semantic_weight,
                "inf weight ceiling must fall back"
            );
            assert_eq!(
                cfg.git.cochange_half_life_days, d.git.cochange_half_life_days,
                "a negative half life must fall back"
            );
            assert_eq!(
                cfg.embedding.sliding_window_overlap_ratio,
                d.embedding.sliding_window_overlap_ratio,
                "an overlap ratio above 1.0 must fall back"
            );
            let _ = std::fs::remove_dir_all(&dir);
        },
    );
}

/// Zero limits look like an empty repository, `timeout_secs = 0` is an immediate
/// reqwest timeout, and inverted chunk/tier thresholds make the setting mean the
/// opposite of what the operator wrote. All four must be reported and repaired.
#[test]
fn test_zero_and_inverted_count_settings_are_repaired() {
    let mut cfg = AceConfig::default();
    cfg.workspace.max_file_bytes = 0;
    cfg.workspace.max_line_chars = 0;
    cfg.embedding.timeout_secs = 0;
    cfg.sync.debounce_ms = 10;
    cfg.chunking.min_non_ws_chars = 5000;
    cfg.chunking.target_non_ws_chars = 4000;
    cfg.chunking.max_non_ws_chars = 3000;
    cfg.storage_tier.upgrade_chunk_threshold = 10;
    cfg.storage_tier.downgrade_chunk_threshold = 100;
    cfg.storage_tier.tier_b_partitions = 0;
    cfg.storage_tier.tier_b_probe = 0;

    let warnings = validate_numeric_settings(&mut cfg);
    let d = AceConfig::default();
    assert_eq!(warnings.len(), 9, "{:?}", warnings);
    assert_eq!(cfg.workspace.max_file_bytes, d.workspace.max_file_bytes);
    assert_eq!(cfg.workspace.max_line_chars, d.workspace.max_line_chars);
    assert_eq!(cfg.embedding.timeout_secs, d.embedding.timeout_secs);
    assert_eq!(cfg.sync.debounce_ms, 300);
    assert!(
        cfg.chunking.min_non_ws_chars <= cfg.chunking.target_non_ws_chars,
        "{:?}",
        cfg.chunking
    );
    assert!(
        cfg.chunking.target_non_ws_chars <= cfg.chunking.max_non_ws_chars,
        "{:?}",
        cfg.chunking
    );
    assert!(cfg.storage_tier.upgrade_chunk_threshold > cfg.storage_tier.downgrade_chunk_threshold);
    assert_eq!(
        cfg.storage_tier.tier_b_partitions,
        d.storage_tier.tier_b_partitions
    );
    assert_eq!(cfg.storage_tier.tier_b_probe, d.storage_tier.tier_b_probe);
}

/// `git.max_commits_scan = 0` walks zero commits and `max_files_per_cochange_commit = 0`
/// records no co-change pairs, yet the scanner still stamps the history as scanned --
/// indistinguishable from a repository with no history. Reset both with a warning.
#[test]
fn test_zero_git_scan_limits_are_rejected_because_they_erase_git_history() {
    let mut cfg = AceConfig::default();
    cfg.git.max_commits_scan = 0;
    cfg.git.max_files_per_cochange_commit = 0;

    let warnings = validate_numeric_settings(&mut cfg);
    let d = AceConfig::default();
    assert_eq!(warnings.len(), 2, "{:?}", warnings);
    assert_eq!(cfg.git.max_commits_scan, d.git.max_commits_scan);
    assert_eq!(
        cfg.git.max_files_per_cochange_commit,
        d.git.max_files_per_cochange_commit
    );
}

/// The same guard has to cover values that arrive from a TOML file, not just the
/// environment: TOML accepts `nan` and `inf` literals directly.
#[test]
fn test_non_finite_toml_value_is_rejected() {
    let dir = temp_dir("nonfinite_toml");
    std::fs::create_dir_all(dir.join(".local-ace")).unwrap();
    std::fs::write(
        dir.join(".local-ace").join("config.toml"),
        "[retrieval]\nrrf_k = nan\nmax_semantic_weight = 2.5\n",
    )
    .unwrap();

    // `load_config` applies `LOCAL_ACE_*` on top of the file layers, and the environment is
    // process-global: `test_env_overrides_every_section` sets
    // `LOCAL_ACE_RETRIEVAL_RRF_K=12.5` in a parallel thread, so reading without the lock
    // saw 12.5 instead of the default this file's `nan` must fall back to. Every test that
    // goes through `load_config` takes `ENV_LOCK`, including this one.
    let cfg = with_env(&[], || load_config(&dir));
    let d = AceConfig::default();
    assert_eq!(cfg.retrieval.rrf_k, d.retrieval.rrf_k);
    assert_eq!(
        cfg.retrieval.max_semantic_weight,
        d.retrieval.max_semantic_weight
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A zero count parses fine and is indistinguishable from "the search found nothing": the
/// reply is truncated to an empty string with no error. Reset it instead of honouring it.
///
/// Holds `ENV_LOCK` like every other test that goes through `load_config`: another test
/// sets `LOCAL_ACE_RETRIEVAL_DEFAULT_TOP_K` and the env is process-global, so reading
/// config without the lock sees that value instead of the file's.
#[test]
fn test_a_zero_count_is_rejected_because_it_empties_every_reply() {
    with_env(&[], || {
        let dir = temp_dir("zero_counts");
        std::fs::create_dir_all(dir.join(".local-ace")).unwrap();
        std::fs::write(
            dir.join(".local-ace").join("config.toml"),
            "[retrieval]\ndefault_top_k = 0\nmax_chunks_per_file = 0\n",
        )
        .unwrap();

        let cfg = load_config(&dir);
        assert!(
            cfg.retrieval.default_top_k > 0,
            "a zero top_k must be reset, got {}",
            cfg.retrieval.default_top_k
        );
        assert!(
            cfg.retrieval.max_chunks_per_file > 0,
            "a zero per-file cap must be reset, got {}",
            cfg.retrieval.max_chunks_per_file
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ace_cfg_{}_{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_env_overrides_every_section() {
    let vars = [
        ("LOCAL_ACE_WORKSPACE_MAX_FILE_BYTES", "4096"),
        ("LOCAL_ACE_SYNC_DEBOUNCE_MS", "50"),
        ("LOCAL_ACE_CHUNKING_MIN_NON_WS_CHARS", "10"),
        ("LOCAL_ACE_EMBEDDING_MODEL", "bge-m3"),
        ("LOCAL_ACE_RETRIEVAL_RRF_K", "12.5"),
        ("LOCAL_ACE_STORAGE_TIER_TIER_B_PROBE", "9"),
        ("LOCAL_ACE_GIT_MAX_COMMITS_SCAN", "7"),
    ];
    let cfg = with_env(&vars, || {
        let mut cfg = AceConfig::default();
        assert!(apply_env_overrides(&mut cfg).is_empty());
        cfg
    });
    assert_eq!(cfg.workspace.max_file_bytes, 4096);
    assert_eq!(cfg.sync.debounce_ms, 50);
    assert_eq!(cfg.chunking.min_non_ws_chars, 10);
    assert_eq!(cfg.embedding.model, "bge-m3");
    assert_eq!(cfg.retrieval.rrf_k, 12.5);
    assert_eq!(cfg.storage_tier.tier_b_probe, 9);
    assert_eq!(cfg.git.max_commits_scan, 7);
}

/// The PRD's own example is `LOCAL_ACE_STORAGE_LOCATION`, with no section prefix.
#[test]
fn test_env_short_form_matches_the_prd_example() {
    let cfg = with_env(&[("LOCAL_ACE_STORAGE_LOCATION", "cache")], || {
        let mut cfg = AceConfig::default();
        apply_env_overrides(&mut cfg);
        cfg
    });
    assert_eq!(cfg.workspace.storage_location, "cache");

    // And it reaches the index path, which is the only reason anyone sets it.
    let ws = std::env::temp_dir().join("ace_cfg_env_short");
    let (db, _) = resolve_index_paths(&ws, &cfg);
    assert!(
        !db.starts_with(&ws),
        "short form must take effect downstream"
    );
}

#[test]
fn test_env_parses_bools_and_lists() {
    let cfg = with_env(
        &[
            ("LOCAL_ACE_RETRIEVAL_ENABLE_RERANK", "true"),
            ("LOCAL_ACE_RETRIEVAL_ENABLE_PATH_COMPRESSION", "0"),
            (
                "LOCAL_ACE_WORKSPACE_EXTRA_IGNORE_GLOBS",
                "**/vendor/**; **/gen/**",
            ),
        ],
        || {
            let mut cfg = AceConfig::default();
            assert!(apply_env_overrides(&mut cfg).is_empty());
            cfg
        },
    );
    assert!(cfg.retrieval.enable_rerank);
    assert!(!cfg.retrieval.enable_path_compression);
    assert_eq!(
        cfg.workspace.extra_ignore_globs,
        vec!["**/vendor/**", "**/gen/**"]
    );
}

/// A bad value must not take the setting down with it, and must not pass silently either.
#[test]
fn test_bad_env_value_is_reported_and_the_field_keeps_its_value() {
    let (cfg, warnings) = with_env(
        &[
            ("LOCAL_ACE_SYNC_DEBOUNCE_MS", "soon"),
            ("LOCAL_ACE_GIT_ENABLED", "maybe"),
        ],
        || {
            let mut cfg = AceConfig::default();
            let warnings = apply_env_overrides(&mut cfg);
            (cfg, warnings)
        },
    );
    assert_eq!(
        cfg.sync.debounce_ms, 1800,
        "default must survive a bad value"
    );
    assert!(cfg.git.enabled);
    assert_eq!(warnings.len(), 2, "{:?}", warnings);
    assert!(warnings[0].contains("LOCAL_ACE_SYNC_DEBOUNCE_MS"));
    assert!(warnings[0].contains("soon"));
}

/// `LOCAL_ACE_X=` in a shell profile must not blank a setting.
#[test]
fn test_empty_env_value_is_treated_as_unset() {
    let cfg = with_env(&[("LOCAL_ACE_EMBEDDING_MODEL", "")], || {
        let mut cfg = AceConfig::default();
        assert!(apply_env_overrides(&mut cfg).is_empty());
        cfg
    });
    assert_eq!(cfg.embedding.model, "text-embedding-3-small");
}

/// PRD §3.8: `provider` is a closed set. A typo used to flow into `{base_url}/embeddings`
/// and report itself as a network error; `"Disabled"` used to *enable* HTTP embedding
/// because the enabled check was case-sensitive.
#[test]
fn test_unknown_provider_falls_back_to_disabled_with_a_config_error() {
    let vars = [
        ("LOCAL_ACE_EMBEDDING_PROVIDER", "typo"),
        ("LOCAL_ACE_EMBEDDING_BASE_URL", "https://api.example.com/v1"),
    ];
    let cfg = with_env(&vars, || {
        let dir = temp_dir("provider_typo");
        let cfg = load_config(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        cfg
    });
    assert_eq!(
        cfg.embedding.provider, "disabled",
        "an unknown provider must never reach the HTTP path"
    );

    let mut cfg = AceConfig::default();
    cfg.embedding.provider = "typo".to_string();
    let messages = normalize_provider(&mut cfg);
    assert_eq!(messages.len(), 1, "{:?}", messages);
    assert!(messages[0].contains("[ERR_CONFIG]"), "{:?}", messages);
    for valid in EMBEDDING_PROVIDERS {
        assert!(
            messages[0].contains(valid),
            "must list {valid}: {:?}",
            messages
        );
    }
}

/// Case and the historical alias are accepted, so existing configs keep working.
#[test]
fn test_provider_normalisation_accepts_case_and_the_compatible_alias() {
    let mut cfg = AceConfig::default();
    cfg.embedding.provider = "Disabled".to_string();
    assert!(normalize_provider(&mut cfg).is_empty());
    assert_eq!(cfg.embedding.provider, "disabled");

    cfg.embedding.provider = "LOCAL".to_string();
    assert!(normalize_provider(&mut cfg).is_empty());
    assert_eq!(cfg.embedding.provider, "local");

    cfg.embedding.provider = "openai_compatible".to_string();
    let messages = normalize_provider(&mut cfg);
    assert_eq!(cfg.embedding.provider, "openai_compat");
    assert_eq!(
        messages.len(),
        1,
        "the alias must be announced: {:?}",
        messages
    );
    assert!(messages[0].contains("alias"), "{:?}", messages);
}

/// The Unix blacklist used to be the *only* blacklist, so on Windows every root fell
/// through to the marker check and `--allow-unmarked-root C:\Windows` was accepted.
/// These are pure string tests so the Windows half runs on the Unix CI runners too.
#[test]
fn test_windows_system_roots_are_refused() {
    let refused = [
        r"\\?\C:\Windows",
        r"\\?\C:\WINDOWS", // case-insensitive filesystem
        r"\\?\C:\Program Files",
        r"\\?\C:\Program Files (x86)",
        r"\\?\C:\",    // bare drive root
        r"\\?\D:\",    // any drive, not just C:
        "C:\\Windows", // canonicalize is expected, but be tolerant
    ];
    for root in refused {
        let why = forbidden_root_reason(root, None, RootPlatform::Windows);
        assert!(why.is_some(), "{root} must be refused on Windows");
    }
    // A drive letter alone is not a root; a repo one level down is fine.
    assert_eq!(
        forbidden_root_reason(r"\\?\C:\dev\repo", None, RootPlatform::Windows),
        None
    );
}

#[test]
fn test_windows_home_desktop_and_downloads_are_refused() {
    let home = r"\\?\C:\Users\dev";
    for root in [
        r"\\?\C:\Users\dev",
        r"\\?\C:\Users\DEV\Desktop",
        r"\\?\C:\Users\dev\Downloads",
    ] {
        let why = forbidden_root_reason(root, Some(home), RootPlatform::Windows);
        assert!(
            why.is_some(),
            "{root} must be refused when it is the home or a dump folder"
        );
    }
    // Other users' folders are not the caller's home.
    assert_eq!(
        forbidden_root_reason(
            r"\\?\C:\Users\other\Desktop",
            Some(home),
            RootPlatform::Windows
        ),
        None
    );
}

#[test]
fn test_unix_blacklist_still_refuses_exact_system_roots() {
    for root in ["/", "/usr", "/etc", "/var", "/System", "/Applications"] {
        let why = forbidden_root_reason(root, None, RootPlatform::Unix);
        assert!(why.is_some(), "{root} must be refused on Unix");
    }
    // Only exact matches: `/usr/local` and `/etcx` are legitimate roots.
    assert_eq!(
        forbidden_root_reason("/usr/local", None, RootPlatform::Unix),
        None
    );
    assert_eq!(
        forbidden_root_reason("/etcx", None, RootPlatform::Unix),
        None
    );
}

/// PRD §3.1 item 2 sits above item 3, so the environment wins over the file.
#[test]
fn test_env_beats_the_repository_config_file() {
    let dir = temp_dir("env_wins");
    std::fs::create_dir_all(dir.join(".local-ace")).unwrap();
    std::fs::write(
        dir.join(".local-ace").join("config.toml"),
        "[retrieval]\ndefault_top_k = 5\n",
    )
    .unwrap();

    let cfg = with_env(&[("LOCAL_ACE_RETRIEVAL_DEFAULT_TOP_K", "9")], || {
        load_config(&dir)
    });
    assert_eq!(cfg.retrieval.default_top_k, 9);
    // Untouched keys still come from the file layer.
    assert_eq!(cfg.retrieval.max_chunks_per_file, 3);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `local-ace.toml` at the repository root is the name the PRD's config section uses.
///
/// Takes `ENV_LOCK` for the same reason as every other `load_config` test: the layer merge
/// it checks is followed by the `LOCAL_ACE_*` overrides, which a parallel test mutates.
#[test]
fn test_repository_config_is_read_from_either_location() {
    let dir = temp_dir("cfg_location");
    std::fs::write(
        dir.join("local-ace.toml"),
        "[chunking]\ntarget_non_ws_chars = 999\n",
    )
    .unwrap();
    let cfg = with_env(&[], || load_config(&dir));
    assert_eq!(cfg.chunking.target_non_ws_chars, 999);

    // `.local-ace/config.toml` is the documented location, so it takes precedence.
    std::fs::create_dir_all(dir.join(".local-ace")).unwrap();
    std::fs::write(
        dir.join(".local-ace").join("config.toml"),
        "[chunking]\ntarget_non_ws_chars = 111\n",
    )
    .unwrap();
    assert_eq!(
        with_env(&[], || load_config(&dir))
            .chunking
            .target_non_ws_chars,
        111
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_path_traversal_rejected() {
    let tmp = std::env::temp_dir().canonicalize().unwrap();
    assert!(safe_resolve_path(&tmp, "../outside.txt").is_err());
}

#[test]
fn test_storage_location_local_keeps_the_index_in_the_checkout() {
    let ws = std::env::temp_dir().join("ace_cfg_local");
    let cfg = AceConfig::default();
    let (db, ann) = resolve_index_paths(&ws, &cfg);
    assert_eq!(db, ws.join(".local-ace").join("index.db"));
    assert_eq!(ann, ws.join(".local-ace").join("ann_tier_b.bin"));
}

#[test]
fn test_storage_location_cache_is_keyed_by_the_workspace_path() {
    let ws = std::env::temp_dir().join("ace_cfg_cache_ws");
    let other = std::env::temp_dir().join("ace_cfg_cache_ws_other");
    let mut cfg = AceConfig::default();
    cfg.workspace.storage_location = "cache".to_string();

    let (db, ann) = resolve_index_paths(&ws, &cfg);
    assert!(db.ends_with("index.db"));
    assert!(ann.ends_with("ann_tier_b.bin"));
    // Same directory for both artefacts, and never inside the checkout.
    assert_eq!(db.parent(), ann.parent());
    assert!(
        !db.starts_with(&ws),
        "cache mode must not write into the repository: {}",
        db.display()
    );

    // Stable for one workspace, distinct across workspaces.
    assert_eq!(db, resolve_index_paths(&ws, &cfg).0);
    assert_ne!(db, resolve_index_paths(&other, &cfg).0);

    // The value is hand-written in TOML; accept any casing.
    cfg.workspace.storage_location = "CACHE".to_string();
    assert_eq!(db, resolve_index_paths(&ws, &cfg).0);

    // Anything else -- including a typo -- falls back to the safe default.
    cfg.workspace.storage_location = "cahce".to_string();
    assert_eq!(
        resolve_index_paths(&ws, &cfg).0,
        ws.join(".local-ace").join("index.db")
    );
}

#[test]
fn test_config_layers_deep_merge_global_and_repo_files() {
    let root = temp_dir("layered_merge");
    let global_path = root.join("global.toml");
    let repo = root.join("repo");
    std::fs::create_dir_all(repo.join(".local-ace")).unwrap();

    std::fs::write(
        &global_path,
        "[embedding]\nprovider = \"local\"\nmodel = \"onnx-community/F2LLM-v2-0.6B-ONNX\"\n\n[retrieval]\nmax_semantic_weight = 0.25\ndefault_top_k = 15\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("local-ace.toml"),
        "[workspace]\nextra_ignore_globs = [\"**/generated/**\"]\n\n[retrieval]\ndefault_top_k = 12\n",
    )
    .unwrap();
    std::fs::write(
        repo.join(".local-ace").join("config.toml"),
        "[retrieval]\nenable_rerank = false\n",
    )
    .unwrap();

    let cfg = load_config_layers_with_global(&repo, Some(&global_path));
    assert_eq!(cfg.embedding.provider, "local");
    assert_eq!(cfg.embedding.model, "onnx-community/F2LLM-v2-0.6B-ONNX");
    assert_eq!(cfg.retrieval.max_semantic_weight, 0.25);
    assert_eq!(cfg.retrieval.default_top_k, 12);
    assert_eq!(cfg.workspace.extra_ignore_globs, vec!["**/generated/**"]);
    assert!(!cfg.retrieval.enable_rerank);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_broken_repo_config_does_not_discard_global_layer() {
    let root = temp_dir("layered_broken");
    let global_path = root.join("global.toml");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    std::fs::write(&global_path, "[embedding]\nprovider = \"local\"\n").unwrap();
    std::fs::write(
        repo.join("local-ace.toml"),
        "[retrieval]\ndefault_top_k = \"not-a-number\"\n",
    )
    .unwrap();

    let cfg = load_config_layers_with_global(&repo, Some(&global_path));
    assert_eq!(cfg.embedding.provider, "local");
    assert_eq!(
        cfg.retrieval.default_top_k,
        AceConfig::default().retrieval.default_top_k
    );

    let _ = std::fs::remove_dir_all(&root);
}
/// `contains("..")` also rejected `a..b.rs` and `src/v1..v2/`, which are ordinary names.
#[test]
fn test_parent_dir_detection_only_looks_at_components() {
    assert!(has_parent_dir_component(".."));
    assert!(has_parent_dir_component("../etc/passwd"));
    assert!(has_parent_dir_component("src/../../x"));
    assert!(has_parent_dir_component("src\\..\\x"));
    assert!(!has_parent_dir_component("a..b.rs"));
    assert!(!has_parent_dir_component("src/v1..v2/mod.rs"));
    assert!(!has_parent_dir_component("src/main.rs"));
}

/// `.git` is a file in a worktree and in a submodule. Joining `info/exclude` onto it gave a
/// path that never exists, so the function returned without excluding the index database.
#[test]
fn test_git_exclude_is_written_when_dot_git_is_a_file() {
    let root = temp_dir("worktree_exclude");
    let repo = root.join("repo");
    let real_git = root.join("main-git");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(real_git.join("info")).unwrap();
    std::fs::write(real_git.join("info").join("exclude"), "# keep\n").unwrap();
    // A worktree's `.git` file points at the per-worktree gitdir, whose `commondir`
    // names the shared one where `info/exclude` actually lives.
    let worktree_git = real_git.join("worktrees").join("wt");
    std::fs::create_dir_all(&worktree_git).unwrap();
    std::fs::write(worktree_git.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        repo.join(".git"),
        format!("gitdir: {}\n", worktree_git.display()),
    )
    .unwrap();

    ensure_git_info_exclude(&repo);

    let exclude = std::fs::read_to_string(real_git.join("info").join("exclude")).unwrap();
    assert!(
        exclude.contains(".local-ace/"),
        "the shared exclude file must gain the entry, got {exclude:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// An exclude file that exists but is not valid UTF-8 must be left byte-for-byte alone.
///
/// `.git/info/exclude` is a user-owned file and git accepts arbitrary bytes in it, so a
/// Latin-1 path pasted into it is a real file, not a corrupt one. `read_to_string` fails,
/// `unwrap_or_default()` turned that into "the file is empty", and the write below then
/// replaced every pattern the user had with the single `.local-ace/` line -- silently, on
/// every `index` and every `serve` start. That is invariant §8-4 for a file this tool does
/// not own.
#[test]
fn test_an_unreadable_exclude_file_is_refused_not_overwritten() {
    let root = temp_dir("binary_exclude");
    let info = root.join(".git").join("info");
    std::fs::create_dir_all(&info).unwrap();
    let path = info.join("exclude");
    // Valid exclude patterns plus a non-UTF-8 byte, which is what a Latin-1 file name
    // pasted from a terminal looks like.
    let original: Vec<u8> = b"target/\nsecret-notes.env\ncaf\xe9-local/\n".to_vec();
    std::fs::write(&path, &original).unwrap();

    ensure_git_info_exclude(&root);

    let after = std::fs::read(&path).unwrap();
    assert_eq!(
        after,
        original,
        "an exclude file that cannot be read must not be rewritten, got {:?}",
        String::from_utf8_lossy(&after)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The ordinary layout must keep working.
#[test]
fn test_git_exclude_is_written_when_dot_git_is_a_directory() {
    let root = temp_dir("dir_exclude");
    std::fs::create_dir_all(root.join(".git").join("info")).unwrap();
    std::fs::write(root.join(".git").join("info").join("exclude"), "").unwrap();

    ensure_git_info_exclude(&root);

    let exclude = std::fs::read_to_string(root.join(".git").join("info").join("exclude")).unwrap();
    assert!(exclude.contains(".local-ace/"), "got {exclude:?}");
    let _ = std::fs::remove_dir_all(&root);
}

/// A repo whose `.git` has no `info/` (tooling-created checkouts, a worktree whose
/// main gitdir lost the directory) used to leave `ensure_git_info_exclude` without a
/// word: `info/exclude` did not exist, so the function returned early and the index
/// database stayed un-ignored. The file is created instead.
#[test]
fn test_git_exclude_is_created_when_info_directory_is_missing() {
    let root = temp_dir("no_info_exclude");
    std::fs::create_dir_all(root.join(".git")).unwrap();

    ensure_git_info_exclude(&root);

    let exclude = std::fs::read_to_string(root.join(".git").join("info").join("exclude"))
        .expect("the exclude file must be created, not skipped");
    assert!(exclude.contains(".local-ace/"), "got {exclude:?}");

    // Re-running on an already-excluding repo must not duplicate the entry.
    ensure_git_info_exclude(&root);
    let exclude = std::fs::read_to_string(root.join(".git").join("info").join("exclude")).unwrap();
    assert_eq!(
        exclude.matches(".local-ace/").count(),
        1,
        "the entry must be added exactly once, got {exclude:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// macOS resolves `/tmp` to `/private/tmp`, so `canonicalize` returned a string the
/// literal `/tmp` blacklist entry never matched and `--root /tmp` bypassed the very
/// rule written for it. The refusal must survive the symlink on macOS and match the
/// literal on Linux.
#[test]
#[cfg(unix)]
fn test_a_symlinked_tmp_is_still_refused_as_a_root() {
    let err = validate_workspace_root(Path::new("/tmp"), true)
        .expect_err("/tmp must be refused as a workspace root")
        .to_string();
    assert!(err.contains("tmp"), "got {err}");
}

#[test]
#[cfg(target_os = "macos")]
fn test_macos_alternate_casing_cannot_bypass_forbidden_roots() {
    for root in ["/system", "/applications"] {
        if Path::new(root).exists() {
            assert!(
                validate_workspace_root(Path::new(root), true).is_err(),
                "{root} must be refused on case-insensitive macOS"
            );
        }
    }
}

#[test]
#[cfg(unix)]
fn test_safe_resolve_path_works_with_non_canonical_workspace_root() {
    let root = temp_dir("safe_resolve_non_canon");
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("hello.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let link = std::env::temp_dir().join(format!("ace_link_{}", std::process::id()));
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&root, &link).unwrap();
    let resolved = safe_resolve_path(&link, "hello.rs").expect("symlinked root must resolve");
    assert_eq!(resolved, file.canonicalize().unwrap());
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_dir_all(&root);
}
