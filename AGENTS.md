# AGENTS.md

本文件约束在本仓库改动代码的人与 agent。与 `local_ace_v2_3_prd.md` 的分工：PRD 定义**做什么**，本文件定义**怎么做、做到什么程度算完、哪些不许做**。冲突时以 PRD 为准，并回头修正本文件。

项目一句话：本地代码上下文引擎。把仓库索引进 SQLite，通过 5 个 MCP 工具供 AI 编码助手替代 grep。单二进制，无常驻进程，无遥测；未配置 embedding provider 时不联网。

## 1. 适用范围

| 范围 | 内容 |
|---|---|
| 适用 | `crates/**`、根 `Cargo.toml`、`Cargo.lock`、`.local-ace/` 的运行时行为、本文件 |
| 只读 | `local_ace_v2_3_prd.md`（需求基线）、`docs/**`（部署指南，不参与构建） |
| 不适用 | `tools/**`（被 `.git/info/exclude` 排除，不在版本控制内） |

规模只作量级参考，不要抄进其他文档：约 3 个 crate、2.1 万行生产代码、410+ 项测试、6 个集成测试 target。准确值以命令为准：`cargo test --workspace`、`find crates -name '*.rs' | xargs wc -l`。

## 2. 协作角色

| 角色 | 职责 | 交付物 |
|---|---|---|
| 维护者（人类） | 批准 §3-B 全部条目；决定版本号与发布 | 明确批准、发布动作 |
| 编码 agent | 实现、自验、写交付报告 | 代码改动 + §7 报告 |
| 审计 agent | 只读排查，提出删除/重构建议 | 结论 + 证据链，不改代码 |

多 agent 并行时：按目录认领，同一文件同时只有一个写者；跨 crate 改动由同一 agent 串行完成。子 agent 的结论必须由主 agent 复核才能写进交付报告——子 agent 会误判，历史上出现过把「未被默认构建使用」当成「死代码」，据此差点删掉仍被 `c`/`cpp` 共用的 grammar。

## 3. 职责边界

### A. 可直接执行

读任意文件、跑任意命令、改实现、加测试、改注释、局部重构；删除已证明无读者的代码（须附 §6 的验证）。

### B. 必须先获得明确批准

1. 改 DDL，或 bump `CURRENT_SCHEMA_VERSION`。
2. 删除公开 API，或改变其签名/语义。
3. 改 `bench.rs` 的 ground truth（`RecallQuery` 的 `symbol` / `en` / `zh`）。
4. 改 §8 不变式，或放宽工作区根校验。
5. 新增依赖，或变更 feature 集合。
6. 改 MCP 工具面（增删工具、改必填参数）。
7. 改 PRD 中已确认的行为。
8. 改 `.github/workflows/` 里的门禁定义（放宽或收紧 CI 都算）。

批准指用户在对话中明确同意。「继续」「接着做」不等于对上述任一项的批准——这类词只授权下一步**调查**，不授权 B 类动作。

> 这条来自真实事故：一次「继续」被理解为可以删一个公开函数、并顺手改掉基准里对应的期望符号，等于改考卷让分数好看。

### C. 禁止

- 提交、推送、改分支或 tag（用户明确要求时除外）。
- 整文件重写以「顺手修」行尾。
- 生产路径出现 `unwrap()` / `expect()`。
- 用 `unwrap_or_default()` 吞掉配置或扫描错误后写回。
- 删测试、跳过测试、放宽断言来让门禁变绿。
- 在被要求「只看一眼」的场景里写盘（见 §8-7）。

## 4. 工作流

1. **定位**：先搜既有实现，确认没有可复用的平行版本。优先改既有函数，不新增平行实现。
2. **读约束**：改动触及检索、缓存、schema、MCP 时，先读 §8 对应条目及其守卫测试。
3. **最小改动**：一次只处理一个可独立验证的问题；跨 crate 的改动串行。
4. **自验**：按 §6 选命令。指标有变化必须归因，不得推断。
5. **交付**：按 §7 写报告。
6. **停手**：改动留在工作区，不提交。是否提交由维护者决定。

## 5. 约定规范

### 目录

| 路径 | 内容 |
|---|---|
| `crates/ace-core/` | 配置分层、错误类型、共享结构、路径安全、脱敏。除读配置外不做 I/O。 |
| `crates/ace-engine/parse/` | tree-sitter 前端、分块、分词、6 级边解析（`resolver.rs`，本目录最密）、中文术语表。 |
| `crates/ace-engine/storage/` | `sqlite.rs`（schema、FTS5、查询）、`ann_tier_b.rs`（chunk 超 2 万时的磁盘向量索引）、`simd.rs`。 |
| `crates/ace-engine/retrieval/` | `pipeline.rs`（多通道融合、权重、rerank、快路径）、`packer.rs`（token 预算渲染）。 |
| `crates/ace-engine/sync/` | `reconcile.rs`（完整索引流程）、`watcher.rs`（去抖文件事件）。 |
| `crates/ace-engine/{embed,git,graph}/` | 嵌入客户端、git 历史与共变、PageRank、SCIP 导入。 |
| `crates/ace-cli/src/` | `main.rs`（子命令）、`mcp_server.rs`（stdio JSON-RPC，CLI 侧最大文件）、`setup.rs`、`hook.rs`、`bench.rs`。 |
| `crates/ace-cli/tests/*_surface.rs` | 以用户视角驱动已编译二进制的集成测试。 |

### 代码

- 注释解释「为什么」。非显然的决策上方要有一条注释，记录它修掉的 bug 或支撑它的测量数字；不要把这类注释改成对代码的复述。
- 错误信息给出下一条命令：`"… run \`local-ace index --force\` to rebuild."`。用户读到报错时不该去翻源码。
- 生产路径返回 `AceResult` / `anyhow::Result`。
- 不扩张巨型文件：`pipeline.rs`、`mcp_server.rs`、`sqlite.rs`、`reconcile.rs` 已接近可维护上限，新逻辑优先落在已有小模块或新建模块。

### 测试

- 测试名是一句话，直接陈述被守护的规则：`test_a_single_cjk_character_is_not_a_query`。
- 注释写「钉住了哪个 bug」，不复述代码在做什么。
- 单元测试放在被测文件底部的 `#[cfg(test)] mod tests`；需要真实二进制、真实 MCP 握手或真实文件系统的，放 `crates/ace-cli/tests/*_surface.rs`。
- 环境变量是进程级的：设置它的测试要持有 `ENV_LOCK`，结束时恢复原值。
- 临时目录用 `std::env::temp_dir()` 加进程号命名，结束时 `remove_dir_all`。

### MCP 输出契约

纯文本，只有两个约定：失败时首个 token 是 `[ERR_SOMETHING]`；元数据行是 `@key: value`（`@mode`、`@target`、`@callers`、`@note`），供调用方解析。

schema 在 `mcp_server.rs` 的 `static_tool_schemas()`，参数校验在 `missing_required()`；两处须同步改，并在 `mcp_surface.rs` 补一条测试。

| 工具 | 用途 | 必填参数 |
|---|---|---|
| `ace_codebase_search` | 自然语言 / 标识符 / 正则检索，`detail=peek` 为默认 | `query` |
| `ace_symbol_outline` | 列出某路径的符号签名，或按 `symbol_ids` 取精确函数体 | `path` 或 `symbol_ids` |
| `ace_find_references` | 调用方 / 被调用方，带置信度与 git 决策历史 | `symbol` |
| `ace_related_files` | 符号图个性化 PageRank + 共变历史，找结构耦合文件 | `paths` |
| `ace_workspace_status` | 新鲜度、SCIP 覆盖、嵌入模式，或 `sync_now` | — |

### 配置

分层由低到高：内置默认 → 全局（macOS `~/Library/Application Support/local-ace/config.toml`）→ `<repo>/local-ace.toml` → `<repo>/.local-ace/config.toml` → `LOCAL_ACE_*` 环境变量。按 TOML 键深合并。每字段有环境变量覆盖，命名 `LOCAL_ACE_<SECTION>_<FIELD>`（也接受 `LOCAL_ACE_<FIELD>`）；空值视为未设置；无法解析的值告警并保留原值。

嵌入后端由 feature 互斥生效：`local-candle` > `local-onnx` > `local-rten`（默认）。`local-onnx` 需 `ORT_DYLIB_PATH` 指向 onnxruntime 动态库；`local-onnx-cuda` / `local-onnx-coreml` 在此之上加加速器。`--no-default-features` 彻底剥离本地推理。详见 `docs/local-onnx-guide.md`、`docs/cuda-switch-guide.md`。

## 6. 质量检查

CI 是权威门禁，本地命令必须与 CI 一致（§6.1）。提交前在本地跑同一组命令，不能把发现问题的责任推给 CI。命令与关键输出要贴进交付报告，不要只写「已通过」。

| 改动类型 | 必跑 | 通过标准 |
|---|---|---|
| 任意 | `cargo test --workspace`、`cargo clippy --workspace --all-targets` | 全绿；clippy 零警告 |
| 检索 / 排序 / 权重 / 分块 | 上者 + `bench recall --root .` | 指标逐位一致；若变化，附归因实验 |
| schema / DDL | 上者 + `index --force` + 旧库不带 `--force` 应被拒 | 结构正确；门禁生效 |
| MCP 工具面 | 上者 + `mcp_surface` + 一次手工 stdio 握手 | 5 个工具均可调用 |
| 性能 / 缓存 | 上者 + `bench hot --root .` | 冷、热分开报数 |
| 诊断类 | 上者 + `doctor` | integrity ok，且不在被检查仓库留下 `.local-ace/` |

### 6.1 CI 流水线

配置在 `.github/workflows/ci.yml`。改动它属于 §3-B 第 8 条，需先批准——它定义门禁。

| 项 | 定义 |
|---|---|
| 触发 | push 到 `main`、任意 PR、手动 `workflow_dispatch` |
| 矩阵 | `ubuntu-latest` + `macos-latest`，`fail-fast: false` |
| 顺序 | `cargo fmt --all -- --check` → `cargo build --workspace --all-targets` → `cargo clippy --workspace --all-targets -- -D warnings` → `cargo test --workspace` → `cargo test --workspace --no-default-features` |
| 缓存 | `Swatinem/rust-cache`，按 OS 分 key；`CARGO_INCREMENTAL=0` 以便缓存命中 |
| 并发 | 同一 ref 的新推送取消尚未完成的旧任务 |
| 发布 | 仅 tag 触发：`cargo build --release`，上传 `target/release/local-ace` |

先 build 再 clippy，顺序不可调换：否则一个编译错误会被报成几十条 lint 失败，掩盖真实原因。

**fmt 门禁已开**：CI 第一步就是 `cargo fmt --all -- --check`。历史包袱已清：全库曾有 274 处不符合 rustfmt，且 5 个核心文件为 CRLF；分两次独立提交归一（先 CRLF 归一，再全量 `cargo fmt`），然后才开门禁，避免格式 diff 淹没语义改动。新代码必须通过 fmt 检查，不要提交未格式化的文件。

**为什么 PR 不跑 release**：默认特性是 RTen，release 构建耗时数分钟且不增加正确性信息；发布产物由 tag 任务负责。

**已实测的环境前提**（决定 CI 在干净机器上能否通过）：
- 在空的 `HOME` / `XDG_CONFIG_HOME` / `XDG_CACHE_HOME` 下跑全量测试，412 项全绿——没有测试依赖本机全局配置或家目录残留。
- Git 测试用临时目录自建仓库（`scanner.rs` 的 `git_repo`，自带 `user.email`/`user.name`），不读当前仓库历史，所以 `actions/checkout` 的浅克隆不影响它们。
- 测试不访问网络：`reqwest` 只在生产代码里，`embedding.provider` 默认 `disabled`。

**失败处置**
- 先本地复现：命令与 CI 逐字一致，不要改参数重跑。
- 新 stable 引入的 clippy lint 导致变红，当次修掉；不得用 `#[allow]` 或去掉 `-D warnings` 掩盖——那等于把门禁改小。
- 只在单一平台变红视为缺陷而非 flake：定位平台相关的路径或行为，不要用重试抹平。
- macOS runner 计费约为 Linux 的 10×。若要省额度，可把 macOS 限制为只在 `main` 的 push 上跑、PR 只跑 ubuntu；这个取舍须写进本文件，不得私自改 workflow。

### 6.2 测量纪律

- **语料决定结论。** 重复副本会放大词项 df，把 FTS 成本高估约 3×。用大量互不相同的文件；重复语料上的数字不算证据。
- **冷、热分开测。** 搜索缓存默认 32 条，测冷查询设 `LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0`。把热态数字当单次成本，最容易「测出」一个不存在的 100×。
- **知道成本在哪**（2.6 万 chunk 的多样语料实测）：bm25 打分约占单次查询 73%，JOIN 与宽列读取各约 35%。`LIMIT 200` 不带 `ORDER BY rank` 只要 0.10 ms——贵的是给每行打分，不是匹配。先取 `id`/`rank`，再按 id 批量回表。
- **跨模型扫权重等于做了两个实验。** 能救 0.6B 模型的语义权重会毁掉 384 维模型。结论对「配置」下，不对「语义有没有用」下。
- **自己改代码会改变语料。** 任何「改动前后对比」必须固定语料，或做回退对照：同一二进制、同一份索引，只切换被测变量。

### 6.3 指标变化必须归因

给至少一项排除性证据，不能推断。可用手段：同一索引上新旧 SQL 对拍；同一二进制重复运行确认属时间噪声（`git_cochange.weight` 受 `SystemTime::now()` 影响）；回退被测改动后重跑，确认指标回到原位。

## 7. 交付要求

完成后在回复中给出：

1. **改动清单**：文件路径 + 每个文件改了什么（一句话）。
2. **验证输出**：实际执行的命令与关键输出行。
3. **指标影响**：无影响写「逐位一致」；有影响附归因证据。
4. **回滚方式**：一条可执行命令。
5. **未完成与风险**：明确列出没做的事，不用「后续可优化」含糊带过。

禁止：未验证就声称「已修复」「已优化」；用时间噪声解释没查清的变化；删了东西却不说删了什么、为什么安全。

## 8. 不变式

违反任一条即为缺陷，不是风格问题。改相关代码前先读对应守卫测试。

1. **任何改动索引的路径都必须 bump revision。** 包括 `sync_now`——它历史上清了缓存却没 bump，导致显式同步后仍返回旧结果。由 `test_cached_reply_is_dropped_when_the_file_changes`、`test_sync_now_advances_synced_revision_without_triggering_redundant_refresh` 钉住。
2. **缓存键用调用方传入的原始 `mode`，不用规范化后的值。** 未知 mode 会回退 hybrid 并在回复前加 `@note`；若用规范化值做键，这条提示会存进 `hybrid` 槽位，再被合法 hybrid 查询复读。由 `test_unknown_search_mode_is_reported_and_falls_back` 钉住。
3. **索引脏（`dirty` 非空）时不得缓存回复。** 陈旧横幅与时间相关，无法重放；被缓存的横幅会比事实活得更久。
4. **存在但解析失败的配置文件：报错并保持字节不变。** 不要 `unwrap_or_default()` 后写回，那会静默抹掉用户全部设置。由 `test_unparseable_config_is_refused_not_overwritten` 钉住。
5. **两条嵌入路径都必须走 `format_chunk_for_embedding_scoped`**（旧 `format_chunk_for_embedding` 保留为委托空 scope 的兼容入口）：冷启动索引与增量 outbox 抽取。两者不一致时，两批向量落在不同空间，相似度退化成噪声。由 `test_unembedded_and_outbox_emit_identical_embedding_text` 钉住。
6. **改 DDL 必须 bump `CURRENT_SCHEMA_VERSION`。** 版本不匹配是硬错误并提示 `index --force`；静默按旧布局读取只会产出错误答案，而不是失败。
7. **诊断工具不得产生状态。** `doctor` 以只读方式打开数据库，向上找最近的已存在目录做写探测，而不是 `create_dir_all`——它不能在只被要求「看一眼」的仓库里留下空 `.local-ace/`。
8. **缓存与快路径必须是分数中性的。** 把 Hit@5 挪动的性能改动，本质是检索改动披了性能外衣。跑 `bench recall`，指标应逐位一致。
9. **工作区根必须校验。** `/`、`/usr`、`~`、`~/Desktop`、`~/Downloads` 一律拒绝；无标记目录需 `--allow-unmarked-root`。别放宽：这个二进制会在被指向的任何位置旁边写数据库。
10. **walk 无变化时 reconcile 不得写库。** 逐文件 `stat` 之后若既无候选文件也无消失路径，必须在开写事务前返回；不许再补一句「顺手清理」的 DML。旧实现依赖「零行 `DELETE` 不脏页」才碰巧不落盘，这种巧合是缺陷的温床。由 `test_a_reconcile_that_finds_no_change_writes_nothing` 钉住（该测试同时比较 db/WAL 字节与临时表数量）。
11. **watcher 的停止信号必须与唤醒同锁。** `Stopping` 标志和 `pending` 队列在同一把 `Mutex` 下，`signal_stop` 持锁置位并 `notify_all`；工作线程的等待是 deadline 有界的 `Condvar::wait_timeout`，deadline 取「重试退避」与「周期全量对账」（`sync.full_stat_reconcile_secs`，默认 300s，0 关闭）两者的最小值——周期对账兜底平台 backend 停止投递事件时的静默丢失，且不得引入第二条会独立 reconcile 的线程。拆开写就留下「检查完状态、还没进入 wait」的窗口，超时则把丢唤醒伪装成变慢。事件路径的前缀剥离要同时试 `root` 与 `root.canonicalize()`：平台上报的是解析后路径，`$TMPDIR`、`/tmp` 这类符号链接会让事件**静默全丢**且没有任何报错。由 `test_stop_does_not_wait_for_a_poll_interval`、`test_a_change_wakes_a_waiting_worker`、`test_a_full_stat_reconcile_runs_without_any_file_event` 钉住。

## 9. 一次查询的流转

```
索引侧：walk(ignore) → tree-sitter 解析 → 分块（按字符预算，对齐符号边界）
        → 解析调用边（L0 SCIP 1.00 → L1 import 0.95 → L2 同文件 0.90
          → L3 接收者/类型 0.85 → L4 全局唯一 0.75 → L5 消歧 0.40）
        → SQLite（chunks、chunks_fts、edges、embedding_cache）→ outbox → 嵌入

服务侧：MCP 调用 → WorkspaceSession（每工作区一个）
        → sync_if_revision_changed（watcher 是否 bump 过 revision）
        → 检索：FTS5 + 符号图（配置 provider 时加向量索引）
        → 按查询形状选权重的 RRF 融合，语义占比受上限约束
        → packer 渲染 peek（≤600 token）或 full（≤4000 token）
```

后台 watcher 线程在文件变化时执行 reconcile 并 bump revision。所有以 revision 为键的缓存（搜索回复、related-files 图、向量索引）都挂在这个计数器上。

## 10. 常用命令

```bash
cargo build                                # 开发构建
cargo build --release                      # 默认特性 = 纯 Rust RTen 嵌入，自包含
cargo test --workspace                     # 全量测试；热态约 3 秒
cargo clippy --workspace --all-targets     # 必须零警告，这是底线不是目标

cargo run -- index --root .                # 增量 reconcile；--force 删库重建
cargo run -- serve                         # stdio MCP 服务
cargo run -- doctor                        # 完整性、可写性、钩子、嵌入延迟
cargo run -- setup --client all --semantic on
cargo run -- bench recall --root .         # 30 目标 × 中英各一句的 Hit@5 / MRR / nDCG@10
cargo run -- bench hot --root .            # 回表、快路径、查询 LRU 微基准
cargo run -- import-scip <dump.scip> --root .
```

## 11. 已知缺口

| 缺口 | 影响 | 处置 |
|---|---|---|
| CI 门禁与本地自验 | 已配置 remote `origin`（`https://github.com/jonntd/local-ace.git`）及 `.github/workflows/ci.yml`；推送前仍须在本地跑通 §6.1 同组命令 | 不得因「CI 会兜底」省略本地验证 |
| 语义检索默认关闭（`embedding.provider = "disabled"`） | 向量通道及其约 2700 行开箱不运行；小模型（MiniLM 384 维）路线已实测 SLO 内可用（180k 块：serve 稳态 267.1 MiB、peek P95 77.6 ms、语义首开一次性 43 min），质量混合（EN +0.069 Hit@5 / MRR −0.075，ZH 持平——模型无中文）；0.6B 级模型 serve 恒超 2× SLO 且全量嵌入 ~18 h | 保持显式 opt-in；`doctor` 与 `index` 各打一行提示；模型选型（bge-small / 代码专用）为调优轴，见 `docs/perf-analysis.md` §13 |
| Tier B 驻留内存随维数线性（`ann_tier_b.rs` 全量堆驻留，非 mmap） | 180k 块实测：384 维稳态 268.7 MiB ✓（真实 MiniLM 嵌入复验 267.1 MiB ✓，含模型驻留）但加载瞬态峰值 424–473 MiB 超 350 MB SLO；1024 维稳态 531.5 MiB ✗；0.6B 模型 serve 714.7 MiB ✗ 且查询嵌入 48 ms | 见 `docs/perf-analysis.md` §12–§13；修法（流式/mmap 加载、加载窗预算 carve-out、维数约束、SLO 修订）均动 §8 不变式相邻行为或 PRD，须维护者裁定后立项 |
| 未解析调用边仍在 `edges` 里（`dst_symbol_id IS NULL`），本仓库约占 85% | 6 个 COUNT 查询耗时偏高；删掉可 0.85 ms → 0.11 ms | 前提是先把 `doctor` 的 `edges_bare_resolvable` 改成 reconcile 期计数器 |
| `tools/ace_playground.py` 被 `.git/info/exclude` 排除 | 换机器或重新 clone 会丢 | 移入版本控制或删除 |
| 大文件流式解析不存在：10 MB 单文件实测峰值 RSS 601 MB；纯文本对照 158 MB 已超 PRD §1.4 的 150 MB | 大文件内存边界不达标 | 已按 `docs/adr-0002-large-single-file-limit.md` 裁定：维持默认 1 MiB 边界，不推流式解析 |
