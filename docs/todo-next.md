# Local-ACE 架构接手待办清单（IDE 派单版）

> 适用范围：供 Cursor / Claude Code / Windsurf / Codex 等 AI 编码助手逐项认领执行。  
> 使用方式：**每次只派 1 项（如“执行 T4”）**，不要一次让 IDE 同时改多项。

## 通用前置约束（每项必守）

动手前先读项目根目录 `AGENTS.md`，严格遵守其中 §3 职责边界与 §8 不变式：

- 每次只改当前任务涉及的文件，不顺手格式化无关文件（避免 CRLF/LF 噪音）。
- 不修改 `crates/ace-cli/src/bench.rs` 中的评测 ground truth。
- 不删测试、不放宽断言、不在生产路径新增 `unwrap()` / `expect()`。
- 未经用户明确同意，不自动 `git commit` / `git push`。
- 涉及 `.github/workflows/ci.yml`、DDL / `CURRENT_SCHEMA_VERSION`、公开 API 签名、新增依赖或 MCP 工具面的改动，动手前先向用户确认。
- 每项改完必须在本地跑通以下门禁并贴出关键输出：
  ```bash
  cargo build --workspace --all-targets
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  ```

## P0：先整理现场

- [ ] **T1. 拆分并整理当前工作区未提交的 24 个修改文件**
  - **现状**：当前工作树堆积了 24 个修改文件（+3,877 / -961 行）与 8 个未跟踪项，横跨多个主题，且未配置 Git 远程仓库。
  - **要求**：先执行 `git status` 和 `git diff --stat --ignore-cr-at-eol`，与维护者确认后按主题拆成干净的提交（性能与 SIMD、Tier B 降级自愈、C/C++ `#include` 与边权重、配置与安全校验、panic 日志、文档），并确认是否绑定远端仓库。
  - **验收**：`git status` 干净，每笔提交后 `cargo test --workspace` 全绿。

- [ ] **T2. 统一 `bench recall` 与生产环境的 `enable_rerank` 默认值**
  - **文件**：`crates/ace-core/src/config.rs`、`crates/ace-cli/src/main.rs`、`AGENTS.md`
  - **现状**：`RetrievalConfig::default()` 中 `enable_rerank = true`，但 `main.rs` 中 `bench recall` 的 `--rerank` 默认是 `false`，导致基准跑分与生产默认行为不一致。
  - **要求**：固定同一份索引，分别以 `rerank=true` 和 `rerank=false` 运行 `cargo run -- bench recall --root .` 并记录 Hit@5 / MRR / nDCG@10 / P95；根据实测结果与维护者确认统一后的默认值（例如 `bench recall` 默认开启并提供 `--no-rerank`，或调整生产默认值），同步更新 `AGENTS.md` §11。
  - **验收**：生产默认配置与 `bench recall` 无参运行行为一致，交付对比数据。

- [ ] **T3. 同步更新过期文档，消除文档与代码的二次漂移**
  - **文件**：`docs/prd-audit-v2.3.md`、`docs/todo-p1-p2.md`
  - **现状**：两份文档中仍有多项标为“未实现”，但最新代码已落地（SIMD AVX2/NEON、`seek` O(1) 直读、`server.log` + panic hook、C/C++ `#include`、边权重与共变归一化、provider 白名单、Windows 根黑名单、Tier B 降级自愈）。
  - **要求**：逐项核对最新源码，将已实现的条目更新为已完成并标注准确文件与符号位置。
  - **验收**：文档状态与当前代码一致，无过期“未实现”误导项。

## P1：修复运行时稳定性缺陷

- [ ] **T4. 解除 MCP 启动与同步时 `drain_outbox` 对 stdio 主循环的同步阻塞**
  - **文件**：`crates/ace-cli/src/mcp_server.rs`（`WorkspaceSession::open`、`refresh_derived_state`、`drain_outbox`）
  - **问题**：`WorkspaceSession::open` 在单线程 stdio 循环中同步调用 `drain_outbox(..., usize::MAX)`。开启嵌入且存在大量待处理 chunk 时，会阻塞 MCP 响应数十秒至数分钟，导致 IDE 客户端超时断连。
  - **要求**：
    1. `WorkspaceSession::open` 不再无限量同步刷完 outbox，改为仅同步处理极小预算或交由后台线程渐进消费，确保首条 `tools/call` 不被卡住。
    2. 后台消费完成后，通过 `dirty.bump_revision()` 或 channel 通知会话刷新 `vec_index`，遵守 `AGENTS.md` §8-1。
    3. 会话关闭或 `roots/list_changed` 切换工作区时能干净停止后台线程，无线程泄漏。
  - **验收**：新增测试验证 outbox 积压时 `WorkspaceSession::open` 不被长时间阻塞；`cargo test --workspace` 全绿。

- [ ] **T5. 修复 Watcher 索引失败后文件永久停留在 `dirty` 状态的问题**
  - **文件**：`crates/ace-engine/src/sync/watcher.rs`（`spawn_background_watcher`）
  - **问题**：当 watcher 遇到瞬时错误（如 `SQLITE_BUSY`）导致 reconcile 失败时，虽然正确地保留了 `dirty` 标记，但循环随后直接回到无超时的 `ready.wait(st)`；如果没有新的文件变更事件，该文件会永久处于 dirty 状态，搜索缓存也会持续无法命中。
  - **要求**：
    1. 当 `committed == false` 时，记录需要重试的状态，在等待循环中改用 `Condvar::wait_timeout` 做指数退避重试（如 500ms → 2s → 5s，上限 30s），直到成功或收到 `stopping`。
    2. 正常无失败时仍保持无超时的 `Condvar::wait`，严格遵守 `AGENTS.md` §8-11（不得退化为轮询）。
  - **验收**：新增单测模拟首次 reconcile 失败，验证释放后无需新文件事件即可自动重试成功并清空 `dirty`；`test_stop_does_not_wait_for_a_poll_interval` 与 `test_a_change_wakes_a_waiting_worker` 继续通过。

## P2：拆解巨型文件与补齐门禁

- [ ] **T6. 拆分 `crates/ace-cli/src/mcp_server.rs`（2,085 行）**
  - **要求**：纯结构重构，拆为目录模块 `crates/ace-cli/src/mcp_server/`：
    - `mod.rs`（入口与 `run_stdio_server`）
    - `session.rs`（`WorkspaceSession`、双缓存、revision 同步、Tier B 轮询）
    - `tools.rs`（5 个 MCP 工具分发、参数校验、`static_tool_schemas`）
    - `reader.rs`（`read_symbol_body` / `read_symbol_slice` 与大纲渲染）
    - `logging.rs`（`server.log`、轮转、panic hook、UTC 时间戳）
  - **约束**：不改变任何对外行为、工具 schema、错误码或文本输出格式。
  - **验收**：`mcp_surface` 集成测试与 `cargo test --workspace` 全绿，clippy 零警告。

- [ ] **T7. 拆分 `crates/ace-engine/src/embed/local.rs`（1,814 行）**
  - **要求**：按后端拆为 `crates/ace-engine/src/embed/local/`：
    - `mod.rs`（`LocalEmbedder` 门面、池化与归一化）
    - `onnx_common.rs`（模型下载、microbatch 规划等公共逻辑）
    - `rten.rs`、`onnx.rs`、`candle.rs`（三套推理后端独立文件）
  - **验收**：默认特性与 `--no-default-features` 均编译通过，全量测试全绿。

- [ ] **T8. 统一换行符、开启格式化门禁并补齐 CI 特性检查（需维护者先批准）**
  - **文件**：`.gitattributes`、`.github/workflows/ci.yml`
  - **要求**：
    1. 单独一笔纯格式化提交：新增 `.gitattributes` 统一为 LF，执行 `cargo fmt --all`。
    2. 在 `.github/workflows/ci.yml` 增加 `cargo fmt --all -- --check` 与 `cargo check --workspace --no-default-features`。
  - **验收**：本地按 CI 逐字跑通全部步骤，零警告。

## P3：检索质量与大仓规模验证

- [ ] **T9. 为 L1 导入解析补齐真实项目配置映射**
  - **文件**：`crates/ace-engine/src/parse/resolver.rs`
  - **要求**：在 `CrateLayout` 之前增加配置映射层：支持 `tsconfig.json`（`baseUrl` + `paths` 别名，兼容带注释的 JSONC）、`Cargo.toml`（workspace members 与 `[lib] name`）、`go.mod`（`module` 前缀）；缺失或解析失败时静默回退到 `CrateLayout`。
  - **验收**：新增单测覆盖 TS `@/*` 别名、Go module 路径、Cargo 自定义 lib 名，均能以 L1（0.95）解析；本仓 L1 边数不下降。

- [ ] **T10. 将符号名匹配升级为独立召回通道**
  - **文件**：`crates/ace-engine/src/retrieval/pipeline.rs`、`crates/ace-engine/src/storage/sqlite.rs`
  - **问题**：当前 `sym` 仅对 FTS5 命中的前 40 条做乘性加权，未进入 FTS5 候选池的精确符号无法召回。
  - **要求**：增加独立的 SQL 符号名精确/前缀召回通道，作为第三路进入 RRF 融合。
  - **验收**：新增单测验证“FTS5 未命中前 40 但符号名精确匹配”可被召回；运行 `bench recall --root .` 并附归因数据。

- [ ] **T11. 建立中大型仓库压测基线（2,000+ 文件 / 20,000+ chunk）**
  - **原因**：Tier B 向量索引（20,000 chunk 触发）目前仅在单测覆盖，尚未在真实大仓验证内存与并发表现。
  - **要求**：在 ≥2,000 文件、≥25,000 chunk 的真实开源仓上实测冷启动 `index`、增量更新、Tier B 升/降档、后台重建 WAL 争抢、`bench hot` 与峰值 RSS，产出实测数据并决定是否需要为 Tier B 引入 mmap。
