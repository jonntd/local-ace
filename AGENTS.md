# AGENTS.md

Orientation for coding agents working in this repository. Read it before editing: most of it is
constraint, not description — each rule below exists because breaking it produced a real bug or a
wrong measurement.

## What this is

`local-ace` is a local code-context engine. It indexes a repository into SQLite and serves five MCP
tools that an AI coding assistant calls instead of grepping the tree. One Rust binary, no daemon, no
telemetry, no network access unless an embedding provider is explicitly configured.

Rust 2021, 3 crates, ~12k lines of production code, 189 tests, 6 test targets.

## Layout

| path | contents |
|---|---|
| `crates/ace-core/` | Config (layered load, env overrides), error types, shared structs, path safety, secret sanitising. Reads config files; does no other I/O. |
| `crates/ace-engine/parse/` | tree-sitter front ends, chunker, tokenizer, the 6-level edge resolver (`resolver.rs`, the densest file here), Chinese→code glossary. |
| `crates/ace-engine/storage/` | `sqlite.rs` (schema, FTS5, all queries), `ann_tier_b.rs` (on-disk vector index above 20k chunks), `simd.rs`. |
| `crates/ace-engine/retrieval/` | `pipeline.rs` (channel fusion, weights, rerank, fast path), `packer.rs` (token-budgeted peek/full rendering). |
| `crates/ace-engine/sync/` | `reconcile.rs` (the whole indexing pass), `watcher.rs` (debounced fs events). |
| `crates/ace-engine/{embed,git,graph}/` | Embedding clients (local + OpenAI-compatible), git history/co-change scan, PageRank, SCIP import. |
| `crates/ace-cli/src/` | `main.rs` (subcommands), `mcp_server.rs` (stdio JSON-RPC, largest CLI file), `setup.rs` (client wiring + `doctor`), `hook.rs` (pre-grep hook), `bench.rs`. |
| `crates/ace-cli/tests/*_surface.rs` | Integration tests that drive the built binary the way a user does. |
| `docs/` | Chinese setup guides for the local ONNX/CUDA backends. Not build inputs. |

## Commands

```bash
cargo build                                # dev
cargo build --release                      # default = pure-Rust RTen embedding, self-contained
cargo test --workspace                     # 189 tests; ~3 s once warm
cargo clippy --workspace --all-targets     # must stay warning-free; this is the bar, not a goal
```

```bash
cargo run -- index --root .            # reconcile; --force drops the DB and rebuilds
cargo run -- serve                     # MCP over stdio (this is how clients launch it)
cargo run -- doctor                    # integrity, writability, hook, embedding latency
cargo run -- setup --client all --semantic on
cargo run -- bench recall --root .     # Hit@5 / MRR / nDCG@10 over 30 targets × EN+ZH
cargo run -- bench hot --root .        # row-fetch, fast-path, LRU microbench
cargo run -- import-scip <dump.scip> --root .
```

Embedding backends are feature-gated and mutually exclusive by priority
`local-candle` > `local-onnx` > `local-rten` (the default): `local-onnx` needs an onnxruntime
shared library via `ORT_DYLIB_PATH`, `local-onnx-cuda` / `local-onnx-coreml` add an accelerator.
`--no-default-features` strips local inference entirely. See `docs/local-onnx-guide.md`.

## How a query flows

```
index:  walk (ignore crate) → tree-sitter parse → chunk (char-budgeted, symbol-aligned)
        → resolve call edges (L0 SCIP 1.00 → L1 import 0.95 → L2 same-file 0.90
          → L3 receiver/type 0.85 → L4 global-unique 0.75 → L5 disambiguated 0.40)
        → SQLite (chunks, chunks_fts, edges, embedding_cache) → outbox → embeddings

serve:  MCP tool call → WorkspaceSession (one per workspace)
        → sync_if_revision_changed (watcher bumped the revision?)
        → search: FTS5 + symbol graph (+ vector index if a provider is configured)
        → RRF fusion with shape-based weights, semantic share capped
        → packer renders peek (≤600 tok) or full (≤4000 tok)
```

A background watcher thread reconciles on file change and bumps a revision counter. Every
revision-keyed cache (search replies, related-files graph, vector index) hangs off that counter.

## Invariants

1. **Every index mutation bumps the revision.** Any code path that changes the DB must call
   `dirty.bump_revision()` — including `sync_now`, which historically cleared caches without
   bumping and therefore kept serving stale results after an explicit sync.
   Pinned by `test_cached_reply_is_dropped_when_the_file_changes` and
   `test_sync_now_advances_synced_revision_without_triggering_redundant_refresh`.
2. **Cache keys use the caller's raw `mode`, never the normalised one.** An unknown mode falls back
   to hybrid and prefixes the reply with `@note: unknown mode …`; keying on the normalised value
   files that note under `hybrid` and replays it to legitimate hybrid queries.
   Pinned by `test_unknown_search_mode_is_reported_and_falls_back`.
3. **Never cache a reply while the index is dirty.** The stale banner is time-dependent and cannot
   be replayed; a cached banner is a lie that outlives its truth.
4. **A config file that exists but does not parse is reported and left byte-identical.** Do not
   `unwrap_or_default()` a broken document and write it back — that silently erases every setting
   the user had. Pinned by `test_unparseable_config_is_refused_not_overwritten`.
5. **Embedding input is produced by `format_chunk_for_embedding` on both paths** — cold indexing
   and incremental outbox draining. If the two disagree, vectors from the two paths live in
   different spaces and similarity becomes noise. Pinned by
   `test_unembedded_and_outbox_emit_identical_embedding_text`.
6. **DDL changes require bumping `CURRENT_SCHEMA_VERSION`.** A mismatch is a hard error telling the
   user to run `index --force`; silently reading an old layout corrupts answers instead of failing.
7. **Diagnostics must not create state.** `doctor` opens the DB read-only and probes the nearest
   existing directory rather than `create_dir_all` — it must not leave an empty `.local-ace/` in a
   repository it was only asked to inspect.
8. **Caching and fast paths must be score-neutral.** A speed change that moves Hit@5 is a retrieval
   change wearing a performance costume; re-run `bench recall` and expect bit-identical metrics.
9. **Workspace roots are validated.** `/`, `/usr`, `~`, `~/Desktop`, `~/Downloads` are refused, and
   an unmarked directory needs `--allow-unmarked-root`. Keep it that way: this binary writes a
   database next to whatever it is pointed at.

## Measuring before you change retrieval

- **Corpus choice dominates the result.** A corpus of duplicated copies (e.g. the same tree ×40)
  inflates every term's document frequency and overstates FTS cost by ~3×. Use many *distinct*
  files. Numbers from a synthetic duplicate corpus are not evidence.
- **Separate cold from warm.** The search cache is on by default (32 entries); set
  `LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0` to measure a genuinely cold query. Quoting a warm
  number as the query cost is the easiest way to claim a 100× win that does not exist.
- **Know where FTS time goes** (measured, diverse 26k-chunk corpus): bm25 scoring ~73% of the
  query, JOINs and wide-column reads ~35% each. `LIMIT 200` without `ORDER BY rank` costs 0.10 ms —
  scoring every matching row is the expense, not matching them. Fetch `id`/`rank` first and batch
  the wide columns back by id.
- **Do not resurrect "AND first, fall back to OR".** It was measured: 7-term AND returns 0–40 rows
  and still falls back, costing +0.3 ms for no recall.
- **A weight sweep across two models is two experiments.** The same semantic weight that rescues a
  0.6B model destroys a 384-dim one; conclude about the configuration, not about "semantics".

## Tests

- Name tests as sentences stating the rule: `test_a_single_cjk_character_is_not_a_query`,
  `test_broken_repo_config_does_not_discard_global_layer`. The name is the assertion's reason.
- Comment the bug a test pins, not what the code does.
- Unit tests live in a `#[cfg(test)] mod tests` at the bottom of the file under test. Anything that
  needs the real binary, a real MCP handshake, or the real filesystem goes in
  `crates/ace-cli/tests/*_surface.rs`.
- Environment variables are process-global: tests that set them hold the `ENV_LOCK` mutex (see
  `config.rs`) and restore the previous value.
- Use `std::env::temp_dir()` with the pid in the name, and `remove_dir_all` at the end.

## Style

- **Comments explain why.** The house style is a comment above any non-obvious decision recording
  the bug it fixes or the measurement that justified the number. Do not replace those with
  restatements of the code.
- **Error strings name the next command.** `"…run \`local-ace index --force\` to rebuild."` A user
  reading an error should not have to search the source to act on it.
- MCP replies are plain text with two conventions: `[ERR_SOMETHING]` as the first token on failure,
  and `@key: value` metadata lines (`@mode`, `@target`, `@callers`, `@note`) that a caller can parse.
- Production paths return `AceResult` / `anyhow::Result`. `unwrap()` belongs in tests.
- Prefer editing an existing function to adding a parallel one; the pipeline and the MCP dispatcher
  are both already large.

## MCP surface

| tool | purpose | required args |
|---|---|---|
| `ace_codebase_search` | natural language / identifier / regex search; `detail=peek` default | `query` |
| `ace_symbol_outline` | signatures for a path, or exact bodies for `symbol_ids` | `path` or `symbol_ids` |
| `ace_find_references` | callers / callees with confidence + git decisions | `symbol` |
| `ace_related_files` | structurally coupled files via personalised PageRank + co-change | `paths` |
| `ace_workspace_status` | freshness, SCIP coverage, embedding mode, `sync_now` | — |

Schemas live in `static_tool_schemas()` in `mcp_server.rs`; `missing_required()` enforces them, and
both are tested. Add a tool by adding to both, plus a `mcp_surface.rs` test.

## Configuration

Layers, lowest to highest: built-in defaults → global config
(`~/Library/Application Support/local-ace/config.toml` on macOS) → `<repo>/local-ace.toml` →
`<repo>/.local-ace/config.toml` → `LOCAL_ACE_*` environment variables. Layers are deep-merged at the
TOML key level, so a repo file setting `[retrieval]` no longer erases a globally configured
`[embedding]`.

Every field has an env override named `LOCAL_ACE_<SECTION>_<FIELD>` (the short `LOCAL_ACE_<FIELD>`
form is also accepted). Empty means unset; an unparseable value warns and keeps the previous value.

Knobs worth knowing: `embedding.provider` (`disabled` by default), `retrieval.max_semantic_weight`
(0.2), `retrieval.search_cache_entries` (32, `0` disables), `embedding.query_cache_entries` (256),
`retrieval.enable_rerank` (true), `workspace.storage_location` (`local` | `cache`).

## Known gaps

- **Semantic search ships off.** `embedding.provider = "disabled"`, so the vector channel and its
  ~2.7k lines never run out of the box; `doctor` and `index` print a hint. Enabling it is measured
  at +0.086 Hit@5 on this corpus, but it downloads a model, which is why it is opt-in.
- **`bench recall`'s `--rerank` default is `false` while production defaults to `true`.** Quoted
  benchmark numbers are therefore not the shipped configuration. Unifying them is open work.
- **Mixed line endings.** Several files are committed with CRLF (`main.rs`, `reconcile.rs`,
  `packer.rs`, `chunker.rs`, `compression.rs`, and the TOMLs). A whole-file rewrite shows up as a
  447-line diff. Use `git diff --ignore-cr-at-eol` before concluding a diff is real, and do not
  "fix" endings in a change that is about something else.
- **`tools/ace_playground.py` is excluded via `.git/info/exclude`** and is not versioned; it will
  not survive a fresh clone.
- **Unresolved call edges are still rows in `edges`** with `dst_symbol_id IS NULL`; roughly 85% of
  rows on this repo. Deleting them was measured as a 7.4× win on the edge-count queries but needs
  `doctor`'s `edges_bare_resolvable` to become a reconcile-time counter first.
