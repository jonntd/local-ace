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
mod tests {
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
        assert!(
            cfg.storage_tier.upgrade_chunk_threshold > cfg.storage_tier.downgrade_chunk_threshold
        );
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

        let exclude =
            std::fs::read_to_string(root.join(".git").join("info").join("exclude")).unwrap();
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
        let exclude =
            std::fs::read_to_string(root.join(".git").join("info").join("exclude")).unwrap();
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
}
