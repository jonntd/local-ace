# AGENTS.md

本文件面向在本仓库工作的编码 agent。动手前先读：这里大部分是**约束**而非介绍——下面每一条都对应一次真实踩过的 bug，或一次错误的测量结论。

## 这是什么

`local-ace` 是一个本地代码上下文引擎。它把一个仓库索引进 SQLite，并通过五个 MCP 工具对外提供服务，让 AI 编码助手用它代替 grep 去检索代码。单个 Rust 二进制，无常驻进程，无遥测；除非显式配置了 embedding provider，否则不访问网络。

Rust 2021，3 个 crate，约 1.2 万行生产代码，189 个测试，6 个测试 target。

## 目录布局

| 路径 | 内容 |
|---|---|
| `crates/ace-core/` | 配置（分层加载、环境变量覆盖）、错误类型、共享结构体、路径安全、敏感信息脱敏。除读取配置文件外不做任何 I/O。 |
| `crates/ace-engine/parse/` | tree-sitter 前端、分块器、分词器、6 级边解析（`resolver.rs`，本目录最密的一个文件）、中文→代码术语表。 |
| `crates/ace-engine/storage/` | `sqlite.rs`（schema、FTS5、全部查询）、`ann_tier_b.rs`（chunk 超过 2 万时启用的磁盘向量索引）、`simd.rs`。 |
| `crates/ace-engine/retrieval/` | `pipeline.rs`（多通道融合、权重、rerank、快路径）、`packer.rs`（按 token 预算渲染 peek/full）。 |
| `crates/ace-engine/sync/` | `reconcile.rs`（完整索引流程）、`watcher.rs`（去抖的文件系统事件）。 |
| `crates/ace-engine/{embed,git,graph}/` | 嵌入客户端（本地 + OpenAI 兼容）、git 历史与共变扫描、PageRank、SCIP 导入。 |
| `crates/ace-cli/src/` | `main.rs`（子命令）、`mcp_server.rs`（stdio JSON-RPC，CLI 侧最大的文件）、`setup.rs`（客户端接线 + `doctor`）、`hook.rs`（pre-grep 钩子）、`bench.rs`。 |
| `crates/ace-cli/tests/*_surface.rs` | 以用户视角驱动已编译二进制的集成测试。 |
| `docs/` | 本地 ONNX/CUDA 后端的中文配置指南。不参与构建。 |

## 常用命令

```bash
cargo build                                # 开发构建
cargo build --release                      # 默认特性 = 纯 Rust 的 RTen 嵌入后端，自包含
cargo test --workspace                     # 189 个测试；热态约 3 秒
cargo clippy --workspace --all-targets     # 必须零警告；这是底线，不是目标
```

```bash
cargo run -- index --root .            # 增量 reconcile；--force 会删库重建
cargo run -- serve                     # stdio 上的 MCP 服务（客户端就是这样启动它的）
cargo run -- doctor                    # 完整性、目录可写、钩子、嵌入延迟
cargo run -- setup --client all --semantic on
cargo run -- bench recall --root .     # 30 个目标 × 中英各一句的 Hit@5 / MRR / nDCG@10
cargo run -- bench hot --root .        # 回表、快路径、查询 LRU 的微基准
cargo run -- import-scip <dump.scip> --root .
```

嵌入后端由 feature 控制，按优先级互斥生效：`local-candle` > `local-onnx` > `local-rten`（默认）。`local-onnx` 需要经 `ORT_DYLIB_PATH` 指定 onnxruntime 动态库，`local-onnx-cuda` / `local-onnx-coreml` 在此基础上加加速器。`--no-default-features` 会彻底剥离本地推理。详见 `docs/local-onnx-guide.md`。

## 一次查询的流转

```
索引侧：walk（ignore crate）→ tree-sitter 解析 → 分块（按字符预算，对齐符号边界）
        → 解析调用边（L0 SCIP 1.00 → L1 import 0.95 → L2 同文件 0.90
          → L3 接收者/类型 0.85 → L4 全局唯一 0.75 → L5 消歧 0.40）
        → SQLite（chunks、chunks_fts、edges、embedding_cache）→ outbox → 嵌入

服务侧：MCP 工具调用 → WorkspaceSession（每个工作区一个）
        → sync_if_revision_changed（watcher 是否 bump 过 revision？）
        → 检索：FTS5 + 符号图（配置了 provider 时再加向量索引）
        → 按查询形状选权重的 RRF 融合，语义占比受上限约束
        → packer 渲染 peek（≤600 token）或 full（≤4000 token）
```

后台 watcher 线程在文件变化时执行 reconcile 并 bump 一个 revision 计数器。所有以 revision 为键的缓存（搜索回复、related-files 图、向量索引）都挂在这个计数器上。

## 不变式

1. **任何改动索引的路径都必须 bump revision。** 包括 `sync_now`——它历史上清了缓存却没 bump，导致显式同步之后依然返回旧索引的结果。由 `test_cached_reply_is_dropped_when_the_file_changes` 和 `test_sync_now_advances_synced_revision_without_triggering_redundant_refresh` 钉住。
2. **缓存键用调用方传入的原始 `mode`，不能用规范化后的值。** 未知 mode 会回退到 hybrid 并在回复前加 `@note: unknown mode …`；若用规范化值做键，这条提示会被存进 `hybrid` 槽位，再被合法的 hybrid 查询复读出来。由 `test_unknown_search_mode_is_reported_and_falls_back` 钉住。
3. **索引脏（`dirty` 非空）时不得缓存回复。** 陈旧横幅与时间相关，无法重放；被缓存的横幅会比事实活得更久。
4. **存在但解析失败的配置文件：报错并保持字节不变。** 不要 `unwrap_or_default()` 之后写回——那会静默抹掉用户原有的全部设置。由 `test_unparseable_config_is_refused_not_overwritten` 钉住。
5. **两条嵌入路径都必须走 `format_chunk_for_embedding`**：冷启动索引与增量 outbox 抽取。两者不一致时，两批向量落在不同空间，相似度就退化成噪声。由 `test_unembedded_and_outbox_emit_identical_embedding_text` 钉住。
6. **改 DDL 必须 bump `CURRENT_SCHEMA_VERSION`。** 版本不匹配是硬错误，提示用户 `index --force`；静默按旧布局读取只会产出错误答案，而不是失败。
7. **诊断工具不得产生状态。** `doctor` 以只读方式打开数据库，并向上找到最近的已存在目录做写探测，而不是 `create_dir_all`——它不能在只被要求“看一眼”的仓库里留下一个空 `.local-ace/`。
8. **缓存与快路径必须是分数中性的。** 一个把 Hit@5 挪动了的性能改动，本质是检索改动披了件性能的外衣；跑 `bench recall`，期望指标逐位一致。
9. **工作区根必须校验。** `/`、`/usr`、`~`、`~/Desktop`、`~/Downloads` 一律拒绝，无标记目录需要 `--allow-unmarked-root`。别放宽：这个二进制会在它被指向的任何位置旁边写一个数据库。

## 改检索之前先测量

- **语料选择比实现细节更能左右结论。** 由重复副本构成的语料（例如同一棵树复制 40 份）会放大每个词项的 df，把 FTS 成本高估约 3×。要用大量**互不相同**的文件。重复语料上得到的数字不算证据。
- **冷、热必须分开测。** 搜索缓存默认开启（32 条）；要测真正的冷查询，设 `LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0`。把热态数字当作单次查询成本，是最容易“测出”一个并不存在的 100× 的方法。
- **知道 FTS 的时间花在哪**（实测，2.6 万 chunk 的多样语料）：bm25 打分约占单次查询的 73%，JOIN 与宽列读取各约 35%。`LIMIT 200` 不带 `ORDER BY rank` 只要 0.10 ms——贵的是给每一行匹配打分，不是匹配本身。所以先取 `id`/`rank`，再按 id 批量回表取宽列。
- **别复活“AND 优先，失败再回退 OR”。** 已经测过：7 词 AND 只返回 0–40 行（其中 40 行还是同一份 README 的副本），必然回退，白付 +0.3 ms。
- **跨模型扫权重等于做了两个实验。** 能救 0.6B 模型的语义权重，会毁掉一个 384 维模型；结论要对“配置”下，不要对“语义有没有用”下。

## 测试

- 测试名写成一句话，直接陈述被守护的规则：`test_a_single_cjk_character_is_not_a_query`、`test_broken_repo_config_does_not_discard_global_layer`。名字本身就是断言的理由。
- 注释写“这条测试钉住了哪个 bug”，不要复述代码在做什么。
- 单元测试放在被测文件底部的 `#[cfg(test)] mod tests` 里。任何需要真实二进制、真实 MCP 握手或真实文件系统的，放到 `crates/ace-cli/tests/*_surface.rs`。
- 环境变量是进程级的：设置它的测试要持有 `ENV_LOCK` 互斥量（见 `config.rs`），并在结束时恢复原值。
- 临时目录用 `std::env::temp_dir()` 加进程号命名，结束时 `remove_dir_all`。

## 代码风格

- **注释解释“为什么”。** 本仓库的既定风格是：任何非显然的决策，上方都要有一条注释记录它修掉的 bug 或支撑这个数字的测量。不要把这类注释改成对代码的复述。
- **错误信息要给出下一条命令。** 例如 `"…run \`local-ace index --force\` to rebuild."`。用户读到报错时，不该还要翻源码才知道下一步做什么。
- MCP 回复是纯文本，只有两个约定：失败时首个 token 是 `[ERR_SOMETHING]`；元数据行是 `@key: value`（`@mode`、`@target`、`@callers`、`@note`），供调用方解析。
- 生产路径返回 `AceResult` / `anyhow::Result`。`unwrap()` 属于测试。
- 优先改既有函数而不是新增一个平行实现：pipeline 与 MCP dispatcher 都已经够大了。

## MCP 工具面

| 工具 | 用途 | 必填参数 |
|---|---|---|
| `ace_codebase_search` | 自然语言 / 标识符 / 正则检索，`detail=peek` 为默认 | `query` |
| `ace_symbol_outline` | 列出某路径的符号签名，或按 `symbol_ids` 取精确函数体 | `path` 或 `symbol_ids` |
| `ace_find_references` | 调用方 / 被调用方，带置信度与 git 决策历史 | `symbol` |
| `ace_related_files` | 基于符号图个性化 PageRank + 共变历史找结构耦合文件 | `paths` |
| `ace_workspace_status` | 新鲜度、SCIP 覆盖、嵌入模式，或 `sync_now` | — |

schema 定义在 `mcp_server.rs` 的 `static_tool_schemas()`，参数校验在 `missing_required()`，两者都有测试。新增工具要同时改这两处，并在 `mcp_surface.rs` 补一条测试。

## 配置

分层，由低到高：内置默认值 → 全局配置（macOS 为 `~/Library/Application Support/local-ace/config.toml`）→ `<repo>/local-ace.toml` → `<repo>/.local-ace/config.toml` → `LOCAL_ACE_*` 环境变量。各层按 TOML 键**深合并**，所以仓库里的文件只写 `[retrieval]` 不会再把全局配置的 `[embedding]` 整体抹掉。

每个字段都有环境变量覆盖，命名为 `LOCAL_ACE_<SECTION>_<FIELD>`（也接受短形式 `LOCAL_ACE_<FIELD>`）。空值视为未设置；无法解析的值会告警并保留原值。

值得记住的几项：`embedding.provider`（默认 `disabled`）、`retrieval.max_semantic_weight`（0.2）、`retrieval.search_cache_entries`（32，`0` 为关闭）、`embedding.query_cache_entries`（256）、`retrieval.enable_rerank`（true）、`workspace.storage_location`（`local` | `cache`）。

## 已知缺口

- **语义检索默认关闭。** `embedding.provider = "disabled"`，所以向量通道及其约 2700 行代码开箱不运行；`doctor` 与 `index` 会各打一行提示。开启后在本仓库实测 +0.086 Hit@5，但它要下载模型，所以保持显式 opt-in。
- **`bench recall` 的 `--rerank` 默认是 `false`，而生产默认 `true`。** 因此对外引用的基准数字并非发布配置的数字。统一两者是待办。
- **行尾混用。** 若干文件在 git 里是 CRLF（`main.rs`、`reconcile.rs`、`packer.rs`、`chunker.rs`、`compression.rs` 以及几个 TOML）。整文件重写会显示成 447 行 diff。判断 diff 真伪请用 `git diff --ignore-cr-at-eol`；也不要在与行尾无关的改动里顺手“修”行尾。
- **`tools/ace_playground.py` 被 `.git/info/exclude` 排除**，未纳入版本控制，换机器或重新 clone 会丢。
- **未解析的调用边仍是 `edges` 表里的行**（`dst_symbol_id IS NULL`），本仓库约占 85%。删掉它们实测能让 6 个 COUNT 查询从 0.85 ms 降到 0.11 ms（7.4×），但前提是先把 `doctor` 的 `edges_bare_resolvable` 改成 reconcile 期计数器。
