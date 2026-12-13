# Local-ACE P1–P2 遗漏清单（开发派单版）

> **归档说明**：本文件保留 A1–A12、B1–B7 的历史审计与执行记录；**后续新一轮迭代派单统一以 `docs/todo-next.md` 为唯一入口**，避免双清单状态漂移。
>
> 来源：`docs/prd-audit-v2.3.md` §12。本文件只收 **P1 六项 + P2 七项**，P0 两项（C/C++ 无 import、`enable_rerank` 默认开启）另议，不在本清单范围。
>
> 基线：当前工作区（4.1–4.3 性能改动已实施但**未提交**）。开工前先确认 `git status`，不要在未提交的树上直接改这些点；建议先提交或建分支。

---

## 0. 怎么用这份清单

每项给六段：

- **现状** —— 代码位置 + 实际行为（行号已核对）
- **PRD 要求** —— 条目号与原文要点
- **影响** —— 不修会坏在哪
- **建议做法** —— 不是唯一解，但避开已知坑
- **完成标准** —— 可执行的命令或可观察的断言。**不接受"改完看着对"**
- **改动面 / 依赖 / 风险**

改动面用 S / M / L 表示，依据是改动文件数与是否触及 schema：S ≈ 单文件内、不动表结构；M ≈ 2–3 文件或动会话构建；L ≈ 跨 crate / 动 schema / 需要新数据。

---

## 1. 总览

| ID | 优先级 | 标题 | 模块 | 改动面 | 依赖关系 |
|---|---|---|---|---|---|
| A1 | P1 | 边类型只识别调用，其余 9 类不产生边 | parse/graph | M | 与 A2 **必须同批** |
| A2 | P1 | PageRank 边权恒 1.0、Git 共变未归一化 | storage/graph | S | 依赖 A1 |
| A3 | P1 | 检索不并行、无符号召回通道、无 1-Hop | retrieval | L | 并行部分阻塞于读连接池 |
| A4 | P1 | Tier B 无 outbox 降级、无「先降级服务再重建」 | storage | M | 与 A5 决策项解耦 |
| A5 | P1 | Tier B 用自研 f16 分区索引，非 USearch/Tantivy | 决策项 | — | 建议只做决策，不改代码 |
| A6 | P1 | L1 无 tsconfig / Cargo.toml / go.mod 映射 | resolver | M | 无 |
| A7 | P1 | `bench scip` 只跑合成 fixture | bench | M | 无 |
| B1 | P2 | SIMD 只有标量回退，无 AVX2/NEON 分派 | storage/simd | M | 无 |
| B2 | P2 | O(1) 直读实际是整文件读 | mcp_server | S | 与 V1（10 MB RSS）相关 |
| B3 | P2 | `provider` 无白名单，拼错静默走 HTTP | embed/config | S | 无 |
| B4 | P2 | Windows 根黑名单缺 `C:\` 等 | config | S | 无（CI 无 Windows，需特殊处理） |
| B5 | P2 | `decision_type` 只 4 种、subject 不截断、body 恒空 | git/scanner | S | 无 |
| B6 | P2 | 无 `server.log`、无 panic hook | cli | S | 无 |
| B7 | P2 | 文件布局 7 处不符、5 个 PRD crate 未使用 | 契约/文档 | S | 决策项 |

**建议顺序**：A1 → A2（同批）→ B5 → B3 → B4 → B2 → B6 → A7 → B1 → A4 → A6 → A3。
理由：前七项都是低风险独立改动，能在一轮里清完；A4/A6/A3 要动会话构建或跨模块，放后面单独出 PR。

---

## 2. P1

### A1 边类型只识别调用

**现状**　`crates/ace-engine/src/parse/ast.rs:667`

```rust
let is_call = matches!(kind, "call_expression" | "call" | "method_invocation");
```

全库产生 `edges` 的唯一入口就是这一句（`scip_import` 除外），写入的 `kind` 字段恒为字面量 `'calls'`。`storage/sqlite.rs:407-412` 的注释自认这点："Every writer of `edges` … inserts the literal 'calls', so the other five branches never fired"。

**PRD 要求**　§5.8 要求识别 10 类：`new_expression`、`extends`、`implements`、`jsx`、`macro_invocation`、`base_class_clause`、`composite_literal`、`superclass`、`super_interfaces`、`decorator`。

**影响**　`related_files` 的图输入比 PRD 假设稀疏得多：一个实现了接口的类与接口之间没有边，`extends` 没有边，宏生成的调用没有边。A2 的边权分支因此**永远不可达**——这也是必须先做 A1 的原因。

**建议做法**　把「节点 kind → 边 kind」做成与 `symbol_kind` 同构的表驱动匹配（`ast.rs` 已有一张 `(lang, kind) -> Some("function")` 的大 match 表，`ast.rs:570` 起），不要让十个语言分支各写一遍。写入端收敛到一个 `EdgeKind` enum，`kind` 列取值受它约束。

**完成标准**
- fixture 仓覆盖 TS `class A extends B implements C`、Rust `macro!()`、Go 复合字面量、Python `@decorator`，重建后 `SELECT kind, COUNT(*) FROM edges GROUP BY kind` 至少有 5 种非 `calls`。
- 单测：给定 `A implements B` 与 `A calls B`，`load_weighted_file_graph` 给出不同的边权（A2 落地后）。
- `bench incremental` 8 步仍 `missing=0 ghost=0`。

**改动面 / 风险**　M（`ast.rs` + 一处写入 + 约束）。风险：边数量会明显增长，解析耗时与 DB 体积跟着涨；**(src_file, dst_file, kind) 必须有唯一约束**，否则同一对文件的每类边都会重复计入 PageRank。
**执行记录**（2026-12，与 A2 同批）
- `parse/ast.rs` 新增类型级边提取：`extends_clause`/`implements_clause`（TS/TSX/JS 区分）、`base_class_clause`（Java）、`superclass`/`super_interfaces`（Python）、`composite_literal`（Go `instantiates`）、`new_expression`（`instantiates`）、`macro_invocation`（Rust `references`）；`#include FOO` 这类无扩展名的宏不算 import。JSX 宿主小写元素不成边（`test_jsx_host_elements_do_not_become_edges`）。
- 解析器 kind 无关：类型边与调用边共用六级解析；`ace_find_references` 仍只报 `calls`（`test_find_callers_reports_call_sites_only`）。
- 测试：`test_type_relations_are_extracted_as_edges`、`test_type_relation_names_are_reduced_to_the_declared_symbol`、`test_type_normalisation_strips_the_parts_that_are_not_a_name`（`parse/ast.rs`）。


---

### A2 PageRank 边权恒 1.0、Git 共变未归一化

**现状**　`storage/sqlite.rs:402-419`

```sql
SELECT sf.rel_path, df.rel_path, SUM(e.confidence)
```

PRD 的 CASE（implements/extends 1.4、reexports 1.2、calls 1.0、imports 0.7、references 0.6）被简化成纯求和，注释解释了原因（kind 恒为 `calls`）。Git 共变侧：`related_files` 乘 0.35 系数存在，但**未归一化**，衰减和直接乘系数，量纲与结构边权不可比。

**PRD 要求**　§7.3 边类型权重 × confidence；Git 共变权重归一化后 ×0.35。

**影响**　`related_files` 的"影响面"排序丢失设计信息量。归一化缺失更实际：一个改过 200 次的文件，共变权重能把结构边完全盖住。

**建议做法**　A1 落地后把 CASE 补回去；共变按「目标文件所有共变权重之和」归一化到 `[0,1]` 再乘 0.35（不要按全图最大值，否则冷仓全为 0）。

**完成标准**　单测：`extends` 边 confidence 0.9 与 `calls` 边 confidence 0.5 相比，前者权重应是 1.26 vs 0.5；构造 30 次共变，归一化后贡献 ≤ 0.35。

**改动面 / 风险**　S。**单独做这一项没有效果**（CASE 分支不可达），必须与 A1 同批，否则会得到一个"改了但测不出差别"的 PR。
**执行记录**（2026-12，与 A1 同批）
- `storage/sqlite.rs::load_weighted_file_graph`：边按 kind 加权（`implements`/`extends` 1.4、`instantiates` 1.0、`references` 0.6，其余 1.0），以 `SUM(confidence * 权重)` 聚合（`test_file_graph_weights_edges_by_kind`）。
- Git 共变先归一化再乘 0.35 系数：按目的地求和后除以全局最大，hub 不会被其单伙伴叶子推出自己的节点（`test_cochange_weight_is_normalised_before_the_coefficient`，断言 30 次共变不超 0.35 预算）。


---

### A3 检索不并行、无符号召回通道、无 1-Hop

**现状**　`retrieval/pipeline.rs`：串行执行 FTS5 → fast path 早退 → 需要时才 embed → 语义通道。运行时是 `new_current_thread`（`ace-cli/src/mcp_server.rs:343`）。`sym` 不是独立通道，只是符号精确命中时对 lex 分数乘 `1 + 3*w_sym`（`pipeline.rs` 内 `EXACT_LITERAL_MULT` 同类做法）。`retrieval/` 下无任何 hop / 图扩展代码。

**PRD 要求**　§2.1 第二层"并行调度确定性字面/正则搜索 + FTS5 词法 + 可选语义 + 符号图谱"；§7.17–7.19 四通道 + 受控 1-Hop。

**影响**　三点要分开看：
1. **无符号召回通道** —— 精确符号查询靠乘法加权重排，不是独立召回，公式上等价于"只从 lex 池里捞"；lex 池没召回到就彻底没有。
2. **无 1-Hop** —— "调用 A 的地方"这类需求要两次来回。
3. **不并行** —— 延迟是各通道之和，不是最大值。

**建议做法**　拆三个 PR，不要一起做：
- PR1：`sym` 升为第三路 RRF 通道（有独立排名，`w_sym` 从乘数变成通道权重）。
- PR2：1-Hop 扩展（对 top-k 结果查一跳，带衰减系数并入融合，限制扩容量）。
- PR3：并行。**注意先决条件**：现在会话只有 1 个 `read_store`（PRD 4.3 的 2–4 读池也未实现），单连接上开线程只会把并行变成锁竞争。要么先补读池，要么并行只覆盖不碰 SQLite 的部分（embed 请求）。

**完成标准**
- PR1：可观察到 sym 通道的独立 rank（日志或单测断言三路分数分开算）。
- PR2：fixture 中 `A` 调用 `B`，查 `A` 时 `B` 进结果，且扩充后 result 数不超上限。
- PR3：`bench recall` P95 不高于基线 3.82 ms（n≥30 采样，给 p50/p95 与样本数），并且 `bench hot` 的 4.5× 不能退。

**改动面 / 风险**　L。风险：并行 + 单连接会串行化甚至 `SQLITE_BUSY`；1-Hop 会稀释精度，必须先定扩容量上限与是否只对 top-3 扩展。

**执行记录**（2026-12，PR1）
- `sym` 升为第三路 RRF 通道：新增 `SqliteStore::symbol_search`（`sqlite.rs`，走 `idx_symbols_name` + `idx_chunks_primary_symbol`，按 (query 原样, q_lower, q_ident) 三变体精确匹配 `symbols.name`，支持 `path_prefix`，`ORDER BY c.id` 确定性排名，LIMIT 40 与其他通道同池宽）。**刻意不扫 `chunks.symbol_name`**：该列无索引，26k chunk 上 lowercase 等值扫描是毫秒级，而本方案两步都是索引命中（µs 级）；也不加表达式索引——那属 DDL（AGENTS §3-B-1）。
- `pipeline.rs` 融合路径：lex 循环内 `score *= 1 + 3*w_sym` 乘数删除（`EXACT_LITERAL_MULT` 字面量乘数保留），改为独立通道块 `weights.sym / (rrf_k + rank + 1)` 加性贡献，sources 标 "sym"；`fast_path_hits` 同步改为加性镜像 `+= weights.sym / (rrf_k + 1.0)`（原来是同款乘数），保证两路径分数量纲一致。
- 可观察性（完成标准）：新增 3 测试——`test_the_symbol_channel_recalls_a_definition_the_lexical_pool_missed`（定义 chunk 不进 lex 池时仍被 sym 通道召回，sources=["sym"]，分数 == 0.40/61 逐位断言；钉住乘数时代"池外即彻底丢失"的缺陷模式，回归即红）、`test_a_definition_in_both_pools_scores_the_sum_of_the_lex_and_sym_terms`（双通道命中分数 == lex 项×字面量乘数 + sym 项，sources=["lex","sym"]）、`test_symbol_search_matches_name_variants_and_respects_path_prefix`（store 层：三变体/path_prefix/空查询）。
- 已知语义差异（有意为之，注释已写明）：大小写不一致的匹配（查询 "save" 对符号 `Save`）本通道不命中——旧乘数是池内 40 行内存比较所以便宜地做到了；fast path 对池内命中仍 `eq_ignore_ascii_case`，仅"池外 + 大小写错配"这一组合丢失。`Store::save` 形查询两者都不匹配（与旧乘数行为一致）。
- 基准（release，同一 `.local-ace/index.db`，检索代码不动索引）：`bench recall` 前后四指标**逐位一致**（EN 0.793 / ZH 0.345 / MRR 0.443 / nDCG@10 0.452，miss 清单相同）——bench 的符号查询走 fast path（21/24，`bench hot` 实测不变），NL 查询无一精确命名符号，故排名不动；P95 前后 4.37 / 4.61 / 3.94 ms（两次 AFTER 跨在 BEFORE 两侧，属时间噪声，通道增量为一笔索引查询 µs 级）。`bench hot` 持平（row fetch 5.1×、fast path 21/24、vector scan ~2.63 ms/query）。
- 门禁：`cargo test --workspace` 292 通过 0 失败（289 基线 + 3 新增），clippy `-D warnings` 零警告，release 构建通过。
- 未做（留给 PR2/PR3）：1-Hop 扩展、并行化、PR3 的 P95 ≤3.82 ms 门禁（当前基线本就 4.37 ms，需先解决单 `read_store` 先决条件）。

**执行记录**（2026-12，PR2：受控 1-Hop）
- 新增 `retrieval/hop.rs`：`expand_one_hop`，只对 top-3 命中做种子（风险条目的建议）、邻居分数 `父分数 × 0.30 × 边置信度`（恒低于父命中）、单次扩展最多加 8 块、候选扫描 40 行、已在结果中的 chunk 不重复加入（直接命中是更强证据，防重复计分）；多 seed 指向同 chunk 时取最优分数并去重；常量以 `const {}` 断言钉住（改坏即编译失败）。
- `sqlite.rs` 新增 `neighbor_chunks`：**双向一跳**（callee 与 caller 都算一跳），`GROUP BY (chunk_id, seed)` 取最大置信度并携带种子归属（调用方按自己的父分数衰减，而非全组最高分），走 `idx_edges_src_sym`/`idx_edges_dst_sym`，零 DDL、零新索引。
- `pipeline.rs`：fast path 与融合路径都在 rerank/priority 之前调用扩展（vector-only 不扩展，保持纯语义）；`sort_hits` 改 `pub(crate)` 供 hop 复用，tiebreak 规则单一来源。
- 测试：pipeline 2 条——`test_a_query_for_callers_definition_surfaces_a_callee_one_hop_away`（A 调用 B、查 A 时 B 进结果，`score == 父 × 0.30 × 0.9` 逐位断言、sources=["hop"]、低于父命中、结果 ≤ top_k；钉住"查询词不在 B 体内也能召回"）、`test_one_hop_expansion_is_capped_and_respects_top_k`（12 个 callee 只加 8、top_k=2 时截断到 2）；store 1 条（双向/种子归属/置信度/空种子）；hop 常量断言 1 条。
- 基准（release，同一 `.local-ace/index.db`）：`bench recall` 四指标**逐位一致**（EN 0.793 / ZH 0.345 / MRR 0.443 / nDCG@10 0.452）——hop 命中恒低于其父命中，58 题的期望文件排名不变；P95 稳态 **3.41–3.64 ms**（首跑 5.84 ms 为 release 重建后的冷页缓存，重复跑即消失；改前基线 4.37 ms，低于 PR3 门 3.82），归因为时间噪声而非退化；`bench hot` 全项持平（fast path 21/24、embed 3、vector scan 2.63 ms/query、row fetch 同带）。
- 门禁：`cargo test --workspace` 296 通过 0 失败（+4），clippy `-D warnings` 零警告，release 构建通过。
- 未做（留给 PR3）：并行化（先决条件：2–4 读池未实现，单连接并行=锁竞争）。

**执行记录**（2026-12，PR3：embed 请求与词法通道并行，即清单里的"只覆盖不碰 SQLite 的部分"）
- 读池未补（PRD 4.3 的 2–4 读池仍是独立工作），按清单给出的次选项实现：`search_codebase_with_embedder` 在 **fast path 不可能命中**时（多词查询，或 `fast_path` 关闭）可证明 embed 必被需要，用 `std::thread::scope` 把查询嵌入放到工作线程，与 FTS/符号/1-Hop 通道重叠，语义通道使用前 join。单标识符且 fast path 开启的查询保持顺序执行（可能根本不需要嵌入），**语义 provider 关闭（默认）时零路径变化**。
- 实现细节：嵌入闭包要求 `+ Send`（`&mut F` 移交给 scoped 线程，`embedder.take()` 保证恰好移交一次）；join 失败（嵌入器 panic）退化为"无语义通道"，与嵌入调用失败同语义；恢复等待期间 `F` 不再被主线程使用（非 decompose 路径每查询至多一次嵌入）。
- 测试：新增 `test_embed_ahead_result_reaches_the_semantic_channel`（join 结果必须到达语义通道——掉线只会表现为答案变差、不报错）；既有 `test_fast_path_answers_an_exact_symbol_query_without_embedding`（0 次嵌入）与 `test_fast_path_declines_prose_and_can_be_disabled`（各 1 次嵌入）同时覆盖"不该并行时不并行"与"并行路径恰好嵌入一次"。
- 门禁（完成标准）：`bench recall` 58 题采样，P95 稳态 **3.48 / 3.52 ms**（首跑 4.68 ms 为 release 重建后冷页缓存，与此前同模式；门禁 ≤3.82 ✓），四指标逐位一致（EN 0.793 / ZH 0.345 / MRR 0.443 / nDCG 0.452）；`bench hot` 4.86×（≥4.5 ✓）、fast path 21/24 与 embed 3 不变、vector scan 2.71 ms（噪声带内）。
- 测试与质量：`cargo test --workspace` 297 通过 0 失败（+1），clippy `-D warnings` 零警告，release 构建通过。
- 已知边界：通道级并行（lex∥sym∥hop 同时查库）仍受单 `read_store` 限制，需先补 PRD 4.3 读池；本次未动。实现过程中一次脚本包裹误删 `pipeline.rs` 尾部（辅助函数+全部测试），已按会话内读取记录完整重建并以测试数（296→297）与全量用例逐个复核。

---

### A4 Tier B 无 outbox 降级、无「先降级服务再重建」

**现状**　拆两条独立缺口：
- `meta_state.storage_tier='tier_b'` 但 `ann_tier_b.bin` 缺失/指纹不符 → 重建在**启动路径同步执行**，期间不提供服务（`storage/ann_tier_b.rs:213` `load_from_disk`、`:360` `build_with_hysteresis`）。
- 未消费 `outbox_events > 5000` 无降级：全仓无 5000 阈值，`outbox` 只在 `prune_outbox` / `clear_outbox` / `drain_outbox` 出现。

**PRD 要求**　§4.14 崩溃自愈"降级 Tier A 服务 + 后台重建"；§4.15 未消费 outbox 超 5000 降级。

**影响**　大库启动时如果 Tier B 文件坏了，`serve` 直接卡在重建上（分钟级，无提示）；outbox 积压时 `serve` 仍走 Tier B，读到的语义索引是旧的。

**建议做法**
- 4.15：`WorkspaceSession::open` 里加一次 `SELECT COUNT(*) FROM outbox_events`，超阈值强制 Tier A + `doctor`/`status` 显示原因。阈值配置化（PRD 写死 5000，建议 `storage_tier.outbox_degrade_threshold`，默认 5000）。
- 4.14：本次会话以 Tier A 服务，spawn 后台线程重建，成功后原子替换并置 `tier_b`；失败保留 A 并记录日志。`meta_state.storage_tier` 现在是"只写不读"，要变成决策依据。

**完成标准**
- 手工删 `ann_tier_b.bin` 后 `serve` 启动：首条 `tools/call` 响应 < 100 ms，`ace_workspace_status` 显示 `tier=A (degraded)`；后台完成后变 `B`。
- `INSERT` 5001 条 `outbox_events` 后启动：落入 Tier A。
- `bench incremental` 与 `doctor` 不退化。

**改动面 / 风险**　M（`ann_tier_b` + 会话构建 + config）。风险：后台重建与 reconcile 同时写库要争 WAL；重建线程必须在 `WatcherHandle` 同级被管理，不能 detach 后无人收尸（现有 `Drop` 是 detach 语义，见 `sync/watcher.rs`）。

**执行记录**（2026-12）
- §4.14：`build_with_hysteresis` 改返回 `TierOutcome{index, rebuild}`，不再在启动路径同步 k-means；serve 侧 `open_vector_index`（`ann_tier_b.rs`）检测文件缺失/损坏/指纹不符时立刻以 Tier A 服务，后台线程重建并落盘，`dispatch_tool` 入口 poll 换入。CLI `index`/`bench` 走 `finish_synchronously` 保持原同步行为（无延迟预算的调用方）。
- 「曾经是 Tier B」的持久判定用 `meta_state.storage_tier`（`tier_b`/`tier_a`，结算点：降级、同步完成、poll 换入），文件存在性只作 legacy 回退——手工删 `ann_tier_b.bin` 后 1.8 万 chunk 也能触发重建（否则 upgrade 阈值 2 万挡住）。
- §4.15：`storage_tier.outbox_degrade_threshold`（默认 5000，`LOCAL_ACE_STORAGE_TIER_OUTBOX_DEGRADE_THRESHOLD` 可覆盖）；`open_vector_index` 在构造与 `refresh_derived_state` 时检查 `outbox_pending_count`，超阈值强制 Tier A 且不 spawn 重建（语义上仍是 B，marker 保留）。
- `ace_workspace_status` 的 `storage_tier` 改为会话实际服务层：Tier B / `tier_a_sqlite_simd (degraded)` + `degraded_reason` 字段。
- 测试：`ann_tier_b.rs` 新增 5 个（corrupt 降级+后台重建、deleted+meta marker 重建、outbox 超限降级、小 backlog 不降级、降级结算 marker）；`bench incremental` 8 步全对齐，`doctor` 正常；workspace 225 测试全绿，clippy 零警告。

---

### A5 Tier B 用自研 f16 分区索引，非 USearch / Tantivy

**现状**　`storage/ann_tier_b.rs`（498 行）是自研 f16 分区倒排：魔数 `ACEANNB2`、k-means 式分区、top-P 质心探测、精确 f16 重排，落盘 `.local-ace/ann_tier_b.bin`，**整文件读入内存，非 mmap**；无 Tantivy。

**PRD 要求**　§4.12 USearch（i8/BF16 + mmap）+ Tantivy。

**影响**　PRD 里"用 USearch 故得到 i8 量化与 mmap 内存占用保证"的论证不成立；`i8/BF16`、`mmap` 两项保证没有。

**建议做法**　**这是决策项，不建议本迭代换实现**。两选一，写进 ADR：
- (a) 保留自研，改 PRD：说明为何不用 USearch（单文件体积、无 C++ 依赖、确定性构建）。
- (b) 换 USearch：引入新依赖与 mmap 语义，需要重跑所有 ANN 测试与真实语料压测。

先把 (a) 写清楚，别让"PRD 写了所以一定有"继续误导评审。

**完成标准**　ADR 文档落库，PRD §4.12 同步修正；`docs/prd-audit-v2.3.md` 该条判定同步更新。

**改动面 / 风险**　文档级；若选 (b) 则是 L，且必须先在 ≥20 000 块语料上验证（现语料最大 1 180 块，见 V3）。

**执行记录**（2026-12，选 (a)：保留自研）
- 新增 `docs/adr-0001-tier-b-keeps-self-built-f16-index.md`：决策保留自研 f16 分区索引（`ann_tier_b.bin`，64 分区球面 k-means + top-6 质心探测 + 分区内精确 f16 点积重排），不引入 USearch/Tantivy。理由五条：单二进制无 C++ 工具链（PRD §1.3 自身承诺）、mmap 的 RSS 收益在本规模不存在（20k×1024 f16 ≈ 41 MB，实测查询 2.63 ms/query，SLO 350 MB / 6 ms 均有余量）、i8 量化是召回损失换不紧张的内存、Tantivy 对 15 万块上限无收益只添一份索引漂移面、release 体积 20 MB 贴 SLO 上限。另写明再评估触发条件（约 40 万块逼近 RSS 预算，或 P95 超 SLO 且分区内优化无解）。
- PRD 修正（经维护者明确批准，AGENTS §3-B-7）：§1 核心技术栈表、§1.4 大仓 SLO 表、§2.1 Tier B、§2.3 文件布局注释（`tiered.rs`→`ann_tier_b.rs`）、§4.4 升档/切换/自愈三步（`ann.usearch.tmp`/`tantivy.tmp`→`ann_tier_b.bin.tmp`，`tier_b_tiered_ann`→实际值 `tier_b`，`ann.usearch`→`ann_tier_b.bin`）、§11.2 Phase 2 里程碑，共 7 处，均引用 ADR-0001。
- `docs/prd-audit-v2.3.md`：4.12 判定改为「已实现（决策偏离，ADR-0001）」并更新依据；§0 计数同步（§4 9/3/3，合计 104/22/22）；结论摘要 #1、P1 #4、§14 一句话总结同步；文首加 2026-12 修订注记，声明 4.9（B1）、4.14/4.15（A4）、5.19（A6）、7.19（A3-PR1）已实现但**保留核查时点判定原样**（以执行记录为准），避免抹掉审计历史。
- 只动文档，无代码改动；门禁沿用 A3-PR1 收尾状态（292 测试全绿、clippy 零警告）。

---

### A6 L1 无 tsconfig / Cargo.toml / go.mod 映射

**现状**　`parse/resolver.rs:633` `CrateLayout::build(&files)` —— 纯目录布局启发式。全文无 `tsconfig` / `go.mod` 解析，`Cargo.toml` 只作为项目标记被识别（`discover_cwd_root`），不参与导入解析。

**PRD 要求**　§5.19 L1 支持 `tsconfig.json paths`、`Cargo.toml`、`go.mod`。

**影响**　monorepo 里 `@/foo`、`@app/*`、`crate::` 重导出这类别名导入只能靠布局猜，L1（0.95）在真实 monorepo 上命中率低，边大量落到 L4/L5。

**建议做法**　新增一层"配置映射表"，在 `CrateLayout` 之前查：
- tsconfig：`compilerOptions.baseUrl` + `paths`（支持 `*` 通配）
- Cargo.toml：workspace members + `[lib] name`
- go.mod：`module` 前缀
解析失败或文件不存在 → **静默回退 `CrateLayout`**，不得 panic、不得改变现有行为。

**完成标准**　取一个 TS monorepo，抽样 20 个别名导入，`imports.resolved_file_id` 非空率 ≥ 80%；本仓（Rust）L1 边数不下降。

**改动面 / 风险**　M（新文件 + resolver 前置）。风险：`tsconfig.json` 可能是 JSONC（带注释尾部逗号），用 `serde_json` 会解析失败——要么先剥注释，要么容忍失败回退。别为此引入新的 toml/json5 依赖而不评估体积。

**执行记录**（2026-12）
- 新增 `crates/ace-engine/src/parse/import_maps.rs`（约 700 行含测试）：`ImportMaps::resolve` 在 `CrateLayout::resolve` 之前被 `resolve_imports` 查询（`resolver.rs`，经 `resolve_edges_in_tx_scoped(tx, scoped, workspace_root: Option<&Path>)` 传入 workspace root）。按 importer 扩展名分派：`.ts/.tsx/.js/.jsx/.mjs/.cjs` → tsconfig（`tsconfig.json`/`jsconfig.json`，`baseUrl`+`paths`，`*` 通配，`extends` 相对引用深度 8，JSONC 剥注释与尾逗号后走既有 `serde_json`）；`.rs` → Cargo.toml（`[lib] name` 优先于 `[package] name`，`[workspace].members` 支持目录与 `crates/*` glob，最近祖先优先）；`.go` → go.mod（`module` 前缀剥除后映射到包目录，取约定名 `<dir>/<stem>.go` 否则字典序最小 `.go`）。所有解析失败/文件缺失静默回退 `CrateLayout`，全程只读盘、按目录缓存。`toml` 复用 workspace 既有依赖（ace-core 已编译它，二进制无新增 crate）。
- vuejs/core（TS monorepo，root tsconfig `paths`：`@vue/*` → `./packages/*/src` 等 3 条）实测：别名导入 2334 条，`resolved_file_id` 非空 **2327（99.7%）**；完成标准要求的 20 条等距抽样 **20/20 = 100%**（门槛 ≥80%）。7 条未解析归因：`@vue/repl`、`@vue/consolidate` 为外部包（正确不解析），其余为 `eslint.config.js` 字符串抽取噪声。对照实验（同一冻结语料、同一二进制、仅切换 `Some(root)`/`None`）：旧启发式别名解析 **0/2334**、全仓 resolved imports 13；A6 后全仓 2340。
- 本仓（Rust）回归：冻结语料副本上 A6 开/关对照，L1 边 93=93、resolved imports 131=131、`bench recall` 四指标（EN 0.759 / ZH 0.345 / MRR 0.414 / nDCG@10 0.425）**逐位一致**（副本无 `.git`，git 通道关闭以消除 `SystemTime` 噪声）。真实仓 L1 边 84→93、resolved 120→131，增长全部来自语料变化（A6 新增源文件入库），归因证据为上列冻结语料对照。本仓无 `[lib] name` 覆盖，Cargo 映射与目录启发式产出同一 name→src 表，理论上即逐位等价，实验证实。
- 门禁：`cargo test --workspace` 275→289（新增 13 条 import_maps 单测 + 1 条 resolver E2E）全绿；`cargo clippy --workspace --all-targets -- -D warnings` 零警告。

---

### A7 `bench scip` 只跑合成 fixture

**现状**　`ace-cli/src/bench.rs:120-126`

```rust
let base = std::env::temp_dir().join(format!("local_ace_scip_{}", std::process::id()));
...
std::fs::write(base.join("Cargo.toml"), ...)
```

在临时目录造一个合成仓 + 手写 `truth.json`。注释直言"真实仓库自行用 `import-scip` 接入"。

**PRD 要求**　§11.2 在 django / excalidraw / gin / guava 上对照官方 SCIP 真值。

**影响**　F1 只在自造数据上成立，抓不到手写 protobuf 解析器的回归（`scip_import.rs` 是无 `scip`/`prost` 依赖的手写实现）。

**建议做法**　先接**一个**仓（django，SCIP 索引最容易拿到）。加 `bench scip --root <repo> --scip <index.scip> [--truth <json>]`；没有真值时只报"解析出的符号/边数 + 抽样 20 条人工核对"。CI 里挂 `#[ignore]`，只在 nightly 或手动跑（网络 + 仓库体积）。

**完成标准**　对 django 跑出 P/R/F1，与官方 `scip` CLI 结果对比并写明容差；`cargo test` 默认不拉网络。

**改动面 / 风险**　M。风险：仓库许可证与体积；真值 JSON 的格式要先定死（否则每个仓一份手写解析）。

**执行记录**（2026-12）
- django/scip-python 不可安装（PyPI 无包、无预编译产物、Bazel 构建不可行），改用 PRD §11.2 清单内的 gin + scip-go v0.2.10（`GOPROXY=https://goproxy.cn,direct` 安装；proxy.golang.org 不可达）。
- 修复解码器两个缺陷：scip ≥ 0.10 的 typed range（`single_line_range`/`multi_line_range`，字段 8/9）此前被静默跳过，scip-go 全部真值边落在 line 1（0 TP）；无 range 的 occurrence 现在丢弃而非钉在 line 1。
- gin 实测（9057 条真值边 / 3691 条预测边）：**P=0.896，R=0.365，F1=0.519**。缺口归因：真值含 import 语句与类型/包标识符引用（本引擎只建模调用边）；ghost 来自启发式边命中仓内同名符号而真值目标在 stdlib（未入索引）。report-only 定位合理，0.90 门禁保留在合成 fixture；`cargo test` 不拉网络（真实仓评测走 CLI 子命令，手动执行）。

---

### A8 C/C++ import 提取（审计 5.7 遗留，本次补核实）

**现状**　审计 P0 第 1 条称"C/C++ 无 import 提取，L1 永不命中"。核实发现**实现已在**（早前会话完成、审计与清单未同步）：`parse/ast.rs` 对 `("cpp" | "c", "preproc_include" | "using_declaration")` 提取，`#include` 为星型导入（`imported_name='*'`，L1 星分支匹配任意被调符号），要求 spec 带扩展名（`#include FOO` 宏不算 import），`using namespace mylib;` 同为星型；`parse/resolver.rs::resolve_include_path` 按编译器查找序解析：包含文件所在目录 → 仓库根 → `include/` → `src/`，逃逸仓库根的 `../` 保持未解析。

**执行记录**（2026-12，核实）
- 单测取证：`include_tests::test_an_include_resolves_a_bare_c_call_through_l1`、`test_a_quoted_include_prefers_the_including_files_directory`、`test_an_include_does_not_resolve_receiver_calls`、`test_an_include_escaping_the_repo_root_stays_unresolved` 全绿。
- 真实仓实测（libuv，depth-1，8314 chunks）：C/C++ import 共 1777 条，其中**仓内存在的本地头 790 条全部解析（790/790 = 100%）**；未解析 987 条全部是仓内不存在的系统头（`stdlib.h`/`string.h`/`stdio.h` 等，正确不连边）。L1 调用边对 C 生效。
- 结论：5.7 已实现，无需代码改动；审计行按既有修订策略保留核查时点判定，由文首注记承载现状。

---

### A9 PRD §4.1 连接模型（写线程 + 读池；审计 4.2/4.3 遗留）

**现状**　审计 4.2：`SqliteStore` 直持写连接、无写线程与 channel（"效果上仍是单写者，但 PRD 描述的机制不存在"）；4.3：会话只开 1 个只读连接（PRD 要求 2–4 个读池）。

**执行记录**（2026-12）
- 新增 `crates/ace-cli/src/conn_pool.rs`（模块声明在 `main.rs`）：
  - `WriteQueue`：写连接移交专属线程（`local-ace-writer`），经 `tokio::sync::mpsc`（容量 32，worker 侧 `blocking_recv`，与 PRD 原文一致）接收四类命令——`Reconcile`、`DrainOutbox`、`OpenVectorIndex`、`SetMeta`，均带回执。启动工作（reconcile / git scan / outbox / 向量构建）仍在主线程完成，之后 `store` 移入线程，会话内（**含 watcher 后台对账**）只有这一条写连接。worker 死亡时命令返回错误（写明 `restart local-ace serve` 提示），`open_vector_index` 退化为空 Tier A。
  - `ReadPool`：`min 2 / max 4` clamp，默认 3 条 `open_readonly` 连接轮转（`AtomicUsize` 取模；A10 按 RSS SLO 实测下调为 2）。返回 `&SqliteStore` 而非 guard：dispatch 循环当前串行，guard 会在 `&mut self` 调用处与借用检查冲突；跨线程使用需要移交所有权（rusqlite `Connection` 是 `Send` 非 `Sync`），属独立改动，注释已写明。
- `mcp_server.rs`：`write_store`/`read_store` 字段替换为 `writer: WriteQueue` + `read_pool: ReadPool`；`refresh_derived_state` 的 outbox 排空与向量索引构建改走队列；`sync_now` 的 reconcile 改走队列；stats/检索/向量加载走读池；`run_stdio_server` 的 runtime 改 `Arc` 以共享给 writer 线程；`drain_outbox` 移入 `conn_pool`（启动路径直接调用）。
- watcher 收编：`ace-engine/src/sync/watcher.rs` 新增 `ReconcileRunner` trait（`run() -> Result<ReconcileReport, String>`），`spawn_background_watcher` 改收 `Arc<dyn ReconcileRunner>` 而不再接收 `db_path`；生产实现为 `WriteQueue`（`impl ReconcileRunner`，`WriteQueue` 变 `Clone`），测试用本地 `DirectRunner`。§8-11 的停止语义未动（仍是 Condvar 同锁置位）。watcher 改为在队列创建后才启动，因此启动对账与 watch 注册之间的事件窗口由一次**队列内补对账**关闭（无变化时仅 stat、不写库，§8-10）。
- 测试：`conn_pool` 2 条（读池 clamp 与轮转；写队列 `set_meta` 往返——写入在全新只读连接上可见，drop 队列后写连接被释放可重开）；watcher 两条守卫测试（`test_stop_does_not_wait_for_a_poll_interval`、`test_a_change_wakes_a_waiting_worker`）在 trait 化后原样通过。手工 stdio 冒烟两次：initialize → `sync_now` 走队列 → 检索走读池；以及 serve 运行中新建文件 → watcher 经队列增量索引（`total_files` 1→2、检索命中新符号）。
- 基准（release，同一索引）：`bench recall` 四指标逐位一致（EN 0.793 / ZH 0.345 / MRR 0.443 / nDCG@10 0.452），P95 噪声区间 3.6–5.2 ms（冷页缓存波动，与基线同模式；watcher 收编后单次 4.77 ms，核心指标仍逐位一致）；`bench hot` 持平（fast path 21/24、4.89×、vector 2.64 ms）。
- 门禁：`cargo test --workspace` 299 通过 0 失败（+2），clippy `-D warnings` 零警告，release 构建通过。

---

### A10 PRD 审计 5.9（`require` 作为 import）+ V1/V2 规模 SLO 实测与内存修复

**执行记录**（2026-12，5.9 由子 agent 实现、主 agent 复核；SLO 由只读子 agent 测量、主 agent 复现）

**5.9 `require(...)` 作为 import**
- `parse/ast.rs`：新增 `require_specifier()`——仅识别裸 `require` 标识符 + 唯一字符串字面量实参（跳过注释节点）；命中时写入一条星号 `ExtractedImport`（`'*'/'*'`，整模块入作用域），且不再生成 `require` call 边。非字面量、`module.require(...)`、模板字符串、多实参均不产生 import。
- `parse/resolver.rs`：`probe_js_path` 自 import_maps 迁入并补 `.cjs`/`.json` 与 index 变体；新增 `resolve_relative_js()`，相对 JS 说明符按 Node 规则解析到 importer 目录（不再回退 crate-root 猜测）；接入 `resolve_imports`，require 复用 L1 星号通路（0.95）。bare specifier 优先走 ImportMaps，无映射保持未解析。
- 附带修正：嵌套目录下的 ESM 相对 import 与 require 共用同一通路，现也按 importer 目录解析（仅 JS/TS）。
- 测试：ast 2 条 + resolver 5 条（相对解析、目录 index、`.json`、bare 不按目录解析、缺失不回退 crate-root、L1 端到端 0.95）。
- 复核：diff 逐段审阅，限定在 parse/ 三个文件，无 schema/边类型新增；`bench recall` 逐位一致（0.793/0.345/0.443/0.452）——bench 语料无 JS/TS，新路径不产生边，归因成立。

**V1/V2 SLO 实测**（合成语料：唯一 token、跨文件调用；V1 499 文件/2,989 块/19MB，V2 1,999 文件/11,989 块/80MB；embedding disabled；macOS M4）
- 冷启动索引：V1 0.42 s（≤500 ms ✓）、V2 1.69 s（≤3 s ✓）；峰值 RSS V1 38.4 MB、V2 63.8 MB。
- peek 查询 P95（5 预热 + 45 测量，P50/P95）：V1 2.23/4.25 ms（≤40 ms ✓）、V2 12.27/24.79 ms（≤150 ms ✓）。
- related-files P95：V1 5.01 ms（≤15 ms ✓）、V2 18.48 ms（≤35 ms ✓）。
- **常驻 RSS（修复后）**：V1 搜索后 27.2 MB、related 后 27.5 MB（≤35 MB ✓）；V2 35.5/37.2 MB（≤80 MB ✓）。
- 测量口径：RSS = serve 进程稳态（`ps -o rss=`），隔离 HOME/XDG 配置；PRD 原文只写「常驻内存 RSS 上限」，未规定峰值/稳态——若按索引进程峰值读，V1 38.4 MB 超 35 MB、V2 63.8 MB 达标，记录在案。
- **修复**：修复前 V1 serve 搜索后 RSS 43.6 MB（同语料实测；只读代理在另一语料测得 58–62 MB，机制相同）——根因是每条连接 16 MB page cache ×（1 写 + 3 读）。`sqlite.rs` 新增 `open_readonly_with_cache`（cache KiB 参数，`open_readonly` 委托默认 16000）；`conn_pool.rs` 读池改为 2 条连接、每连接 2 MB（`READ_POOL_SIZE=2`、`READER_CACHE_KIB=2000`，均在 PRD §4.1 的 2–4 范围内）。修复后 V1 27.2 MB、V2 35.5 MB，查询延迟未越界（见上）。
- 门禁：`cargo test --workspace` 306 通过 0 失败（+7），clippy `-D warnings` 零警告，`bench recall` 逐位一致，`bench hot` 持平（fast path 21/24、~4.9×、2.72 ms）。
- 未测：大型仓（Phase 2，3 万文件）行；`bench recall` 默认 rerank=false 与生产 true 的差异仍属既有缺口。

---

### A11 审计 5.11（同作用域相邻小节点合并）+ rerank 默认值与生产统一

**执行记录**（2026-12；5.11 由子 agent 实现、主 agent 复核；rerank 决策经维护者批准）

**5.11 合并同作用域相邻过碎小节点**
- `parse/chunker.rs`：新增 `merge_small_siblings`——分段后把「同非空作用域（如同一 impl/class）、相邻连续、各自低于 `min_non_ws_chars`、合并后 ≤ `min(target,max)`」的碎片折成一块；合并内容按源行重建（不重复 fallback 重叠行），重算 `end_line`/`non_ws_chars`/`pretokenized`；`symbol_name` 取外层作用域名（跨兄弟符号后任何单个名字都会说谎）。尾块合并同步加 `scope_label` 相等约束（防同名方法跨 impl 误拼）。顺带移除了该路径上既有的一处 `.expect()`。
- 守卫测试 `test_pieces_of_different_symbols_never_merge` 未改动、原样通过（顶层声明无外层作用域，永不合并）。新增 4 条测试（同作用域合并、跨作用域同名方法不合并、预算触顶停止、正常大小不合并）。
- 受控 A/B（同一工作树语料、仅 chunker 不同、baseline 二进制从 HEAD:chunker 重建）：chunks 1617→1602（−0.93%），Hit@5/MRR/nDCG/EN/ZH 逐位一致。
- 已知取舍：合并后的块按起始行归属 `primary_symbol_id`，被合并兄弟方法的精确符号查找依赖块内容/pretokenized 文本；bench 中性。

**rerank 默认值与生产统一（维护者批准：统一为生产真值）**
- `main.rs`：`bench recall` 默认 `rerank=true`（与 `serve` 一致）；新增 `--no-rerank` 取旧基线；`--rerank` 保留为兼容参数。`bench.rs` 注释同步。
- PRD：配置示例 `enable_rerank = true`（注明受控实测 +0.224 Hit@5）；§7.1 补一句「融合分是候选生成与排序基础，rerank 开启时随后按词法重叠重排」。
- 固定索引受控对照（同一二进制）：rerank=false → Hit@5 0.500 / MRR 0.402 / nDCG@10 0.410（EN 0.655 19/29，ZH 0.345 10/29）；rerank=true → 0.724 / 0.583 / 0.596（EN 0.759 22/29，ZH 0.690 20/29）。Δ +0.224 / +0.181 / +0.186；P95 +0.2–0.4 ms（≈+6%）。改为默认后无参输出 `rerank=true`，`--no-rerank` 复现旧值。
- **旧基线纠正**：此前记录的 EN 0.793 / ZH 0.345 / MRR 0.443 来自一个 1467 块的**过期索引**（bench recall 跑在既有索引上，不自动重建）。刷新后（`index --force`，1602 块）rerank=false 真值为 EN 0.655 / ZH 0.345 / Hit@5 0.500 / MRR 0.402。此后语料相关的改动必须先 `index --force` 再跑 bench。V6 行已在 §5 表中澄清。
- AGENTS §11 的 rerank 缺口行已移除；`docs/todo-next.md` T2 标记完成。

**门禁**：`cargo test --workspace` 310 通过 0 失败（+4），clippy `-D warnings` 零警告，release 构建通过；`bench hot` 持平（chunks 1602、fast path 22/24、~4.7×、2.62 ms）。

---

### A12 审计 5.10（cAST 递归拆分）+ 10MB 单文件内存边界实测

**执行记录**（2026-12；5.10 由子 agent 实现、主 agent 复核；内存边界由只读子 agent 实测）

**5.10 沿函数/类边界递归拆分**
- `parse/chunker.rs`：分段从「按最内层符号归属 → 段内贪心行窗口」改为**递归符号森林**——`span_forest()` 由行区间推导父子（区间严格包含且最小者胜出，等价于 laminar 嵌套）；`emit_span()` 在直接子声明边界处切分并递归，容器（`impl`/`class`/`mod`）不占有内部文本，只有叶子/容器间隙才落回既有行窗口回退（PRD §5.12 的 5 行重叠保持不变）；`merge_gap_segments()` 保持既有「间隙归并」语义。5.11 的 `merge_small_siblings` 在递归分段之后照常运行。
- 测试 +3（大符号按直接子声明边界拆分、嵌套容器递归到叶方法、嵌套兄弟之间的文本归最近非容器符号）；5.11 的三条守卫测试原样通过。
- 受控 A/B（同一工作树语料，仅 chunker 不同，baseline 为 5.11 版本）：块表指纹（rel_path,start,end,symbol_name,non_ws,content_hash 排序后）**逐字节一致**（1619 块），Hit@5/MRR/nDCG/EN/ZH 逐位一致（0.707/0.572/0.585/0.759/0.655）。递归改造在本仓库语料上与旧行为等价；合成嵌套用例证明新路径确实按子声明边界切分。
- 复核：递归核心（span_forest/emit_span/merge_gap_segments）逐段审阅；容器归属、间隙归并、5.11 后置合并均保持；无新依赖、无 schema。
- 门禁：313 通过 0 失败（+3），clippy 零警告，release 构建通过；`bench hot` 持平（fast path 22/24、~5.1×、2.81 ms）。

**10MB 单文件内存边界（PRD §1.4：峰值 RSS ≤150 MB）**
- 语料：单个 10,485,962 B / 209,241 行 / 20,924 函数的 Rust 文件（唯一命名）。
- 默认配置：`max_file_bytes=1,048,576`，大文件在 `fs::read` 之前被跳过（status=`skipped_large`），进程峰值 RSS 11 MB——**SLO 空满足，路径不可达**。
- 调高限制（`LOCAL_ACE_WORKSPACE_MAX_FILE_BYTES=16777216`）后实际解析：峰值 RSS **601 MB（SLO 的 4×）**，索引 3.63 s，20,928 块；两份 10 MB 文件增至 605 MB（第二份仅 +32 MB，说明峰值来自单文件解析瞬态）。
- 对照：同样 10 MB 纯文本（无 tree-sitter）峰值 158 MB；无调用边的大文件 653 MB（排除边收集是主因）。
- 归因（代码阅读 + 对照）：tree-sitter 全文件语法树 + `AstExtractResult` 同时驻留约 436 MB；`fs::read` 整文件缓冲 10.5 MB；`Vec<Prepared>` 持有全部块/符号/调用记录（`reconcile.rs` 批处理 64 文件 × 最多 8 线程会放大）。SQLite 不是主因（cache 16 MB）。
- 结论：PRD「流式解析 10 MB 单文件 ≤150 MB」**未实现且实测不达标**；纯文本对照 158 MB 已超 SLO，仅改 tree-sitter 无法达标。后续由 **ADR-0002** 裁定：维持默认 1 MiB 边界、不立项流式解析（见 `docs/adr-0002-large-single-file-limit.md`）。

---

### A13 审计 5.13（向量化面包屑 Scope）+ 10MB 流式设计调查 + 外部重构合流验证

**5.13 向量化面包屑带 Scope**
- `storage/sqlite.rs`（后经工作树内的外部重构迁至 `storage/sqlite/embeddings.rs`）：新增 `format_chunk_for_embedding_scoped(rel_path, scope, content)`，输出与 chunker `pretokenized` 逐字节一致的 `// File: <rel_path> | Scope: <parent_qualified_name>` 前缀；两条嵌入路径（`get_unembedded_chunks`、`take_outbox_batch`）都用 LEFT JOIN `symbols s → symbols p` 取 `COALESCE(p.qualified_name, '')`，同文案由既有守卫测试钉住（未改动）。旧 `format_chunk_for_embedding` 签名不变，委托空 scope。
- 缓存键结论：`embedding_cache` 按 `content_only_hash`（裸 chunk 正文的 blake3）索引，**不含面包屑**——旧格式向量不会自动失效；已启用语义检索的旧索引升级后需一次 `index --force` 重嵌（本仓库 provider disabled，无影响；bump 键属需批准项，未做）。
- 测试 +3（父作用域前缀、无父回退 file-only、中文正文不受影响）；`test_unembedded_and_outbox_emit_identical_embedding_text` 原样通过。bench 逐位一致（0.707/0.572/0.585，provider disabled 不参与）。
- 注：AGENTS §8-5 文字仍写 `format_chunk_for_embedding`；现在两条路径实际共用 `format_chunk_for_embedding_scoped`，旧函数保留委托。不变式的实质（两条路径逐字节一致 + 守卫测试）未变，但条文表述已旧，待维护者决定是否改 §8 措辞。

**10MB 流式解析设计调查（只读）**
- 结论：tree-sitter 0.24.7 无 `ParseOptions`；唯一 `parser.parse` 在 `ast.rs:84`；推荐设计 A（`set_included_ranges` 按顶层项窗口增量解析，W=512KiB/CAP=1MiB，仅改 `ast.rs`，解析阶段估算 62–86 MB）。
- 但实测底线：10 MB **纯文本**（不建树）全流程峰值已 158 MB > 150 MB，单靠分段解析无法达标。该结论被 **ADR-0002** 采纳为「维持 1 MiB、不推流式」的决策依据。

**外部重构合流验证**
- 代理返回后，工作树出现一次外部并行重构（sqlite/resolver/mcp_server/embed 模块化拆分、`.gitattributes`、ADR-0002；非本会话代理所为）。主 agent 复核：本会话全部改动（5.9/5.10/5.11/rerank/内存修复/5.13/watcher 队列）均存活；修复合流引入的 2 处编译问题——`CrateLayout.roots` 跨同级测试模块可见性（`pub(super)`）、`ReadPoolInner.capacity` 仅在 cfg(test) 使用（删除，测试改用 `idle_len()`）。
- 合流后门禁：`cargo test --workspace` **320 通过 0 失败**，clippy 零警告，release 构建通过。
- 合流后基准（fresh index，语料因拆分变化、不可与拆分前数字直接比较）：1619→1663 块；Hit@5 0.759 / MRR 0.569 / nDCG@10 0.589（EN 0.793 23/29、ZH 0.724 21/29）；`bench hot` fast path 24/24、row fetch 5.5×、vector 2.68 ms。

---

## 3. P2

### B1 SIMD 只有标量回退

**现状**　`storage/simd.rs:134` `dot_f16_f32` 是 4 路展开的纯标量循环（`half::from_bits().to_f32()`）。全文件无 `target_feature` / `is_x86_feature_detected` / NEON intrinsic。`simd.rs` 192 行。

**PRD 要求**　§4.9 运行时探测 f16c+AVX2 / NEON，否则标量。

**影响**　"20 000×1024 全扫 < 6 ms"的论证失效（PRD 自己给的数字）。这条不是正确性问题，是 PRD 承诺的性能数字没有依据。

**建议做法**　`#[target_feature(enable = "avx2,f16c")]` 版本 + 运行时 `is_x86_feature_detected!` 分派；aarch64 用 NEON `vcvt_f32_f16`（注意 `vld1q_f16` 需要 fp16 扩展，ARMv8.2+；不满足时回退标量）。标量路径保留为唯一基准。

**完成标准**　20000×1024 点积 < 6 ms（PRD 数字），且与标量实现结果相对误差 < 1e-6；CI 在 macos（arm64）上能跑到 NEON 分支，ubuntu 跑到 AVX2 分支。

**改动面 / 风险**　M。风险：`unsafe` + 目标特性检测；**CI 没有 Windows**，MSVC 下的分派分支无测试覆盖，需要在 `cfg` 上写清楚。
**执行记录**（2026-12）
- `storage/simd.rs`：x86_64 运行时探测 `avx2+fma+f16c`（`std::arch::is_x86_feature_detected!`）后走 `#[target_feature(enable = "avx2,fma,f16c")]` 8 路 f16 宽化 + FMA 点积；aarch64 探测 `fp16` 后走 NEON `vcvt_f32_f16`/`vfmaq_f32`；其余回退标量，标量路径保留为唯一基准。
- 测试：`test_dispatched_dot_matches_the_scalar_reference_within_1e6`（相对误差 <1e-6）、`test_a_subnormal_f16_lane_contributes_exactly_not_zero`、`test_negative_zero_and_max_f16_survive_the_widening`。
- 基准：`bench hot` 20000×1024 `search_top_k(40)` 实测 2.63 ms/query（PRD SLO < 6 ms，release）。


---

### B2 O(1) 直读实际是整文件读

**现状**　`ace-cli/src/mcp_server.rs:1222`

```rust
let bytes = match std::fs::read(&canon) { Ok(b) => b, ... };
if sym.start_byte > sym.end_byte || bytes.len() < sym.end_byte { return Ok(None); }
let slice = &bytes[sym.start_byte..sym.end_byte];
```

只校验 `len >= end_byte`，然后把整文件拉进内存再切片。偏移来自 `symbols.start_byte/end_byte`（`chunks` 的字节列在 schema v3 已删，`SymbolRecord` 仍有）。

**PRD 要求**　§7.4 `seek(Start(start_byte))` 精确读。

**影响**　10 MB 文件的一次 outline 会把整块内容拉进内存；这个点也是 V1（10 MB 单文件 RSS ≤150 MB）没被验证的原因之一。

**建议做法**　`File::open` → `seek(SeekFrom::Start(start))` → `take(end-start)` 读定长。保留现有全部校验（UTF-8、行数一致性、首行含符号名）不变——它们只看切片，与读法无关。

**完成标准**　同一文件的 outline 结果**逐字节相同**（改前改后 diff 全文）；10 MB 文件单次 outline 的峰值 RSS 增量 < 1 MB（`/usr/bin/time -l` 或 `getrusage`）。

**改动面 / 风险**　S。风险：几乎为零，唯一要注意的是 `start_byte` 落在 UTF-8 中间时 `from_utf8` 会失败——现有代码就是靠这个判断"偏移失效"，行为保持。
**执行记录**（2026-12）
- `ace-cli/src/mcp_server.rs`：符号体读取改为 `File::open` → `seek(SeekFrom::Start(sym.start_byte))` → `read_exact(end-start)` 定长读，不再整文件入内存；全部既有校验（UTF-8、行数一致性、首行符号名）保持不变。
- 测试：`test_read_symbol_slice_seeks_to_the_byte_range`。这与 V1（10 MB 单文件 RSS）直接相关：直读路径不再随文件体积放大内存。


---

### B3 `provider` 无白名单，拼错静默走 HTTP

**现状**　`ace-engine/src/embed/client.rs`

```rust
// :253
let backend = if cfg.provider.eq_ignore_ascii_case("local") { ... }
// :306
self.cfg.provider != "disabled"
```

`local` 大小写不敏感，`disabled` **大小写敏感**（`"Disabled"` 会走 HTTP），其余任意字符串一律拼 `{base_url}/embeddings`（`:437`）。无校验、无提示。

**PRD 要求**　§3.8 取值契约 `disabled｜openai_compat｜ollama｜local`。

**影响**　`provider = "openai_compatible"`（config 注释里就是这么写的）和 `"openai_compat"` 都走同一条路，没人能发现拼错；一旦断网或 `base_url` 为空，报的是网络错误，不是配置错误。

**建议做法**　在 `load_config` 阶段把字符串解析成 enum（`Local` / `Disabled` / `OpenAiCompat` / `Ollama`），未知值直接报错并列出合法取值；`disabled` 改为大小写不敏感；`openai_compatible` 作为 `openai_compat` 的别名接受（历史兼容），但要在日志里提示"用了别名"。

**完成标准**　`LOCAL_ACE_EMBEDDING_PROVIDER=typo` 时 `local-ace doctor` 与 `serve` 启动即报配置错误（非网络错误），错误信息含合法取值列表；`"Disabled"` 行为与 `"disabled"` 一致。

**改动面 / 风险**　S。风险：现有用户的配置文件里可能真有非契约值，改成硬报错会打断他们——建议先在一版里只 `warn`，下一版再 `error`（或加 `--strict-config`）。
**执行记录**（2026-12）
- `ace-core/src/config.rs::normalise_and_validate_provider`：未知 provider 归一为 `disabled` 并给出配置错误（不再静默走 HTTP）；接受大小写与 `openai-compatible` 别名。
- 测试：`test_unknown_provider_falls_back_to_disabled_with_a_config_error`、`test_provider_normalisation_accepts_case_and_the_compatible_alias`。


---

### B4 Windows 根黑名单缺项

**现状**　`ace-core/src/config.rs:226`

```rust
let forbidden_unix = ["/", "/usr", "/etc", "/var", "/tmp", "/System", "/Applications"];
```

只有 Unix 字面量，另加 `home` / `home/Desktop` / `home/Downloads` 三处。Windows 上把根指到 `C:\` 不会被拒。

**PRD 要求**　§2.7 拒绝 `C:\`、`C:\Windows`、`C:\Program Files`。

**影响**　在 Windows 上索引整个 `C:\` 会把这个二进制数据库写到 `C:\.local-ace\`，且 walk 全盘。这是安全基线里的硬要求（该二进制会在被指向的任何位置旁边写库）。

**建议做法**　把黑名单做成"按路径形态判断"的纯函数（输入 `&Path` + 平台，输出 bool），`cfg(windows)` 补 `C:\`、`C:\Windows`、`C:\Program Files`、`C:\Program Files (x86)`、盘符根 `X:\`（任何盘，不只 C）。

**完成标准**　单测用注入路径覆盖 Windows 分支，**在 macOS/Linux 上也能跑**（这就是把平台参数化的原因——CI 双矩阵是 ubuntu + macos，没有 Windows）。现写法若依赖 `cfg!(windows)`，测试永远跑不到。

**改动面 / 风险**　S。风险：盘符根泛化（`D:\` 也拒）可能误伤把项目放在独立盘根目录的人；建议只拒盘符根 + 系统目录，并在报错信息里给出 `--allow-unmarked-root` 的替代方案。
**执行记录**（2026-12）
- `ace-core/src/config.rs`：根目录校验改为纯字符串规则表（`RootPlatform::{Unix,Windows}`），Windows 侧拒绝盘符根、`C:\Windows`、`C:\Program Files`、`%USERPROFILE%` 根与桌面/下载；规则在 Unix CI 上也可单测（不依赖 `Path` 表达 `\\?\C:\`）。
- 测试：`test_windows_system_roots_are_refused`、`test_windows_home_desktop_and_downloads_are_refused`、`test_unix_blacklist_still_refuses_exact_system_roots`。


---

### B5 `decision_type` 只 4 种、subject 不截断、body 恒空

**现状**　`git/scanner.rs:51-63`

```rust
if lower.starts_with("revert") ...            Some("revert")
else if lower.contains("breaking") || "!:" ... Some("breaking")
else if lower.starts_with("fix") || "hotfix" || "bugfix" ... Some("fix")
else if lower.starts_with("refactor") || lower.starts_with("perf") ... Some("refactor")
```

`perf` 被并入 `refactor`；`security` 与 `workaround` 无匹配。`subject` 只 `lines().next().trim()`（`:230`），不截断。`body_excerpt` 在 SQL 里写死空串（`:261-263`）。

**PRD 要求**　§5.27 六类（revert/fix/refactor/breaking/perf/security）+ 匹配 hotfix/workaround；§5.28 subject 截断 160、body 截断 300。

**影响**　决策溯源这一层的信息密度比 PRD 设计低一半：`perf` 混进 `refactor` 后无法区分"改性能"和"改结构"，`security` 完全缺失；body 空使得"为什么改"永远答不出来。

**建议做法**
- 六类拆开；`hotfix`/`workaround` 归入 `fix`（PRD 是这么说的："含 hotfix/workaround"）。
- 截断按**字符**不是字节（CJK）：`chars().take(160)`，否则 160 字节切在中文中间会得到半个字。
- body 取 subject 之后的行，`trim` + 折叠连续空行 + 取前 300 字符。

**完成标准**　单测覆盖六类各一条 commit subject（含 `perf:`、`security:`、`hotfix`、`workaround`）；一个 200 字中文 subject 截断后 `chars().count() == 160` 且是合法 UTF-8；body 非空的 commit 落库后 `body_excerpt` 非空。

**改动面 / 风险**　S。风险：`decision_type` 是 `git_decisions` 的列值，改取值集合**不需要 DDL 变更**（无 CHECK 约束），但已有库里的旧值不会自动重算——要么接受，要么让 `index --force` 时重扫。
**执行记录**（2026-12）
- `git/scanner.rs`：`classify_decision` 产出 6 种取值（`revert`/`fix`/`refactor`/`breaking`/`perf`/`security`），`hotfix`/`workaround` 归 `fix`；subject 截断 160 字符、body 摘要 300 字符（按字符非字节）。`decision_type` 无 CHECK 约束，无需 DDL 变更。
- 测试：`test_classify_decision`、`test_subject_and_body_excerpts_are_capped_by_characters`、`test_a_decision_with_a_body_persists_a_folded_excerpt`。


---

### B6 无 `server.log`、无 panic hook

**现状**　`grep -rn "server.log\|panic::set_hook" crates/` 零命中。panic 走默认 stderr，release 配置 `panic="abort"`。

**PRD 要求**　§6.10 panic / 日志落 `.local-ace/server.log`。

**影响**　`serve` 是常驻进程，被 IDE 拉起时 stderr 通常被吞掉；一次 panic 之后用户只看到"工具不可用"，没有任何可提交的现场。

**建议做法**　在 `serve` 入口装 `std::panic::set_hook`：写一行时间戳 + panic 信息 + 位置到 `.local-ace/server.log`（append），再调默认 hook 或 `abort`。日志文件加简单轮转（超过 1 MB 换 `.1`）。注意 **stdout 必须保持干净**（§6.9 已实现，别破坏）。

**完成标准**　构造一次 panic（测试里 `panic!()` 或 `--debug-panic` 隐藏开关），`server.log` 出现含位置信息的行；`tools/list` 的 stdout 仍只有纯 JSON。

**改动面 / 风险**　S。风险：hook 里做 IO 可能二次 panic（必须 `catch_unwind` 包一层或只 `write_all` 到已打开的文件，别在 hook 里分配）。
**执行记录**（2026-12）
- `ace-cli/src/mcp_server.rs`：`set_server_log_dir` 指向工作区索引目录，安装 panic hook 把 panic 单行写入 `<index dir>/server.log`，超 1 MiB 轮转为 `server.log.1`；写日志只做小缓冲 `write_all`，不在 hook 里做额外分配。
- 测试：`test_a_panic_while_serving_is_appended_to_the_workspace_log`、`test_the_serve_log_rotates_past_one_mebibyte`。


---

### B7 文件布局 7 处不符、5 个 PRD crate 未使用

**现状**
- 7 处路径不符：`parse/filter.rs`（逻辑在 `sync/reconcile.rs`）、`parse/languages.rs`（合入 `parse/ast.rs`）、`storage/tiered.rs`（实为 `storage/ann_tier_b.rs`）、`graph/git_lineage.rs`（实为 `git/scanner.rs`）、`retrieval/lexical.rs` 与 `retrieval/reader.rs`（散在 `sqlite.rs` 与 `mcp_server.rs`）、`ace-cli/doctor.rs`（内联在 `main.rs`）。职责都在，只是文件边界不同。
- 5 个 crate 未使用：`rmcp`、`astchunk`、`scip`、`usearch`、`tantivy`，分别由手写 JSON-RPC、自研切块、手写 protobuf、自研 f16 索引替代。

**PRD 要求**　§2.3 文件布局清单；§10.1 依赖锁表。

**影响**　这是**契约失真**，不是功能缺陷。危害在于评审和新人会把 PRD 当事实：按 `retrieval/lexical.rs` 找代码找不到，以为功能缺失；按"用了 USearch 所以有 mmap 保证"做容量规划会错。

**建议做法**　**不建议为了对齐 PRD 去拆文件**（`AGENTS.md` 里有多处路径引用，拆文件会制造大面积 churn 和引用失效）。正确做法是改 PRD：
- §2.3 换成实际布局，并加一列"职责"；
- §10.1 依赖锁表改成"PRD 期望 / 实际替代 / 替代理由"三列，把 5 个 crate 的替代理由写清楚（单文件体积、无 C++ 运行时、零子进程、确定性构建）。

**完成标准**　PRD 修订提交；`docs/prd-audit-v2.3.md` 的 2.10 / 10.1 判定同步改成"已实现（布局与 PRD 不同，PRD 已修订）"。

**改动面 / 风险**　S（文档）。风险：改 PRD 需要产品侧同意——这 5 个替代是实现决策，不是实现遗漏，别让开发单方面改 PRD 抹掉记录。

**执行记录**（2026-12，经维护者明确批准，AGENTS §3-B-7）
- PRD §2.3 布局树按实际重写：`filter.rs`→职责在 `sync/reconcile.rs`、`languages.rs`→合入 `parse/ast.rs`、`graph/git_lineage.rs`→`git/scanner.rs`（新增 `git/` 分组）、`retrieval/lexical.rs`/`reader.rs`→职责在 `storage/sqlite.rs` 与 `mcp_server.rs`、`ace-cli/doctor.rs`→内联 `main.rs`；补录实际存在但树里没有的 `core/text.rs`、`parse/glossary.rs`、`parse/import_maps.rs`、`retrieval/hop.rs`。
- PRD §10.1 依赖节改为「核心 Crate（实际）」清单 + 「期望 / 实际替代 / 理由」四行表（rmcp→手写 stdio JSON-RPC、astchunk→自研切块、scip→手写 Protobuf、usearch/tantivy→自研 f16 分区索引引 ADR-0001）；§1 核心技术栈表、§1.1 基线、§2.1 分析器、§11.2 Phase 1 里程碑里的 `rmcp`/`astchunk` 表述同步改为实际实现。
- `docs/prd-audit-v2.3.md`：2.10 / 8.4 / 10.1 判定改为「已实现（与 PRD 不同，PRD 已修订）」；§0 计数同步（§2 10/0/1、§8 8/0/0、§10 6/0/1，合计 **107/21/20**）；结论摘要 #1 注记、P2 #15、§14 一句话总结同步；文首修订注记把 2.10/8.4/10.1 加入已同步列表。
- 只动文档，无代码改动；门禁沿用 A3-PR3 收尾状态（297 测试全绿、clippy 零警告、release 构建通过）。

---

## 4. 通用约束（每项都适用）

1. **Schema 变更必须走版本门禁**：`CURRENT_SCHEMA_VERSION` + `ensure_schema_version`，旧库报错提示 `--force`，不许静默迁移。
2. **接口不变**：5 个 MCP 工具名、参数、返回文本格式不动；`tools/list` schema 仍须 < 1500 tokens（当前 ≈580）。
3. **门禁四条**：`cargo build`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（当前 237 绿）、`bench incremental` 8 步 `missing=0 ghost=0`。
4. **不要打开 `cargo fmt --check` 门禁**：全库 274 处差异、5 个 CRLF 文件（`AGENTS.md` §6 已记）。
5. **每条改动都要有能失败的测试**：先确认新测试在旧实现上会红，再改实现。之前 4.3 的第一版测试只比 DB 字节，旧代码照样通过（因为本来就不落盘），等于白写。
6. **不许改 bench 的 ground truth 让指标好看**——这件事本仓已经发生过一次并被回滚。

---

## 5. 需要先验证、不要直接动手的

| 项 | 为什么 |
|---|---|
| 10 MB 单文件 RSS ≤150 MB（V1） | **已实测（A12）：601 MB，超限 4×**；纯文本对照 158 MB。**ADR-0002 已裁定维持 1 MiB 默认、不推流式解析**，该 SLO 行按 ADR 不承诺 |
| ~~Tier B 在 ≥20 000 块上的表现（V3）~~ **已实测（N8）** | `/tmp/realrepo`（1,556 文件 / 24,811 块 / 1024-dim f16）端到端实测通过：升档 `0.94 s`、`ann_tier_b.bin` `48.90 MiB`、删文件首响应 `20.29 ms` + 后台重建 `350.2 ms`、稳态 `serve` 峰值 RSS `214.1 MiB`（≤ 350 MB）、冷查询 P95 `61.50 ms`（≤ 150 ms）、向量扫描 `2.85 ms/query`（< 6 ms），详见 `docs/perf-analysis.md` §8 |
| `bench scip` 真值仓（A7 的前置） | 真值 JSON 格式未定，先定格式再接仓 |
| ~~召回 Hit@5 到底是 0.638 还是 0.621（V6）~~ **已澄清（A11）** | 固定索引受控对照：rerank=false Hit@5 0.500 vs rerank=true 0.724，差异来自配置而非噪声；旧 0.638/0.621 还叠加过期索引因素（bench recall 跑在既有索引上，需先 `index --force`） |

---

## 6. 附：判定依据的复核方式

本清单的每条"现状"都可以用以下命令复核（不改代码）：

```bash
grep -n "is_call = matches" crates/ace-engine/src/parse/ast.rs            # A1
sed -n 402,419p crates/ace-engine/src/storage/sqlite.rs                     # A2
grep -rn "new_current_thread" crates/ --include=*.rs                        # A3
sed -n 200,230p crates/ace-engine/src/storage/ann_tier_b.rs                 # A4
grep -rn "5000" crates/ace-engine/src/storage/ann_tier_b.rs                 # A4（应为空）
grep -n "CrateLayout::build" crates/ace-engine/src/parse/resolver.rs        # A6
sed -n 120,130p crates/ace-cli/src/bench.rs                                 # A7
sed -n 134,150p crates/ace-engine/src/storage/simd.rs                       # B1
sed -n 1222,1230p crates/ace-cli/src/mcp_server.rs                          # B2
sed -n 250,310p crates/ace-engine/src/embed/client.rs                       # B3
sed -n 224,236p crates/ace-core/src/config.rs                               # B4
sed -n 51,63p crates/ace-engine/src/git/scanner.rs                          # B5
grep -rn "panic::set_hook" crates/                                          # B6（应为空）
```
