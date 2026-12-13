# 变更说明：watcher 停止路径（4.2）与 reconcile 空跑短路（4.3）

- 日期：2026-12-13
- 对应报告：`docs/perf-analysis.md` 第 4.2、4.3 节
- 状态：已实施并验证，**未提交**
- 范围：仅这两项。`reconcile.rs` 里本批次之外的改动属于此前性能批次，不在本说明内。

## 1. 摘要

| 项 | 内容 | 结果 |
|---|---|---|
| 4.3 | `reconcile_workspace` 在 walk 无变化时不开写事务 | 空跑 p50 **3.75 → 2.43 ms**（555 文件）、**786 → 457 µs**（49 文件） |
| 4.2 | watcher 用 `Condvar` 唤醒替代 200 ms 轮询 | `stop()` **175.96 ms → 0.21–0.54 ms**（n=5） |
| 4.2 附带 | 修掉事件路径前缀剥离的既有缺陷 | 工作区路径含符号链接时事件不再被静默丢弃 |

功能、对外接口、输出内容、数据库 schema 均未改变；无 DDL 变更，故 `CURRENT_SCHEMA_VERSION` 不动。

## 2. 变更一：4.3 reconcile 空跑短路

### 问题

`reconcile_workspace` 无论树有没有变化，都先 `store.conn_mut().transaction()`、再建边作用域临时表。空跑时这些工作全部无意义，但每次 `serve` 启动都要付一遍。

### 改动

1. walk 结束后、开事务之前先判定：

```rust
if candidates.is_empty() && vanished.is_empty() {
    return Ok(report);
}
```

`candidates` 是 size + mtime 未命中的文件；`vanished` 是"索引里有、walk 里没有"的路径，提前到事务外算好并复用给删除循环。
2. outbox 孤儿清理（`DELETE FROM outbox_events WHERE chunk_id NOT IN (SELECT id FROM chunks)`）从无条件执行移进"确有变更"分支。孤儿行只可能由写操作产生，而队列行与 chunk 在同一事务内写，所以不写就不可能产生孤儿。
3. 逐文件 `stat` 保持原样。它是判断内容有没有动的唯一手段，也是这条改动的正确性底线——**不能用目录 mtime 代替**，同目录新增文件不会改变目录的 mtime。

### 修正一条此前的错误结论

性能报告初稿写的是"旧实现每次启动都改 WAL，白占磁盘"。**实测为假**：旧实现空跑 100 轮后 `index.db` 与 `-wal` 与 100 轮前字节完全一致。原因是命中 0 行的 `DELETE` 不产生脏页，SQLite 的提交因此落不了盘。

所以省下的 1.3 ms 是事务开启与临时表构建，不是磁盘写入。这条改动的价值因此变为**把"不写"从巧合变成显式保证**：依赖"零行 DML 不脏页"这个巧合，任何一句将来会碰页的语句都会让每次启动静默变成写操作。

### 实测（release，p50，同树同二进制，只切换这一个变量）

| 语料 | 改前 | 改后 |
|---|---|---|
| 555 个 `.rs`（7.9 MB，cargo registry 源码拷贝） | 3.75 ms | 2.43 ms（−35%） |
| 49 个文件（本仓库 `git archive` 副本） | 786 µs | 457 µs（−42%） |

### 风险

- 漏检窗口未扩大：比较仍用 `mtime_ns`（纳秒）+ 文件大小，与改动前一致。
- 行为面唯一变化：空跑时不再执行 outbox 孤儿清理。理由见上，孤儿不可能由空跑产生。
- 未做"更大版本"（用目录 mtime 跳过整段 walk）。在 49 文件规模 walk 本身只占 0.2 ms，收益不抵漏检风险。

## 3. 变更二：4.2 条件变量替代轮询

### 问题

工作线程阻塞在 `mpsc::recv_timeout(200ms)`，停止标志是裸 `AtomicBool`——只有等超时才可能读到它。4.1 的 detach 就是为了不陪这 200 ms，代价是线程滞留。实测 `stop()` 花 **175.96 ms**，正好是超时剩余量。

### 改动

```rust
struct Shared { state: Mutex<State>, ready: Condvar }
struct State  { pending: Vec<String>, stopping: bool }
```

1. **频道整体换成共享状态**。worker 有两个互不相关的唤醒源（文件变更、关闭），`recv_timeout` 只能被其中一个叫醒。两个源必须共用同一把锁。
2. **`signal_stop()` 持锁置位并 `notify_all`**。若拆成"先原子置位、后 notify"，就留下"检查完状态、还没进入 wait"的窗口；同锁后该窗口不存在。
3. **`Condvar::wait`，不留超时**。留超时等于把轮询换个名字，还会把"丢失唤醒"从"挂住"伪装成"慢 N 秒"。能这样做的前提就是第 2 点。
4. **debounce 回调在自己的线程完成前缀剥离与忽略过滤**，只在最后加锁 `extend` + `notify`，worker 的临界区里没有字符串处理。
5. **`Drop` 仍然 detach，不 `join`**。worker 可能正卡在 reconcile 中途，join 会把这段延迟转嫁给调用方。区别是空闲线程被通知后立刻退出，滞留窗口从 200 ms 降到微秒级。`stop()` 保留同步 join 语义（空闲时 < 1 ms）。

### 附带的既有缺陷修复

事件路径原本用字面 `strip_prefix(workspace_root)`，而平台 watcher 上报的是**解析后的真实路径**。macOS 上 `std::env::temp_dir()` 是 `/var/folders/...`、真实路径是 `/private/var/folders/...`，于是工作区路径里只要有符号链接，**每个事件都被静默丢弃**，增量索引完全不工作，且没有任何报错。旧代码同样如此——200 ms 轮询只会去看频道为空，永远发现不了。

现在同时试 `root` 与 `root.canonicalize()` 两段前缀：每会话一次 syscall，而不是每事件一次。

### 实测

| 指标 | 改前 | 改后 |
|---|---|---|
| `stop()`（worker 已 parked） | 175.96 ms | 0.21 / 0.22 / 0.28 / 0.30 / 0.54 ms（n=5） |
| 端到端 `serve` + 1 次 search | 13.5 ms | 10.89 ms（n=9 p50，9/9 成功，min 10.2 / max 56.6） |

端到端 13.5 → 10.89 ms 的差值**未逐项归因**：其中只有约 0.3 ms 能确定来自 4.3，其余混有机器负载差异。

### 风险

- 丢失唤醒：由"谓词判定与 `wait` 在同一临界区"排除；`wait` 无超时是这一点的**依赖条件**，不是疏忽。
- 死锁：回调只在短暂临界区里加锁；worker 取走 `pending` 后立刻放锁再 reconcile，两者不会互相等待。
- `stop()` 仍会被正在执行的 reconcile 拖住（与 4.1 相同的固有边界）。
- **新增缺口**：移除超时后 watcher 没有健康信号。平台 backend 若停止投递事件，索引只是不再更新、不报错。已记入 `AGENTS.md` 已知缺口表，未做存活探测。
- 测试代价：唤醒测试在 macOS 上约 1.8 s（FSEvents 自身延迟，非本代码），`ace-engine` 单测从 0.49 s 变 2.28 s。

## 4. 改动文件

| 文件 | 改了什么 |
|---|---|
| `crates/ace-engine/src/sync/reconcile.rs` | 空跑短路 + outbox 清理下沉 + 删除循环复用 `vanished`；新增守卫测试 |
| `crates/ace-engine/src/sync/watcher.rs` | `Mutex`/`Condvar` 替换 mpsc 轮询；前缀剥离支持 canonical 路径；新增 2 个测试 |
| `docs/perf-analysis.md` | 4.2、4.3 两节按实测重写；摘要表补一行复测数据；执行顺序标注完成 |
| `AGENTS.md` | 新增不变式 10（空跑不写库）、11（停止信号与唤醒同锁 + 路径双前缀）；已知缺口补一条 watcher 无健康信号 |

## 5. 验证证据

| 命令 | 结果 |
|---|---|
| `cargo test --workspace` | **237 passed / 0 failed**（40+2+4+17+2+23+149） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 零输出 |
| `cargo run --release -- bench incremental` | 8 步全部 `missing=0 ghost=0` |
| `cargo run --release -- bench recall` | EN Hit@5 **0.621**（门槛 ≥0.600）、MRR **0.485** |
| `cargo run --release -- bench hot` | row fetch **4.5×**、fast path **21/24**、prose **0/3** |
| `cargo run --release -- doctor` | `SQLite integrity: ok`、`outbox_pending 0`（边数随语料变动，不宜引用具体值） |

召回数字与 4.3 那轮一致。语料因本批次改文档从 1171 → 1180 chunk，属语料变化，非代码影响。

### 两条守卫测试都做过反证

不这么验证无法确认测试有判别力——4.3 的第一版测试就白写了。

- **4.3**：`test_a_reconcile_that_finds_no_change_writes_nothing`。
  - 只断言"db/WAL 字节不变"**不能**判别：旧代码字节也不变。补上 `sqlite_temp_master` 计数不变后才有判别力。
  - 把跳过改成 `if false`，测试失败：临时表 6 vs 基线 2；恢复后通过。
- **4.2**：`test_stop_does_not_wait_for_a_poll_interval`。
  - 把信号路径换回旧语义（`wait_timeout(200ms)` + `signal_stop` 不 notify），测试失败并打印 `stop() took 175.96ms`。
- **4.2 前缀缺陷**：`test_a_change_wakes_a_waiting_worker`。去掉 `canonicalize` 回退，测试失败（事件全丢、5 s 内 revision 不动）；恢复后通过。

## 6. 回滚

```bash
# 4.2 单独回滚（该文件只有本批改动）
git checkout -- crates/ace-engine/src/sync/watcher.rs

# 4.3 与先前性能批次同文件，需按 hunk 回退：
git diff crates/ace-engine/src/sync/reconcile.rs    # 定位 `vanished` / 空跑短路 / outbox 下沉三段
```

文档与规范（`docs/perf-analysis.md`、`AGENTS.md`）可与代码分开回退，二者不影响运行时。

## 7. 未完成

- 4.3 的"更大版本"（目录 mtime 跳过 walk）：**不做**，理由见第 2 节。
- watcher 存活探测：未做，已记入已知缺口。
- `WatcherHandle::stop()` 目前没有生产调用点（只有测试）。`serve` 走 `Drop` 的 detach 路径，因此 4.2 的收益主要体现在"空闲线程立即退出"与"`stop()` 成为可用的同步关闭手段"，不在端到端延迟的主路径上。
