# Local-ACE 下一轮迭代 TODO（代码对齐版）

> **更新日期**：2026-12-13（基于 `9f1b1b8` 及其上 13 个未提交改动重新核对）
> **执行记录（2026-12-13）**：N2–N10 已全部本地验证通过——`cargo build`、`clippy -D warnings` 零警告、`cargo test --workspace` 331 全绿、`--no-default-features` 328 全绿、`bench incremental` 8 步 missing=0 ghost=0、固定语料 `bench recall` 新旧二进制对拍逐位一致（nDCG@10 0.609）。N1 的工作树拆分已完成（`2d42004`…`22a2c01`，含 EOL renormalize 与全仓 `cargo fmt --all` 独立提交）；**仅剩 remote 接入悬置：`git remote -v` 为空，需维护者提供远端 URL 后 `git remote add origin <url>` 并推送触发云端 CI**。
> **定位**：给另一个 IDE / AI 助手直接执行的精简派单清单。每一项都已核对最新源码，**不再包含上一轮已完成的项目**（已完成项见文末归档表）。
> **执行铁律**：
> 1. 每完成一项单独提交一个原子 commit，不要再把几十个文件打成一个大包。
> 2. 不改 5 个 MCP 工具名、参数契约与返回格式；不改 `bench` ground truth。
> 3. 每项改动必须通过四条门禁：`cargo build`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`bench incremental`（8 步 `missing=0 ghost=0`）。

---

## P0：先止血，再改功能（必须最先做）

### [~] N1. 清理 Git 工作树、隔离临时目录并接入远端备份（commit 拆分与 `.gitignore` 归档已完成；仅剩 remote 接入待维护者提供 URL）
- **现状**：
  - `9f1b1b8` 之后工作树又堆了 13 个未提交修改文件（+1,244 行，主要是 A10–A12 的 `chunker.rs`/`resolver.rs`/`conn_pool.rs`/`bench.rs` 与文档）以及未跟踪目录 `.workbuddy/`。
  - `git remote -v` 为空，无任何远端备份，`.github/workflows/ci.yml` 从未在云端执行过。
  - `docs/todo-next.md` 与 `docs/todo-p1-p2.md` 并行维护，容易造成重复派单。
- **改动要求**：
  1. 在 `.gitignore` 中加入 `.workbuddy/`（如已有则跳过）。
  2. 将当前 13 个未提交文件按主题拆分为 2–3 个清晰 commit（例如：① `parse/chunker.rs` + `ast.rs` + `resolver.rs` + `import_maps.rs` 的切块与解析改动；② `conn_pool.rs` + `sqlite.rs` + `main.rs` + `bench.rs` 的内存调优与 rerank 对齐；③ `docs/` + `AGENTS.md` 文档同步）。
  3. 确认是否已有远端仓库；如有则 `git remote add origin <url>` 并推送，触发一次云端 CI。
  4. 在 `docs/todo-p1-p2.md` 文首加一行说明：历史审计执行记录归档于此，**后续派单统一以 `docs/todo-next.md` 为准**。
- **验收标准**：`git status` 干净无未跟踪临时文件；每个 commit 职责单一。

### [x] N2. 修复写线程共享 `current_thread` Runtime 隐患 + 解除 `drain_outbox` 同步全量阻塞（原 T4，2026-12-13 已本地验证）
- **涉及文件**：
  - `crates/ace-cli/src/conn_pool.rs`
  - `crates/ace-cli/src/mcp_server.rs`
- **现状问题**：
  1. `mcp_server.rs` 创建的是 `tokio::runtime::Builder::new_current_thread()`，却通过 `Arc` 传进了 `local-ace-writer` 线程的 `WriteContext`。一旦主线程（`embed_query_cached`）与写线程（`drain_outbox`）并发调 `rt.block_on(...)`，就会发生争用甚至互相饿死。
  2. `WorkspaceSession::open()` 启动时同步调用 `drain_outbox(..., usize::MAX)`，且 `refresh_derived_state()` 通过 `self.writer.drain_outbox()` 同样是全量 `usize::MAX` + 主线程同步 `rx.recv()` 等待。开启远程 Embedding 且一次性改动大量文件时，既卡死 MCP stdio 响应，又锁死写线程导致 watcher 对账排队。
- **改动要求**：
  1. **隔离 Runtime**：在 `local-ace-writer` 线程内部自建独立的 Tokio runtime（或将全局 runtime 改为 `multi_thread` 2 worker），严禁跨线程共享 `current_thread` runtime。
  2. **有界/异步排空**：
     - 给 `drain_outbox` 引入单次预算上限（如启动同步最多排空 N 条或耗时预算 ≤ 1s，剩余交由后台批次排空；`refresh_derived_state` 不再无限阻塞 stdio）。
     - 保持 `ace_workspace_status` 能如实暴露 `outbox_pending` 积压数，且超过 `outbox_degrade_threshold`（5000）时仍正确触发 Tier A 降级。
- **验收标准**：
  - 新增单测：模拟慢速/阻塞的 embedder 与 500 条 outbox 记录，验证 `serve` 启动与工具调用不会无限期卡死，且后台能逐步排空。
  - 新增单测或并发测试：主线程查询嵌入与写线程排空并发运行无死锁/panic。

### [x] N3. 修复后台 Watcher 对账失败后永久不重试（原 T5，2026-12-13 已本地验证）
- **涉及文件**：`crates/ace-engine/src/sync/watcher.rs`
- **现状问题**：当 `runner.run()` 返回 `Err` 时，`committed = false`，`dirty` 标志不清除，但循环立刻回到无超时的 `worker.ready.wait(st)`。如果用户之后不再保存文件，这次失败的变更**永远不会自动重试**，索引静默陈旧。
- **改动要求**：
  1. 当 `runner.run()` 失败且 `dirty == true` 时，使用 `ready.wait_timeout(st, backoff)` 做指数退避重试（例如 `1s -> 2s -> 4s -> 8s -> 16s -> 30s` 上限），成功后将退避清零。
  2. 保持停机秒退语义：`stop` 置位时 `notify_all()` 立即打断退避等待，不拖延进程退出。
- **验收标准**：
  - 新增单测：构造前 2 次返回 `Err`、第 3 次返回 `Ok` 的 `ReconcileRunner`，验证无需再次触发文件事件即可自动重试成功；同时保留现有 `test_stop_does_not_wait_for_a_poll_interval` 守卫测试全绿。

---

## P1：CI 门禁与工程基线

### [x] N4. 统一行尾、补齐 `--no-default-features` 与 `cargo fmt --check` CI 门禁（原 T8；EOL renormalize、全仓 `cargo fmt --all` 独立提交与 CI 门禁均已完成并本地验证，fmt --check 零 diff）
- **涉及文件**：
  - `.gitattributes`（新建）
  - `.github/workflows/ci.yml`
- **现状问题**：仓库中仍有若干 CRLF 文件导致 `git diff` 噪声大；CI 仅测默认 feature `local-rten`，未验证纯词法模式（`--no-default-features`）能否编译通过；也未开启格式检查。
- **改动要求**：
  1. 新建 `.gitattributes`，约定 `* text=auto eol=lf`（并对 `.rs`/`.toml`/`.md`/`.yml` 强制 LF），一次性规范化行尾并单独提交。
  2. 在 `.github/workflows/ci.yml` 中增加：
     - `cargo check --workspace --no-default-features`（或 `cargo test --workspace --no-default-features`）
     - `cargo fmt --all -- --check`（先单独提交一次全仓 `cargo fmt --all`）
- **验收标准**：本地与 CI 均通过 `cargo fmt --all -- --check`、`cargo test --workspace`、`cargo test --workspace --no-default-features` 和 `cargo clippy --workspace --all-targets -- -D warnings`。

---

## P2：巨型文件拆分（纯重构，不改行为）

> 当前全仓已有 7 个超过 1,100 行的文件（最大 `sqlite.rs` 2,390 行），此前迭代甚至出现过脚本误删 `pipeline.rs` 尾部的情况。以下拆分为**纯结构重构**，要求零行为变更、每个拆分单独成 PR/commit。

### [x] N5. 拆分 `crates/ace-engine/src/storage/sqlite.rs`（原 2,532 行；已拆分为 `sqlite.rs` + `sqlite/{embeddings,graph,search,tests}.rs`，2026-12-13 已本地验证）
- **建议拆分**：转为 `crates/ace-engine/src/storage/sqlite/` 目录模块：
  - `mod.rs`：连接打开（读写/只读/缓存配置）、schema 初始化与版本门禁、meta_state
  - `index_write.rs`：文件/符号/块/边/outbox 的批量写入与删除
  - `search.rs`：`fts_search`、`regex_search`、`symbol_search`、`get_chunks_by_ids`
  - `graph.rs`：`neighbor_chunks`、`load_weighted_file_graph`、`find_callers`、Git 共变查询
  - `tests.rs`（或保留在各子模块内）
- **验收标准**：对外 `pub` API 签名零变更，313+ 单测全绿，单文件 ≤ 700 行。

### [x] N6. 拆分 `crates/ace-cli/src/mcp_server.rs`（原 2,080 行，原 T6；已拆分为 `mcp_server.rs` + `mcp_server/{session,handlers,helpers,tests}.rs`，2026-12-13 已本地验证）
- **建议拆分**：转为 `crates/ace-cli/src/mcp/` 目录模块：
  - `mod.rs` / `protocol.rs`：JSON-RPC stdio 帧读写、`server.log` + panic hook、`tools/list` schema
  - `session.rs`：`WorkspaceSession` 生命周期、`refresh_derived_state`、watcher/Tier B 轮询
  - `handlers.rs`：5 个 MCP 工具（`ace_search_codebase`、`ace_symbol_outline`、`ace_find_references`、`ace_related_files`、`ace_workspace_status`）的实现与直读逻辑
- **验收标准**：`tools/list` 输出与 5 个工具返回文本逐字节一致，单测与 stdio 冒烟全绿。

### [x] N7. 拆分 `resolver.rs`（原 2,249 行）与 `embed/local.rs`（原 1,814 行，原 T7；已拆分为目录子模块，2026-12-13 已本地验证，含 `--no-default-features`）
- **建议拆分**：
  - `parse/resolver/`：拆为导入解析（`imports.rs`）、六级符号/调用边解析（`calls.rs`）、单测（`tests.rs`）。
  - `embed/local/`：拆为模型下载与缓存校验（`model_loader.rs`）、分词与输入构批（`tokenizer.rs`）、rten 推理与池化（`inference.rs`）。
- **验收标准**：对外接口不变，`--no-default-features` 与默认 feature 均编译测试全绿。

---

## P3：规模边界收口与架构演进

### [x] N8. ≥20,000 块真实大仓 Tier B 端到端压测（原 T11；已在 `/tmp/realrepo` 24,811 块语料实测并写入 `docs/perf-analysis.md` §8）
- **现状**：V1（499 文件）/ V2（1,999 文件 / 11,989 块）已实测通过；本次在 `/tmp/realrepo`（1,556 文件 / 24,811 块 / 1024-dim f16）完成 Tier B 端到端压测。
- **改动要求**：
  1. 选一个真实开源中大型仓（如 ≥3,000 文件、≥20,000 块），完整实测：冷启动索引耗时、Tier A → Tier B 自动升档、`ann_tier_b.bin` 落盘体积、删文件后的降级后台重建首响应延迟、稳态 RSS（对照 350 MB SLO）与检索 P95（对照 6 ms / 150 ms SLO）。
  2. 将复现命令与实测数据写入 `docs/perf-analysis.md`（或新报告文档），不将测试仓提交进 Git。
- **验收标准**：产出可复现的 Tier B 实测基线；如某项超 SLO，在文档中明确瓶颈定位。
- **实测摘要**：冷启动索引 `4.14 s`（峰值 RSS `125.9 MiB`）；Tier A → Tier B 升档 `0.94 s`（`ann_tier_b.bin` `48.90 MiB`）；删文件后首响应 `20.29 ms`（降级 Tier A）、后台重建切回 Tier B `350.2 ms`；稳态 `serve` 峰值 RSS `214.1 MiB`（≤ 350 MB）；冷查询 lexical peek P95 `61.50 ms`（≤ 150 ms）；向量扫描 `2.85 ms/query`（< 6 ms）。详见 `docs/perf-analysis.md` §8。

### [x] N9. 10 MB 单文件解析内存边界决策（`docs/adr-0002-large-single-file-limit.md` 与 PRD §1.4 已同步完成）
- **现状**：A12 已实测 10 MB 单文件（调高 `max_file_bytes` 后）峰值 RSS 为 **601 MB**（PRD SLO 为 ≤150 MB），默认配置靠 `max_file_bytes = 1 MiB` 跳过兜底。
- **改动要求**：像 `ADR-0001` 一样二选一落盘 `docs/adr-0002-large-single-file-limit.md`：
  - **选项 A（推荐）**：明确产品边界为“常规源码文件（≤1 MiB）”，默认跳过生成/超大单文件，同步修正 PRD §1.4 中“10 MB 单文件 ≤150 MB”的表述；
  - **选项 B**：立项分段/流式 tree-sitter 解析改造，拆分独立技术方案。
- **验收标准**：ADR 落盘且 PRD 与实现边界一致，不再保留“纸面达标、实测 4 倍超标”的悬空承诺。

### [x] N10. （可选性能优化）`ReadPool` 真并发借出 + 消除启动双次 `reconcile`（代码与并发单测已完成，2026-12-13 已本地验证，`bench recall` 固定语料对拍逐位一致）
- **现状**：
  1. `ReadPool::get()` 返回 `&SqliteStore`（非 `Sync`），只能单线程轮转，A3-PR3 的“lex ∥ sym ∥ hop 多线程并发查库”仍被此阻塞。
  2. `WorkspaceSession::open()` 启动时先在主线程跑一次 `reconcile_workspace`，起 watcher 后又经 `writer.reconcile()` 补跑一次。
- **改动要求**：
  1. 将 `ReadPool` 改为可归还的并发连接池（如 `Mutex<Vec<SqliteStore>>` + RAII Guard），验证多线程同时查 FTS5 / symbol / hop 无锁竞争且不涨 RSS。
  2. 优化启动顺序（先注册 watcher 缓存事件，再执行唯一一次启动 `reconcile`），消除万级文件仓的重复 stat 遍历。
- **验收标准**：`bench recall` 与 `bench hot` P95 持平或更低，RSS 不超标。

---

## 附：上一轮已完成项归档（本轮勿重复开发）

| 原编号 | 内容 | 当前状态 |
|---|---|---|
| T2 / A11 | `bench recall` 默认 `rerank=true` 与生产统一 + 受控实测 | 已完成（Hit@5 `0.500 → 0.724`） |
| T9 / A6 | L1 配置映射（`tsconfig`/`Cargo.toml`/`go.mod`） | 已完成（`crates/ace-engine/src/parse/import_maps.rs`） |
| T10 / A3 | 独立 `sym` 召回通道 + 1-Hop 图扩展 + embed 并发重叠 | 已完成（`pipeline.rs` + `hop.rs`） |
| A9 / A10 | 单写者写线程 + 读池收编 watcher + 读池缓存 RSS 调优 | 已完成（`conn_pool.rs`，V1 稳态 RSS 27.2 MB） |
| A1 / A2 | 多类类型边提取 + 边权 PageRank + Git 共变归一化 | 已完成（`ast.rs` + `sqlite.rs`） |
| A4 / A5 | Tier B 崩溃后台重建 + `outbox > 5000` 降级 + ADR-0001 | 已完成（`ann_tier_b.rs` + `docs/adr-0001-*.md`） |
| A11 / A12 | cAST 递归符号森林切块 + 同作用域小节点合并 | 已完成（`parse/chunker.rs`） |
| B1–B7 | AVX2/NEON SIMD、O(1) seek 直读、provider 校验、Win 根黑名单、6 类 Git 决策、`server.log` + panic hook、PRD 布局同步 | 已全部完成（详见 `docs/todo-p1-p2.md`） |
