# local-ace 本地 ONNX 模型配置与排错指南

本文档说明如何在 `local-ace` 中启用本地 ONNX 嵌入推理（含 `ORT_DYLIB_PATH`、`CUDAExecutionProvider` GPU 加速、MRL 截断维度以及网络代理/镜像下载），并整理常见问题排查步骤。

## 1. 编译特性要求

使用本地 ONNX 后端前，需确保二进制包含对应的 Cargo feature：

- **仅 CPU 推理**：
  ```bash
  cargo build --release -p ace-cli --features local-onnx
  ```
- **CUDA GPU 加速（不可用时默认自动回退 CPU）**：
  ```bash
  cargo build --release -p ace-cli --features local-onnx-cuda
  ```
- **纯 Rust CPU 推理（RTen，无需 onnxruntime 动态库）——已设为默认 feature**：
  ```bash
  cargo build --release -p ace-cli          # 默认即包含 local-rten
  cargo build --release -p ace-cli --no-default-features   # 完全剥离本地 embedding 后端
  ```

### RTen 纯 Rust 后端说明（`local-rten`）

`local-rten` 通过 [RTen](https://crates.io/crates/rten)（100% Rust 实现的 ONNX 推理引擎）在 CPU 上运行，与 `local-onnx` 共用完全相同的模型资产与解析逻辑：

- **模型文件复用**：同样消费 `tokenizer.json` / `config.json` / `model_quantized.onnx` / `model.onnx` / 外部权重 `*_data`，`LOCAL_ACE_EMBEDDING_MODEL` 与 HF 下载、`HF_ENDPOINT` 代理配置无需改动。
- **零外部依赖**：二进制内嵌推理引擎，不存在 `ORT_DYLIB_PATH`、System32 stub 拦截或 CUDA DLL 缺失问题。
- **默认启用**：`ace-engine` 的 `default = ["local-rten"]`，普通 `cargo build --release` 即包含该后端；需完全剥离时用 `--no-default-features`（`ace-cli` 对 `ace-engine` 以 `default-features = false` 依赖，opt-out 真实生效）。
- **dtype 限制**：RTen（CPU）仅支持 f32 与 i8/u8 量化权重，**不支持 fp16 ONNX**；模型候选解析优先 `model_quantized.onnx`，若仅有 `model_fp16.onnx` 会在加载阶段报错。
- **后端优先级**：多个 feature 同时编译时 `local-candle` > `local-onnx` > `local-rten`，仅优先级最高者生效。
- **环境变量复用**：`LOCAL_ACE_ONNX_MAX_SEQ_LEN`、`LOCAL_ACE_ONNX_BATCH_SIZE`、`LOCAL_ACE_ONNX_MAX_BATCH_TOKENS`、`LOCAL_ACE_ONNX_MODEL_FILE` 对 RTen 后端同样生效。
- **线程数**：RTen 默认按物理核心数自建 Rayon 线程池，可通过 `RTEN_NUM_THREADS` 覆盖。

---

## 2. 环境变量说明

| 环境变量 | 默认值 / 可选值 | 说明与示例 |
|---|---|---|
| `LOCAL_ACE_EMBEDDING_PROVIDER` | `disabled` / `local` 等 | 设为 `local` 启用本地嵌入后端。 |
| `LOCAL_ACE_EMBEDDING_MODEL` | `BAAI/bge-small-zh-v1.5` | 支持 Hugging Face Repo ID（如 `codefuse-ai/F2LLM-v2-0.6B`）或**本地模型目录绝对路径**（离线/代理环境推荐）。 |
| `LOCAL_ACE_EMBEDDING_DIMENSIONS` | `config.json` 中的 `hidden_size` | **MRL 截断维度**。对于支持 Matryoshka 表示的模型（如 `F2LLM-v2-0.6B`），可设为 `512`、`256` 等以降低 SQLite 向量存储和检索开销；截断后自动执行 L2 归一化。 |
| `ORT_DYLIB_PATH` | 未设置（按系统路径查找） | 显式指定完整版 `onnxruntime.dll`（Windows）/ `libonnxruntime.so`（Linux）/ `libonnxruntime.dylib`（macOS）路径，要求 **v1.17+（ORT API v17+）**。Windows 强烈建议显式配置以绕过系统 stub。 |
| `LOCAL_ACE_ONNX_DEVICE` | 未设置（自动优先 CUDA） | 仅 `local-onnx-cuda` 生效：`cuda` 强制使用 GPU（注册失败直接报错）；`cpu` 强制走 `CPUExecutionProvider`；留空则优先尝试 CUDA，不可用时记录警告并回退 CPU。 |
| `LOCAL_ACE_ONNX_CUDA_DEVICE_ID` | `0` | 多卡环境指定 CUDA 设备编号（整数）。 |
| `LOCAL_ACE_ONNX_CUDA_ARENA_STRATEGY` | `same_as_requested` | CUDA EP 显存 Arena 扩展策略：默认 `same_as_requested` 按需分配以压低峰值显存；设为 `next_power_of_two`（或 `pow2`）按 2 的幂次扩张以换取极少重分配。 |
| `LOCAL_ACE_ONNX_CUDA_MEM_LIMIT_MB` | 未设置（不限制） | 为 CUDA EP 设置显存上限（单位 MiB，如 `4096` 或 `6144`），避免与桌面或其他本地模型抢占显存。 |
| `LOCAL_ACE_ONNX_MODEL_FILE` | 未设置（默认优先 `model.onnx`） | 显式指定模型目录内的权重相对路径（如 `onnx/model_fp16.onnx`）。`local.rs` 同时兼容 `f32` 与 `f16` 输出张量。 |
| `HF_ENDPOINT` | `https://huggingface.co` | Hugging Face 镜像源地址（如 `https://hf-mirror.com`），下载模型文件时自动拼接 `{HF_ENDPOINT}/{model_id}/resolve/main/{file}`。 |
| `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` / `NO_PROXY` | 未设置 | 模型下载 HTTP 客户端的代理与直连绕过规则（支持大小写变量名，如 `http://127.0.0.1:7897`）。 |
| `HF_TOKEN` | 未设置 | 访问受限或私有 Hugging Face 仓库时附带的 Bearer 令牌。 |
| `RUST_LOG` | `warn` | 排错时建议设为 `info` 或 `debug`，可直接查看实际加载的 `dylib`、`ep`、`model`、`external_data` 路径与下载 URL。 |

---

## 3. 离线模型目录结构

当 `LOCAL_ACE_EMBEDDING_MODEL` 指向本地目录时，`local-ace` 按以下结构解析模型文件（以 `codefuse-ai/F2LLM-v2-0.6B` 为例）：

```text
<模型根目录>/
├── config.json            # 读取 hidden_size、max_position_embeddings、model_type
├── tokenizer.json         # 分词器配置（必填）
└── onnx/
    ├── model.onnx         # 计算图（也支持直接放在模型根目录）
    └── model.onnx_data    # 外部权重文件（模型大于 2 GB 时必填，需与 model.onnx 同级）
```

---

## 4. 快速验证模板（Windows PowerShell + CUDA）

```powershell
$env:ORT_DYLIB_PATH = 'C:\path\to\onnxruntime.dll'
$env:LOCAL_ACE_EMBEDDING_PROVIDER = 'local'
$env:LOCAL_ACE_EMBEDDING_MODEL = "$HOME\.cache\local-ace\models\F2LLM-v2-0.6B"
$env:LOCAL_ACE_EMBEDDING_DIMENSIONS = '512'
$env:LOCAL_ACE_ONNX_DEVICE = 'cuda'
$env:HF_ENDPOINT = 'https://huggingface.co'
$env:HTTPS_PROXY = 'http://127.0.0.1:7897'
$env:RUST_LOG = 'info'

# 1. 诊断并拆分统计 load / cold / warm 延迟
.\target\release\local-ace.exe doctor --root <工作区路径>

# 2. 对工作区建索引
.\target\release\local-ace.exe index --root <工作区路径>

# 3. 启动 MCP 服务（语义检索通过 MCP 工具 ace_codebase_search 调用）
.\target\release\local-ace.exe serve --root <工作区路径>
```

### `doctor` 延迟指标说明

启用 `local` 嵌入后端时，`Embedding latency:` 会拆分为三段耗时：

- **`load`**：实例化 `EmbeddingClient` 与 `LocalEmbedder` 的耗时，包含读取权重/分词器、加载 ORT 动态库与初始化执行提供者（EP）。大容量外部权重（如 2.38 GB 的 `model.onnx_data`）主要体现在此阶段。
- **`cold`**：首次执行 `embed_single` 的耗时，包含首次推理、算子/Kernel 初始化与显存工作区分配。
- **`warm`**：紧随其后的第二次 `embed_single` 稳态热推理耗时，用于衡量持续索引或查询时的单次推理基准。

**验证通过标志**：
- `doctor` 输出中的 `Embedding latency:` 形如 `load XXX ms | cold XXX ms | warm XX ms (dim 512)`。
- 日志包含 `Registered CUDAExecutionProvider for local-onnx` 且 `ep="CUDAExecutionProvider"`。

---

## 5. 常见报错与排错指南

### 5.1 Windows `System32\onnxruntime.dll` Stub 拦截

- **报错特征**：
  `Cannot initialize local-onnx: default DLL search would load Windows stub 'C:\Windows\system32\onnxruntime.dll' (2832 bytes), which does not export OrtGetApiBase`
- **根因**：Windows 自带的 WinML 占位 DLL 体积小于 64 KB，不导出标准 ORT C API 符号。`local-ace` 会在加载前主动预检并阻断加载。
- **解决方法**（二选一）：
  1. 设置 `ORT_DYLIB_PATH` 指向完整版 `onnxruntime.dll`（v1.17+）。
  2. 将完整版 `onnxruntime.dll`（及配套 CUDA DLL）复制到 `local-ace.exe` 同级目录。
- **验证**：重新运行 `local-ace doctor`，不再出现 stub 拦截提示。

### 5.2 CUDA EP 注册失败或自动回退到 CPU

- **报错特征**：日志出现 `CUDAExecutionProvider unavailable (...); falling back to CPUExecutionProvider`，或设置 `LOCAL_ACE_ONNX_DEVICE=cuda` 后直接报错。
- **排查步骤**：
  1. **确认编译特性**：二进制必须通过 `--features local-onnx-cuda` 编译。
  2. **确认依赖 DLL 完整**：`local-ace` 会自动从 `ORT_DYLIB_PATH` 所在目录预加载 CUDA/cuDNN 动态库。确保 `onnxruntime_providers_cuda.dll`、`onnxruntime_providers_shared.dll` 以及与 ORT 版本匹配的 `cudart` / `cublas` / `cudnn` DLL 位于 `onnxruntime.dll` 同目录或系统 `PATH` 中。
  3. **检查显卡与驱动**：运行 `nvidia-smi` 确认驱动正常且 `LOCAL_ACE_ONNX_CUDA_DEVICE_ID` 未越界。
- **验证**：以 `RUST_LOG=debug` 和 `LOCAL_ACE_ONNX_DEVICE=cuda` 运行 `local-ace doctor`，确认日志输出 `ep="CUDAExecutionProvider"` 且 `warm` 延迟明显低于 `CPUExecutionProvider`。

### 5.3 模型下载超时或镜像不可达

- **报错特征**：`Request failed for 'https://huggingface.co/...'`、`HTTP 401/403` 或连接超时。
- **排查与解决方法**：
  1. 若需走代理，检查 `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` 格式是否正确（如 `http://127.0.0.1:7897`），必要时设置 `NO_PROXY` 排除内网地址。
  2. 若直连 `huggingface.co` 慢或不通，设置 `HF_ENDPOINT` 指向可用镜像地址。
  3. 若模型需要授权，设置 `HF_TOKEN`。
  4. 大文件（如 `onnx/model.onnx_data`）也可先用支持断点续传的工具下载至缓存目录（`~/.cache/local-ace/models/<sanitized_model_id>/`）或本地目录，再将 `LOCAL_ACE_EMBEDDING_MODEL` 指向本地路径。
- **验证**：运行 `local-ace doctor` 时日志显示下载成功或直接命中本地文件并进入 `load` 阶段。

### 5.4 修改 MRL 维度或更换模型后检索异常

- **现象**：修改 `LOCAL_ACE_EMBEDDING_DIMENSIONS` 或更换模型后，历史缓存向量与新查询向量维度或语义空间不一致。
- **解决方法**：删除工作区下的 `.local-ace/index.db`（或对应缓存目录中的索引库），重新执行 `local-ace index --root <工作区路径>`。
- **验证**：`local-ace doctor` 输出的 `dim` 与预期 MRL 维度一致，且 `cached_embeddings` 与 `total_chunks` 数量匹配。
