use ace_core::config::{load_config, resolve_index_paths, validate_workspace_root};
use ace_engine::graph::impact::{compute_impact, ImpactReport, MAX_IMPACT_EDGES, MAX_SEED_SYMBOLS};
use ace_engine::graph::normalize_rel_path;
use ace_engine::storage::sqlite::SqliteStore;
use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::Command;

const DEFAULT_MAX_DEPTH: usize = 2;
const HARD_MAX_DEPTH: usize = 6;

pub struct ImpactArgs<'a> {
    pub root: &'a Path,
    pub allow_unmarked_root: bool,
    pub symbols: &'a [String],
    pub files: &'a [String],
    pub base: Option<&'a str>,
    pub depth: usize,
    pub json: bool,
}

pub fn run_impact(args: ImpactArgs<'_>) -> Result<()> {
    let ws = validate_workspace_root(args.root, args.allow_unmarked_root)?;
    let cfg = load_config(&ws);
    let (db_path, _) = resolve_index_paths(&ws, &cfg);
    if !db_path.exists() {
        bail!(
            "[ERR_INDEX_MISSING] {} does not exist; run `local-ace index --root {}` first.",
            db_path.display(),
            ws.display()
        );
    }

    let store = SqliteStore::open_readonly(&db_path)
        .with_context(|| format!("failed to open index read-only at {}", db_path.display()))?;

    let mut seed_files: Vec<String> = args.files.iter().map(|f| normalize_rel_path(f)).collect();
    let use_git = args.base.is_some() || (args.symbols.is_empty() && seed_files.is_empty());
    if use_git {
        let changed = git_changed_files(&ws, args.base)?;
        seed_files.extend(changed);
    }
    seed_files.sort();
    seed_files.dedup();

    let depth = if args.depth == 0 {
        DEFAULT_MAX_DEPTH
    } else {
        args.depth.min(HARD_MAX_DEPTH)
    };

    let report = compute_impact(&store, args.symbols, &seed_files, depth)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report(&report));
    }
    Ok(())
}

fn git_changed_files(root: &Path, base: Option<&str>) -> Result<Vec<String>> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .args(["diff", "--name-only", "--diff-filter=ACMRT"]);
    match base {
        Some(r) => {
            cmd.arg(r);
        }
        None => {
            cmd.arg("HEAD");
        }
    }
    let output = cmd
        .output()
        .context("failed to run `git diff --name-only`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "[ERR_GIT_DIFF] `git diff` failed: {} (pass `--symbol` or `--file` directly if this is not a git repo)",
            stderr.trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .map(normalize_rel_path)
        .filter(|s| !s.is_empty())
        .collect())
}

pub fn format_report(report: &ImpactReport) -> String {
    let mut out = String::new();
    if report.seeds.is_empty() && report.seed_files.is_empty() {
        out.push_str(
            "No changed files or seed symbols found. Pass `--symbol <name>`, `--file <path>`, or `--base <git-ref>`.\n",
        );
        return out;
    }

    out.push_str(&format!(
        "Impact report (depth <= {}, seeds: {} symbol(s), {} file(s))\n",
        report.depth,
        report.seeds.len(),
        report.seed_files.len()
    ));
    if !report.seed_files.is_empty() {
        out.push_str(&format!("  seed files: {}\n", report.seed_files.join(", ")));
    }
    if report.hits.is_empty() {
        out.push_str("\nNo callers found within the requested depth.\n");
        return out;
    }

    out.push_str(&format!(
        "\nAffected code files ({}):\n",
        report.affected_code_files.len()
    ));
    if report.affected_code_files.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for f in &report.affected_code_files {
            out.push_str(&format!("  - {}\n", f));
        }
    }

    out.push_str(&format!(
        "\nLikely tests to run ({}):\n",
        report.affected_test_files.len()
    ));
    if report.affected_test_files.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for f in &report.affected_test_files {
            out.push_str(&format!("  - {}\n", f));
        }
    }

    out.push_str(&format!("\nCall chain ({} hit(s)):\n", report.hits.len()));
    for hit in &report.hits {
        let caller = hit.caller_symbol.as_deref().unwrap_or("<file>");
        let tag = if hit.is_test { " [test]" } else { "" };
        out.push_str(&format!(
            "  [d={}] {}:{} {} -> {} (conf {:.2}, weakest {:.2}, {}){}\n",
            hit.depth,
            hit.caller_file,
            hit.call_line,
            caller,
            hit.target_symbol,
            hit.confidence,
            hit.weakest_confidence,
            hit.source,
            tag
        ));
    }

    if report.truncated {
        out.push_str(&format!(
            "\nNote: output truncated at cap (max {} seed symbols / {} edges).\n",
            MAX_SEED_SYMBOLS, MAX_IMPACT_EDGES
        ));
    }
    out
}
