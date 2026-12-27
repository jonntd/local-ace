use crate::error::{AceError, AceResult};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct AceConfig {
    pub workspace: WorkspaceConfig,
    pub sync: SyncConfig,
    pub chunking: ChunkingConfig,
    pub embedding: EmbeddingConfig,
    pub retrieval: RetrievalConfig,
    pub storage_tier: StorageTierConfig,
    pub git: GitConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    pub storage_location: String,
    pub auto_git_exclude: bool,
    pub max_file_bytes: u64,
    pub max_line_chars: usize,
    pub extra_ignore_globs: Vec<String>,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            storage_location: "local".to_string(),
            auto_git_exclude: true,
            max_file_bytes: 1_048_576,
            max_line_chars: 8192,
            extra_ignore_globs: vec!["**/fixtures/**".into(), "**/snapshots/**".into()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    pub debounce_ms: u64,
    pub stale_banner_grace_secs: u64,
    pub reconcile_threads: usize,
    /// Full stat-reconcile cadence for the background watcher, in seconds. A platform
    /// watcher backend can be alive yet silently stop delivering events -- the only
    /// symptom is an index revision that never moves. This periodic pass re-stats the
    /// workspace so the loss is caught within one cadence; a no-change pass writes
    /// nothing (invariant §8-10), so the cost is one stat walk. 0 disables it.
    pub full_stat_reconcile_secs: u64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            debounce_ms: 1800,
            stale_banner_grace_secs: 30,
            reconcile_threads: 0,
            full_stat_reconcile_secs: 300,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ChunkingConfig {
    pub min_non_ws_chars: usize,
    pub target_non_ws_chars: usize,
    pub max_non_ws_chars: usize,
    pub fallback_overlap_lines: usize,
}

impl Default for ChunkingConfig {
    fn default() -> Self {
        Self {
            min_non_ws_chars: 120,
            target_non_ws_chars: 1400,
            max_non_ws_chars: 2200,
            fallback_overlap_lines: 8,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbeddingConfig {
    /// "disabled" | "openai_compatible" | "ollama"
    pub provider: String,
    pub base_url: String,
    pub api_key_env: String,
    pub model: String,
    pub dimensions: usize,
    /// "auto" | "mean" | "last_token"
    pub pooling: String,
    /// Optional instruction prefix prepended only to query embeddings (e.g. F2LLM-v2 / Qwen3).
    pub query_prefix: String,
    pub max_input_chars: usize,
    pub sliding_window_overlap_ratio: f32,
    pub max_batch_size: usize,
    pub max_batch_chars: usize,
    pub max_concurrency: usize,
    pub timeout_secs: u64,
    pub sanitize_secrets: bool,
    /// How many query embeddings to keep in the client-side LRU. `0` disables caching.
    ///
    /// A query vector costs one model call (20-200 ms locally, one HTTP round-trip
    /// remotely) and the same handful of questions get asked repeatedly -- a retry after a
    /// tool error, a follow-up with a different `detail`, or two MCP tools in one turn.
    /// 256 entries at 768 dimensions is ~750 KB, which is cheap next to re-embedding.
    pub query_cache_entries: usize,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            provider: "disabled".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            api_key_env: "LOCAL_ACE_API_KEY".to_string(),
            model: "text-embedding-3-small".to_string(),
            dimensions: 0,
            pooling: "auto".to_string(),
            query_prefix: String::new(),
            max_input_chars: 6000,
            sliding_window_overlap_ratio: 0.15,
            max_batch_size: 32,
            max_batch_chars: 60_000,
            max_concurrency: 4,
            timeout_secs: 20,
            sanitize_secrets: true,
            query_cache_entries: 256,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RetrievalConfig {
    pub rrf_k: f64,
    pub default_top_k: usize,
    pub max_chunks_per_file: usize,
    pub default_peek_tokens: usize,
    pub default_full_tokens: usize,
    pub enable_path_compression: bool,
    /// Phase 3 switches. Off by default: they cost latency and are only worth enabling once
    /// `local-ace bench recall` shows a net gain on the target corpus.
    pub enable_rerank: bool,
    pub enable_query_decomposition: bool,
    /// How many formatted search replies the MCP server keeps for replay. `0` disables the
    /// cache entirely, which is what `local-ace bench` uses to measure a cold query.
    pub search_cache_entries: usize,
    /// Ceiling on the semantic channel's share of the fused RRF score (`0.0..=1.0`).
    ///
    /// The channel weights are chosen by query shape, and a long natural-language query gets
    /// 60% semantic. That is only correct if the embedding model is stronger than BM25 on the
    /// corpus at hand, so the ceiling is what stops a weak model from outvoting the lexical
    /// channel.
    ///
    /// 0.2 is measured, not guessed (`bench recall`, 58 queries, this repository):
    ///   cap 1.0 -> 0.810 Hit@5, cap 0.3 -> 0.845, cap 0.2 -> 0.879, cap 0.1 -> 0.862
    /// with F2LLM-v2-0.6B; and with a much weaker e5-small the same 0.2 is the best of the
    /// caps tried (0.638) while 1.0 collapses to 0.569. The curve is flat between 0.1 and 0.3,
    /// so treat 0.2 as "do not let the vectors dominate", not as a precise optimum. Lexical
    /// only scores 0.793, so 0.2 is also the point where the semantic channel first pays for
    /// itself.
    pub max_semantic_weight: f64,
}

impl Default for RetrievalConfig {
    fn default() -> Self {
        Self {
            rrf_k: 60.0,
            default_top_k: 20,
            max_chunks_per_file: 3,
            default_peek_tokens: 600,
            default_full_tokens: 4000,
            enable_path_compression: true,
            enable_rerank: true,
            enable_query_decomposition: false,
            search_cache_entries: 32,
            max_semantic_weight: 0.2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageTierConfig {
    pub upgrade_chunk_threshold: usize,
    pub downgrade_chunk_threshold: usize,
    pub tier_b_partitions: usize,
    pub tier_b_probe: usize,
    /// PRD 4.15: serving Tier B semantics while more than this many outbox events are
    /// un-embedded reads a stale vector index as if it were current. Degrade to Tier A
    /// until the queue drains.
    pub outbox_degrade_threshold: usize,
}

impl Default for StorageTierConfig {
    fn default() -> Self {
        Self {
            upgrade_chunk_threshold: 20_000,
            downgrade_chunk_threshold: 15_000,
            tier_b_partitions: 64,
            tier_b_probe: 6,
            outbox_degrade_threshold: 5_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GitConfig {
    pub enabled: bool,
    pub max_commits_scan: usize,
    pub max_files_per_cochange_commit: usize,
    pub cochange_half_life_days: f64,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_commits_scan: 1000,
            max_files_per_cochange_commit: 30,
            cochange_half_life_days: 90.0,
        }
    }
}

/// Which platform's path rules judge a canonical workspace root. The judgement itself is a
/// pure string test (`forbidden_root_reason`), so the Windows rules stay testable on the
/// Unix CI runners where `Path` cannot even hold a `\\?\C:\...` root.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RootPlatform {
    Unix,
    Windows,
}

impl RootPlatform {
    /// The platform this binary is running on.
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

/// Why a canonical workspace root is refused, if it is; `None` means the blacklist is
/// satisfied (marker files are checked separately, they need the filesystem).
///
/// The engine writes a database next to whatever root it is pointed at, so roots that hold
/// an operating system are refused outright. On Windows this used to be a Unix-only list
/// that never matched, letting `--allow-unmarked-root C:\Windows` through. Inputs are
/// *canonicalised* strings: on Windows `canonicalize` yields `\` separators plus a `\\?\`
/// verbatim prefix, which is stripped here because no user ever types it; comparison is
/// case-insensitive there because the filesystem is.
/// The raw blacklist for `platform`. Shared by the literal pass in
/// [`forbidden_root_reason`] and the resolved pass in [`validate_workspace_root`] so the
/// two cannot drift apart.
fn forbidden_entries(platform: RootPlatform) -> Vec<&'static str> {
    match platform {
        RootPlatform::Unix => vec![
            "/",
            "/usr",
            "/etc",
            "/var",
            "/tmp",
            "/System",
            "/Applications",
        ],
        RootPlatform::Windows => vec![
            "c:\\windows",
            "c:\\program files",
            "c:\\program files (x86)",
        ],
    }
}

pub fn forbidden_root_reason(
    canonical: &str,
    home: Option<&str>,
    platform: RootPlatform,
) -> Option<String> {
    const VERBATIM_PREFIX: &str = r"\\?\";
    let (path, sep, forbidden): (String, &str, Vec<&str>) = match platform {
        RootPlatform::Unix => (canonical.to_string(), "/", forbidden_entries(platform)),
        RootPlatform::Windows => {
            let stripped = canonical.strip_prefix(VERBATIM_PREFIX).unwrap_or(canonical);
            (
                stripped.to_ascii_lowercase(),
                "\\",
                forbidden_entries(platform),
            )
        }
    };

    if forbidden.iter().any(|f| *f == path) {
        return Some(path);
    }

    // A bare drive root slips the list above -- nobody thinks to blacklist `c:\`, but a
    // binary that writes next to whatever it is pointed at must refuse it anyway.
    if platform == RootPlatform::Windows {
        let b = path.as_bytes();
        if b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            return Some(path);
        }
    }

    if let Some(home) = home {
        // Both sides went through `canonicalize`, so on Windows both carry the verbatim
        // prefix and both need the same normalisation before comparing.
        let home = match platform {
            RootPlatform::Windows => home
                .strip_prefix(VERBATIM_PREFIX)
                .unwrap_or(home)
                .to_ascii_lowercase(),
            RootPlatform::Unix => home.to_string(),
        };
        if path == home {
            return Some(path);
        }
        for leaf in ["Desktop", "Downloads"] {
            // Windows compares case-insensitively (`DEV\Desktop` is the same folder);
            // Unix filesystems are case-sensitive, so the candidate stays as typed there.
            let candidate = match platform {
                RootPlatform::Windows => format!("{home}{sep}{leaf}").to_ascii_lowercase(),
                RootPlatform::Unix => format!("{home}{sep}{leaf}"),
            };
            if path == candidate {
                return Some(path);
            }
        }
    }
    None
}

pub fn validate_workspace_root(root: &Path, allow_unmarked: bool) -> AceResult<PathBuf> {
    let canonical = root
        .canonicalize()
        .map_err(|e| AceError::ForbiddenRoot(format!("{} ({})", root.display(), e)))?;

    let s = canonical.to_string_lossy();
    let home = dirs::home_dir()
        .and_then(|h| h.canonicalize().ok())
        .map(|h| h.to_string_lossy().into_owned());
    if let Some(reason) = forbidden_root_reason(&s, home.as_deref(), RootPlatform::current()) {
        return Err(AceError::ForbiddenRoot(reason));
    }

    // macOS resolves `/tmp` -> `/private/tmp` (likewise `/var`, `/etc`), and default APFS is
    // case-insensitive (`/system`, `/applications`, `~/desktop`), so literal case-sensitive
    // comparisons miss valid spellings of forbidden roots on this OS.
    let same_path = |a: &str, b: &str| {
        if cfg!(target_os = "macos") {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    if let Some(h) = home.as_deref() {
        if same_path(&s, h) {
            return Err(AceError::ForbiddenRoot(s.into_owned()));
        }
        for leaf in ["Desktop", "Downloads"] {
            let candidate = format!("{h}/{leaf}");
            if same_path(&s, &candidate) {
                return Err(AceError::ForbiddenRoot(s.into_owned()));
            }
        }
    }
    for entry in forbidden_entries(RootPlatform::current()) {
        let resolved = std::fs::canonicalize(entry)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| entry.to_string());
        if same_path(&s, &resolved) || same_path(&s, entry) {
            return Err(AceError::ForbiddenRoot(s.into_owned()));
        }
    }

    if !allow_unmarked {
        let markers = [
            ".git",
            "Cargo.toml",
            "package.json",
            "pyproject.toml",
            "go.mod",
            "pom.xml",
            "CMakeLists.txt",
            ".local-ace",
            "local-ace.toml",
            "config.toml",
        ];
        let has_marker = markers.iter().any(|m| canonical.join(m).exists());
        if !has_marker {
            return Err(AceError::ForbiddenRoot(format!(
                "{} (no project marker found; pass --allow-unmarked-root to override)",
                canonical.display()
            )));
        }
    }

    Ok(canonical)
}

/// Where the index lives, honouring `workspace.storage_location`.
///
/// `"local"` keeps everything under `<repo>/.local-ace/` so the index travels with the
/// checkout. `"cache"` puts it under the OS cache directory keyed by a hash of the
/// workspace path -- for read-only checkouts, CI, and anyone who does not want a 300 MB
/// database inside their repository.
///
/// Returns `(database path, tier-B index path)`; the caller creates the parent directory,
/// because this function is also used to *report* paths (doctor) where creating them would
/// be a side effect nobody asked for.
pub fn resolve_index_paths(workspace_root: &Path, cfg: &AceConfig) -> (PathBuf, PathBuf) {
    let dir = if cfg.workspace.storage_location.eq_ignore_ascii_case("cache") {
        let key = blake3::hash(workspace_root.to_string_lossy().as_bytes())
            .to_hex()
            .to_string();
        cache_root().join("local-ace").join(&key[..16])
    } else {
        workspace_root.join(".local-ace")
    };
    (dir.join("index.db"), dir.join("ann_tier_b.bin"))
}

/// OS cache directory, with `LOCAL_ACE_CACHE_DIR` as an explicit override for tests and CI.
fn cache_root() -> PathBuf {
    if let Ok(explicit) = std::env::var("LOCAL_ACE_CACHE_DIR") {
        if !explicit.is_empty() {
            return PathBuf::from(explicit);
        }
    }
    dirs::cache_dir().unwrap_or_else(std::env::temp_dir)
}

/// `true` when `rel_path` climbs out of its root via a `..` component.
///
/// A substring test -- `rel_path.contains("..")` -- also rejects legitimate names such as
/// `a..b.rs` or `src/v1..v2/`, which are ordinary file names, and it misses nothing that a
/// component test catches. Both separators are split on because callers pass Windows-style
/// paths too.
pub fn has_parent_dir_component(rel_path: &str) -> bool {
    rel_path.split(['/', '\\']).any(|part| part == "..")
}

pub fn safe_resolve_path(workspace_root: &Path, rel_path: &str) -> AceResult<PathBuf> {
    if has_parent_dir_component(rel_path) {
        return Err(AceError::PathTraversal(rel_path.to_string()));
    }
    let canonical_root = workspace_root
        .canonicalize()
        .map_err(|_| AceError::PathTraversal(rel_path.to_string()))?;
    let candidate = workspace_root.join(rel_path);
    let canonical = candidate
        .canonicalize()
        .map_err(|_| AceError::PathTraversal(rel_path.to_string()))?;
    if !canonical.starts_with(&canonical_root) {
        return Err(AceError::PathTraversal(rel_path.to_string()));
    }
    Ok(canonical)
}

/// Add `.local-ace/` to `.git/info/exclude` when the repository has one.
///
/// `.git` is a directory in an ordinary checkout but a *file* in a worktree or a submodule,
/// containing `gitdir: <path>`. Joining `info/exclude` onto it therefore produced a path that
/// never exists, and the function returned silently -- leaving the index database, which is
/// routinely hundreds of megabytes, un-ignored in exactly the checkouts people copy around.
///
/// For a worktree the gitdir is `.git/worktrees/<name>`, whose own `info/` is not the shared
/// one; `commondir` points at the main `.git`, and that is where the effective exclude lives.
pub fn ensure_git_info_exclude(workspace_root: &Path) {
    let dot_git = workspace_root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let Ok(pointer) = std::fs::read_to_string(&dot_git) else {
            return;
        };
        let Some(target) = pointer
            .lines()
            .next()
            .and_then(|l| l.trim().strip_prefix("gitdir:"))
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            return;
        };
        let target = PathBuf::from(target);
        if target.is_absolute() {
            target
        } else {
            workspace_root.join(target)
        }
    };

    let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|p| {
            let p = PathBuf::from(p);
            if p.is_absolute() {
                p
            } else {
                git_dir.join(p)
            }
        })
        .unwrap_or_else(|| git_dir.clone());

    let info_dir = common_dir.join("info");
    let exclude_path = info_dir.join("exclude");
    if let Err(e) = std::fs::create_dir_all(&info_dir) {
        // The signature stays fire-and-forget (it is hygiene, not indexing correctness),
        // but a failure here used to be invisible: the database stayed un-ignored with no
        // hint why.
        eprintln!(
            "[WARN] could not create {}: {} -- `.local-ace/` will stay visible to git",
            info_dir.display(),
            e
        );
        return;
    }
    // A repo can legitimately lack `info/exclude` (worktrees whose main `.git` was
    // created by tooling that skips it); starting a fresh file still gives the entry a
    // home instead of quietly doing nothing.
    //
    // "Absent" and "unreadable" are not the same thing. Git stores exclude patterns as raw
    // bytes, so a file with a Latin-1 path in it is a valid file that `read_to_string`
    // rejects -- and `unwrap_or_default()` made that indistinguishable from empty, after
    // which the write below replaced every pattern the user had with the one line this
    // function adds. A file this tool does not own is never rewritten blind: report it and
    // leave the bytes alone (invariant §8-4).
    let content = match std::fs::read_to_string(&exclude_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            eprintln!(
                "[WARN] not touching {}: it cannot be read as UTF-8 ({}) -- add \
                 `.local-ace/` to it by hand, or the index database will stay visible to git",
                exclude_path.display(),
                e
            );
            return;
        }
    };
    if !content
        .lines()
        .any(|l| l.trim() == ".local-ace/" || l.trim() == ".local-ace")
    {
        let sep = if content.ends_with('\n') || content.is_empty() {
            ""
        } else {
            "\n"
        };
        let updated = format!("{}{}.local-ace/\n", content, sep);
        if let Err(e) = std::fs::write(&exclude_path, updated) {
            eprintln!(
                "[WARN] could not add `.local-ace/` to {}: {} -- the index database will stay visible to git",
                exclude_path.display(),
                e
            );
        }
    }
}

/// Load the effective configuration (PRD §3.1, precedence high to low):
///
/// 1. CLI flags -- applied by the caller, which is why `--root` and `--no-embed` are not here.
/// 2. `LOCAL_ACE_*` environment variables -- see [`apply_env_overrides`].
/// 3. `<repo>/.local-ace/config.toml` (and `<repo>/local-ace.toml`, the name the PRD's config
///    section is titled with).
/// 4. `~/.config/local-ace/config.toml` (`%APPDATA%` on Windows).
/// 5. Built-in defaults.
///
/// A layer that exists but fails to parse is reported and skipped rather than silently
/// discarded: a typo in `config.toml` used to fall through to the next layer with no hint that
/// the file was never read, which is indistinguishable from the settings being ignored.
pub fn load_config(workspace_root: &Path) -> AceConfig {
    let mut cfg = load_config_layers(workspace_root);
    for warning in apply_env_overrides(&mut cfg) {
        eprintln!("{}", warning);
    }
    for warning in normalize_provider(&mut cfg) {
        eprintln!("{}", warning);
    }
    for warning in validate_numeric_settings(&mut cfg) {
        eprintln!("{}", warning);
    }
    cfg
}

/// Every provider name the engine dispatches on (PRD §3.8).
pub const EMBEDDING_PROVIDERS: [&str; 4] = ["disabled", "openai_compat", "ollama", "local"];

/// Normalise and validate `embedding.provider`.
///
/// The value is hand-written config, and every unknown string used to flow straight into
/// `{base_url}/embeddings`, so a typo surfaced as a *network* error at request time and
/// `"Disabled"` (capitalised) silently enabled HTTP embedding while `is_enabled` compared
/// case-sensitively. The value is normalised to lower case so every later comparison agrees,
/// the historical `openai_compatible` spelling is accepted as an alias, and anything else is
/// reported at startup and falls back to `disabled`: embedding is optional, so the lexical
/// and graph channels keep working while the misconfiguration is visible immediately.
fn normalize_provider(cfg: &mut AceConfig) -> Vec<String> {
    let mut messages = Vec::new();
    let raw = cfg.embedding.provider.trim().to_ascii_lowercase();
    let normalized = match raw.as_str() {
        "openai_compatible" => {
            messages.push(
                "embedding.provider=\"openai_compatible\" is accepted as an alias; prefer \"openai_compat\""
                    .to_string(),
            );
            "openai_compat".to_string()
        }
        "disabled" | "openai_compat" | "ollama" | "local" => raw,
        other => {
            messages.push(format!(
                "[ERR_CONFIG] embedding.provider={other:?} is not one of: {}. \
                 Falling back to \"disabled\" for this run; fix the value in config.toml \
                 or LOCAL_ACE_EMBEDDING_PROVIDER.",
                EMBEDDING_PROVIDERS.join(", ")
            ));
            "disabled".to_string()
        }
    };
    cfg.embedding.provider = normalized;
    messages
}

/// Reject numbers that parse but cannot be used, resetting them to the built-in default.
///
/// This runs after every layer, because `NaN` and `inf` get in through two different doors:
/// `"NaN".parse::<f64>()` succeeds, and TOML itself accepts `rrf_k = nan`. `clamp` does not
/// help -- `f64::NAN.clamp(0.0, 1.0)` is still `NaN` -- so a single
/// `LOCAL_ACE_RETRIEVAL_MAX_SEMANTIC_WEIGHT=NaN` turned every fusion weight, and therefore
/// every score, into `NaN`, and the caller received an empty result set with no error. A
/// negative `rrf_k` is worse than useless: `weights.lex / (rrf_k + rank + 1)` divides by zero
/// at the rank that cancels it out.
///
/// Resetting rather than failing matches how `apply_env_overrides` already treats an
/// unparseable value: warn, keep something usable, carry on.
fn validate_numeric_settings(cfg: &mut AceConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    let defaults = AceConfig::default();

    require_finite(
        &mut warnings,
        "retrieval.rrf_k",
        &mut cfg.retrieval.rrf_k,
        defaults.retrieval.rrf_k,
        |v| v > 0.0,
        "must be a finite number greater than 0",
    );
    require_finite(
        &mut warnings,
        "retrieval.max_semantic_weight",
        &mut cfg.retrieval.max_semantic_weight,
        defaults.retrieval.max_semantic_weight,
        |v| (0.0..=1.0).contains(&v),
        "must be between 0.0 and 1.0",
    );
    require_finite(
        &mut warnings,
        "git.cochange_half_life_days",
        &mut cfg.git.cochange_half_life_days,
        defaults.git.cochange_half_life_days,
        |v| v > 0.0,
        "must be a finite number greater than 0",
    );

    // A zero commit cap walks no commits and a zero file cap records no co-change pairs,
    // yet the scanner still stamps the history as scanned -- indistinguishable from a
    // repository with no history.
    if cfg.git.max_commits_scan == 0 {
        warnings.push(
            "ignoring git.max_commits_scan=0: must be at least 1, or no git history is scanned"
                .to_string(),
        );
        cfg.git.max_commits_scan = defaults.git.max_commits_scan;
    }
    if cfg.git.max_files_per_cochange_commit == 0 {
        warnings.push(
            "ignoring git.max_files_per_cochange_commit=0: must be at least 1, or no co-change pairs are recorded"
                .to_string(),
        );
        cfg.git.max_files_per_cochange_commit = defaults.git.max_files_per_cochange_commit;
    }

    let ratio = &mut cfg.embedding.sliding_window_overlap_ratio;
    if !ratio.is_finite() || !(0.0..=1.0).contains(ratio) {
        warnings.push(format!(
            "ignoring embedding.sliding_window_overlap_ratio={}: must be between 0.0 and 1.0",
            ratio
        ));
        *ratio = defaults.embedding.sliding_window_overlap_ratio;
    }

    // Counts that a caller cannot distinguish from "no results" when they are zero. A zero
    // `default_top_k` truncates every reply to nothing, and a zero `max_chunks_per_file` makes
    // `format_full` skip every block, leaving a header and no content -- both look exactly like
    // a search that found nothing, so the misconfiguration is invisible. A zero token budget is
    // left alone on purpose: the packers degrade to a heading and the caller can see that.
    require_at_least_one(
        &mut warnings,
        "retrieval.default_top_k",
        &mut cfg.retrieval.default_top_k,
        defaults.retrieval.default_top_k,
    );
    require_at_least_one(
        &mut warnings,
        "retrieval.max_chunks_per_file",
        &mut cfg.retrieval.max_chunks_per_file,
        defaults.retrieval.max_chunks_per_file,
    );

    // A zero file/line limit looks like an empty repository, and a zero request timeout
    // becomes `Duration::ZERO` in reqwest (an immediate timeout on every embedding call).
    require_at_least_one_u64(
        &mut warnings,
        "workspace.max_file_bytes",
        &mut cfg.workspace.max_file_bytes,
        defaults.workspace.max_file_bytes,
    );
    require_at_least_one(
        &mut warnings,
        "workspace.max_line_chars",
        &mut cfg.workspace.max_line_chars,
        defaults.workspace.max_line_chars,
    );
    require_at_least_one_u64(
        &mut warnings,
        "embedding.timeout_secs",
        &mut cfg.embedding.timeout_secs,
        defaults.embedding.timeout_secs,
    );

    // Chunk sizes must be strictly ordered. `merge_small_siblings` already honours the
    // tighter of target/max, but a hand-edited config should say what it means instead of
    // quietly producing one chunk per line or never merging at all.
    require_at_least_one(
        &mut warnings,
        "chunking.min_non_ws_chars",
        &mut cfg.chunking.min_non_ws_chars,
        defaults.chunking.min_non_ws_chars,
    );
    require_at_least_one(
        &mut warnings,
        "chunking.target_non_ws_chars",
        &mut cfg.chunking.target_non_ws_chars,
        defaults.chunking.target_non_ws_chars,
    );
    require_at_least_one(
        &mut warnings,
        "chunking.max_non_ws_chars",
        &mut cfg.chunking.max_non_ws_chars,
        defaults.chunking.max_non_ws_chars,
    );
    if cfg.chunking.min_non_ws_chars > cfg.chunking.target_non_ws_chars {
        warnings.push(format!(
            "ignoring chunking.min_non_ws_chars={}: must not exceed target_non_ws_chars={}",
            cfg.chunking.min_non_ws_chars, cfg.chunking.target_non_ws_chars
        ));
        cfg.chunking.min_non_ws_chars = cfg.chunking.target_non_ws_chars;
    }
    if cfg.chunking.target_non_ws_chars > cfg.chunking.max_non_ws_chars {
        warnings.push(format!(
            "ignoring chunking.max_non_ws_chars={}: must be at least target_non_ws_chars={}",
            cfg.chunking.max_non_ws_chars, cfg.chunking.target_non_ws_chars
        ));
        cfg.chunking.max_non_ws_chars = cfg.chunking.target_non_ws_chars;
    }

    // The watcher clamps to 300 ms. Report the override rather than letting the effective
    // value differ silently from what the operator configured.
    if cfg.sync.debounce_ms < 300 {
        warnings.push(format!(
            "ignoring sync.debounce_ms={}: the watcher floor is 300 ms",
            cfg.sync.debounce_ms
        ));
        cfg.sync.debounce_ms = 300;
    }

    // Hysteresis requires room between the two thresholds; an inverted pair flips the
    // tier on every open for a workspace near the boundary.
    require_at_least_one(
        &mut warnings,
        "storage_tier.upgrade_chunk_threshold",
        &mut cfg.storage_tier.upgrade_chunk_threshold,
        defaults.storage_tier.upgrade_chunk_threshold,
    );
    require_at_least_one(
        &mut warnings,
        "storage_tier.downgrade_chunk_threshold",
        &mut cfg.storage_tier.downgrade_chunk_threshold,
        defaults.storage_tier.downgrade_chunk_threshold,
    );
    require_at_least_one(
        &mut warnings,
        "storage_tier.tier_b_partitions",
        &mut cfg.storage_tier.tier_b_partitions,
        defaults.storage_tier.tier_b_partitions,
    );
    require_at_least_one(
        &mut warnings,
        "storage_tier.tier_b_probe",
        &mut cfg.storage_tier.tier_b_probe,
        defaults.storage_tier.tier_b_probe,
    );
    if cfg.storage_tier.upgrade_chunk_threshold <= cfg.storage_tier.downgrade_chunk_threshold {
        warnings.push(format!(
            "ignoring storage_tier thresholds {}/{}: upgrade must exceed downgrade",
            cfg.storage_tier.upgrade_chunk_threshold, cfg.storage_tier.downgrade_chunk_threshold
        ));
        cfg.storage_tier.upgrade_chunk_threshold = defaults.storage_tier.upgrade_chunk_threshold;
        cfg.storage_tier.downgrade_chunk_threshold =
            defaults.storage_tier.downgrade_chunk_threshold;
    }

    warnings
}

fn require_at_least_one(warnings: &mut Vec<String>, name: &str, value: &mut usize, default: usize) {
    if *value == 0 {
        warnings.push(format!(
            "ignoring {}={}: must be at least 1, or every reply is empty",
            name, *value
        ));
        *value = default;
    }
}

fn require_at_least_one_u64(warnings: &mut Vec<String>, name: &str, value: &mut u64, default: u64) {
    if *value == 0 {
        warnings.push(format!("ignoring {}={}: must be at least 1", name, *value));
        *value = default;
    }
}

fn require_finite(
    warnings: &mut Vec<String>,
    name: &str,
    value: &mut f64,
    default: f64,
    acceptable: impl Fn(f64) -> bool,
    rule: &str,
) {
    if !value.is_finite() || !acceptable(*value) {
        warnings.push(format!("ignoring {}={}: {}", name, *value, rule));
        *value = default;
    }
}

fn merge_toml_value(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base_tbl), toml::Value::Table(overlay_tbl)) => {
            for (k, v) in overlay_tbl {
                if let Some(existing) = base_tbl.get_mut(&k) {
                    merge_toml_value(existing, v);
                } else {
                    base_tbl.insert(k, v);
                }
            }
        }
        (slot, val) => *slot = val,
    }
}

fn load_config_layers(workspace_root: &Path) -> AceConfig {
    let global_cfg = dirs::config_dir().map(|d| d.join("local-ace").join("config.toml"));
    load_config_layers_with_global(workspace_root, global_cfg.as_deref())
}

/// Merge configuration files from lowest to highest precedence:
/// built-in defaults -> global config -> `<repo>/local-ace.toml` -> `<repo>/.local-ace/config.toml`.
/// Each layer is merged at the TOML key level so setting one section in a repository file
/// does not erase unrelated settings (such as `[embedding]`) configured globally.
fn load_config_layers_with_global(workspace_root: &Path, global_cfg: Option<&Path>) -> AceConfig {
    let mut merged = toml::Value::try_from(AceConfig::default())
        .unwrap_or_else(|_| toml::Value::Table(Default::default()));
    let mut effective = AceConfig::default();

    let mut candidates: Vec<PathBuf> = Vec::with_capacity(3);
    if let Some(g) = global_cfg {
        candidates.push(g.to_path_buf());
    }
    candidates.push(workspace_root.join("local-ace.toml"));
    candidates.push(workspace_root.join(".local-ace").join("config.toml"));

    for candidate in candidates {
        let text = match std::fs::read_to_string(&candidate) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                eprintln!("ignoring {}: {}", candidate.display(), e);
                continue;
            }
        };
        let overlay = match toml::from_str::<toml::Value>(&text) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("ignoring {}: {}", candidate.display(), e);
                continue;
            }
        };
        let mut trial = merged.clone();
        merge_toml_value(&mut trial, overlay);
        match trial.clone().try_into::<AceConfig>() {
            Ok(cfg) => {
                merged = trial;
                effective = cfg;
            }
            Err(e) => eprintln!("ignoring {}: {}", candidate.display(), e),
        }
    }

    effective
}

/// Apply `LOCAL_ACE_*` environment variables over `cfg`, returning any rejected values.
///
/// Naming is `LOCAL_ACE_<SECTION>_<FIELD>`, e.g. `LOCAL_ACE_WORKSPACE_STORAGE_LOCATION`. The
/// short form `LOCAL_ACE_<FIELD>` is accepted too, because the PRD's own example is
/// `LOCAL_ACE_STORAGE_LOCATION`; it is unambiguous today since no field name appears in two
/// sections, and `env_value` is the one place to change if that ever stops being true.
///
/// An empty value counts as unset, so `LOCAL_ACE_FOO=` in a shell profile cannot silently blank
/// a setting. A value that does not parse is returned as a warning and the field keeps its
/// previous value: exiting over one bad variable makes the tool unusable in CI, and swallowing
/// it silently is exactly how a setting ends up looking applied while doing nothing.
pub fn apply_env_overrides(cfg: &mut AceConfig) -> Vec<String> {
    let mut warnings: Vec<String> = Vec::new();

    macro_rules! set {
        ($section:ident, $field:ident, $conv:expr) => {
            if let Some((name, raw)) = env_value(stringify!($section), stringify!($field)) {
                match $conv(&raw) {
                    Ok(value) => cfg.$section.$field = value,
                    Err(e) => warnings.push(format!("ignoring {}={:?}: {}", name, raw, e)),
                }
            }
        };
    }

    set!(workspace, storage_location, |s: &str| Ok::<String, String>(
        s.to_string()
    ));
    set!(workspace, auto_git_exclude, parse_bool);
    set!(workspace, max_file_bytes, |s: &str| s
        .parse::<u64>()
        .map_err(|e| e.to_string()));
    set!(workspace, max_line_chars, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(workspace, extra_ignore_globs, parse_list);

    set!(sync, debounce_ms, |s: &str| s
        .parse::<u64>()
        .map_err(|e| e.to_string()));
    set!(sync, stale_banner_grace_secs, |s: &str| s
        .parse::<u64>()
        .map_err(|e| e.to_string()));
    set!(sync, reconcile_threads, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(sync, full_stat_reconcile_secs, |s: &str| s
        .parse::<u64>()
        .map_err(|e| e.to_string()));

    set!(chunking, min_non_ws_chars, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(chunking, target_non_ws_chars, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(chunking, max_non_ws_chars, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(chunking, fallback_overlap_lines, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));

    set!(embedding, provider, |s: &str| Ok::<String, String>(
        s.to_string()
    ));
    set!(embedding, base_url, |s: &str| Ok::<String, String>(
        s.to_string()
    ));
    set!(embedding, api_key_env, |s: &str| Ok::<String, String>(
        s.to_string()
    ));
    set!(embedding, model, |s: &str| Ok::<String, String>(
        s.to_string()
    ));
    set!(embedding, pooling, |s: &str| Ok::<String, String>(
        s.to_string()
    ));
    set!(embedding, query_prefix, |s: &str| Ok::<String, String>(
        s.to_string()
    ));
    set!(embedding, dimensions, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(embedding, max_input_chars, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(embedding, sliding_window_overlap_ratio, |s: &str| s
        .parse::<f32>()
        .map_err(|e| e.to_string()));
    set!(embedding, max_batch_size, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(embedding, max_batch_chars, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(embedding, max_concurrency, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(embedding, timeout_secs, |s: &str| s
        .parse::<u64>()
        .map_err(|e| e.to_string()));
    set!(embedding, sanitize_secrets, parse_bool);
    set!(embedding, query_cache_entries, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));

    set!(retrieval, rrf_k, |s: &str| s
        .parse::<f64>()
        .map_err(|e| e.to_string()));
    set!(retrieval, default_top_k, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(retrieval, max_chunks_per_file, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(retrieval, default_peek_tokens, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(retrieval, default_full_tokens, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(retrieval, enable_path_compression, parse_bool);
    set!(retrieval, enable_rerank, parse_bool);
    set!(retrieval, enable_query_decomposition, parse_bool);
    set!(retrieval, search_cache_entries, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(retrieval, max_semantic_weight, |s: &str| s
        .parse::<f64>()
        .map_err(|e| e.to_string()));

    set!(storage_tier, upgrade_chunk_threshold, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(storage_tier, downgrade_chunk_threshold, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(storage_tier, tier_b_partitions, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(storage_tier, tier_b_probe, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(storage_tier, outbox_degrade_threshold, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));

    set!(git, enabled, parse_bool);
    set!(git, max_commits_scan, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(git, max_files_per_cochange_commit, |s: &str| s
        .parse::<usize>()
        .map_err(|e| e.to_string()));
    set!(git, cochange_half_life_days, |s: &str| s
        .parse::<f64>()
        .map_err(|e| e.to_string()));

    warnings
}

/// Look up `LOCAL_ACE_<SECTION>_<FIELD>`, then `LOCAL_ACE_<FIELD>`. Returns the name that
/// matched so a warning can point at the variable the user actually set.
fn env_value(section: &str, field: &str) -> Option<(String, String)> {
    let long = format!(
        "LOCAL_ACE_{}_{}",
        section.to_ascii_uppercase(),
        field.to_ascii_uppercase()
    );
    if let Some(value) = std::env::var(&long).ok().filter(|v| !v.is_empty()) {
        return Some((long, value));
    }
    let short = format!("LOCAL_ACE_{}", field.to_ascii_uppercase());
    std::env::var(&short)
        .ok()
        .filter(|v| !v.is_empty())
        .map(|value| (short, value))
}

fn parse_bool(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!("expected a boolean, got {:?}", other)),
    }
}

/// `;`-separated, because the values are globs and paths, and a comma is more likely to appear
/// inside one than a semicolon.
fn parse_list(raw: &str) -> Result<Vec<String>, String> {
    let items: Vec<String> = raw
        .split(';')
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect();
    if items.is_empty() {
        return Err("expected a ';'-separated list".to_string());
    }
    Ok(items)
}

#[cfg(test)]
mod tests;
