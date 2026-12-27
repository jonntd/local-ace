mod bench;
mod call_path;
mod conn_pool;
mod hook;
mod impact;
mod mcp_server;
mod report;
mod setup;

use ace_core::config::{
    ensure_git_info_exclude, load_config, resolve_index_paths, validate_workspace_root,
};
use ace_engine::embed::client::EmbeddingClient;
use ace_engine::git::scanner::scan_git_history;
use ace_engine::graph::scip_import::import_scip;
use ace_engine::storage::ann_tier_b::VectorIndex;
use ace_engine::storage::sqlite::{SqliteStore, CURRENT_SCHEMA_VERSION};
use ace_engine::sync::reconcile::reconcile_workspace;
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::Instant;

const CLI_AFTER_HELP: &str = "\
Quick Start:
  local-ace index --root .                  Build or incrementally update the index
  local-ace setup --root .                  Configure MCP clients (use --semantic on for local vectors)
  local-ace doctor --root .                 Read-only check: DB integrity, edge resolution, latency
  local-ace serve --root .                  Start stdio MCP server

Code Analysis Commands (read-only):
  local-ace impact --root .                 Check callers & tests affected by current git diff
  local-ace impact --symbol foo --root .    Trace reverse callers of symbol `foo`
  local-ace path entry leaf --root .        Find shortest static call path between two symbols
  local-ace report --root . --top 10        Generate architecture overview (hubs & coupled pairs)

Example Prompts for AI Coding Assistants (MCP):
  - \"Use ace_codebase_search to find where workspace root validation happens.\"
  - \"Use ace_symbol_outline to list symbols in crates/ace-cli/src/main.rs.\"
  - \"Use ace_find_references on find_callers to inspect callers and git history.\"
  - \"Use ace_related_files on src/storage/sqlite.rs to see coupled modules before editing.\"
  - \"Use ace_workspace_status with sync_now to refresh the index after switching branches.\"
";

#[derive(Parser)]
#[command(
    name = "local-ace",
    version,
    about = "Local Augment-class Context Engine (Rust v2.2)",
    after_help = CLI_AFTER_HELP
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Serve {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        allow_unmarked_root: bool,
    },
    Index {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        allow_unmarked_root: bool,
        /// Discard the existing index and rebuild from scratch instead of reconciling.
        #[arg(long)]
        force: bool,
        /// Build the structural index only; skip embedding generation.
        #[arg(long)]
        no_embed: bool,
    },
    Setup {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long, default_value = "all")]
        client: String,
        #[arg(long)]
        enforce_tools: bool,
        #[arg(long)]
        uninstall: bool,
        /// Configure semantic embeddings: `on` selects the measured local model, `off` disables.
        ///
        /// Kept explicit rather than defaulting to on: enabling it downloads a ~600 MB model
        /// on the next `index`, which is not something a first run should do unasked.
        #[arg(long, value_name = "on|off")]
        semantic: Option<String>,
    },
    ImportScip {
        file: PathBuf,
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },
    Bench {
        #[command(subcommand)]
        suite: BenchSuite,
    },
    Hook {
        #[command(subcommand)]
        kind: HookCommands,
    },
    Doctor {
        #[arg(long, default_value = ".")]
        root: PathBuf,
    },
    /// Show callers and likely tests affected by changed files or symbols.
    Impact {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        allow_unmarked_root: bool,
        /// Seed symbol name(s) to trace callers from (repeatable).
        #[arg(long = "symbol")]
        symbols: Vec<String>,
        /// Seed relative file path(s) to trace callers from (repeatable).
        #[arg(long = "file")]
        files: Vec<String>,
        /// Git base ref for changed files (e.g. HEAD~1 or main). Defaults to HEAD when no seeds are given.
        #[arg(long)]
        base: Option<String>,
        /// Maximum reverse call-graph hops to traverse (1..=6, default 2).
        #[arg(long, default_value_t = 2)]
        depth: usize,
        /// Emit structured JSON instead of plain text.
        #[arg(long)]
        json: bool,
    },
    /// Find the shortest call path from one symbol to another.
    Path {
        from: String,
        to: String,
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        allow_unmarked_root: bool,
        /// Optional relative file path to disambiguate `<from>`.
        #[arg(long)]
        from_file: Option<String>,
        /// Maximum call-graph hops to traverse (1..=12, default 6).
        #[arg(long, default_value_t = 6)]
        depth: usize,
        /// Emit structured JSON instead of plain text.
        #[arg(long)]
        json: bool,
    },
    /// Generate a read-only Markdown or JSON architecture overview from the index.
    Report {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        allow_unmarked_root: bool,
        /// Number of hub files and coupled pairs to show (1..=100, default 10).
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// Optional output file path (prints to stdout when omitted).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Emit structured JSON instead of Markdown.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum BenchSuite {
    /// Incremental vs cold rebuild equivalence, step by step.
    Incremental,
    /// Precision / Recall / F1 of the AST cascade against a SCIP truth dump.
    ///
    /// With no arguments this runs the synthetic fixture (offline, gated at 0.90).
    /// With `--root` + `--scip` it evaluates a real repository against a native
    /// SCIP protobuf index produced by e.g. `scip-python index .` (manual,
    /// network/repo size make it unfit for CI).
    Scip {
        /// Repository checkout to index with the AST cascade.
        #[arg(long)]
        root: Option<PathBuf>,
        /// Native binary SCIP index (protobuf), the truth source.
        #[arg(long)]
        scip: Option<PathBuf>,
    },
    /// Bilingual (30 EN + 30 ZH) retrieval quality on an existing index.
    Recall {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Deprecated: rerank is on by default now (it matches `serve`); accepted so
        /// existing scripts keep working.
        #[arg(long)]
        rerank: bool,
        /// Measure the pre-rerank baseline instead of the shipped default.
        #[arg(long, conflicts_with = "rerank")]
        no_rerank: bool,
        /// Phase 3: split multi-clause queries and merge the result sets.
        #[arg(long)]
        decompose: bool,
        /// Measure without the Chinese term glossary, i.e. the pre-Phase-3 baseline.
        #[arg(long)]
        no_glossary: bool,
        /// Measure without the lexical fast path, i.e. the behaviour before it existed.
        #[arg(long)]
        no_fast_path: bool,
    },
    /// Hot-path microbenchmark: batched row fetch, lexical fast path, query LRU.
    Hot {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long, default_value_t = 200)]
        rounds: usize,
    },
}

#[derive(Subcommand)]
enum HookCommands {
    PreGrep,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter("info")
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Hook { kind } => match kind {
            HookCommands::PreGrep => std::process::exit(hook::run_pre_grep_hook()),
        },
        Commands::Bench { suite } => match suite {
            BenchSuite::Incremental => bench::run_incremental_bench()?,
            BenchSuite::Scip { root, scip } => match (root, scip) {
                (Some(root), Some(scip)) => bench::run_scip_bench_repo(&root, &scip)?,
                (None, None) => bench::run_scip_bench()?,
                _ => anyhow::bail!("bench scip: --root and --scip must be given together"),
            },
            BenchSuite::Recall {
                root,
                rerank,
                no_rerank,
                decompose,
                no_glossary,
                no_fast_path,
            } => {
                let ws = root.canonicalize()?;
                // The bench must measure what ships: `serve` runs rerank=true by default,
                // and the controlled A/B on a fixed index measured Hit@5 0.500 -> 0.724.
                let rerank = rerank || !no_rerank;
                let mut opts =
                    ace_engine::retrieval::pipeline::SearchOptions::from_flags(rerank, decompose);
                opts.glossary = !no_glossary;
                opts.fast_path = !no_fast_path;
                bench::run_recall_bench(&ws, opts)?;
            }
            BenchSuite::Hot { root, rounds } => {
                let ws = root.canonicalize()?;
                bench::run_hot_bench(&ws, rounds)?;
            }
        },
        Commands::Serve {
            root,
            allow_unmarked_root,
        } => {
            let explicit_root = match root {
                Some(r) => Some(validate_workspace_root(&r, allow_unmarked_root)?),
                None => None,
            };
            mcp_server::run_stdio_server(explicit_root, allow_unmarked_root)?;
        }
        Commands::Index {
            root,
            allow_unmarked_root,
            force,
            no_embed,
        } => {
            let t0 = Instant::now();
            let ws = validate_workspace_root(&root, allow_unmarked_root)?;
            let cfg = load_config(&ws);
            if cfg.workspace.auto_git_exclude {
                ensure_git_info_exclude(&ws);
            }
            let (db_path, tier_b_path) = resolve_index_paths(&ws, &cfg);
            if let Some(parent) = db_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if force {
                // A true full rebuild: dropping the file also drops the embedding cache and
                // the FTS shadow tables, which an in-place reconcile would keep reusing.
                for p in [&db_path, &tier_b_path] {
                    if p.exists() {
                        std::fs::remove_file(p)?;
                    }
                }
                for suffix in ["-wal", "-shm"] {
                    let p = PathBuf::from(format!("{}{}", db_path.to_string_lossy(), suffix));
                    if p.exists() {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
            let mut store = SqliteStore::open(&db_path)?;
            store.set_meta("schema_version", &CURRENT_SCHEMA_VERSION.to_string())?;
            store.set_meta("workspace_root", &ws.to_string_lossy())?;
            // Lets a concurrently running `serve` answer ERR_INDEX_BUILDING instead of
            // returning half-built results. Cleared below on both success and failure.
            let started_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            store.set_meta(mcp_server::INDEX_BUILDING_KEY, &started_at.to_string())?;

            let outcome = (|| -> Result<()> {
                let report = reconcile_workspace(&mut store, &ws, &cfg)?;
                // A failed scan must not stop the index, but it also must not be mistaken for a
                // successful one: the scanner records `git_head` only when its transaction
                // commits, so a failure here leaves the key untouched and the next run retries.
                let git_rep = match scan_git_history(&mut store, &ws, &cfg.git) {
                    Ok(rep) => rep,
                    Err(e) => {
                        eprintln!("[ERR_GIT_SCAN] git history scan failed: {:#}", e);
                        Default::default()
                    }
                };
                // The structural index (files, chunks, FTS5, symbols, edges, git history) is now
                // committed and queryable. Clear `INDEX_BUILDING_KEY` before entering the
                // potentially multi-minute embedding drain so a concurrent `serve` can answer
                // lexical and symbol-graph queries immediately instead of returning
                // ERR_INDEX_BUILDING until every vector finishes. (The outer cleanup below still
                // covers errors raised before this point.)
                let _ = store.clear_meta(mcp_server::INDEX_BUILDING_KEY);

                let mut embedded_new = 0usize;
                // Whether a provider is *configured*, not whether this run embedded anything.
                // `--no-embed` skips the work, but `serve` still drains the queue later, so
                // those rows must survive. Only a workspace with no provider at all has
                // nowhere for the queue to drain to.
                //
                // Derived from the config, not from `EmbeddingClient::new` succeeding: a
                // configured provider whose backend fails to load (missing model file, bad
                // dylib) used to leave this `false`, so `clear_outbox()` below deleted the
                // chunks reconcile had just queued -- work that is never re-queued because
                // reconcile only enqueues *new* chunks. Keeping the rows lets a later run with
                // a working provider drain them.
                let mut provider_configured = cfg.embedding.provider != "disabled";
                match EmbeddingClient::new(cfg.embedding.clone()) {
                    Ok(client) => {
                        let client = std::sync::Arc::new(client);
                        if !client.is_enabled() {
                            // A disabled provider that constructed successfully: nothing will
                            // drain the queue, so drop it (handled below).
                            provider_configured = false;
                        } else if !no_embed {
                            // PRD §6.5: the embedding run degrades to lexical + symbol graph
                            // instead of failing the index. The structural index is already
                            // complete at this point, and the outbox keeps every unembedded
                            // chunk queued, so the next run with a working provider resumes
                            // instead of starting over.
                            let embed_outcome: std::result::Result<usize, anyhow::Error> = (|| {
                                let unembedded =
                                    store.get_unembedded_chunks(&cfg.embedding.model)?;
                                if unembedded.is_empty() {
                                    return Ok(0usize);
                                }
                                let rt = tokio::runtime::Builder::new_current_thread()
                                    .enable_all()
                                    .build()?;
                                // Persist each finished batch immediately. A long embedding run
                                // that is interrupted then resumes from where it stopped instead
                                // of paying for every chunk again.
                                let mut written = 0usize;
                                rt.block_on(client.embed_chunks_streaming(
                                    &unembedded,
                                    &mut |part| {
                                        written += store
                                            .insert_embeddings_batch(&cfg.embedding.model, &part)?;
                                        Ok(())
                                    },
                                ))?;
                                Ok(written)
                            })(
                            );
                            match embed_outcome {
                                Ok(written) => {
                                    embedded_new = written;
                                    // Whatever now has a vector leaves the queue; whatever does
                                    // not stays there for the next run to pick up.
                                    store.clear_embedded_outbox(&cfg.embedding.model)?;
                                    let mem_store =
                                        store.load_vector_store(&cfg.embedding.model)?;
                                    VectorIndex::build_with_hysteresis(
                                        mem_store,
                                        tier_b_path.exists(),
                                        &cfg.storage_tier,
                                        &tier_b_path,
                                    )
                                    .finish_synchronously(
                                        &store,
                                        &cfg.storage_tier,
                                        &tier_b_path,
                                    );
                                }
                                Err(e) => {
                                    eprintln!(
                                        "[WARN_EMBED] embedding run failed: {e:#}. The index is \
                                         complete but semantic search stays lexical + symbol graph \
                                         this run; queued chunks are preserved -- fix the provider \
                                         and re-run `local-ace index`."
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        // Report it: silently treating a configured-but-broken embedder as
                        // "no provider" made `index` print success while producing a
                        // lexical-only index. The outbox is preserved for a later run.
                        eprintln!(
                            "[ERR_EMBED] embedding client unavailable: {e:#}. \
                             Queued chunks are preserved; fix the provider and re-run `local-ace index`."
                        );
                    }
                }
                store.prune_outbox()?;
                // With no provider configured nothing will ever drain the queue, so rows left
                // behind by an earlier enabled run would be reported as pending work forever.
                if !provider_configured {
                    store.clear_outbox()?;
                }

                eprintln!(
                    "Reconciled in {:.2}s: updated={}, deleted={}, unchanged={}, chunks={}, new_embeddings={}, git_decisions={}, cochange_pairs={} -> {}",
                    t0.elapsed().as_secs_f32(),
                    report.added_or_updated,
                    report.deleted,
                    report.unchanged,
                    report.total_chunks,
                    embedded_new,
                    git_rep.decisions_recorded,
                    git_rep.cochange_pairs,
                    db_path.display()
                );
                Ok(())
            })();
            let _ = store.clear_meta(mcp_server::INDEX_BUILDING_KEY);
            outcome?;
            if cfg.embedding.provider == "disabled" {
                eprintln!(
                    "hint: semantic search is off, so retrieval is lexical + symbol graph only. \
                     `local-ace setup --semantic on` enables it (the project's 58-query benchmark \
                     gains +0.086 Hit@5; your corpus may differ)."
                );
            }
        }
        Commands::ImportScip { file, root } => {
            let ws = validate_workspace_root(&root, true)?;
            let cfg = load_config(&ws);
            let (db_path, _) = resolve_index_paths(&ws, &cfg);
            let mut store = SqliteStore::open(&db_path)?;
            let report = import_scip(&mut store, &file)?;
            eprintln!(
                "Imported {} compiler-grade SCIP edges into {} ({} skipped: path not in index, {} collapsed: same call site)",
                report.imported,
                db_path.display(),
                report.skipped,
                report.duplicates
            );
        }
        Commands::Setup {
            root,
            client,
            enforce_tools,
            uninstall,
            semantic,
        } => {
            // Setup writes into the workspace (`.mcp.json`, `CLAUDE.md`, client configs),
            // so the root goes through the same blacklist as indexing: a bare
            // `canonicalize` used to accept `--root /` and scatter config files across
            // system directories. Markers are not required -- setup often runs before
            // the first index -- matching Doctor and ImportScip.
            let ws = validate_workspace_root(&root, true)?;
            if let Some(mode) = semantic.as_deref() {
                if !matches!(mode, "on" | "local" | "off" | "disabled") {
                    anyhow::bail!("--semantic expects `on` or `off`, got {mode:?}");
                }
            }
            setup::run_setup(&ws, &client, enforce_tools, uninstall)?;
            if let Some(mode) = semantic {
                setup::configure_semantic(&ws, &mode)?;
            }
        }
        Commands::Doctor { root } => {
            let ws = validate_workspace_root(&root, true)?;
            let cfg = load_config(&ws);
            let (db_path, _) = resolve_index_paths(&ws, &cfg);
            // A diagnostic must not create the thing it is diagnosing. `open` ran the whole
            // schema DDL and left an empty database behind on a repository that had never been
            // indexed, and it needed write permission on a file it only ever reads.
            let inspected = if db_path.exists() {
                let store = SqliteStore::open_readonly(&db_path)?;
                let integrity = store.check_integrity()?;
                Some((
                    integrity,
                    store.stats(&ws.to_string_lossy(), &cfg.embedding.provider, 0)?,
                ))
            } else {
                None
            };

            // §9.1 asks doctor for four things: integrity, embedding latency, hook state and
            // directory permissions. Reporting only integrity left three of them unchecked.
            let dir_writable = {
                // Probe where the index actually lives: with storage_location = "cache" the
                // workspace has no .local-ace directory at all, and probing there reported a
                // permission failure that did not exist.
                //
                // If that directory does not exist yet, walk up to the nearest one that does
                // and probe there. `create_dir_all` first would answer the same question, but
                // it left an empty `.local-ace` behind on a repository that had never been
                // indexed -- a diagnostic tool writing to the tree it was asked to inspect.
                let mut probe_dir = db_path
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| ws.clone());
                while !probe_dir.exists() {
                    match probe_dir.parent() {
                        Some(parent) => probe_dir = parent.to_path_buf(),
                        None => break,
                    }
                }
                let probe = probe_dir.join(format!(".doctor_write_probe.{}", std::process::id()));
                let created = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&probe);
                match created {
                    Ok(_) => {
                        let _ = std::fs::remove_file(&probe);
                        true
                    }
                    Err(_) => false,
                }
            };
            let hook_installed = setup::is_pregrep_hook_installed(&ws);
            let embedding_latency = if cfg.embedding.provider == "disabled" {
                "skipped (provider disabled)".to_string()
            } else {
                let t_load = Instant::now();
                match EmbeddingClient::new(cfg.embedding.clone()) {
                    Ok(client) => {
                        let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()?;
                        let t_cold = Instant::now();
                        match rt.block_on(client.embed_single("local-ace doctor cold warmup probe"))
                        {
                            Ok(v_cold) => {
                                let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
                                let t_warm = Instant::now();
                                match rt.block_on(client.embed_single("local-ace doctor warm steady probe")) {
                                    Ok(v_warm) => {
                                        let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
                                        format!(
                                            "load {:.0} ms | cold {:.0} ms | warm {:.0} ms (dim {})",
                                            load_ms,
                                            cold_ms,
                                            warm_ms,
                                            v_warm.len()
                                        )
                                    }
                                    Err(e) => format!(
                                        "load {:.0} ms | cold {:.0} ms (dim {}) | warm FAILED: {:#}",
                                        load_ms,
                                        cold_ms,
                                        v_cold.len(),
                                        e
                                    ),
                                }
                            }
                            Err(e) => format!("load {:.0} ms | cold FAILED: {:#}", load_ms, e),
                        }
                    }
                    Err(e) => format!(
                        "FAILED (after {:.0} ms): {:#}",
                        t_load.elapsed().as_secs_f64() * 1000.0,
                        e
                    ),
                }
            };

            match &inspected {
                Some((integrity, _)) => println!("SQLite integrity: {}", integrity),
                None => println!(
                    "SQLite integrity: not built ({} does not exist; run `local-ace index`)",
                    db_path.display()
                ),
            }
            println!(
                "Directory writable: {}",
                if dir_writable { "ok" } else { "FAILED" }
            );
            println!(
                "Grep hook: {}",
                if hook_installed {
                    "installed"
                } else {
                    "not installed (run `local-ace setup --enforce-tools`)"
                }
            );
            println!("Embedding latency: {}", embedding_latency);
            // The tool ships with semantic search off, and nothing said so. A user reading
            // "SQLite integrity: ok" had no way to learn that half the retrieval stack was
            // idle and that turning it on is worth +0.086 Hit@5 on this corpus.
            println!(
                "Semantic search: {}",
                if cfg.embedding.provider == "disabled" {
                    "off (lexical + symbol graph only). On the project's own 58-query benchmark \
                     this scores Hit@5 0.793 vs 0.879 with it on: `local-ace setup --semantic on`"
                        .to_string()
                } else {
                    format!(
                        "{} / {} (semantic weight ceiling {:.2})",
                        cfg.embedding.provider,
                        cfg.embedding.model,
                        cfg.retrieval.max_semantic_weight
                    )
                }
            );
            // The single "resolved / total" figure is misleading on its own: most edges are
            // calls into `std` or an external crate, which have no definition in this
            // workspace and never will. `Ok(..)` and `to_string()` are not failures. The
            // meaningful number is resolved / resolvable -- bare calls whose name exists
            // somewhere in the workspace.
            let Some((_, stats)) = inspected else {
                return Ok(());
            };
            let pct = |n: usize, d: usize| {
                if d == 0 {
                    0.0
                } else {
                    100.0 * n as f64 / d as f64
                }
            };
            println!(
                "Edge resolution: {}/{} overall ({:.1}%) | bare calls {}/{} resolvable ({:.1}%) | method calls {}/{} ({:.1}%)",
                stats.edges_resolved,
                stats.total_edges,
                pct(stats.edges_resolved, stats.total_edges),
                stats.edges_bare_resolved,
                stats.edges_bare_resolvable,
                pct(stats.edges_bare_resolved, stats.edges_bare_resolvable),
                stats.edges_method_resolved,
                stats.edges_method,
                pct(stats.edges_method_resolved, stats.edges_method),
            );
            println!("{}", serde_json::to_string_pretty(&stats)?);
        }
        Commands::Impact {
            root,
            allow_unmarked_root,
            symbols,
            files,
            base,
            depth,
            json,
        } => {
            impact::run_impact(impact::ImpactArgs {
                root: &root,
                allow_unmarked_root,
                symbols: &symbols,
                files: &files,
                base: base.as_deref(),
                depth,
                json,
            })?;
        }
        Commands::Path {
            from,
            to,
            root,
            allow_unmarked_root,
            from_file,
            depth,
            json,
        } => {
            call_path::run_call_path(call_path::CallPathArgs {
                root: &root,
                allow_unmarked_root,
                from: &from,
                to: &to,
                from_file: from_file.as_deref(),
                depth,
                json,
            })?;
        }
        Commands::Report {
            root,
            allow_unmarked_root,
            top,
            out,
            json,
        } => {
            report::run_report(report::ReportArgs {
                root: &root,
                allow_unmarked_root,
                top,
                out: out.as_deref(),
                json,
            })?;
        }
    }
    Ok(())
}
