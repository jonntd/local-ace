# ADR-0002：常规源码文件单文件解析上限维持 1 MiB，不强推 10 MB 单文件流式解析

- 状态：已采纳（2026-12）
- 决策范围：PRD §1.4（10 MB 单文件解析峰值 RSS ≤ 150 MB）、`WorkspaceConfig.max_file_bytes` 默认边界、`ace_symbol_outline` 大文件直读策略
- 关联：`docs/todo-p1-p2.md` §A12 / §B2、`docs/prd-audit-v2.3.md` §1.10 / §7.15、实现 `crates/ace-engine/src/sync/reconcile.rs`、`crates/ace-cli/src/mcp_server/helpers.rs`

## 背景

PRD v2.3 §1.4 将“10 MB 单文件解析峰值 RSS ≤ 150 MB”列为内存护栏，期望通过流式解析支撑超大单文件。A12 实测核查（`docs/todo-p1-p2.md` §A12）表明该指标与当前架构存在 4 倍差距，且默认配置早已将其绕开：

- 默认 `workspace.max_file_bytes = 1 MiB` 会直接跳过 10 MB 文件（跳过时峰值 RSS 仅 11 MB）；
- 临时放开限制（`LOCAL_ACE_WORKSPACE_MAX_FILE_BYTES=16777216`）后实测 10 MB 单文件：
  - Rust/AST 解析峰值 RSS **601 MB**（SLO 的 4×），耗时 3.63 s，切出 20,928 块；
  - 同时索引两份 10 MB 文件，峰值仅增至 605 MB（第二份增量 +32 MB），说明 601 MB 是 tree-sitter 整文件 AST 构树期间的瞬态内存；
  - 去除调用边提取的对照仍达 653 MB，排除边收集为主因；
  - 同样 10 MB 纯文本（完全不走 tree-sitter）对照峰值仍为 **158 MB**，已超过 150 MB SLO；
- 读取侧（`ace_symbol_outline` 按 `symbol_ids` 查源码）已在 B2 中改为 `SeekFrom::Start(start_byte)` + `read_exact` 的 O(1) 字节直读，不再把整文件拉入内存。

继续在 PRD 中保留“10 MB 单文件解析 ≤ 150 MB”的承诺，只会让评审基准与真实实现长期脱节。

## 决策

**采纳选项 A：明确产品索引边界为常规源码文件（`≤ 1 MiB`，可由 `workspace.max_file_bytes` 显式放宽），默认跳过超大/生成单文件；不立项改造分段/流式 tree-sitter 解析器（否决选项 B）。**

## 理由

1. **纯文本对照已超 SLO，单靠流式 tree-sitter 也无法达标。** 即使不构造语法树，10 MB 单文件切块 + SQLite 批量写入 + FTS5 词条构建本身的峰值已达 158 MB；要硬压进 150 MB，必须同时重写文件读取、分段 AST、流式切块与增量事务，复杂度与收益严重失衡。
2. **10 MB 单文件几乎都是生成物或打包产物，本身不应进入语义检索。** 典型 10 MB 单文件是 minified JS bundle、protobuf/OpenAPI 生成代码、SQL dump 或内嵌静态数据；将其切出 20,000+ 块塞入 FTS5 和向量索引，只会污染召回排序、抬高 Tier B 升档压力，对代码理解毫无帮助。
3. **直读路径已完成 O(1) 化，边界清晰。** B2 已将 `read_symbol_slice` 改为 `seek` + `read_exact`，即使未来用户主动调高 `max_file_bytes`，查询单符号源码也不会触发整文件读入。
4. **保持默认配置诚实可配置。** `workspace.max_file_bytes` 默认 1 MiB 保护常规开发机内存；确有超大源码需求的用户可通过配置项或环境变量 `LOCAL_ACE_WORKSPACE_MAX_FILE_BYTES` 主动放开，并明确知晓内存成本。

## 后果与修正

- **PRD 修正**（AGENTS §3-B-7，待维护者批准后执行）：将 PRD §1.4 中“10 MB 单文件解析峰值 RSS ≤ 150 MB”调整为“常规源码文件上限默认 `1 MiB`（`workspace.max_file_bytes`），超大/生成单文件默认跳过以保护内存与召回质量”，并引用本 ADR。
- **不变量保留**：小仓（≤35 MB）、中仓（≤150 MB）、大仓（≤350 MB）稳态 RSS SLO 及 `read_symbol_slice` O(1) 字节直读契约不变。
- **重新评估的触发条件**：若真实目标语言出现普遍超过 1 MiB 且必须索引的手写源码文件（非生成物），再按“按顶层声明分段解析 + 分批提交事务”立项独立方案，并在 10 MB 真实语料上实测验证 RSS。
