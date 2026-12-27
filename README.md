# local-ace

本地代码上下文引擎（Rust）。将代码仓库索引进 SQLite（FTS5 + 符号调用图 + 可选半精度向量索引），通过 5 个 stdio MCP 工具供 AI 编码助手进行精准检索与关系分析。

- **单二进制，无常驻守护进程，无遥测**
- **默认不联网**：`embedding.provider` 默认为 `disabled`；开启本地推理后默认使用纯 Rust **RTen** 后端，无需额外动态库
- **多语言支持**：Rust、TypeScript/TSX、JavaScript、Python、Go、Java、C/C++
- **增量同步**：`serve` 启动时自动对账并挂载后台文件监听，无变更对账不写库

---

## 1. 构建与安装

```bash
# 默认特性：自包含纯 Rust RTen 本地嵌入后端
cargo build --release --bin local-ace

# 可执行文件位置
./target/release/local-ace --version
```

可选特性（互斥优先级：`local-candle` > `local-onnx` > `local-rten`）：

```bash
# 完全剥离本地推理依赖（仅词法 + 符号图，或配合远端 OpenAI/Ollama 端点）
cargo build --release --no-default-features --bin local-ace

# ONNX Runtime 动态库后端（需要 ORT_DYLIB_PATH）
cargo build --release --features local-onnx --bin local-ace
```

GPU / ONNX 部署细节见 [docs/local-onnx-guide.md](docs/local-onnx-guide.md) 与 [docs/cuda-switch-guide.md](docs/cuda-switch-guide.md)。

---

## 2. 快速开始

```bash
# 1. 对目标仓库建立索引（增量更新；--force 会删库重建）
local-ace index --root /path/to/repo

# 2. 检查索引完整性、可写性、边解析率与嵌入延迟（只读，不产生状态）
local-ace doctor --root /path/to/repo

# 3. 为 AI 客户端写入 MCP 配置（默认 --client all，不会擅自开启语义）
local-ace setup --root /path/to/repo

# 4. 如需开启本地语义检索（首次 index 会下载/加载 ~600 MB 模型）
local-ace setup --root /path/to/repo --semantic on

# 5. 以 stdio 模式启动 MCP 服务
local-ace serve --root /path/to/repo
```

### 手动配置 MCP 客户端（可选）

如果未使用 `local-ace setup`，可在客户端 MCP 配置中加入：

```json
{
  "mcpServers": {
    "local-ace": {
      "command": "/path/to/local-ace",
      "args": ["serve", "--root", "/path/to/repo"]
    }
  }
}
```

> **提示**：`--root` 会拒绝系统根目录与常见非项目目录（`/`、`/usr`、`~`、`~/Desktop`、`~/Downloads` 等，macOS 大小写不敏感路径同样拦截）。没有 `.git`、`Cargo.toml`、`package.json`、`pyproject.toml`、`go.mod`、`pom.xml` 等项目标记的目录需显式加 `--allow-unmarked-root`。

---

## 3. CLI 命令参考

| 命令 | 说明 |
|---|---|
| `local-ace index [--root DIR] [--force] [--no-embed] [--allow-unmarked-root]` | 增量对账并更新索引；`--force` 删库重建；`--no-embed` 仅建结构索引不生成向量 |
| `local-ace serve [--root DIR] [--allow-unmarked-root]` | 启动 stdio JSON-RPC MCP 服务（显式 `--root` 时固定工作区，不随 `roots/list_changed` 切换） |
| `local-ace setup [--root DIR] [--client NAME] [--enforce-tools] [--semantic on\|off] [--uninstall]` | 配置/卸载 MCP 客户端（`--enforce-tools` 安装广范围 grep 拦截钩子；`--semantic` 在全局配置中开关本地语义） |
| `local-ace doctor [--root DIR]` | 只读诊断：SQLite `integrity_check`、目录可写性、hook 状态、边解析率、嵌入延迟 |
| `local-ace impact [--root DIR] [--symbol NAME]... [--file PATH]... [--base REF] [--depth N] [--json]` | 只读变更影响面分析：按 git diff、文件或符号反向追踪受影响的调用方与测试文件（默认深度 2，上限 6） |
| `local-ace path <FROM> <TO> [--root DIR] [--from-file PATH] [--depth N] [--json]` | 只读最短调用路径查询：查找两个符号间的调用链路，并标注整条路径的最弱一跳置信度（默认深度 6，上限 12） |
| `local-ace report [--root DIR] [--top N] [--out FILE] [--json]` | 只读架构概览：输出索引统计、核心枢纽文件（Hub Files）与强耦合文件对 |
| `local-ace import-scip <FILE> [--root DIR]` | 导入编译器级 SCIP dump，将精确调用边以置信度 `1.0` 写入图 |
| `local-ace bench <SUBCMD>` | 基准与回归：`recall`（中英双语召回）、`hot`（热路径微基准）、`incremental`（增量与冷重建等价性）、`scip`（AST 级联对拍 SCIP） |
| `local-ace hook ...` | 供客户端 PreToolUse 调用的拦截钩子（配合 `setup --enforce-tools`） |

常用示例：

```bash
# 查看双语召回基线
local-ace bench recall --root .

# 仅测冷查询（关闭默认 32 条搜索 LRU 缓存）
LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0 local-ace bench hot --root .

# 分析当前未提交改动影响哪些调用方与测试文件
local-ace impact --root .

# 查某个符号的反向调用链并输出 JSON
local-ace impact --root . --symbol find_callers --depth 2 --json

# 查两个符号之间的最短调用路径
local-ace path dispatch_tool find_callers --root .

# 输出项目架构概览（核心枢纽文件与强耦合文件对）
local-ace report --root . --top 10

# 卸载客户端配置
local-ace setup --root /path/to/repo --uninstall
```

---

## 4. MCP 工具参考

所有工具返回纯文本，遵循两条契约：
- **失败**：首个 token 为 `[ERR_*]`（且 `isError: true`）。
- **元数据**：以 `@key: value` 行开头（如 `@mode`、`@target`、`@callers`、`@callees`、`@note`）。

### 4.1 `ace_codebase_search`
自然语言、标识符或正则检索。

| 参数 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `query` | `string` | 是 | 查询词、标识符或正则表达式 |
| `mode` | `string` | 否 | `hybrid`（默认）、`lexical`、`vector`、`regex` |
| `detail` | `string` | 否 | `peek`（默认，≤600 token）或 `full`（≤4000 token） |
| `path_prefix` | `string` | 否 | 限定到指定文件或目录前缀 |
| `max_tokens` | `integer` | 否 | 覆盖默认 token 预算 |

### 4.2 `ace_symbol_outline`
列出文件/目录的符号签名树，或按 `symbol_ids` 读取精确函数体。

| 参数 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `path` | `string` | 二选一 | 文件或目录路径 |
| `symbol_ids` | `integer[]` | 二选一 | 从 `ace_codebase_search` 结果中的 `[id:N]` 读取精确源码（若同时传 `path` 且 `symbol_ids: []`，按 `path` 处理） |
| `max_depth` | `integer` | 否 | 嵌套展开深度 |

### 4.3 `ace_find_references`
查询调用方/被调用方，附带置信度与可选 Git 决策历史。

| 参数 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `symbol` | `string` | 是 | 符号名 |
| `file_hint` | `string` | 否 | 限定定义所在文件 |
| `direction` | `string` | 否 | `callers`、`callees` 或 `both` |
| `depth` | `integer` | 否 | 调用链追溯深度（`1..=5`；仅作用于 `callers`） |
| `include_history` | `boolean` | 否 | 是否附带相关 Git 决策提交 |

### 4.4 `ace_related_files`
基于符号耦合图 Personalized PageRank + Git 共变历史，查找结构耦合文件。

| 参数 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `paths` | `string[]` | 是 | 起始文件路径列表 |
| `limit` | `integer` | 否 | 返回文件数上限 |
| `include_repo_map` | `boolean` | 否 | 是否附带导出符号摘要 |
| `include_history` | `boolean` | 否 | 是否附带 Git 决策提交 |

### 4.5 `ace_workspace_status`
查看索引新鲜度、统计信息、存储层级与嵌入状态，或手动触发同步。

| 参数 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `action` | `string` | 否 | 传入 `"sync_now"` 可立即执行增量对账、Git 扫描并刷新向量快照与缓存 |

### 4.6 如何在聊天中触发 MCP（可直接复制的提示词）

完成 `local-ace setup --root /path/to/repo --enforce-tools` 并重启 AI 客户端后，日常提问时客户端会自动调用 MCP；如需**强制指定**使用 `local-ace`，可在对话中直接点名工具：

| 场景 | 可直接复制的提示词 |
|---|---|
| 确认已连上 | `查一下 ace_workspace_status` |
| 搜代码逻辑 | `用 ace_codebase_search 帮我找一下登录鉴权是在哪里处理的` |
| 看文件结构 / 读函数体 | `用 ace_symbol_outline 看一下 src/main.rs 里有哪些函数` |
| 查谁调用了某个函数 | `用 ace_find_references 查一下 find_callers 被哪些地方调用了，顺便看下最近的修改历史` |
| 改文件前看关联模块 | `用 ace_related_files 看看和 src/storage/sqlite.rs 关联最紧的文件` |
| 切分支后手动刷新索引 | `用 ace_workspace_status 执行 sync_now 刷新索引` |

> **说明**：`local-ace serve` 启动时**会自动建索引并扫描 Git 历史**，运行期间修改文件也会自动增量更新，正常情况下**无需手动跑 `local-ace index`**。只有在超大仓库、或开启本地语义向量（首次需下载模型/生成向量）时，才建议先在终端手动执行一次 `local-ace index --root .`（避免客户端启动超时）；结构索引构建期间 MCP 会返回 `[ERR_INDEX_BUILDING]`，结构索引与 Git 扫描完成后即刻解除锁定，后续向量回填期间词法与符号图查询可正常响应。

---

## 5. 配置与环境变量

配置按优先级从低到高深度合并：

1. 内置默认
2. 全局配置：macOS 为 `~/Library/Application Support/local-ace/config.toml`
3. 仓库根 `<repo>/local-ace.toml`
4. `<repo>/.local-ace/config.toml`
5. 环境变量 `LOCAL_ACE_<SECTION>_<FIELD>`（也接受无 section 短形式 `LOCAL_ACE_<FIELD>`）

常用环境变量示例：

```bash
# 临时开启本地语义检索（不改配置文件）
export LOCAL_ACE_EMBEDDING_PROVIDER=local
export LOCAL_ACE_EMBEDDING_MODEL=onnx-community/F2LLM-v2-0.6B-ONNX

# 关闭搜索缓存（适合做冷态性能测量）
export LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0

# 仅使用英文轻量模型
export LOCAL_ACE_EMBEDDING_MODEL=Xenova/all-MiniLM-L6-v2
```

### 模型选择参考（基于本机 `release` + `local-rten` 实测）

| 模型 | 维度 | 体积 | 单条查询延迟 | 特点与适用场景 |
|---|---:|---:|---:|---|
| `Xenova/all-MiniLM-L6-v2` | 384 | 23 MB | `cold 3 / warm 2 ms` | 适合英文仓库与低内存预算（180k 块稳态 ~267 MiB）；无中文跨语言对齐 |
| `onnx-community/F2LLM-v2-0.6B-ONNX` | 1024 | 581 MB | `cold 75 / warm 52 ms`（ORT CPU：`28 / 26 ms`） | 中英文跨语言代码检索质量显著更强（`setup --semantic on` 默认模型）；164k 块全量首次嵌入在纯 CPU 下需数小时，内存高于小模型 |

> **后端建议**：上述两款 `int8` 量化模型在 macOS **ORT CoreML** 上实测反而比 CPU 慢 **4.8–8.1×**（动态形状子图重编译/回退），默认保持 `local-rten`（CPU）即可；若对 `0.6B` 单条查询延迟敏感，可选 `local-onnx`（CPU）。

---

## 6. 实测性能参考（`release` 构建）

### 全量冷建优化复测（`282d59a`，Rust 真实语料，关闭向量）

- **3,988–3,992 `.rs` 文件 / ~77–83k chunks / ~202 MB DB**：冷建 p50 **`29.83 s` → `3.49 s`**（**~8.5×**，峰值 RSS `326 MiB`）
- **9,976 `.rs` 文件 / 331,410 chunks / 625 MB DB**：冷建 **`14.17 s`**，峰值 RSS **`339.8 MiB`**（< `350 MiB`）

### 历史基线（优化前，18,658 文件 / 66,494 符号 / 163,966 chunks / 818,325 边，909.8 MB DB 的 TypeScript monorepo）

- **全量冷建索引（`--force`，关闭向量）**：`30.23 s`，峰值 RSS `194.3 MiB`
- **无变更增量对账**：`0.21 s`，峰值 RSS `28.2 MiB`，不写库、不生成 `-wal`/`-shm`
- **MCP `initialize`**：`92–448 ms`（RSS ~`31 MiB`）
- **`ace_workspace_status`**：热态 `0.015–0.026 ms`
- **`ace_symbol_outline`**：`1.2–1.5 ms`
- **`ace_find_references`**：`1.55 ms`
- **`ace_codebase_search`（带整词锚点 `regex`）**：`0.33–1.90 ms`
- **`ace_related_files`（热图）**：`7.10 ms`

---

## 7. 常见问题

- **提示 schema version 不匹配**：升级二进制后若 DDL 版本变化，按报错提示执行 `local-ace index --force --root <repo>` 重建。
- **`mode=vector` 返回 0 条**：检查 `ace_workspace_status` 中的 `cached_embeddings` 与 `degraded_reason`。若构建时用了 `--no-default-features`，则本地嵌入后端未编译进二进制。
- **首次启动下载模型慢 / 离线环境**：Hugging Face 缓存位于 `~/.cache/local-ace/models/`，可将 `LOCAL_ACE_EMBEDDING_MODEL` 直接指向本地模型目录绝对路径；可选外部权重文件（`*.onnx_data`）在确认 404 后会写入 `<name>.absent` 负缓存，避免后续启动重复联网探测。
- **大仓库首次开启语义检索**：建议先用 `local-ace index --root <repo>` 在 `release` 构建下完成一次性全量嵌入，或对大仓库配置远端 OpenAI/Ollama 兼容端点。
- **已有旧索引包含早期误绑的方法边**：执行一次 `local-ace index --force --root <repo>` 可刷新边解析结果。

---

## 8. 开发与文档索引

```bash
cargo fmt --all -- --check
cargo build --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test --workspace --no-default-features
```

### 现行文档
- 仓库约束与不变式：[AGENTS.md](AGENTS.md)
- 产品需求基线：[local_ace_v2_3_prd.md](local_ace_v2_3_prd.md)
- 本地 ONNX 部署：[docs/local-onnx-guide.md](docs/local-onnx-guide.md)
- CUDA 切换指南：[docs/cuda-switch-guide.md](docs/cuda-switch-guide.md)
- 性能分析与内存评估：[docs/perf-analysis.md](docs/perf-analysis.md)

### 架构决策（ADR）
- [docs/adr-0001-tier-b-keeps-self-built-f16-index.md](docs/adr-0001-tier-b-keeps-self-built-f16-index.md)
- [docs/adr-0002-large-single-file-limit.md](docs/adr-0002-large-single-file-limit.md)

### 历史记录
- [docs/prd-audit-v2.3.md](docs/prd-audit-v2.3.md) — PRD v2.3 逐条审计报告
