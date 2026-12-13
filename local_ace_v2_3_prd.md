# Local-ACE (Rust v2.3) 工程级产品需求与详细技术规格书（Implementation-Ready PRD）

> **文档定位**：本规格书面向直接编码与工程交付（可直接作为研发团队或 AI 编程代理的架构蓝图），完整定义 Local-ACE 的产品边界、配置契约、SQLite SSOT Schema 与触发器、解析/分词/图谱/检索算法、并发线程模型、MCP 线缆格式、跨平台装配与原生 Hook、安全基线以及双层防自嗨评测体系。

| 文档属性 | 规格定义 | 
| ----- | ----- | 
| **产品名称** | Local-ACE（Local Augment-class Context Engine） | 
| **文档版本** | v2.3（RTen 默认化修订版；在 v2.2 工程落地版基础上引入纯 Rust 本地推理默认后端） | 
| **交付形态** | 全平台单静态二进制 CLI + 本地 MCP Server（`local-ace` / `local-ace.exe`，含 Linux musl） | 
| **MCP 协议基线** | MCP `2026-07-28` 规范（手写 `stdio` JSON-RPC 实现，依赖选型见 §10.1），首版仅开放 `stdio` 传输 | 
| **核心技术栈** | 手写 stdio JSON-RPC + `rusqlite (bundled)` + `tree-sitter` + 手写 Protobuf 解析（SCIP）+ `gix` + 内存 f16 精确 SIMD（大仓按需升档自研 f16 分区索引，见 ADR-0001）+ `RTen`（v2.3 起为默认内嵌本地 CPU 推理引擎）；替代选型见 §10.1 | 
| **核心设计铁律** | 单 SQLite SSOT 零漂移；永不私自拉起实时 LSP；5 工具静态门面锁死 Prompt Cache；本地推理默认内嵌纯 Rust RTen 引擎，C++ ML 运行时（ONNX Runtime/CUDA）一律剥离至显式 feature | 

## 1. 产品定位、高 ROI 边界与硬性 SLO

### 1.1 产品定位

Local-ACE 是一款**零外部数据库、完全本地运行、亚百毫秒响应**的代码库上下文与结构导航 MCP 引擎。它在核心体验上对标 Augment Context Engine 与 `godsagent-ace`（跨文件语义检索、符号大纲、引用追踪、关联文件、自动识别根目录与增量同步），同时彻底消除云端服务的源码隐私红线、Python/Node 运行时环境碎片化、实时 LSP 内存泄漏与多存储引擎同步漂移。

### 1.2 明确聚焦的三类高 ROI 场景

结合 2026 年下半年行业范式回调（Cursor 3.12 移除云端向量索引、前沿推理模型原生 Grep 能力跃升），Local-ACE 放弃“万物皆向量”的粗放定位，聚焦于纯 Grep 无法高效解决的三类高净值场景：

1. **概念与命名失配的冷启动定位**：支持中英文自然语言描述定位抽象实现，兼顾中端/高性价比模型显著降本增效。

2. **中大型仓库跨文件调用链与爆炸半径分析**：用单次结构图谱与个性化 PageRank 查询替代“Grep 命中数十文件后逐个读整文件”的上下文污染。

3. **跨会话结构记忆与 Git 决策溯源**：零 LLM 成本提取历史 `fix` / `revert` / `refactor` / `breaking` 提交摘要，补齐静态代码缺失的“为何如此修改”维度。

### 1.3 明确非目标（Non-Goals，严防过度设计）

* **Phase 1 不做三引擎并行同步**：常规仓库（$< 20{,}000$ 代码块）严禁引入 Tantivy/USearch/Outbox，单 SQLite 承担全部持久化与检索。

* **永不运行时拉起实时 LSP 进程**：杜绝数 GB 内存泄漏、激活超时与僵尸进程；编译器级精度统一由 `local-ace import-scip` 离线导入获得。

* **默认发布包不捆绑 C++ ML 运行时 / 任何模型权重**：ONNX Runtime、CUDA/cuDNN 栈与 Candle 等重型依赖一律剥离至显式 opt-in feature（`local-onnx` / `local-onnx-cuda` / `local-candle`）。本地 CPU 推理由内嵌的 100% 纯 Rust RTen 引擎承担（默认 feature `local-rten`，约 +5 MB）：RTen 自带跨 ISA 运行时分派 SIMD，不存在 musl / Intel Mac / 无 AVX2 CPU 的兼容断层，且可用 `--no-default-features` 整体剥离。

* **不暴露冗余工具与长提示词**：固定 5 工具静态门面，总 Schema 体积严控在 $1{,}500$ Tokens 以内；装配指引严格控制在 $15$ 行以内。

### 1.4 分规模硬性性能与资源 SLO

| 仓库规模档位 | 典型体量 | 冷启动解析耗时（不含远程向量化） | 单文件增量同步耗时 | `peek` 查询 P95 延迟 | 常驻内存 RSS 上限 | 存储层级 | 
| ----- | ----- | ----- | ----- | ----- | ----- | ----- | 
| **小型仓** | $< 500$ 文件 / $< 3{,}000$ 块 | $\le 500\text{ ms}$ | $\le 40\text{ ms}$ | $\le 15\text{ ms}$ | $\le 35\text{ MB}$ | Tier A（单 SQLite + 内存 f16 SIMD） | 
| **中型仓** | $2{,}000$ 文件 / $\approx 12{,}000$ 块 | $\le 3\text{ s}$ | $\le 150\text{ ms}$ | $\le 35\text{ ms}$ | $\le 80\text{ MB}$ | Tier A（单 SQLite + 内存 f16 SIMD） | 
| **大型仓（Phase 2）** | $30{,}000$ 文件 / $\approx 150{,}000$ 块 | $\le 45\text{ s}$ | $\le 400\text{ ms}$（大仓图更新 $\le 4\text{ s}$） | $\le 80\text{ ms}$ | $\le 350\text{ MB}$ | Tier B（SQLite SSOT + 自研 f16 分区索引，见 ADR-0001） | 

* **单二进制体积**：默认静态发行包（含 Linux musl）严格控制在 $18\text{–}25\text{ MB}$（v2.3 起默认内嵌 RTen 引擎，Windows MSVC 实测 $22.1\text{ MB}$，仍在 SLO 区间内）。

* **大文件内存边界**：常规源码单文件解析上限默认 $1\text{ MiB}$（`workspace.max_file_bytes`，超大/生成单文件默认跳过以保护内存与召回质量），单符号源码直读走 O(1) 字节偏移寻址（见 ADR-0002）。

## 2. 系统架构、工作区解析与 3-Crate 工程结构

### 2.1 四层多视图分层架构

系统自上而下解耦为四个严格分层的职责域，侧边挂载可热插拔的嵌入提供者（Embedding Provider）插槽——v2.3 起该插槽默认由内嵌纯 Rust RTen 后端填充（见 §6.4），确保无 API Key 或完全断网时词法与结构图谱能力仍 100% 可用，且本地语义检索开箱即用：

1. **第一层：AI 代理接入与装配层（Interface & Harness Layer）**

   * stdio JSON-RPC 服务门面：仅注册 5 个静态不变的核心 MCP 工具，支持通过 `--root` 或 MCP `roots/list` 自动识别工作区根目录。

   * `local-ace setup` 自动装配器与 `local-ace hook pre-grep` 跨平台原生钩子。

2. **第二层：多视图路由与上下文精炼层（Retrieval & Refinement Layer）**

   * 混合查询路由器：并行调度确定性正则/字面搜索、FTS5+CJK 词法检索、可选语义向量检索与符号图谱查询。

   * 后处理与压缩管线：意图分类动态权重 → 加权 RRF 融合 → 受控 1-Hop 图扩展 / 个性化 PageRank → 覆盖率感知贪心装箱 → 两段式 `peek` / `full` 输出裁剪 → 响应级路径前缀表压缩。

3. **第三层：三层保鲜与多源解析层（Sync & Analysis Layer）**

   * 三层本地保鲜器：防抖文件监听 + 脏窗口期单文件陈旧横幅（Staleness Banner） + 启动/重连 mtime/size/blake3 追赶对账。

   * 多源分析器：Tree-sitter 流式提取 + 按符号边界切块 + 6 级置信度调用消歧 + 离线 `index.scip` 边融合 + 零 LLM 成本 `gix` Git 决策溯源。

4. **第四层：分层嵌入式本地存储底座（Tiered Storage Layer）**

   * **Tier A（默认，有效块数** $< 20{,}000$**）**：单文件 SQLite（WAL 模式）承载文件元数据、符号与调用图、预分词 FTS5（含零体积 CJK）、`blake3` 内容指纹 f16 向量缓存；查询时直接内存精确 SIMD 余弦扫描（召回率 $1.000$，零建图耗时，单文件 ACID）。

   * **Tier B（Phase 2 自动升档，有效块数** $\ge 20{,}000$**）**：SQLite 仍为 SSOT，按需激活自研 f16 分区索引（`.local-ace/ann_tier_b.bin`：球面 k-means 分区 + top-P 质心探测 + 分区内精确 f16 重排；不引入 USearch/Tantivy，理由与再评估触发条件见 ADR-0001），配合 `outbox_events` 实现崩溃自愈与零漂移同步。

### 2.2 工作区根目录解析与 Monorepo 策略

`local-ace serve` 启动时按以下优先级确定 `workspace_root`：

1. CLI 显式传入 `--root <path>`；

2. 宿主客户端通过 MCP 协议握手后响应的 `roots/list` 首个合法 `file://` URI；

3. 当前进程工作目录 `std::env::current_dir()` 向上回溯至最近包含 `.git` 或项目清单的目录。

* **动态根目录变更**：监听 MCP `notifications/roots/list_changed`，若宿主切换了工作区且新路径通过安全校验，则平滑关闭旧 `Watcher` 与 `SqliteStore` 并热切换至新工作区索引库。

* **根目录硬安全拦截**：绝对禁止索引 `/`、`/usr`、`/etc`、`/var`、`/tmp`、`/System`、`/Applications`、`C:\`、`C:\Windows`、`C:\Program Files`、`$HOME` / `%USERPROFILE%` 根目录本身以及桌面/下载目录。命中黑名单直接返回 `[ERR_FORBIDDEN_ROOT]`。

### 2.3 3-Crate Cargo Workspace 结构

```
local-ace/
├── Cargo.toml                      # Workspace 定义、统一依赖锁与 release 体积裁剪 profile
├── crates/
│   ├── ace-core/                   # 零重型 IO 依赖：领域模型、配置、错误、脱敏与压缩
│   │   └── src/
│   │       ├── config.rs           # TOML/ENV 加载、目录黑名单、供应商批处理上限覆盖
│   │       ├── model.rs            # FileRecord, Chunk, Symbol, Edge, SearchResult, DecisionCommit
│   │       ├── compression.rs      # 响应级公共路径前缀压缩（@dirs）与轻量 Token 估算
│   │       ├── sanitizer.rs        # 远程 Embedding 前的高熵密钥/凭证正则脱敏
│   │       ├── text.rs             # CJK/标识符判定等共享文本工具
│   │       └── error.rs            # 统一结构化错误码（thiserror）
│   ├── ace-engine/                 # 核心引擎：存储、解析、图谱、保鲜、检索、嵌入、SCIP、Git
│   │   └── src/
│   │       ├── storage/
│   │       │   ├── sqlite.rs       # 单写者 + 只读连接、DDL 迁移、FTS5/BM25 查询、单事务原子更新
│   │       │   ├── simd.rs         # f16 解包与 AVX2/NEON/标量自适应精确余弦扫描
│   │       │   └── ann_tier_b.rs   # Phase 2 规模阈值检测、自研 f16 分区索引升档与 Outbox 自愈
│   │       ├── parse/
│   │       │   ├── ast.rs          # Tier 1 七语言静态语法注册、流式符号/导入/调用提取
│   │       │   ├── chunker.rs      # 按符号边界对齐的字符预算切块 + 生成文件识别
│   │       │   ├── tokenizer.rs    # CodeTokenizer（驼峰/下划线双轨）+ 零体积 CJK N-gram(1,2)
│   │       │   ├── glossary.rs     # 中英代码术语表（CJK 查询扩展）
│   │       │   ├── import_maps.rs  # tsconfig paths / Cargo.toml / go.mod 配置映射（L1 前置）
│   │       │   └── resolver.rs     # 跨语言路径别名解析 + 6 级置信度调用消歧
│   │       ├── sync/
│   │       │   ├── watcher.rs      # notify 防抖监听 + DashMap 脏文件窗口追踪
│   │       │   └── reconcile.rs    # 启动/重连 mtime+size+blake3 追赶对账 + 准入过滤状态机 + 悬空边重连
│   │       ├── embed/
│   │       │   ├── client.rs       # OpenAI 兼容 HTTP / Ollama 客户端 + 滑窗加权池化
│   │       │   └── local.rs        # 三后端条件编译分发：rten_impl（默认）> onnx_impl（ORT/CUDA）> candle_impl；onnx_common 共享模型解析与微批管线
│   │       ├── git/
│   │       │   └── scanner.rs      # gix 纯 Rust 零 LLM 成本决策提交提取与共变衰减统计
│   │       ├── graph/
│   │       │   ├── pagerank.rs     # 符号依赖图 + Git 共变个性化 PageRank
│   │       │   └── scip_import.rs  # 手写 Protobuf 解析（SCIP dump 格式）与高置信度边融合
│   │       └── retrieval/
│   │           ├── pipeline.rs     # 意图分类、多通道召回（lex/sym/sem）、动态加权 RRF、embed 并行调度
│   │           ├── hop.rs          # 受控 1-Hop 图扩展（top-3 种子 + 衰减 + 扩容量上限）
│   │           └── packer.rs       # 覆盖率感知贪心装箱与 peek/full 裁剪
│   └── ace-cli/                    # 二进制入口：stdio JSON-RPC 服务 + CLI + setup + hook + bench
│       └── src/
│           ├── main.rs             # clap 路由（serve / index / setup / import-scip / hook / bench / doctor）
│           ├── mcp_server.rs       # 手写 stdio JSON-RPC 极简 5 工具静态门面（含 O(1) 直读）
│           ├── setup.rs            # 多客户端配置探测、可逆块写入、Hook 注册
│           ├── hook.rs             # 跨平台原生 local-ace hook pre-grep 实现
│           └── bench.rs            # 双层离线评测器（SCIP F1、7 步增量压测、防作弊召回评测）

```

## 3. 完整配置契约（`local-ace.toml` 与环境变量）

### 3.1 配置加载优先级（由高到低）

1. CLI 命令行显式参数（如 `--root`、`--no-embed`）

2. 环境变量（统一前缀 `LOCAL_ACE_*`，如 `LOCAL_ACE_API_KEY`、`LOCAL_ACE_STORAGE_LOCATION`）

3. 仓库级配置文件：`<repo_root>/.local-ace/config.toml`

4. 用户全局配置文件：`~/.config/local-ace/config.toml`（Windows 为 `%APPDATA%\local-ace\config.toml`）

5. 代码内置默认值

### 3.2 完整 `config.toml` 规范与默认值

```
[workspace]
# "local" (<repo>/.local-ace/index.db) | "cache" (~/.cache/local-ace/<sha256_prefix>/index.db)
storage_location = "local"
auto_git_exclude = true           # 自动向 .git/info/exclude 写入 .local-ace/
max_file_bytes = 1048576          # 1 MiB 单文件 AST 解析体积上限
max_line_chars = 8192             # 拦截压缩 JS / 单行超大 JSON
extra_ignore_globs = ["**/fixtures/**", "**/snapshots/**"]

[sync]
debounce_ms = 1800                # OS 文件监听防抖合并窗口
stale_banner_grace_secs = 30      # 脏标记触发 Staleness Banner 的宽限期
reconcile_threads = 0             # 0 = 自动取 CPU 核心数一半（最小 2 最大 8）

[chunking]
min_non_ws_chars = 120
target_non_ws_chars = 1400
max_non_ws_chars = 2200
fallback_overlap_lines = 8

[embedding]
# "disabled" | "openai_compat" | "ollama" | "local"
# "local" 的具体推理后端由 Cargo feature 决定（默认 local-rten，
# 可显式启用 local-onnx / local-onnx-cuda / local-candle 覆盖，优先级见 §6.4）
provider = "disabled"
base_url = "https://api.openai.com/v1"
api_key_env = "LOCAL_ACE_API_KEY"
model = "text-embedding-3-small"
dimensions = 0                    # 0 = 首次响应自动探测并锁定写入 meta_state
max_input_chars = 6000            # 超过则触发滑窗加权池化，绝不截断语法块
sliding_window_overlap_ratio = 0.15
max_batch_size = 32
max_batch_chars = 60000           # 可按供应商覆写（如硅基流动设为 30000）
max_concurrency = 4
timeout_secs = 20
sanitize_secrets = true           # 远程发送前强制高熵密钥与凭证脱敏

[retrieval]
rrf_k = 60.0
default_top_k = 20
max_chunks_per_file = 3
default_peek_tokens = 600
default_full_tokens = 4000
enable_path_compression = true
# 阶段三开关：rerank 默认开启（受控 bench 实测 Hit@5 +0.224，dev 与 serve 同值）；
# query decomposition 默认关闭
enable_query_decomposition = false
enable_rerank = true

[storage_tier]
upgrade_chunk_threshold = 20000   # 带迟滞区间防止临界点反复抖动
downgrade_chunk_threshold = 15000

[git]
enabled = true
max_commits_scan = 1000
max_files_per_cochange_commit = 30
cochange_half_life_days = 90.0

```

## 4. 核心存储设计：SQLite SSOT 完整契约与分层升档协议

### 4.1 连接模型与 Pragma 基线

* **单写者 + 多读者模型**：

  * 写连接：全局唯一 `WriteConnection` 运行在专属同步线程，经 `tokio::sync::mpsc` 接收写命令；配置 `PRAGMA journal_mode = WAL;`、`PRAGMA synchronous = NORMAL;`、`PRAGMA foreign_keys = ON;`、`PRAGMA temp_store = MEMORY;`、`PRAGMA cache_size = -16000;`、`PRAGMA busy_timeout = 5000;`。

  * 读连接池：2–4 个只读连接（`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON`），MCP 工具并发查询完全不阻塞后台写索引。

* **原子文件更新事务**：单文件重新索引必须在单个 `BEGIN IMMEDIATE ... COMMIT` 事务内完成，确保任意时刻读取到的文件、符号、代码块、FTS5 与边表状态严格一致。

### 4.2 完整 DDL 与 FTS5 自动同步触发器

```
-- 0. 迁移版本与系统状态
CREATE TABLE IF NOT EXISTS meta_state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- 1. 文件表（唯一路径，级联删除所有下游产物）
CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    rel_path TEXT NOT NULL UNIQUE,           -- 统一 '/' 分隔相对路径
    language TEXT NOT NULL,                  -- 'rust'|'typescript'|'tsx'|'javascript'|'python'|'go'|'java'|'cpp'|'c'|'text'|'ignored'
    size_bytes INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    content_hash BLOB NOT NULL,              -- 32B blake3
    status TEXT NOT NULL DEFAULT 'ready',    -- 'ready' | 'empty_ready' | 'skipped_large' | 'skipped_generated'
    line_count INTEGER NOT NULL DEFAULT 0,
    indexed_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_files_status ON files(status);

-- 2. 符号表（树形层级 + 字节偏移 O(1) 直读 + 可选 SCIP 锚点）
CREATE TABLE IF NOT EXISTS symbols (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    parent_symbol_id INTEGER REFERENCES symbols(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    kind TEXT NOT NULL,                      -- 'module'|'class'|'struct'|'interface'|'trait'|'enum'|'function'|'method'|'const'|'type_alias'
    signature TEXT NOT NULL,                 -- 归一化单行签名（最大 240 字符）
    visibility TEXT NOT NULL DEFAULT 'unknown', -- 'public'|'private'|'internal'|'unknown'
    start_line INTEGER NOT NULL,             -- 1-based inclusive
    end_line INTEGER NOT NULL,               -- 1-based inclusive
    start_byte INTEGER NOT NULL,             -- 0-based inclusive UTF-8 byte offset
    end_byte INTEGER NOT NULL,               -- 0-based exclusive UTF-8 byte offset
    arity INTEGER,                           -- 参数个数（用于 L5 消歧剪枝）
    scip_symbol TEXT                         -- SCIP 规范全局符号串
);
CREATE INDEX IF NOT EXISTS idx_symbols_file ON symbols(file_id);
CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name);
CREATE INDEX IF NOT EXISTS idx_symbols_qname ON symbols(qualified_name);
CREATE INDEX IF NOT EXISTS idx_symbols_scip ON symbols(scip_symbol) WHERE scip_symbol IS NOT NULL;

-- 3. cAST 代码块表
CREATE TABLE IF NOT EXISTS chunks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    primary_symbol_id INTEGER REFERENCES symbols(id) ON DELETE SET NULL,
    rel_path TEXT NOT NULL,                  -- 冗余供 FTS5 外部内容表直读
    symbol_name TEXT NOT NULL DEFAULT '',    -- 冗余供 FTS5 外部内容表直读
    chunk_hash BLOB NOT NULL,
    content_only_hash BLOB NOT NULL,         -- 纯内容 blake3，跨文件移动/回滚复用向量缓存
    start_line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    start_byte INTEGER NOT NULL,
    end_byte INTEGER NOT NULL,
    non_ws_chars INTEGER NOT NULL,
    content TEXT NOT NULL,
    pretokenized TEXT NOT NULL               -- CodeTokenizer + CJK N-gram(1,2) 空格分隔词项流
);
CREATE INDEX IF NOT EXISTS idx_chunks_file ON chunks(file_id);
CREATE INDEX IF NOT EXISTS idx_chunks_content_hash ON chunks(content_only_hash);

-- 4. FTS5 外部内容全文表 + 强一致触发器
CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
    rel_path,
    symbol_name,
    pretokenized,
    content='chunks',
    content_rowid='id',
    tokenize='unicode61 tokenchars ''_'''
);

CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks BEGIN
    INSERT INTO chunks_fts(rowid, rel_path, symbol_name, pretokenized)
    VALUES (new.id, new.rel_path, new.symbol_name, new.pretokenized);
END;

CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
    INSERT INTO chunks_fts(chunks_fts, rowid, rel_path, symbol_name, pretokenized)
    VALUES ('delete', old.id, old.rel_path, old.symbol_name, old.pretokenized);
END;

CREATE TRIGGER IF NOT EXISTS chunks_au AFTER UPDATE ON chunks BEGIN
    INSERT INTO chunks_fts(chunks_fts, rowid, rel_path, symbol_name, pretokenized)
    VALUES ('delete', old.id, old.rel_path, old.symbol_name, old.pretokenized);
    INSERT INTO chunks_fts(rowid, rel_path, symbol_name, pretokenized)
    VALUES (new.id, new.rel_path, new.symbol_name, new.pretokenized);
END;

-- 5. 内容寻址 f16 向量缓存
CREATE TABLE IF NOT EXISTS embedding_cache (
    content_only_hash BLOB NOT NULL,
    model_id TEXT NOT NULL,
    dim INTEGER NOT NULL,
    vector_f16 BLOB NOT NULL,                -- L2 归一化后的小端序 IEEE 754 f16 数组（dim * 2 字节）
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (content_only_hash, model_id)
);

-- 6. 导入与路径映射表（支撑 L1 精确消歧与重命名后重连）
CREATE TABLE IF NOT EXISTS imports (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    raw_specifier TEXT NOT NULL,
    resolved_file_id INTEGER REFERENCES files(id) ON DELETE SET NULL,
    imported_name TEXT NOT NULL,             -- '*' 表示通配导入
    local_alias TEXT NOT NULL,
    is_reexport INTEGER NOT NULL DEFAULT 0,  -- 1 表示 export { x } from '...' / pub use
    line INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_imports_file ON imports(file_id);
CREATE INDEX IF NOT EXISTS idx_imports_resolved ON imports(resolved_file_id);

-- 7. 跨文件结构边表
CREATE TABLE IF NOT EXISTS edges (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    src_file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    src_symbol_id INTEGER REFERENCES symbols(id) ON DELETE CASCADE,
    dst_file_id INTEGER REFERENCES files(id) ON DELETE SET NULL,
    dst_symbol_id INTEGER REFERENCES symbols(id) ON DELETE SET NULL,
    dst_name_hint TEXT NOT NULL,
    receiver_hint TEXT,
    call_arity INTEGER,
    edge_kind TEXT NOT NULL,                 -- 'calls'|'imports'|'implements'|'extends'|'references'|'reexports'
    call_line INTEGER NOT NULL,
    confidence REAL NOT NULL,                -- 0.40 ~ 0.95 (AST) 或 1.00 (SCIP)
    source TEXT NOT NULL                     -- 'ast' | 'scip'
);
CREATE INDEX IF NOT EXISTS idx_edges_src_sym ON edges(src_symbol_id);
CREATE INDEX IF NOT EXISTS idx_edges_dst_sym ON edges(dst_symbol_id);
CREATE INDEX IF NOT EXISTS idx_edges_src_file ON edges(src_file_id);
CREATE INDEX IF NOT EXISTS idx_edges_dst_file ON edges(dst_file_id);
CREATE INDEX IF NOT EXISTS idx_edges_unresolved ON edges(dst_name_hint) WHERE dst_symbol_id IS NULL;

-- 8. Git 决策溯源与文件共变表
CREATE TABLE IF NOT EXISTS git_decisions (
    commit_hash TEXT PRIMARY KEY,
    author_time INTEGER NOT NULL,
    decision_type TEXT NOT NULL,             -- 'revert'|'fix'|'refactor'|'breaking'|'perf'|'security'
    subject TEXT NOT NULL,
    body_excerpt TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS git_decision_files (
    commit_hash TEXT NOT NULL REFERENCES git_decisions(commit_hash) ON DELETE CASCADE,
    rel_path TEXT NOT NULL,
    PRIMARY KEY (commit_hash, rel_path)
);
CREATE INDEX IF NOT EXISTS idx_git_dec_path ON git_decision_files(rel_path);

CREATE TABLE IF NOT EXISTS git_cochange (
    file_a TEXT NOT NULL,                    -- 约定字典序 file_a < file_b
    file_b TEXT NOT NULL,
    cochange_count INTEGER NOT NULL,
    weight REAL NOT NULL,
    PRIMARY KEY (file_a, file_b)
);
CREATE INDEX IF NOT EXISTS idx_git_cochange_a ON git_cochange(file_a);
CREATE INDEX IF NOT EXISTS idx_git_cochange_b ON git_cochange(file_b);

-- 9. Phase 2 规模升档专用增量 Outbox 表（Tier A 期间为空表，零开销）
CREATE TABLE IF NOT EXISTS outbox_events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    chunk_id INTEGER NOT NULL,
    op TEXT NOT NULL,                        -- 'upsert' | 'delete'
    created_at INTEGER NOT NULL
);

```

### 4.3 `vector_f16` 内存精确 SIMD 扫描规范（Tier A 主力）

* **二进制格式**：向量入库前在 `f32` 下完成 L2 归一化（若模长 $< 10^{-12}$ 或含 `NaN`/`Inf` 则拒收），随后使用 `half::f16::from_f32` 转为小端序 `u16` 数组存入 `vector_f16`。

* **内存连续布局**：`MemoryVectorStore` 将有效 `(chunk_id, f16_slice)` 加载至单一连续 `Vec<u16>`，维护平行的 `Vec<i64>`（`chunk_ids`）与 `HashMap<i64, usize>`（`id_to_slot`）。增删改采用 **swap-remove** 实现 $O(1)$ 内存同步。

* **余弦点积加速**：库内向量与查询向量均已 L2 归一化，余弦相似度退化为纯点积。`x86_64` 运行时探测 `f16c + avx2` 使用 `_mm256_cvtph_ps` + `_mm256_fmadd_ps`；`aarch64` 使用 NEON `vcvt_f32_f16` + `vfmaq_f32`；其余平台自动回退至 8 路展开的纯 Rust 标量点积。$20{,}000 \times 1{,}024 \times 2\text{ B} \approx 40.96\text{ MB}$，全量扫描耗时 $< 6\text{ ms}$，召回率严格为 $1.000$。

### 4.4 Phase 2 分层升档与崩溃自愈状态机（Tier A $\leftrightarrow$ Tier B）

1. **升档触发**：有效块数 $\ge 20{,}000$ 时，后台线程异步构建 `.local-ace/ann_tier_b.bin.tmp`（自研 f16 分区索引，见 ADR-0001），同时在 `meta_state` 记录构建起始 `outbox_seq`。

2. **原子切换**：构建完成后，追平构建期间新增的 `outbox_events`，执行原子 `rename`，将 `meta_state.storage_tier` 更新为 `tier_b` 并释放 `MemoryVectorStore` 内存。

3. **崩溃自愈**：启动时若发现 `meta_state.storage_tier = 'tier_b'` 但 `ann_tier_b.bin` 缺失/校验失败，或未消费 `outbox_events` 超过 $5{,}000$ 条，立即安全降级回 Tier A 提供服务，同时后台重建 Tier B 索引，绝不阻断 MCP 响应。

## 5. 解析、分块、分词与跨文件调用图算法详设

### 5.1 文件准入过滤状态机（短路判定）

1. 命中 `.gitignore` / `.aceignore` / 内置目录黑名单（`.git/`、`node_modules/`、`target/`、`dist/`、`build/`、`__pycache__/`、`.venv/`、`vendor/`、`.local-ace/`）→ **完全忽略**。

2. 命中锁文件/二进制/打包产物黑名单（`*.lock`、`package-lock.json`、`pnpm-lock.yaml`、`*.min.js`、`*.map`、`*.wasm`、前 $4\text{ KB}$ 含 `\0` 字节）→ **完全忽略**。

3. 体积 $> \text{max\_file\_bytes}$ 或单行 $> \text{max\_line\_chars}$ → 入库 `files` 并置 `status = 'skipped_large'`。

4. 前 $512$ 字节命中生成代码特征（`Code generated by`、`DO NOT EDIT`、`@generated`、`AUTO-GENERATED`）或路径匹配 `*.pb.go`、`*_pb2.py`、`*.g.dart`、`zz_generated*.go` → 入库 `files` 并置 `status = 'skipped_generated'`（等效 `empty_ready`，防止反复重扫与排序污染）。

5. 其余源码文件进入流式 Tree-sitter 解析，完成后置 `status = 'ready'`。

### 5.2 Tier 1 七语言 AST 节点提取映射表

所有语言均采用**流式顶层节点遍历**（逐节点提取后立即释放捕获缓冲，解析完文件立刻 `drop(tree)`）：

| 语言 | 符号定义节点（`symbols`） | 导入/重导出节点（`imports`） | 调用/继承引用节点（`edges`） | 
| ----- | ----- | ----- | ----- | 
| **TypeScript / TSX / JS** | `function_declaration`, 命名 `arrow_function`, `class_declaration`, `method_definition`, `interface_declaration`, `type_alias_declaration`, `enum_declaration` | `import_statement`, 带 `source` 的 `export_statement`, `require(...)` | `call_expression`, `new_expression`, `extends_clause`, `implements_clause`, `jsx_opening_element` | 
| **Python** | `function_definition`, `class_definition`, 顶层全大写常量 `assignment` | `import_statement`, `import_from_statement` | `call`, 基类 `argument_list`, `decorator` | 
| **Rust** | `function_item`, `struct_item`, `enum_item`, `trait_item`, `impl_item`（内含方法）, `type_item`, `const_item`, `mod_item` | `use_declaration`（`pub use` 标记 `is_reexport=1`） | `call_expression`, `macro_invocation`, `impl_item` (`trait`) | 
| **Go** | `function_declaration`, `method_declaration`, `type_spec`, `const_spec` | `import_spec` | `call_expression`, `composite_literal`, 结构体嵌套类型 | 
| **Java** | `class_declaration`, `interface_declaration`, `enum_declaration`, `record_declaration`, `method_declaration`, `constructor_declaration` | `import_declaration` | `method_invocation`, `object_creation_expression`, `superclass`, `super_interfaces` | 
| **C / C++** | `function_definition`, `class_specifier`, `struct_specifier`, `enum_specifier`, `namespace_definition`, `type_definition` | `preproc_include`, `using_declaration` | `call_expression`, `base_class_clause` | 

### 5.3 cAST 递归“先分后合”切块与零体积中英文分词

* **cAST 切块**：以非空白字符数 $\text{non\_ws\_len}(s)$ 计量，先沿完整函数/类/方法边界递归拆分至 $\le 1{,}400$ 非空白字符，再合并同作用域下相邻过碎小节点；单叶子超 $2{,}200$ 时按行安全切分并保留 $5$ 行重叠。向量化与分词时前置轻量面包屑：`// File: <rel_path> | Scope: <parent_qualified_name>`。

* **零体积双轨分词器（`CodeTokenizer + CJK N-gram(1,2)`）**：

  * ASCII 标识符双轨保留：同时保留小写全词（`gethttpresponse2`）与按驼峰/下划线/数字边界拆分的子词（`get`、`http`、`response`、`2`）。

  * CJK 字符段生成单字 + 相邻双字切片（`Ngram(1,2)`），依托 BM25 罕见双字高 IDF 获得约 85% 词典分词精度且增加 $0\text{ B}$ 包体。

  * FTS5 查询安全转义：所有词项逐项包裹双引号，杜绝用户输入中的 `:`、`-`、`*`、`NEAR`、`NOT` 触发 SQL 语法错误。

### 5.4 6 级置信度调用消歧与离线 SCIP 融合

1. **L0 (`1.00`, `source='scip'`)**：离线 `local-ace import-scip` 导入的编译器级精确边，优先级最高。

2. **L1 (`0.95`)**：命中本文件 `imports` 映射（支持 `tsconfig.json` `paths`、`Cargo.toml`、`go.mod`、Python 相对/绝对包路径及最多 3 跳 `re-export` 穿透）。

3. **L2 (`0.90`)**：同文件或同目录模块作用域匹配。

4. **L3 (`0.85`)**：`receiver_hint`（`self`/`this` 或局部类型注解）限定父类型方法集合匹配。

5. **L4 (`0.75`)**：全仓唯一公开定义符号名匹配。

6. **L5 (`0.40`)**：多候选按 `(目录公共前缀深度, arity 匹配, public)` 排序取前 3；若全仓同名候选超过 $15$ 个（如 `new`/`get`/`run`），直接放弃连边并置 `dst_symbol_id = NULL`，防止高频方法制造垃圾边。

## 6. 嵌入管线、三层保鲜并发模型与 Git 决策溯源

### 6.1 超长块滑窗加权池化与密钥脱敏

* **滑窗加权池化**：当块文本长度 $L > M$（`max_input_chars`）时，以步长 $S = \lfloor M \times (1 - \text{overlap\_ratio}) \rfloor$ 沿换行边界切分为 $m$ 个子窗（长度 $l_i$），分别请求向量 $\mathbf{v}_i$ 后加权平均并重新 L2 归一化：
  

  $$
  \mathbf{v}_{\text{chunk}} = \frac{\sum_{i=1}^{m} l_i \cdot \mathbf{v}_i}{\left\| \sum_{i=1}^{m} l_i \cdot \mathbf{v}_i \right\|_2}
  $$

* **双维度批处理护栏**：单批同时满足条数 $\le \text{max\_batch\_size}$ 与累计字符数 $\le \text{max\_batch\_chars}$；429/5xx 执行 3 次抖动退避重试，最终失败则优雅降级为词法+图谱模式。

* **远端发送前密钥脱敏**：非回环地址发送前，内存脱敏替换 PEM 私钥、`AKIA*`、`sk-*`、`ghp_*`、`xox*`、`AIza*` 及高熵（香农熵 $> 3.8$）敏感赋值变量为 `<REDACTED_SECRET>`。

### 6.2 并发架构与三层保鲜契约

* **`stdout` 绝对洁癖**：`serve` 模式下所有 `tracing` 日志与 panic 必须定向至 `stderr` 或 `.local-ace/server.log`。

* **无锁/短锁铁律**：查询路径持 `MemoryVectorStore` 读锁严禁跨越 `.await`；`dirty_paths` 采用 `DashMap<String, Instant>`。

* **三层保鲜**：

  1. **Layer 1（防抖监听 + 悬挂边自愈）**：`notify` 变更立即写入 `dirty_paths`，防抖后单事务更新 SQLite，并对受影响符号名集合重连 `edges.dst_symbol_id IS NULL` 与 `imports.resolved_file_id IS NULL` 的边，确保增量更新 0 漏边。

  2. **Layer 2（Staleness Banner）**：命中文件与 `dirty_paths` 有交集时，响应首行强制注入 `[STALE WARNING: <path> (modified X.Xs ago) is re-indexing; read directly for latest edits]`。

  3. **Layer 3（启动/重连追赶对账）**：比对磁盘 `mtime_ns`/`size_bytes`，仅变化时校验 `blake3` 批量追平离线改动。

### 6.3 零 LLM 成本 Git 决策溯源与共变衰减

使用纯 Rust `gix` 扫描最近 `max_commits_scan` 条非 Merge 提交（零 `git` 子进程，杜绝命令注入）：

* 匹配 `revert|fix|bugfix|refactor|breaking|perf|security|hotfix|workaround` 写入 `git_decisions`（标题截断 160 字符，首段说明截断 300 字符）。

* 对触及文件数 $\le 30$ 的提交，统计文件对共变并按时间半衰期 $T_{1/2} = 90\text{ 天}$ 累加权重：
  

  $$
  w_{\text{co}}(a, b) = \sum_{c \in C(a,b)} \exp\!\left(-\frac{\ln 2 \cdot \Delta t_c}{T_{1/2}}\right)
  $$

### 6.4 本地嵌入后端矩阵与实测基准（v2.3 新增）

本地 `provider = "local"` 的推理后端由 Cargo feature 决定，多个后端共存时按 **`local-candle` > `local-onnx` > `local-rten`** 优先级取唯一生效者：

| 后端 | Cargo feature | 运行时依赖 | dtype 支持 | 定位 |
| ----- | ----- | ----- | ----- | ----- |
| **RTen（默认）** | `local-rten`（v2.3 起进入 `default`） | 无（100% Rust 内嵌，跨 ISA 运行时分派 SIMD） | f32 / i8-u8 量化；**不支持 fp16** | CPU 场景默认后端，零依赖单文件分发 |
| ONNX Runtime CPU | `local-onnx` | `onnxruntime` 动态库（v1.17+ / API 17+） | f32 / f16 / 量化 | 依赖 ORT 特有算子兼容性时 |
| ONNX Runtime CUDA | `local-onnx-cuda` | ORT + CUDA/cuDNN 栈 | 同上 | 有 NVIDIA GPU 且可常驻显存的场景 |
| Candle | `local-candle` | 无（纯 Rust，HuggingFace safetensors） | f32 | 实验路径 |

* **模型资产完全互通**：RTen 与 ORT 后端共用同一批 ONNX 产物（`tokenizer.json` / `config.json` / `model_quantized.onnx` / `model.onnx` / 外部权重 `*_data`）及 HF 下载与代理配置（`HF_ENDPOINT` / `HTTPS_PROXY` 等）；`LOCAL_ACE_ONNX_MODEL_FILE`、`LOCAL_ACE_ONNX_MAX_SEQ_LEN`、`LOCAL_ACE_ONNX_BATCH_SIZE`、`LOCAL_ACE_ONNX_MAX_BATCH_TOKENS` 环境变量对两条后端同等生效。模型解析优先 `model_quantized.onnx`（RTen 友好），仅有 fp16 权重时 RTen 在加载阶段显式报错。

* **RTen 输入契约**：`i64`/`bool` 张量按 RTen 规范以 `i32` 输入；节点探测 `input_ids` / `attention_mask` / `token_type_ids` / `position_ids`，输出优先 `last_hidden_state` → `logits` → 首个图输出；池化复用全局 `mean` / `last_token` + MRL 截断 + L2 归一化管线。线程池默认按物理核心数，可用 `RTEN_NUM_THREADS` 覆盖。

* **同仓同模型实测基准**（F2LLM-v2-0.6B f32 ONNX + 2.38 GB 外部权重，`doctor` 探针 batch=1，Windows release 构建，热缓存轮次）：

  | 后端 | load | cold | warm |
  | ----- | ----- | ----- | ----- |
  | RTen CPU | 1.6 s | 62 ms | **57 ms** |
  | ORT CPU EP | 2.5 s | 141 ms | 140 ms |
  | ORT CUDA EP | 2.3 s | 495 ms | **29 ms** |

  结论：CPU 场景 RTen 全面优于 ORT CPU EP（warm 约 $2.4\times$，load 约 $1.6\times$）；CUDA 稳态最快（约 $2\times$ 于 RTen）但伴随约 2.4 s 冷启动惩罚与约 1.7 GB 外部依赖。该基准仅作后端选型依据，不构成跨硬件 SLO。

## 7. 多视图检索、PageRank、装箱、O(1) 直读与输出压缩

### 7.1 动态加权 RRF

轻量分类器按查询特征分配 $(w_{\text{lex}}, w_{\text{sem}}, w_{\text{sym}})$：

* 精确符号/路径查询：`(0.40, 0.15, 0.45)`

* 中文或纯自然语言概念查询：`(0.25, 0.60, 0.15)`

* 混合技术查询：`(0.35, 0.40, 0.25)`

* 无向量降级模式：`(0.60, 0.00, 0.40)`

融合公式（$k = 60$，命中完整字面子串追加 $B_{\text{exact}} = 0.015$）：

$$
\text{Score}(c) = \sum_{r \in \{\text{lex}, \text{sem}, \text{sym}\}} \frac{w_r}{k + \text{rank}_r(c)} + B_{\text{exact}}(c)
$$

融合分是候选生成与排序基础；`enable_rerank`（默认开启，CLI 与 `serve` 同值）随后按查询词法在对候选上重排，关闭时融合分即最终排序。

### 7.2 覆盖率感知贪心装箱与路径前缀压缩

* **保守 Token 估算**：$\text{est\_tokens}(s) = \lceil 0.28 N_{\text{ascii}} + 1.5 N_{\text{cjk}} + 0.5 N_{\text{other}} \rceil$。

* **贪心装箱（`detail = "full"`）**：单文件最多入选 $3$ 个块；同文件重叠或间隔 $\le 5$ 行的块自动合并区间；触及硬预算时剩余 Top-5 降级为 1 行 `peek` 索引。

* **路径前缀压缩**：唯一路径 $\ge 3$ 条时，贪心提取最多 $8$ 个高频公共目录前缀（频次 $\ge 2$ 且长度 $> 8$）声明为 `@dirs: $1=...  $2=...`，实测省 $38\%\text{–}44\%$ 输出 Token。

### 7.3 个性化 PageRank 关联文件（`ace_related_files`）

以文件为节点聚合结构边权重（`implements`/`extends`=1.4, `reexports`=1.2, `calls`=1.0, `imports`=0.7, `references`=0.6，乘以边置信度 `confidence`）并叠加归一化 Git 共变权重（系数 $0.35$），以种子文件分布 $\mathbf{p}$、阻尼系数 $\alpha = 0.85$ 执行 20 轮幂迭代：

$$
\mathbf{r}^{(t+1)} = (1 - \alpha)\mathbf{p} + \alpha \mathbf{M}^T \mathbf{r}^{(t)}
$$

### 7.4 O(1) 字节偏移直读容错算法（`ace_symbol_outline`）

当传入 `symbol_ids` 时：

1. 查出 `(rel_path, start_byte, end_byte, start_line, end_line)` 并校验 `canonicalize()` 归属 `workspace_root`。

2. 以只读打开磁盘文件，校验 `file_len >= end_byte`，执行 `seek(Start(start_byte))` 读取精确字节切片。

3. 校验切片首尾为合法 UTF-8 边界且与记录行号一致；若文件已被外部编辑导致偏移越界或 UTF-8 截断，自动回退读取 SQLite `chunks` 缓存并在顶部附加 `[STALE FALLBACK]` 警告。

## 8. MCP 协议接口规范：极简 5 工具静态门面

* **Prompt Cache 铁律**：5 个工具名称、参数顺序与描述运行时严格静态固化，总 Schema 体积 $< 1{,}500$ **Tokens**。

* **高密度微格式返回**：返回紧凑纯文本而非冗长嵌套 JSON，最大化节省输出 Token。

| 工具名 | 核心职责 | 关键参数 | 默认预算 / 特性 | 
| ----- | ----- | ----- | ----- | 
| `ace_codebase_search` | 混合语义、词法与正则搜索 | `query`, `mode` (`hybrid`|`lexical`|`regex`), `detail` (`peek`|`full`), `path_prefix`, `max_tokens` | 默认 `peek`（$\le 600$ Tokens） | 
| `ace_symbol_outline` | 文件/目录零正文大纲，或 O(1) 字节直读符号源码 | `path`, `symbol_ids`, `max_depth` | 零正文大纲 / 精准按需点单 | 
| `ace_find_references` | 跨文件调用者/被调者追踪 | `symbol`, `file_hint`, `direction` (`callers`|`callees`|`both`), `depth`, `include_history` | 附 `[SCIP:1.00]` / `[AST:0.95]` 与可选 Git 决策 | 
| `ace_related_files` | 个性化 PageRank + Git 共变影响面分析 | `paths`, `limit`, `include_repo_map`, `include_history` | 返回关联文件 + 顶层符号签名地图 | 
| `ace_workspace_status` | 直查 SQLite SSOT 状态或触发立即对账 | `action` (`status`|`sync_now`) | 杜绝内存快照失步误报未索引 | 

**标准化错误码前缀**：`[ERR_FORBIDDEN_ROOT]`、`[ERR_PATH_TRAVERSAL]`、`[ERR_REGEX_INVALID]`、`[ERR_SYMBOL_NOT_FOUND]`、`[ERR_INDEX_BUILDING]`。

## 9. CLI、跨平台自动装配与原生 Hook 规范

### 9.1 CLI 子命令矩阵

* `local-ace serve [--root <dir>]`：启动 stdio MCP Server + 后台三层保鲜器。

* `local-ace index [--root <dir>] [--force] [--no-embed]`：离线全量/增量建索并输出统计表。

* `local-ace setup [--client all|claude|cursor|windsurf|codex] [--enforce-tools] [--uninstall]`：幂等无损写入 MCP 配置、12 行可逆规则块与可选 Hook。

* `local-ace import-scip <file.scip> [--root <dir>]`：离线融合编译器级 SCIP 边。

* `local-ace hook pre-grep`：跨平台原生 Claude Code `PreToolUse` 判定入口（放行 `exit 0`，硬拦截宽泛全局 Grep 返回 **`exit 2`** 并向 `stderr` 输出引导理由；零 Bash/sed 依赖，100% 兼容 Windows/macOS/Linux）。

* `local-ace bench <scip|incremental|recall> [args]`：运行第一层离线评测。

* `local-ace doctor [--root <dir>]`：检查 SQLite `PRAGMA integrity_check`、Embedding API 延迟、Hook 生效状态与目录权限。

### 9.2 可逆极简规则块模板（严格 12 行）

```
<!-- local-ace:start -->
## Codebase Navigation (local-ace)
- For conceptual queries or unknown file locations, call `ace_codebase_search(detail="peek")` first, then fetch exact bodies via `ace_symbol_outline(symbol_ids=[...])`.
- Before modifying shared functions/types, call `ace_find_references` and `ace_related_files` to inspect callers and blast radius.
- When you already know the exact file path and line range, use native `Read` directly.
<!-- local-ace:end -->

```

## 10. Rust 依赖锁表、静态发布与安全基线

* **核心 Crate（实际）**：`rusqlite 0.32+`（`bundled`, `modern_sqlite`）、`tree-sitter 0.24+`（7 种 Tier 1 静态语法）、`gix 0.91`（纯 Rust 无子进程，最小 feature 集）、`ignore`、`notify`、`blake3`、`half`、`reqwest`（强制 `rustls-tls` 禁 OpenSSL）、`tokio`、`rayon`、`dashmap`、`toml`/`toml_edit`、`clap`、`serde`/`serde_json`。

* **期望 / 实际替代 / 理由**（评审以此为准，不要按原始 crate 名称做能力假设）：

  | 期望（早期版本） | 实际替代 | 理由 |
  |---|---|---|
  | `rmcp 3.x` | 手写 stdio JSON-RPC | 工具面固定 5 个静态工具，无需框架；少一层异步服务依赖，二进制更小 |
  | `astchunk 0.2` | 自研按符号边界切块 | 与 tree-sitter 提取共用一次解析，避免二次 AST 遍历的依赖 |
  | `scip 0.10` | 手写 Protobuf 解析（varint/wire-type） | 免 `prost` 依赖树；只需读取边的子集 |
  | `usearch` + `tantivy`（Tier B） | 自研 f16 分区索引 | 单二进制无 C++ 工具链、RSS 与延迟 SLO 有实测余量，见 ADR-0001 |

* **发布矩阵（`cargo-dist`）**：`x86_64/aarch64-unknown-linux-musl`、`aarch64/x86_64-apple-darwin`、`x86_64-pc-windows-msvc`；Phase 2 追加极薄 `npx @local-ace/cli` 自动下载包装器。

* **安全铁律**：全局禁止 `Command::new("sh")`/`cmd /C`；所有文件读取经 `canonicalize()` 沙箱校验防软链逃逸；检索结果包裹结构化边界并在 Server instructions 中声明为不可信代码数据以防 Prompt 注入。

## 11. 双层防自嗨评测体系与三阶段研发交付清单

### 11.1 双层评测门禁（`local-ace bench`）

1. **第一层（确定性离线评测，每次 PR 必跑，零 LLM 费用）**：

   * **SCIP 真值图谱评测**：在 `django`、`excalidraw`、`gin`、`guava` 上对照官方 SCIP 真值计算 Precision / Recall / F1。

   * **7 步增量保真压测**：顺序执行重命名、删文件、移动留 re-export、新增多文件特性、删方法与调用方、清空、回滚，强制验收 **漏边 = 0、幽灵边 = 0**。

   * **防作弊中英双语召回集（60 题 = 30 EN + 30 ZH）**：前置自动化过滤剔除一切单条 `rg -l` 即可 100% 命中的“注水题”，考核剩余高难题 `Hit@5`、`MRR`、`nDCG@10` 与 P95 延迟。

2. **第二层（前沿模型端到端 A/B 实测，发版前必跑）**：

   * 30 道真实闭环题（10 道单文件简单修复 + 20 道跨 $\ge 4$ 文件复杂重构） × 2 档模型（前沿推理模型 + 中端高性价比模型） × 每组 3–5 次重复取中位数；基线组彻底清洗 `PATH` 防污染。

   * **四维准入看板**：单元测试通过率零退化、简单题不发生 Token 倒挂（波动 $\le +5\%$）、复杂题综合账单净降本且耗时净缩短、会话末尾驻留上下文 $\le 1.15\times$ 基线。

### 11.2 三阶段研发执行清单

| 阶段 | 周期 | 核心交付物与里程碑 | 
| ----- | ----- | ----- | 
| **Phase 1：单 SQLite 零漂移 MVP** | 第 1–2 周 | 搭建 3-Crate 工作区；完成 SQLite DDL + 触发器 + 单写者通道；实现 7 语言流式 Tree-sitter + 按符号边界切块 + 6 级消歧 + Code/CJK FTS5 + 内存 f16 SIMD；接入 OpenAI/Ollama 嵌入（滑窗池化 + 脱敏）；交付 5 工具静态门面（手写 stdio JSON-RPC）、三层保鲜、路径压缩、`setup` 与原生 `hook pre-grep`。 | 
| **Phase 2：编译器级精度与大仓升档** | 第 3–5 周 | 实现 `import-scip` 离线边融合与 `gix` Git 决策/共变溯源；实现 $\ge 20{,}000$ 块自动升档自研 f16 分区索引 + Outbox 自愈（见 ADR-0001）；上线 `local-ace bench`、`doctor` 与 `cargo-dist` 全平台静态包 + `npx` 包装。 | 
| **Phase 3：高阶离线与条件精排** | 按需迭代 | 开放 `--features local-candle`（Metal/CUDA）与 `--features local-onnx`；实现可选 Rerank / 查询拆解开关，仅在双层评测证明端到端净收益时转正。v2.3 已交付：`local-rten` 转正为默认后端，实测优于 ORT CPU EP（见 §6.4）。 | 

## 12. 修订记录

| 版本 | 日期 | 修订内容 |
| ----- | ----- | ----- |
| **v2.3** | 2026-12-12 | ① 本地 CPU 推理默认化：新增 100% 纯 Rust RTen 后端（`local-rten`，v0.28）并纳入 `default` features；核心铁律与 Non-Goals 相应改写为"剥离 C++ ML 运行时与模型权重"，新增 `--no-default-features` opt-out 契约。② `embed/local.rs` 重构为三后端架构（`rten_impl` / `onnx_impl` / `candle_impl` + `onnx_common` 共享模型解析、HF 下载与长度排序微批管线），模型资产与环境变量在 RTen/ORT 间互通；ace-cli 以 `default-features = false` 依赖 ace-engine 保证 opt-out 真实生效。③ 新增 §6.4 后端矩阵与同仓实测基准（RTen warm 57 ms，优于 ORT CPU EP 140 ms 约 $2.4\times$；CUDA 稳态 29 ms 最快）。④ 修正 `[embedding] provider` 契约与实现不一致：`local_candle` / `local_onnx` 合并为 `local`，后端选择移交 Cargo feature 优先级。⑤ 体积 SLO 复测确认：默认含内嵌引擎的 Windows release 二进制 22.1 MB，仍处 18–25 MB 区间。 |
| **v2.2** | — | 初版工程落地规格（本文件主体内容）。 |
