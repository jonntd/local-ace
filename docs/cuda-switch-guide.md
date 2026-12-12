# Local-ACE CUDA 模式切换与验证指南

本文记录在本机（Windows + RTX 5060 Ti）上把 Local-ACE 从默认的纯词法模式切换到 **CUDA GPU 嵌入推理**的完整步骤，以及已实测的性能数据。所有操作均未修改工程源码，也未改动系统 PATH 或注册表。

## 1. 三种运行模式

| 模式 | 二进制 feature | 配置 | 实际效果 |
| --- | --- | --- | --- |
| 默认 | 无 | `provider = disabled`（默认） | 纯词法检索，MCP 输出标 `[lex]` |
| 本地 ONNX / CPU | `local-onnx` | `LOCAL_ACE_EMBEDDING_PROVIDER=local` + 完整 ORT DLL | hybrid 检索，含 `[lex,sem]` |
| 本地 ONNX / CUDA | `local-onnx-cuda` | 同上，另加 `LOCAL_ACE_ONNX_DEVICE=cuda` + CUDA 版 ORT DLL | hybrid 检索，GPU 推理，延迟最低 |

当前仓库的 `target/release/local-ace.exe` 已恢复为**默认构建**（无 feature）。

## 2. 本机依赖位置

- 工程根目录：`C:\Users\YX\Downloads\local-ace-phase1\local-ace`
- CUDA 版 ONNX Runtime 及依赖 DLL（测试时下载并保留，约 2.9 GB）：
  `C:\Users\YX\AppData\Local\Temp\ort-gpu\runtime`
  - `onnxruntime.dll`、`onnxruntime_providers_cuda.dll`、`onnxruntime_providers_shared.dll`
  - CUDA 13.2 运行库：cublas / cudart / nvrtc / cufft / curand
  - cuDNN 9 DLL：复用本机 CUDA 12.4 工具箱
- 嵌入模型：`C:\Users\YX\.cache\local-ace\models\F2LLM-v2-0.6B`
  - `onnx/model_fp16.onnx` + `onnx/model_fp16.onnx_data`
  - `tokenizer.json`
- 默认二进制备份：`/tmp/local-ace-default.exe`

## 3. 切换到 CUDA 模式

```bash
cd "C:/Users/YX/Downloads/local-ace-phase1/local-ace"

# 1) 备份当前二进制（切回时用）
cp target/release/local-ace.exe /tmp/local-ace-default.exe

# 2) 编译 CUDA 版本（首次约 24 秒，后续有缓存会更快）
"C:/Users/YX/.cargo/bin/cargo.exe" build --release -p ace-cli --features local-onnx-cuda

# 3) 设置运行时环境变量
export PATH="C:/Users/YX/AppData/Local/Temp/ort-gpu/runtime:$PATH"
export ORT_DYLIB_PATH='C:\Users\YX\AppData\Local\Temp\ort-gpu\runtime\onnxruntime.dll'
export LOCAL_ACE_EMBEDDING_PROVIDER=local
export LOCAL_ACE_EMBEDDING_MODEL='C:\Users\YX\.cache\local-ace\models\F2LLM-v2-0.6B'
export LOCAL_ACE_EMBEDDING_DIMENSIONS=512
export LOCAL_ACE_ONNX_MODEL_FILE='onnx/model_fp16.onnx'
export LOCAL_ACE_ONNX_DEVICE=cuda
```

验证：

```bash
./target/release/local-ace.exe doctor --root . | head -5
```

成功标志：日志出现 `Registered CUDAExecutionProvider for local-onnx device_id=0` 与 `ep="CUDAExecutionProvider"`，且 `Embedding latency:` 显示 `(dim 512)`。

## 4. 切回默认模式

```bash
cd "C:/Users/YX/Downloads/local-ace-phase1/local-ace"
cp /tmp/local-ace-default.exe target/release/local-ace.exe
unset ORT_DYLIB_PATH LOCAL_ACE_EMBEDDING_PROVIDER LOCAL_ACE_EMBEDDING_MODEL \
      LOCAL_ACE_EMBEDDING_DIMENSIONS LOCAL_ACE_ONNX_MODEL_FILE LOCAL_ACE_ONNX_DEVICE

./target/release/local-ace.exe doctor --root . | head -5
# 期望：Embedding latency: skipped (provider disabled)
```

## 5. 实测性能对比

同一工程、同一索引、同一模型（F2LLM-v2-0.6B fp16，MRL 截断 512 维）：

| 指标 | CPU（普通 ORT DLL） | CUDA GPU | 说明 |
| --- | --- | --- | --- |
| 模型加载 | 3.5–4.0 s | 2.8 s | 一次性 |
| 冷推理 | 418 ms | 8205 ms | GPU/cuDNN 首次初始化 |
| 热推理（单查询） | 219 ms | **16 ms** | 约 13.7 倍 |
| `bench recall` P95 | 276.75 ms | 102.37 / 84.36 ms | 约 2.7–3.3 倍 |
| Hit@5 | 0.948 | 0.948 | 质量不变 |
| MRR | 0.861 | 0.854 | 基本不变 |
| nDCG@10 | 0.870 | 0.862 | 基本不变 |
| EN / ZH Hit@5 | 0.931 / 0.966 | 0.931 / 0.966 | 不变 |

结论：GPU 只改推理速度，不改检索质量；代价是首次冷启动 8.2 秒和 2.9 GB 的 DLL 依赖包。

## 6. 常见问题

| 现象 | 原因 | 处理 |
| --- | --- | --- |
| `Local embedding backend is not compiled in` | 二进制没有 feature | 重新执行 `cargo build --release -p ace-cli --features local-onnx-cuda` |
| `default DLL search would load Windows stub ... onnxruntime.dll` | 没设 `ORT_DYLIB_PATH` 或指向了 System32 的 2.8 KB stub | 指向 `C:\Users\YX\AppData\Local\Temp\ort-gpu\runtime\onnxruntime.dll` |
| `CUDAExecutionProvider requested ... failed to register` | ORT DLL 不含 CUDA EP，或缺少 provider DLL | 确认使用的是 `onnxruntime-gpu 1.32.0` 解压出的 DLL |
| 客户端里仍然只有 `[lex]` | 环境变量没被 MCP 客户端进程继承 | 把环境变量写进客户端的 MCP 配置，或用包装脚本启动 |
| 恢复二进制时报 `Device or resource busy` | 有遗留的 `local-ace serve` 进程 | 结束该进程后再 `cp` |
| 首次查询要 8 秒 | CUDA/cuDNN 初始化 | 只在服务启动时发生一次，后续热查询 16 ms |

## 7. 由 MCP 客户端启动时保留环境变量

`export` 只对当前终端有效。若由 Claude Code / Cursor 等客户端拉起 `serve`，需要在 MCP 配置里提供 `env`，例如 `.mcp.json`：

```json
{
  "mcpServers": {
    "local-ace": {
      "command": "C:/Users/YX/Downloads/local-ace-phase1/local-ace/target/release/local-ace.exe",
      "args": ["serve", "--root", "C:/Users/YX/Downloads/local-ace-phase1/local-ace"],
      "env": {
        "ORT_DYLIB_PATH": "C:/Users/YX/AppData/Local/Temp/ort-gpu/runtime/onnxruntime.dll",
        "LOCAL_ACE_EMBEDDING_PROVIDER": "local",
        "LOCAL_ACE_EMBEDDING_MODEL": "C:/Users/YX/.cache/local-ace/models/F2LLM-v2-0.6B",
        "LOCAL_ACE_EMBEDDING_DIMENSIONS": "512",
        "LOCAL_ACE_ONNX_MODEL_FILE": "onnx/model_fp16.onnx",
        "LOCAL_ACE_ONNX_DEVICE": "cuda"
      }
    }
  }
}
```

更稳妥的做法是写一个包装脚本，在其中设置环境变量后再启动 `local-ace`，然后让 MCP 配置指向该脚本。

## 8. 真实交互延迟（启动服务 + 连续 8 个问题）

测试方式：启动 `local-ace serve`，发 1 次 `initialize`，再连续发 8 个真实检索问题（中英混合，最后一个重复第一个以测缓存），记录每轮 JSON-RPC 往返耗时。两轮结果：

| 模式 | 启动（含模型加载） | 首查询 | 热查询（第 2–7 个） | 重复查询 | 8 题总耗时 |
| --- | --- | --- | --- | --- | --- |
| 默认（纯词法） | 1.4–1.5 s | 3–15 ms | 2–16 ms | 2 ms | 1.4–1.6 s |
| ONNX CPU | 4.0–4.6 s | 317–349 ms | 198–361 ms | 3 ms | 5.8–6.4 s |
| **ONNX CUDA** | 4.2–5.5 s | 428–607 ms | **12–16 ms** | 2 ms | 4.9–6.0 s |

解读：

- **热查询提速最明显**：CUDA 模式每个新问题约 15 ms，CPU 模式约 200–350 ms，约 **15 倍**；且 CUDA 热查询已经接近纯词法模式的延迟，但保留了 `[lex,sem]` 语义召回（每个查询 5–8 个语义命中）。
- **启动开销会稀释总收益**：模型加载要 4–5 秒。如果每问一次就重启服务，CUDA 与 CPU 的总耗时接近；真实 MCP 使用方式是客户端启动一次、长期驻留，所以 GPU 的优势会完全体现。
- **重复问题几乎免费**：三种模式的重复查询都是 2–3 ms，因为 `query_vec_cache` 命中，不再做嵌入。

## 9. 注意事项

- 不要在真实工程上直接运行 `index --root . --force`：会删除现有索引及其中缓存的 embedding。
- 临时 DLL 包位于系统临时目录，可能被清理工具删除；若删除需重新下载 `onnxruntime-gpu 1.32.0` 并重新汇集 CUDA DLL。
- 本方案不是纯 Rust，依赖系统 DLL；如果你需要零系统依赖，只能走 candle + BERT 小模型路线，并接受换模型和重建索引。
