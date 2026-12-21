use ace_core::config::AceConfig;
use ace_core::model::SearchHit;
use ace_engine::embed::client::EmbeddingClient;
use ace_engine::retrieval::pipeline::{search_codebase_with_embedder, SearchOptions};
use ace_engine::storage::ann_tier_b::VectorIndex;
use ace_engine::storage::sqlite::SqliteStore;
use ace_engine::sync::reconcile::reconcile_workspace;
use anyhow::Result;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::Instant;

/// `(src_path, dst_name_hint, call_line, dst_path, dst_symbol, confidence_millis)`
type EdgeKey = (String, String, u32, String, String, i64);

pub fn run_incremental_bench() -> Result<()> {
    let base = std::env::temp_dir().join(format!("local_ace_bench_{}", std::process::id()));
    if base.exists() {
        std::fs::remove_dir_all(&base)?;
    }
    std::fs::create_dir_all(base.join("src"))?;
    std::fs::write(base.join("Cargo.toml"), "[package]\nname = \"bench\"\n")?;

    let cfg = AceConfig::default();
    let inc_db = base.join(".local-ace").join("inc.db");
    let cold_db = base.join(".local-ace").join("cold.db");
    let mut inc_store = SqliteStore::open(&inc_db)?;

    // Each step applies one incremental change and then verifies the incremental index
    // against a from-scratch rebuild of the same tree. Checking only the final state would
    // hide drift that happens to cancel out by the last step.
    std::fs::write(base.join("src/a.rs"), "pub fn alpha() { beta(); }\n")?;
    std::fs::write(base.join("src/b.rs"), "pub fn beta() {}\n")?;
    reconcile_workspace(&mut inc_store, &base, &cfg)?;
    verify_step("1 initial", &base, &cfg, &cold_db, &inc_store)?;

    std::fs::rename(base.join("src/b.rs"), base.join("src/b2.rs"))?;
    reconcile_workspace(&mut inc_store, &base, &cfg)?;
    verify_step("2 rename b.rs -> b2.rs", &base, &cfg, &cold_db, &inc_store)?;

    std::fs::write(
        base.join("src/c.rs"),
        "pub fn gamma() { alpha(); beta(); }\n",
    )?;
    reconcile_workspace(&mut inc_store, &base, &cfg)?;
    verify_step("3 add caller c.rs", &base, &cfg, &cold_db, &inc_store)?;

    std::fs::write(base.join("src/b2.rs"), "pub fn beta_v2() {}\n")?;
    reconcile_workspace(&mut inc_store, &base, &cfg)?;
    verify_step(
        "4 rename beta -> beta_v2",
        &base,
        &cfg,
        &cold_db,
        &inc_store,
    )?;

    std::fs::write(base.join("src/c.rs"), "")?;
    reconcile_workspace(&mut inc_store, &base, &cfg)?;
    verify_step("5 empty c.rs", &base, &cfg, &cold_db, &inc_store)?;

    std::fs::write(base.join("src/b2.rs"), "pub fn beta() {}\n")?;
    reconcile_workspace(&mut inc_store, &base, &cfg)?;
    verify_step("6 restore beta()", &base, &cfg, &cold_db, &inc_store)?;

    std::fs::write(
        base.join("src/c.rs"),
        "pub fn gamma() { alpha(); beta(); }\n",
    )?;
    reconcile_workspace(&mut inc_store, &base, &cfg)?;
    verify_step("7 refill c.rs", &base, &cfg, &cold_db, &inc_store)?;

    std::fs::remove_file(base.join("src/c.rs"))?;
    reconcile_workspace(&mut inc_store, &base, &cfg)?;
    verify_step("8 delete c.rs", &base, &cfg, &cold_db, &inc_store)?;

    let _ = std::fs::remove_dir_all(&base);
    println!("Incremental bench: incremental and cold rebuild agree at every step.");
    Ok(())
}

fn verify_step(
    label: &str,
    base: &Path,
    cfg: &AceConfig,
    cold_db: &Path,
    inc: &SqliteStore,
) -> Result<()> {
    let _ = std::fs::remove_file(cold_db);
    let mut cold = SqliteStore::open(cold_db)?;
    reconcile_workspace(&mut cold, base, cfg)?;

    let inc_edges = dump_edges(inc)?;
    let cold_edges = dump_edges(&cold)?;
    let missing: Vec<_> = cold_edges.difference(&inc_edges).cloned().collect();
    let ghost: Vec<_> = inc_edges.difference(&cold_edges).cloned().collect();

    println!(
        "  [{:<24}] edges={} missing={} ghost={}",
        label,
        cold_edges.len(),
        missing.len(),
        ghost.len()
    );
    if !missing.is_empty() || !ghost.is_empty() {
        anyhow::bail!(
            "incremental drift at step '{}': missing={:?} ghost={:?}",
            label,
            missing,
            ghost
        );
    }
    Ok(())
}

fn dump_edges(store: &SqliteStore) -> Result<BTreeSet<EdgeKey>> {
    Ok(store.dump_edge_snapshots()?.into_iter().collect())
}

// ---------------------------------------------------------------------------
// bench scip: Precision / Recall / F1 against compiler-grade ground truth
// ---------------------------------------------------------------------------

/// `(src_path, line, dst_symbol)` -- the coarsest tuple both sides can produce.
type TruthEdge = (String, u32, String);

/// Compares the AST cascade against a SCIP truth dump on a fixture workspace.
///
/// The fixture is small on purpose: the metric is only meaningful when the truth is exact,
/// and a hand-written truth file is exact by construction. Real repositories plug in their
/// own dump via `bench scip --root <repo> --scip <index.scip>` (`run_scip_bench_repo`);
/// this suite guards the cascade from regressing.
pub fn run_scip_bench() -> Result<()> {
    let base = std::env::temp_dir().join(format!("local_ace_scip_{}", std::process::id()));
    if base.exists() {
        std::fs::remove_dir_all(&base)?;
    }
    std::fs::create_dir_all(base.join("src"))?;
    std::fs::write(base.join("Cargo.toml"), "[package]\nname = \"scipbench\"\n")?;

    // Three calls on one line, each resolved by a different cascade level:
    // beta/gamma are globally unique (L4), Store::save needs the receiver (L3).
    std::fs::write(
        base.join("src/a.rs"),
        "pub fn alpha() { beta(); gamma(); Store::save(); }\n",
    )?;
    std::fs::write(base.join("src/b.rs"), "pub fn beta() {}\n")?;
    std::fs::write(base.join("src/c.rs"), "pub fn gamma() {}\n")?;
    std::fs::write(
        base.join("src/d.rs"),
        "pub struct Store;\nimpl Store {\n    pub fn save(&self) {}\n}\n",
    )?;

    let cfg = AceConfig::default();
    let db_path = base.join(".local-ace").join("index.db");
    let mut store = SqliteStore::open(&db_path)?;
    reconcile_workspace(&mut store, &base, &cfg)?;

    let truth_path = base.join("truth.json");
    std::fs::write(
        &truth_path,
        r#"{"edges":[
            {"src_path":"src/a.rs","src_line":1,"dst_path":"src/b.rs","dst_symbol":"beta"},
            {"src_path":"src/a.rs","src_line":1,"dst_path":"src/c.rs","dst_symbol":"gamma"},
            {"src_path":"src/a.rs","src_line":1,"dst_path":"src/d.rs","dst_symbol":"save"}
        ]}"#,
    )?;

    let truth = read_truth(&truth_path)?;
    let predicted = dump_resolved(&store)?;

    let (precision, recall, _f1) = print_prf(&truth, &predicted, "SCIP bench (fixture)");
    println!("  truth edges      {}", truth.len());
    println!("  predicted edges  {}", predicted.len());

    let _ = std::fs::remove_dir_all(&base);
    if precision < 0.9 || recall < 0.9 {
        anyhow::bail!(
            "SCIP bench below gate: precision={:.3} recall={:.3}",
            precision,
            recall
        );
    }
    println!("SCIP bench: above gate (precision >= 0.90, recall >= 0.90).");
    Ok(())
}

/// Real-repository SCIP evaluation: `bench scip --root <repo> --scip <index.scip>`.
///
/// Decodes a compiler-grade SCIP index (e.g. `scip-python index .` over django),
/// builds our AST cascade over the same checkout in a throwaway store, and reports
/// Precision / Recall / F1 of the resolver against the SCIP edges as truth. The
/// store lives in a temp dir: a bench must not clobber the repo's own index.
///
/// Report-only on purpose. The hard gate stays on the hand-written fixture, where
/// the truth is exact; here the truth is compiler-grade, not exact -- SCIP sees
/// dynamic calls we cannot see statically, and the cascade emits edge kinds SCIP
/// does not model -- so a fixed threshold would encode a lie.
pub fn run_scip_bench_repo(root: &Path, scip: &Path) -> Result<()> {
    use ace_engine::graph::scip_import::{decode_scip_protobuf_edges, short_symbol_name};

    let root = root.canonicalize()?;
    anyhow::ensure!(
        root.is_dir(),
        "--root {} is not a directory",
        root.display()
    );
    anyhow::ensure!(scip.is_file(), "--scip {} is not a file", scip.display());

    let bytes = std::fs::read(scip)?;
    let decoded = decode_scip_protobuf_edges(&bytes)?;
    anyhow::ensure!(
        !decoded.is_empty(),
        "no edges decoded from {}; is it a native SCIP protobuf index (not a JSON dump)?",
        scip.display()
    );

    // Truth tuples are normalised to the bare callee name -- the same shape
    // `dump_resolved_edge_keys` produces; SCIP's fully-qualified strings would
    // otherwise never match `edges.dst_name_hint`.
    let truth: BTreeSet<TruthEdge> = decoded
        .iter()
        .map(|e| {
            (
                e.src_path.clone(),
                e.src_line,
                short_symbol_name(&e.dst_symbol).to_string(),
            )
        })
        .collect();

    // A SCIP index covers only what the build tool actually compiled. guava
    // ships an `android/` flavor tree its Maven reactor never touches, so our
    // edges there can never match a truth occurrence -- scoring them would
    // manufacture ghosts and understate precision. Restrict predictions to the
    // source set the index saw; for single-tree repos this is a no-op.
    let scip_paths: BTreeSet<String> = decoded.iter().map(|e| e.src_path.clone()).collect();

    let base = std::env::temp_dir().join(format!("local_ace_scip_repo_{}", std::process::id()));
    if base.exists() {
        std::fs::remove_dir_all(&base)?;
    }
    std::fs::create_dir_all(&base)?;
    let cfg = AceConfig::default();
    let mut store = SqliteStore::open(&base.join("index.db"))?;
    let t = Instant::now();
    reconcile_workspace(&mut store, &root, &cfg)?;
    let predicted_all = dump_resolved(&store)?;
    let total_predicted = predicted_all.len();
    let predicted = restrict_predicted_to_scip_paths(predicted_all, &scip_paths);
    let outside = total_predicted - predicted.len();

    println!(
        "repo {} indexed in {:.1}s: {} chunks",
        root.display(),
        t.elapsed().as_secs_f64(),
        store.chunk_count()?
    );
    let (_precision, _recall, _f1) = print_prf(&truth, &predicted, "SCIP bench (real repo)");
    println!(
        "  scip edges       {} (from {})",
        truth.len(),
        scip.display()
    );
    println!(
        "  predicted edges  {} ({} dropped: source not in the SCIP index)",
        predicted.len(),
        outside
    );
    println!("  note: report-only; the 0.90 gate runs on the synthetic fixture");
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}

/// Keeps only predictions whose source path appears in the SCIP index. The
/// difference is normally zero; it is nonzero when the checkout contains source
/// trees the indexed build never compiles (guava's `android/` flavor).
fn restrict_predicted_to_scip_paths(
    predicted: BTreeSet<TruthEdge>,
    scip_paths: &BTreeSet<String>,
) -> BTreeSet<TruthEdge> {
    predicted
        .into_iter()
        .filter(|e| scip_paths.contains(&e.0))
        .collect()
}

/// Prints precision / recall / F1 plus the first misses and ghosts, and returns the
/// triple. Shared by the fixture and real-repo SCIP benches so both report the same
/// way.
fn print_prf(
    truth: &BTreeSet<TruthEdge>,
    predicted: &BTreeSet<TruthEdge>,
    title: &str,
) -> (f64, f64, f64) {
    let tp = truth.intersection(predicted).count();
    let precision = if predicted.is_empty() {
        0.0
    } else {
        tp as f64 / predicted.len() as f64
    };
    let recall = if truth.is_empty() {
        1.0
    } else {
        tp as f64 / truth.len() as f64
    };
    let f1 = if precision + recall == 0.0 {
        0.0
    } else {
        2.0 * precision * recall / (precision + recall)
    };

    println!("{title}:");
    println!("  true positives   {}", tp);
    println!("  precision        {:.3}", precision);
    println!("  recall           {:.3}", recall);
    println!("  F1               {:.3}", f1);
    for miss in truth.difference(predicted).take(10) {
        println!("  missed: {}:{} -> {}", miss.0, miss.1, miss.2);
    }
    for ghost in predicted.difference(truth).take(10) {
        println!("  ghost:  {}:{} -> {}", ghost.0, ghost.1, ghost.2);
    }
    (precision, recall, f1)
}

fn read_truth(path: &Path) -> Result<BTreeSet<TruthEdge>> {
    let raw = std::fs::read_to_string(path)?;
    let v: serde_json::Value = serde_json::from_str(&raw)?;
    let mut out = BTreeSet::new();
    for e in v
        .get("edges")
        .and_then(|e| e.as_array())
        .cloned()
        .unwrap_or_default()
    {
        out.insert((
            e["src_path"].as_str().unwrap_or_default().to_string(),
            e["src_line"].as_u64().unwrap_or(0) as u32,
            e["dst_symbol"].as_str().unwrap_or_default().to_string(),
        ));
    }
    Ok(out)
}

fn dump_resolved(store: &SqliteStore) -> Result<BTreeSet<TruthEdge>> {
    Ok(store.dump_resolved_edge_keys()?.into_iter().collect())
}

// ---------------------------------------------------------------------------
// bench recall: 60 bilingual queries (30 EN + 30 ZH), Hit@5 / MRR / nDCG@10 / P95
// ---------------------------------------------------------------------------

struct RecallQuery {
    en: &'static str,
    zh: &'static str,
    /// Symbol whose file is the expected answer. The query text never names it, so a literal
    /// grep cannot trivially win.
    symbol: &'static str,
}

const RECALL_QUERIES: &[RecallQuery] = &[
    RecallQuery {
        en: "how are call edges between symbols resolved with confidence levels",
        zh: "符号之间的调用边是怎么按置信度逐级解析的",
        symbol: "resolve_edges_in_tx",
    },
    RecallQuery {
        en: "split source text into chunks aligned to symbol boundaries",
        zh: "把源码按符号边界切成块而不是按固定宽度",
        symbol: "chunk_source_with_symbols",
    },
    RecallQuery {
        en: "nearest neighbour search over half precision vectors",
        zh: "用半精度向量做最近邻相似度检索",
        symbol: "search_top_k",
    },
    RecallQuery {
        en: "personalized pagerank ranking of related files",
        zh: "用个性化网页排名给相关文件打分排序",
        symbol: "personalized_pagerank",
    },
    RecallQuery {
        en: "strip secrets and api keys before sending text to a remote provider",
        zh: "发往远端之前把密钥和隐私信息脱敏",
        symbol: "sanitize_for_remote",
    },
    RecallQuery {
        en: "build a safe full text search query from arbitrary user input",
        zh: "把用户输入拼成安全的全文检索查询语句",
        symbol: "build_safe_fts5_query",
    },
    RecallQuery {
        en: "refuse to index a forbidden or unmarked root directory",
        zh: "拒绝索引根目录或者没有标记的工作区",
        symbol: "validate_workspace_root",
    },
    RecallQuery {
        en: "scan commit history for architectural decisions",
        zh: "扫描提交历史提取架构决策记录",
        symbol: "scan_git_history",
    },
    RecallQuery {
        en: "import compiler grade symbol edges from an offline dump",
        zh: "从离线导出文件导入编译器级别的符号边",
        symbol: "import_scip_json",
    },
    RecallQuery {
        en: "reconcile the workspace index with what is on disk",
        zh: "让索引和磁盘上的文件对账保持一致",
        symbol: "reconcile_workspace",
    },
    RecallQuery {
        en: "warn that search results may be stale because files changed",
        zh: "文件改动后提示检索结果可能已经过期",
        symbol: "staleness_banner",
    },
    RecallQuery {
        en: "render nested symbol outline honouring a depth limit",
        zh: "按层级渲染符号大纲并限制展开深度",
        symbol: "render_outline",
    },
    RecallQuery {
        en: "format compact one line previews within a token budget",
        zh: "在词元预算内输出紧凑的单行预览",
        symbol: "format_peek",
    },
    RecallQuery {
        en: "fuse lexical and semantic candidates into one ranking",
        zh: "把词法召回和语义召回的候选融合成一个排序",
        symbol: "search_codebase",
    },
    RecallQuery {
        en: "reuse the persisted approximate index only when vectors match",
        zh: "只有当向量一致时才复用磁盘上的近似索引",
        symbol: "build_with_hysteresis",
    },
    RecallQuery {
        en: "compress repeated directory prefixes in output paths",
        zh: "把输出里重复出现的目录前缀压缩掉",
        symbol: "compress_paths",
    },
    RecallQuery {
        en: "estimate how many tokens a snippet will cost",
        zh: "估算一段代码大概要花多少词元",
        symbol: "estimate_tokens",
    },
    RecallQuery {
        en: "run a full text search over stored code chunks",
        zh: "在已存的代码块上执行全文检索",
        symbol: "fts_search",
    },
    RecallQuery {
        en: "extract symbols calls and imports from a syntax tree",
        zh: "从语法树里抽取符号调用和导入关系",
        symbol: "extract_symbols_and_calls",
    },
    RecallQuery {
        en: "classify a commit message into a decision type",
        zh: "把提交信息归类成某种决策类型",
        symbol: "classify_decision",
    },
    RecallQuery {
        en: "tokenize code identifiers together with chinese bigrams",
        zh: "把代码标识符和中文二元组一起分词",
        symbol: "tokenize_code_and_cjk",
    },
    RecallQuery {
        en: "detect generated or vendored files and skip them",
        zh: "识别自动生成的文件并跳过不索引",
        symbol: "is_generated_file",
    },
    RecallQuery {
        en: "block broad grep calls before the tool runs",
        zh: "在工具执行前拦截过于宽泛的全局搜索",
        symbol: "run_pre_grep_hook",
    },
    RecallQuery {
        en: "install the pre tool use hook without clobbering user settings",
        zh: "安装前置钩子且不破坏用户已有的配置",
        symbol: "install_pregrep_hook",
    },
    RecallQuery {
        en: "verify incremental indexing never drifts from a cold rebuild",
        zh: "验证增量索引与全量重建之间不会产生漂移",
        symbol: "run_incremental_bench",
    },
    RecallQuery {
        en: "weighted average of sliding window embeddings",
        zh: "把滑动窗口的多个向量做加权平均",
        symbol: "weighted_pool_and_normalize",
    },
    RecallQuery {
        en: "split long text into overlapping windows before embedding",
        zh: "长文本切分成带重叠的窗口再送去嵌入",
        symbol: "split_sliding_windows",
    },
    RecallQuery {
        en: "map a file extension to a programming language",
        zh: "根据文件后缀判断它是什么编程语言",
        symbol: "detect_language",
    },
    RecallQuery {
        en: "who calls this function across the repository",
        zh: "这个函数在整个仓库里被谁调用了",
        symbol: "find_callers",
    },
    RecallQuery {
        en: "resolve a relative path safely inside the workspace",
        zh: "在工作区范围内安全地解析相对路径",
        symbol: "safe_resolve_path",
    },
];

/// Runs the bilingual recall set against an already-built index.
pub fn run_recall_bench(root: &Path, opts: SearchOptions) -> Result<()> {
    // Honour storage_location: with the index in the cache directory, looking under
    // `<root>/.local-ace` would report "no index" for a workspace that has one.
    let cfg = ace_core::config::load_config(root);
    // Measure the configuration that would actually ship. The channel ceiling is a config
    // value, so a bench that ignored it would report a quality number for a setup nobody
    // runs. The `--rerank` default was flipped to match `serve` (rerank=true) after a
    // controlled A/B measured Hit@5 0.500 -> 0.724 on a fixed index; `--no-rerank` keeps
    // the old baseline reachable.
    let opts = SearchOptions {
        max_semantic_weight: cfg.retrieval.max_semantic_weight,
        ..opts
    };
    let (db_path, tier_b_path) = ace_core::config::resolve_index_paths(root, &cfg);
    if !db_path.exists() {
        anyhow::bail!(
            "no index at {}; run `local-ace index` first",
            db_path.display()
        );
    }
    let store = SqliteStore::open(&db_path)?;
    let chunks = store.chunk_count()?;
    if chunks == 0 {
        anyhow::bail!("the index holds 0 chunks; run `local-ace index` first");
    }

    let embed_client = match EmbeddingClient::new(cfg.embedding.clone()) {
        Ok(client) if client.is_enabled() => Some(client),
        Ok(_) => None,
        Err(e) => {
            eprintln!("[ERR_EMBED] bench: embedding client unavailable: {e:#}");
            None
        }
    };
    let vec_index: Option<VectorIndex> = if embed_client.is_some() {
        match store.load_vector_store(&cfg.embedding.model) {
            Ok(mem_store) if !mem_store.is_empty() => Some(
                VectorIndex::build_with_hysteresis(
                    mem_store,
                    tier_b_path.exists(),
                    &cfg.storage_tier,
                    &tier_b_path,
                )
                .finish_synchronously(&store, &cfg.storage_tier, &tier_b_path),
            ),
            Ok(_) => None,
            Err(e) => {
                eprintln!("[ERR_VECTOR] bench: vector snapshot unavailable: {e:#}");
                None
            }
        }
    } else {
        None
    };
    let rt = if embed_client.is_some() && vec_index.is_some() {
        Some(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
        )
    } else {
        None
    };
    let semantic_active = embed_client.is_some() && vec_index.is_some() && rt.is_some();

    let mut hit5 = 0usize;
    let mut rr_sum = 0.0f64;
    let mut ndcg_sum = 0.0f64;
    let mut latencies: Vec<f64> = Vec::new();
    let mut skipped_missing_symbol = 0usize;
    let mut skipped_anti_water = 0usize;
    let mut scored = 0usize;
    let mut misses: Vec<String> = Vec::new();
    let mut per_lang = [0usize; 2]; // [en, zh] scored
    let mut per_lang_hit = [0usize; 2];
    let mut cache = ContentCache::default();
    // A query whose embedding fails silently drops to the lexical channel while the run is
    // still reported as `hybrid`. That mixes two different systems into one score, so keep
    // a count and refuse to publish the numbers if it happens.
    let mut embed_failures = 0usize;
    let mut first_embed_error: Option<String> = None;

    for q in RECALL_QUERIES {
        let Some(expected) = symbol_file(&store, q.symbol)? else {
            skipped_missing_symbol += 1;
            continue;
        };
        for (lang_idx, query) in [q.en, q.zh].iter().enumerate() {
            // Anti-water filter (PRD §11.1): if the query string appears verbatim in the
            // expected file, one `rg -l` would answer it -- it tests nothing about ranking.
            // The check is case-insensitive and ignores whether other files also contain the
            // string, so it is a strict superset of the PRD's "single `rg -l` with 100%
            // hits" rule: every rg-solvable query is caught here, plus instances that would
            // be unwinnable anyway because the self-match filter below removes any file
            // containing the query verbatim from the hit list.
            if cache.contains(root, &expected, query)? {
                skipped_anti_water += 1;
                continue;
            }
            let t0 = Instant::now();
            let hits = search_codebase_with_embedder(
                &store,
                vec_index.as_ref(),
                query,
                "hybrid",
                None,
                cfg.retrieval.rrf_k,
                cfg.retrieval.default_top_k,
                opts,
                |q| match (&embed_client, &rt) {
                    (Some(client), Some(rt)) => match rt.block_on(client.embed_single(q)) {
                        Ok(vec) => Some(vec),
                        Err(e) => {
                            embed_failures += 1;
                            if first_embed_error.is_none() {
                                first_embed_error = Some(format!("{e:#}"));
                            }
                            None
                        }
                    },
                    _ => None,
                },
            )?;
            // Self-match filter: this bench's own query table lives in the indexed source
            // tree, so every query string is also a literal in bench.rs. A file that
            // contains the query verbatim is a duplicate of the harness, not a retrieval
            // hit; without this, all 30 Chinese queries "found" the bench file first.
            let mut kept = Vec::with_capacity(hits.len());
            for h in hits {
                if !cache.contains(root, &h.rel_path, query)? {
                    kept.push(h);
                }
            }
            let hits = kept;
            latencies.push(t0.elapsed().as_secs_f64() * 1000.0);
            scored += 1;
            per_lang[lang_idx] += 1;

            let rank = hits
                .iter()
                .position(|h| h.rel_path == expected)
                .map(|i| i + 1);
            match rank {
                Some(r) => {
                    if r <= 5 {
                        hit5 += 1;
                        per_lang_hit[lang_idx] += 1;
                    } else if misses.len() < 8 {
                        misses.push(format!(
                            "[{}] {} -> expected {} (rank={}, top1: {})",
                            if lang_idx == 0 { "EN" } else { "ZH" },
                            truncate(query, 56),
                            expected,
                            r,
                            hits.first()
                                .map(|h| h.rel_path.as_str())
                                .unwrap_or("<none>")
                        ));
                    }
                    rr_sum += 1.0 / r as f64;
                    ndcg_sum += dcg_at(&hits, &expected, 10);
                }
                None => {
                    if misses.len() < 8 {
                        misses.push(format!(
                            "[{}] {} -> expected {} (rank=none, top1: {})",
                            if lang_idx == 0 { "EN" } else { "ZH" },
                            truncate(query, 56),
                            expected,
                            hits.first()
                                .map(|h| h.rel_path.as_str())
                                .unwrap_or("<none>")
                        ));
                    }
                }
            }
        }
    }

    if embed_failures > 0 {
        anyhow::bail!(
            "recall bench is not a clean hybrid run: {embed_failures} query embedding(s) failed \
             and silently fell back to lexical. First error: {}",
            first_embed_error.unwrap_or_else(|| "unknown".into())
        );
    }
    if scored == 0 {
        anyhow::bail!("no recall query could be scored against this index");
    }
    latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p95 = latencies[((latencies.len() as f64 * 0.95) as usize).min(latencies.len() - 1)];

    println!(
        "Recall bench: {} queries scored, {} skipped (missing-symbol {}, anti-water {}; mode={}, rerank={}, decompose={})",
        scored,
        skipped_missing_symbol + skipped_anti_water,
        skipped_missing_symbol,
        skipped_anti_water,
        if semantic_active {
            "hybrid"
        } else {
            "lexical-only"
        },
        opts.rerank,
        opts.decompose
    );
    println!("  Hit@5    {:.3}", hit5 as f64 / scored as f64);
    println!("  MRR      {:.3}", rr_sum / scored as f64);
    println!("  nDCG@10  {:.3}", ndcg_sum / scored as f64);
    println!("  P95      {:.2} ms", p95);
    println!(
        "  EN hit@5 {:.3} ({}/{}), ZH hit@5 {:.3} ({}/{})",
        ratio(per_lang_hit[0], per_lang[0]),
        per_lang_hit[0],
        per_lang[0],
        ratio(per_lang_hit[1], per_lang[1]),
        per_lang_hit[1],
        per_lang[1]
    );
    if !misses.is_empty() {
        println!("  sample misses:");
        for m in &misses {
            println!("    {}", m);
        }
    }

    let hit5_rate = hit5 as f64 / scored as f64;
    let en_rate = ratio(per_lang_hit[0], per_lang[0]);
    let zh_rate = ratio(per_lang_hit[1], per_lang[1]);
    let cached_embeddings = store.cached_embedding_count()?;

    // The gate must describe what actually ran, not what the index happens to hold.
    // A broken embedder or a missing vector snapshot leaves cached rows in SQLite but
    // disables the semantic channel; grading those lexical numbers with the hybrid
    // threshold would turn a configuration failure into a false "gate passed".
    if !semantic_active {
        // Without vectors the only cross-lingual bridge is the glossary, which translates
        // the query's terms into English identifiers. That is a keyword mapping, not a
        // language model: it gets a Chinese question into the right neighbourhood, and it
        // cannot tell "how do I resolve an edge" from "which file mentions resolution".
        //
        // The remaining Chinese misses are almost all the same shape -- the Chinese PRD
        // document is a stronger bigram match for any question about this system than the
        // implementation it describes. The gate asserts what the offline lexical path can
        // actually do and states the limitation instead of hiding it.
        let why = if cached_embeddings == 0 {
            "0 cached embeddings".to_string()
        } else {
            format!(
                "{cached_embeddings} cached embeddings but the semantic channel did not run; \
                 check the embedding provider and vector snapshot"
            )
        };
        println!(
            "  note: {why} -- semantic channel inactive. Chinese queries rely on the term \
             glossary (ZH Hit@5 {:.3}); run `local-ace index` with a provider to evaluate \
             true cross-lingual retrieval.",
            zh_rate
        );
        if en_rate < 0.6 {
            anyhow::bail!(
                "recall bench below gate: EN Hit@5 = {:.3} < 0.600 (lexical path)",
                en_rate
            );
        }
        println!("Recall bench: above gate (EN Hit@5 >= 0.600, lexical path).");
    } else if hit5_rate < 0.5 {
        anyhow::bail!("recall bench below gate: Hit@5 = {:.3} < 0.500", hit5_rate);
    } else {
        println!("Recall bench: above gate (Hit@5 >= 0.500).");
    }
    Ok(())
}

fn ratio(n: usize, d: usize) -> f64 {
    if d == 0 {
        0.0
    } else {
        n as f64 / d as f64
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "..."
    }
}

/// Binary-relevance file-level DCG@k. A single relevant file makes the ideal DCG 1.0, so
/// only the first occurrence of `expected` in the top-k hits is scored (preventing
/// multiple chunks from the same file from pushing nDCG@k above 1.0).
fn dcg_at(hits: &[SearchHit], expected: &str, k: usize) -> f64 {
    for (i, h) in hits.iter().take(k).enumerate() {
        if h.rel_path == expected {
            return 1.0 / (1.0 + (i as f64 + 1.0).log2());
        }
    }
    0.0
}

fn symbol_file(store: &SqliteStore, symbol: &str) -> Result<Option<String>> {
    Ok(store.find_symbol_file(symbol)?)
}

/// Memoises file text so the verbatim-match checks do not re-read the corpus per query.
#[derive(Default)]
struct ContentCache {
    files: HashMap<String, String>,
}

impl ContentCache {
    /// An unreadable file must fail the bench, not count as "the query is not verbatim in it":
    /// the anti-water filter is what makes each query test ranking rather than `rg -l`, and
    /// a missing file silently admits a water question into the score.
    fn contains(&mut self, root: &Path, rel: &str, needle: &str) -> Result<bool> {
        let text = match self.files.entry(rel.to_string()) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let path = root.join(rel);
                let text = std::fs::read_to_string(&path).map_err(|err| {
                    anyhow::anyhow!("anti-water check cannot read {}: {err}", path.display())
                })?;
                e.insert(text)
            }
        };
        Ok(text.to_lowercase().contains(&needle.to_lowercase()))
    }
}

/// Microbenchmark for the three hot-path changes: batched row fetch, the lexical fast path,
/// and the query-vector LRU.
///
/// It runs against an existing index (it never builds one) and uses a synthetic vector store,
/// so it measures the code paths rather than the embedding model. That is deliberate: what
/// the changes remove is *round trips and model calls*, and those cost the same whether the
/// vectors came from a local model or an HTTP provider.
pub fn run_hot_bench(root: &Path, rounds: usize) -> Result<()> {
    use ace_core::config::{load_config, resolve_index_paths};
    use ace_engine::storage::simd::MemoryVectorStore;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let root = root.canonicalize()?;
    let cfg = load_config(&root);
    let (db_path, _) = resolve_index_paths(&root, &cfg);
    if !db_path.exists() {
        anyhow::bail!(
            "no index at {}; run `local-ace index --root {}` first",
            db_path.display(),
            root.display()
        );
    }
    let store = SqliteStore::open_readonly(&db_path)?;
    let rounds = rounds.max(1);
    let total_chunks = store.chunk_count()?;
    println!(
        "index: {} ({} chunks, {} rounds)",
        db_path.display(),
        total_chunks,
        rounds
    );

    // ---- 1. Row fetch: one statement per id vs one per batch -------------------------
    let ids: Vec<i64> = store.list_chunk_ids(40)?;
    anyhow::ensure!(!ids.is_empty(), "index has no chunks to fetch");

    // Warm the page cache so the first iteration does not pay for reading the database.
    for _ in 0..5 {
        for id in &ids {
            let _ = store.get_chunk_by_id(*id)?;
        }
        let _ = store.get_chunks_by_ids(&ids)?;
    }

    let t = Instant::now();
    for _ in 0..rounds {
        for id in &ids {
            let _ = store.get_chunk_by_id(*id)?;
        }
    }
    let per_id = t.elapsed().as_secs_f64() * 1e6 / (rounds * ids.len()) as f64;

    let t = Instant::now();
    for _ in 0..rounds {
        let _ = store.get_chunks_by_ids(&ids)?;
    }
    let batched = t.elapsed().as_secs_f64() * 1e6 / (rounds * ids.len()) as f64;

    // The batch path must return exactly the same rows, not just a faster subset.
    let mut single = std::collections::HashMap::new();
    for id in &ids {
        if let Some(c) = store.get_chunk_by_id(*id)? {
            single.insert(*id, c.content);
        }
    }
    let group = store.get_chunks_by_ids(&ids)?;
    anyhow::ensure!(
        single.len() == group.len()
            && single
                .iter()
                .all(|(id, c)| group.get(id).map(|g| &g.content) == Some(c)),
        "batched fetch disagreed with per-id fetch"
    );

    println!(
        "row fetch ({} ids): per-id {:.1} us/id | batched {:.1} us/id | {:.1}x",
        ids.len(),
        per_id,
        batched,
        if batched > 0.0 { per_id / batched } else { 0.0 }
    );

    // ---- 2. Fast path: does an exact symbol query skip the embedding call? ------------
    let symbol_names: Vec<String> = store.list_distinct_chunk_symbol_names(2000)?;
    let looks_like_identifier = |s: &str| {
        s.chars().count() >= 3
            && s.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '.' | '#' | '$'))
    };
    let symbol_queries: Vec<String> = symbol_names
        .into_iter()
        .filter(|s| looks_like_identifier(s))
        .take(24)
        .collect();
    anyhow::ensure!(
        !symbol_queries.is_empty(),
        "index has no symbol names to query"
    );

    // A synthetic Tier-A index keeps `can_embed` true so the semantic channel is reachable;
    // the embedder below is a stub, so any call it receives is a call the fast path failed
    // to avoid.
    let mut mem = MemoryVectorStore::new(8);
    for (i, id) in ids.iter().enumerate() {
        let mut v = [0.0f32; 8];
        v[i % 8] = 1.0;
        mem.upsert_f32(*id, &v);
    }
    let vi = VectorIndex::TierA(mem);
    let stub = |_: &str| {
        let mut v = vec![0.0f32; 8];
        v[0] = 1.0;
        Some(v)
    };

    let mut fast_taken = 0usize;
    let mut embed_calls = 0usize;
    for q in &symbol_queries {
        let calls = AtomicUsize::new(0);
        let hits = search_codebase_with_embedder(
            &store,
            Some(&vi),
            q,
            "hybrid",
            None,
            cfg.retrieval.rrf_k,
            cfg.retrieval.default_top_k,
            SearchOptions::default(),
            |text| {
                calls.fetch_add(1, Ordering::Relaxed);
                stub(text)
            },
        )?;
        embed_calls += calls.load(Ordering::Relaxed);
        if hits
            .first()
            .map(|h| h.sources.iter().any(|s| s == "fast"))
            .unwrap_or(false)
        {
            fast_taken += 1;
        }
    }

    // Control group: the same queries with the fast path disabled.
    let mut embed_calls_off = 0usize;
    for q in &symbol_queries {
        let calls = AtomicUsize::new(0);
        let _ = search_codebase_with_embedder(
            &store,
            Some(&vi),
            q,
            "hybrid",
            None,
            cfg.retrieval.rrf_k,
            cfg.retrieval.default_top_k,
            SearchOptions {
                fast_path: false,
                ..Default::default()
            },
            |text| {
                calls.fetch_add(1, Ordering::Relaxed);
                stub(text)
            },
        )?;
        embed_calls_off += calls.load(Ordering::Relaxed);
    }
    println!(
        "fast path: {}/{} symbol queries took it | embed calls {} (vs {} with fast_path=off)",
        fast_taken,
        symbol_queries.len(),
        embed_calls,
        embed_calls_off
    );

    // A multi-word question must never take the fast path; if it does, the heuristic is
    // matching prose and the next change should be reverted, not tuned.
    let prose = [
        "how are call edges resolved across files",
        "where is the index written to disk",
        "调用边怎么按置信度解析",
    ];
    let mut prose_fast = 0usize;
    for q in prose {
        let hits = search_codebase_with_embedder(
            &store,
            Some(&vi),
            q,
            "hybrid",
            None,
            cfg.retrieval.rrf_k,
            cfg.retrieval.default_top_k,
            SearchOptions::default(),
            stub,
        )?;
        if hits
            .first()
            .map(|h| h.sources.iter().any(|s| s == "fast"))
            .unwrap_or(false)
        {
            prose_fast += 1;
        }
    }
    println!(
        "fast path: {}/{} prose queries took it (must be 0)",
        prose_fast,
        prose.len()
    );

    // ---- 3. Query-vector LRU ---------------------------------------------------------
    println!(
        "query cache: {} entries configured",
        cfg.embedding.query_cache_entries
    );
    if cfg.embedding.provider == "disabled" {
        println!("query cache: cold/warm comparison skipped (embedding provider disabled)");
    } else {
        match EmbeddingClient::new(cfg.embedding.clone()) {
            Ok(client) => {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let q = &symbol_queries[0];
                let t = Instant::now();
                let cold = rt.block_on(client.embed_query_cached(q));
                let cold_ms = t.elapsed().as_secs_f64() * 1000.0;
                let t = Instant::now();
                let warm = client.cached_query(q);
                let warm_us = t.elapsed().as_secs_f64() * 1e6;
                println!(
                    "query cache: cold {:.1} ms -> warm {:.1} us (hit={}, cold_ok={})",
                    cold_ms,
                    warm_us,
                    warm.is_some(),
                    cold.is_ok()
                );
            }
            Err(e) => println!("query cache: client unavailable ({:#})", e),
        }
    }

    // ---- 4. Vector scan at PRD Tier-A scale -------------------------------------------
    // PRD §4.9 promises a 20 000 x 1024 f16 sweep under 6 ms. This builds that store
    // synthetically (the same LCG trick the simd tests use, no rand dependency) and
    // times the dispatched kernel end to end, so `bench hot` shows a regression next
    // to the number it would move. ~41 MB of f16 data, by design.
    let (scan_ms, scan_n, scan_dim) = {
        const N: usize = 20_000;
        const DIM: usize = 1024;
        let mut state = 0x853c_49e6_748f_ea9bu64;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 33) as f32 / u32::MAX as f32) * 2.0 - 1.0
        };
        let mut mem = MemoryVectorStore::new(DIM);
        let mut unit = vec![0.0f32; DIM];
        for i in 0..N {
            for v in unit.iter_mut() {
                *v = next();
            }
            mem.upsert_f32(i as i64, &unit);
        }
        let mut q = vec![0.0f32; DIM];
        for v in q.iter_mut() {
            *v = next();
        }
        let _ = mem.search_top_k(&q, 40); // warm caches, first call pages the store in
        let reps = rounds.max(3);
        let t = Instant::now();
        for _ in 0..reps {
            let _ = mem.search_top_k(&q, 40);
        }
        (t.elapsed().as_secs_f64() * 1000.0 / reps as f64, N, DIM)
    };
    println!(
        "vector scan: {scan_n} x {scan_dim} search_top_k(40): {scan_ms:.2} ms/query (PRD SLO < 6 ms)"
    );

    println!(
        "{}",
        serde_json::json!({
            "chunks": total_chunks,
            "row_fetch_us_per_id": { "per_id": per_id, "batched": batched },
            "fast_path": {
                "symbol_queries": symbol_queries.len(),
                "taken": fast_taken,
                "embed_calls": embed_calls,
                "embed_calls_without_fast_path": embed_calls_off,
                "prose_queries_taken": prose_fast
            },
            "query_cache_entries": cfg.embedding.query_cache_entries,
            "vector_scan_ms_per_query": scan_ms,
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_recall_set_is_bilingual_and_balanced() {
        assert_eq!(
            RECALL_QUERIES.len(),
            30,
            "30 targets x 2 languages = 60 queries"
        );
        for q in RECALL_QUERIES {
            assert!(!q.en.is_empty() && !q.zh.is_empty());
            // A query that names its own target symbol is a water question.
            assert!(
                !q.en.contains(q.symbol) && !q.zh.contains(q.symbol),
                "query leaks the symbol name: {}",
                q.symbol
            );
        }
    }

    #[test]
    fn test_scip_bench_scores_only_sources_the_index_compiled() {
        let predicted: BTreeSet<TruthEdge> = [
            ("guava/src/A.java".to_string(), 10, "callee".to_string()),
            (
                "android/guava/src/A.java".to_string(),
                10,
                "callee".to_string(),
            ),
        ]
        .into_iter()
        .collect();
        let scip_paths: BTreeSet<String> = ["guava/src/A.java".to_string()].into_iter().collect();
        let kept = restrict_predicted_to_scip_paths(predicted, &scip_paths);
        assert_eq!(kept.len(), 1);
        assert!(kept.iter().all(|e| e.0 == "guava/src/A.java"));
    }

    #[test]
    fn test_dcg_prefers_higher_rank() {
        let mk = |path: &str| SearchHit {
            chunk_id: 1,
            file_id: 1,
            symbol_id: None,
            rel_path: path.to_string(),
            symbol_name: String::new(),
            start_line: 1,
            end_line: 2,
            content: String::new(),
            score: 1.0,
            sources: Vec::new(),
        };
        let top = vec![mk("a.rs"), mk("b.rs")];
        let dup = vec![mk("a.rs"), mk("a.rs"), mk("a.rs"), mk("b.rs")];
        let low = vec![mk("b.rs"), mk("a.rs")];
        assert!((dcg_at(&top, "a.rs", 10) - 1.0).abs() < 1e-9);
        assert!(
            (dcg_at(&dup, "a.rs", 10) - 1.0).abs() < 1e-9,
            "duplicate chunks must not push nDCG above 1.0"
        );
        assert!(dcg_at(&top, "a.rs", 10) > dcg_at(&low, "a.rs", 10));
        assert_eq!(dcg_at(&top, "missing.rs", 10), 0.0);
    }

    #[test]
    fn test_an_unreadable_anti_water_file_fails_the_bench_instead_of_scoring_the_query() {
        let dir = std::env::temp_dir().join(format!(
            "ace_bench_water_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cache = ContentCache::default();
        let err = cache
            .contains(&dir, "not_there.rs", "anything")
            .expect_err("a missing source file must not look like a non-water query");
        assert!(err.to_string().contains("not_there.rs"), "{err:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
