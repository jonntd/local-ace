# 性能瓶颈分析与优化方案

测量对象：`local-ace` release 构建，macOS，workspace 为 `/Users/jonntd/Documents/ace`。
语料：53 个文件、1146 个 chunk、7190 条 edge、库文件 5.3 MB、`embedding.provider = disabled`。
所有数字为 7–9 次运行的中位数，冷热状态在每条结论中单独标注。

---

## 1. 结论先行

| 判断 | 结论 |
|---|---|
| 100× 是否可达 | **不可达**。目标 219 ms → 2.19 ms，而仅进程启动就是 6.6 ms |
| 端到端理论天花板 | 约 33×（219 / 6.6），且要求其余工作全部归零 |
| 已实施并实测 | **17.1×**（230.6 ms → 13.5 ms），修掉一处 200 ms 的退出阻塞（见 4.1） |
| 另一条已实施项 | `index` 17.3 → 13.9 ms（git 扫描短路，见 4.4） |
| 4.1 / 4.3 / 4.2 全部实施后复测 | **10.89 ms**（n=9 p50，9/9 成功，min 10.2 / max 56.6）；与 13.5 ms 的差值**未逐项归因**，含 4.3 的 0.3 ms 与机器负载差异 |
| 叠加其余优化后的现实区间 | 约 18–20×（11–13 ms），受进程启动成本封顶 |
| 真正的性能风险不在检索 | 单次检索 120 µs，已优于目标三个数量级 |

一句话：这个项目的检索已经足够快，慢的是**进程生命周期**。任何以“查询耗时”为口径的 100× 目标都不成立，因为它测量的不是检索。

---

## 2. 基线数据

### 2.1 端到端

| 场景 | 耗时 |
|---|---|
| `--version`（纯启动） | 6.6 ms |
| `serve` + `initialize`（不建会话） | 6.3 ms |
| `serve` + 一次搜索（会话懒建） | **219–232 ms** |
| `serve` + 51 次搜索 | 25.4 ms（修掉退出阻塞后） |
| 单次检索增量（51 次与 1 次之差 / 50） | **120 µs** |

### 2.2 会话内各阶段（临时插桩实测，已移除）

| 阶段 | 耗时 |
|---|---|
| `SqliteStore::open` | 5.6 ms |
| `reconcile_workspace`（无变更） | 4.8 ms |
| `reconcile_workspace`（有变更） | 20–340 ms |
| git head 检查 + watcher 启动 | 1.5 ms |
| embedding / outbox / 向量索引（provider 关闭） | 1.5 ms |
| `dispatch_tool`（`ace_workspace_status`） | 2.7–6.0 ms |

会话内部合计 5.5 ms，端到端却是 219 ms —— **差额 213 ms 不在会话里**。

### 2.3 SQL 层

`ace_workspace_status` 依赖的 13 条 `COUNT`（其中一条带 `EXISTS` 子查询）在 sqlite3 CLI 逐条计时，合计 **< 10 ms**；最慢的一条（`edges_bare_resolvable`）6 ms。`stats_fingerprint` 有注释记录 0.045 ms。SQL 不是瓶颈。

### 2.4 其他基线

| 指标 | 值 |
|---|---|
| `index`（增量，无变更） | 16.2 ms |
| 其中 git 历史扫描 | 4.6 ms |
| `doctor` | 22.9 ms |
| row fetch（40 id，批量 / 逐条） | 0.81 / 3.76 µs per id（4.7×） |
| 快路径命中（符号查询） | 20/24，embed 调用 24 → 4 |

---

## 3. 瓶颈定位过程

不是推断，是逐层二分：

1. **二分固定成本与规模成本**：单文件仓库首次调用 10.9 ms，本仓库 224.7 ms ⇒ 成本随仓库规模增长，固定初始化只有约 10 ms。
2. **二分工具类型**：`initialize` 6.3 ms、`outline` 246 ms、`search` 232 ms、`status` 224.7 ms ⇒ 只要建立会话就慢，与查询内容无关。
3. **插桩会话内部**：五个阶段合计 5.5 ms ⇒ 慢点不在会话内。
4. **回填缺口**：219 − 6.6（启动）− 5.5（会话）− 3（分派）≈ 204 ms，与 `watcher.rs:117` 的 `recv_timeout(Duration::from_millis(200))` 数值吻合。
5. **因果验证**：把该超时临时改为 5 ms，端到端从 219 ms 降到 **18.8 ms**；改回 200 ms 后恢复到 230.6 ms。可逆，因果成立。

根因：`WatcherHandle::drop`（`watcher.rs:83`）先置 `stop` 再 `join()`，而工作线程正阻塞在 200 ms 的 `recv_timeout` 上。**每一个短命会话都要为空转的 200 ms 买单。**

---

## 4. 优化方案

### 4.1 修复退出阻塞（已实施，实测 17.1×）

**状态**：已实施并验证（`crates/ace-engine/src/sync/watcher.rs`）。

**改动**：`Drop for WatcherHandle` 只置停止标志，不 `join`；显式 `stop()` 保留 `join` 语义。

```rust
impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.join.take(); // drop 即 detach，不等待
    }
}
```

**为什么 detach 是安全的**：停止标志在工作线程里被检查两次——循环顶部一次，收到事件后、**调用 `reconcile_workspace` 之前**再一次。所以已置标志的线程不会打开 store、不会写库、不会清 dirty 集合，只会在下一次唤醒时退出。停止标志的存取从 `Relaxed` 提到 `Release`/`Acquire`，与这一语义配对。

**适用条件**：进程即将退出、或会话被丢弃后不再需要 watcher 的场景。本项目的 `serve` 属于前者；`roots/list` 切换根目录时新旧索引文件不同，也不会互相争用。

**风险（低）**
- 丢弃后最多 200 ms 内线程仍存活（仅空转，无 DB 写入）。进程退出时直接回收；SQLite 的 WAL 由下一次打开时回滚。
- 若 worker 恰在 reconcile 中途被丢，该次 reconcile 会跑完（标志只在 reconcile 前检查）。这是 detach 的固有代价，也是它比 join 更快的原因之一：join 会把这段不可中断的耗时转嫁给调用方。
- 若将来出现"长驻进程里高频创建/销毁 session"的用法，改用 4.2 的方案可以把这个窗口也消掉。

**验证（本轮实测）**
- 端到端 `serve` + 1 次 search：`230.6 ms → 13.5 ms`（n=9 p50），25 次采样分布 13–16 ms，p90 15.8 ms。
- 229 个测试全绿；`clippy --workspace --all-targets -- -D warnings` 零输出。
- 召回**零影响**，用受控实验确认：只回退 `watcher.rs`、同库同二进制，`bench recall` 三次输出逐位相同（0.603 / 0.479 / 0.496）。
- `bench hot` 指标不变（row fetch 4.7×、fast path 20/24、prose 0/3）；`bench incremental` 8 步全部 `missing=0 ghost=0`；`doctor` integrity ok；MCP 5 个工具冒烟通过。

### 4.2 用唤醒替代轮询（已实施，实测 stop 176 ms → 0.28 ms）

**状态**：已实施并验证（`crates/ace-engine/src/sync/watcher.rs`）。

**原状**：工作线程阻塞在 `mpsc::recv_timeout(200ms)`，停止标志是一个裸 `AtomicBool`——只能等超时才有机会读到它。4.1 的 detach 正是为了不陪这 200 ms，代价是线程滞留。实测 `stop()` 耗时 **175.96 ms**，就是超时剩余量。

**改动**

- 频道换成 `Shared { Mutex<State>, Condvar }`，`State { pending: Vec<String>, stopping: bool }`。两个唤醒源（debounce 回调、shutdown）必须共用同一把锁，否则就回到“一个源能叫醒、另一个只能靠超时”。
- `signal_stop()` 在**持锁状态下**置 `stopping` 并 `notify_all`。置标志与唤醒拆成两步（先原子置位、后 notify）会留下“检查完状态、还没进入 wait”这个窗口；同锁后该窗口不存在。
- 等待用 `Condvar::wait`，**不留超时**。留超时等于把轮询换个名字，还会把丢失的唤醒从“挂住”变成“慢 5 秒”，更难查。
- debounce 回调在自己的线程里完成前缀剥离与忽略过滤，只在最后加锁 `extend` + `notify`，临界区里没有字符串处理。
- `Drop` 仍然 detach（不 `join`）：worker 可能正在 reconcile 中途，`join` 会把这单延迟转嫁给调用方。区别是现在空闲线程被通知后立刻退出，滞留窗口从 200 ms 降到微秒级。

**实测**

| 指标 | 原状 | 现状 |
|---|---|---|
| `stop()`（worker 已 parked） | 175.96 ms | 0.21 / 0.22 / 0.28 / 0.30 / 0.54 ms（n=5） |
| 端到端 `serve` + 1 次 search | 13.5 ms | 10.89 ms（n=9 p50，9/9 成功，min 10.2 / max 56.6） |

**顺带修掉一个真实缺陷（不是本次改动引入的）**

事件路径的前缀剥离用的是字面 `strip_prefix(workspace_root)`，而平台 watcher 上报的是**解析后的真实路径**。macOS 上 `std::env::temp_dir()` 是 `/var/folders/...`、真实路径是 `/private/var/folders/...`，于是工作区只要路径里有符号链接，**每一个事件都被静默丢弃**，增量索引彻底不工作；旧代码同样如此，200 ms 轮询只会去看频道，永远发现不了。现在按 `cb_root` 与 `cb_root.canonicalize()` 两段前缀各试一次（每会话一次 syscall，而不是每事件一次）。

**风险（低）**
- 丢失唤醒：已由“谓词判定与 `wait` 在同一临界区”排除；`wait` 无超时是这一点的**依赖条件**，不是疏忽。
- 死锁：回调只在短暂临界区里加锁，worker 取走 `pending` 后立刻放锁再 reconcile，两者不会互相等待。
- `stop()` 仍会被正在执行的 reconcile 拖住（与 4.1 相同的固有边界）。

**验证**
- `test_stop_does_not_wait_for_a_poll_interval`：spawn 后 30 ms 调 `stop()`，要求 < 100 ms。把信号路径换回“只置标志 + 200 ms 超时”后该测试失败（`stop() took 175.96ms`），恢复后通过。
- `test_a_change_wakes_a_waiting_worker`：worker 已 parked 后写文件，要求 5 s 内 revision 自增。去掉 `canonicalize` 回退时该测试失败（事件全部丢弃），恢复后通过——它是那个前缀缺陷的回归守卫。

### 4.3 启动 reconcile 条件化（已实施最小版本，实测 −35% ~ −42%）

**状态**：已实施并验证（`crates/ace-engine/src/sync/reconcile.rs`）。

**原状**：`WorkspaceSession::open`（`mcp_server.rs:151`）无条件执行 `reconcile_workspace`，函数内部无条件开写事务、无条件建边作用域临时表。无变更时在 555 文件树上 p50 3.75 ms。

**改动**：保留 walk（逐文件 `stat`，这是正确性底线），walk 结束、写事务开启之前先做一次判定：若无候选文件（size+mtime 全部命中）且无消失路径，直接 `return Ok(report)`。同时把 outbox 孤儿清理从无条件执行移进“确有变更”分支——孤儿行只可能由写操作产生，而队列行和 chunk 在同一个事务里写，所以不写就不可能产生孤儿。

**实测（release，p50，同树同二进制，只切换这一个变量）**

| 语料 | 原状 | 现状 | 差值 |
|---|---|---|---|
| 555 个 `.rs`（7.9 MB，registry 源码拷贝） | 3.75 ms | 2.43 ms | −1.32 ms（−35%） |
| 49 个文件（本仓库 `git archive` 副本） | 786 µs | 457 µs | −330 µs（−42%） |

**原判断已修正**：报告初稿写“每次启动都改 WAL”是**错的**。实测旧实现在 100 轮空跑后 `index.db` 与 `-wal` 字节完全一致——命中 0 行的 `DELETE` 不产生脏页，SQLite 的提交因此落不了盘。省下的 1.3 ms 是事务与临时表构建开销，不是磁盘写入。所以这条改动的价值是“把不写变成显式保证”，而不是“修掉一处磁盘写”：依赖“零行 DML 不脏页”这个巧合，任何一句将来会碰页的语句都会让每次启动变成写操作。

**适用条件**：启动路径、且库已由 `index` 构建过。

**风险（低，已降到原评估以下）**
- 漏检来源仍是 mtime 精度（比较用 `mtime_ns`，纳秒）与“同秒内同尺寸改写 + mtime 未变”。该窗口是既有设计，本次未扩大。
- 不用目录 mtime 替代逐文件检查，原因见改动：同目录新增文件不会改目录 mtime 之外的状态。
- 行为面唯一变化：outbox 孤儿清理不再在空跑时执行。孤儿只能由本函数内的写产生，因此不漏。

**验证**：新增 `test_a_reconcile_that_finds_no_change_writes_nothing`，断言两件事——空跑后数据库与 WAL 字节不变，且临时表数量不增长（后者才是真正的判别条件：旧代码字节也不变，只有临时表会多出 4 张）。把跳过逻辑改成 `if false` 时该测试失败（6 vs 2），恢复后通过。`bench incremental` 8 步 `missing=0 ghost=0` 保持。

### 4.4 git 扫描短路（已实施，实测 17.3 → 13.9 ms）

**状态**：已实施并验证（`crates/ace-engine/src/git/scanner.rs`、`crates/ace-cli/src/mcp_server.rs`）。

**原状**：`scan_git_history`（`git/scanner.rs:46`）自身没有“HEAD 未变”判断；`serve` 在调用前自己比了一次 HEAD，`index`（`main.rs:209`）无条件调用。同一个函数，两条路径行为不同，每次 `index` 都 `rev_walk` + `DELETE FROM git_cochange` + 重算（上限 `max_commits_scan = 1000`）。

**改动**：判断下沉到 `scan_git_history`，成为唯一权威。
- 跳过条件是三元组：`git_head` + `git_scan_fingerprint` + `git_scanned_at` 同时匹配。只比 HEAD 不够——权重依赖半衰期、表内容依赖两个 commit/path 上限，规则变了却复用旧结果就是错的。
- 跳过不是“什么都不做”：权重随时间衰减，跳过时按 `0.5^(elapsed/half_life)` 统一缩放存量权重。这是**等式而非近似**（每对文件年龄同样增长），再按阈值剔除跌到 0.05 以下的行，与全量重扫一致。
- 衰减幅度 < 0.01%（默认 30 天半衰期下约 1 小时）时**不开启写事务**，否则 `serve` 每次启动都要改 53 行、白占 WAL。
- `serve` 删掉了自己的 HEAD 判断，改为无条件调用；`git history:` 那行只在真的扫了时打印。

**适用条件**：仓库有提交历史且 `git.enabled = true`。

**风险（低）**
- amend / rebase / 强制推送都改 HEAD，仍会重扫；同一 HEAD 下的工作区改动不属于历史，归 reconcile 管。
- 保留性风险：`classify_decision` 规则若修改，必须 bump `scan_fingerprint` 的版本前缀（`v1`），否则旧分类会被继续复用。已写进函数注释。
- 剩余小偏差：衰减缩放是一次乘法，全量重扫是逐 commit 求和，浮点尾部可能差 ~1e-16。实测 53 对的比值一致到 8.8e-13。

**验证（本轮实测）**
- `index`：17.3 → **12.9–13.9 ms**（p50，两次各 n=5，差异来自当次是否刷新工作区）。
- `serve` + 1 search：**14.5 ms**（p50，n=11），与改动前的 13.5–14.6 区间一致，无回归。
- 等价性（真实库对拍，不只是 COUNT）：跳过路径 vs 全量重扫 53 对文件，`cochange_count` 全同，权重比值一致到 **8.8e-13**，对应两者相隔的 1.7 秒衰减。
- 行为：清掉扫描标记后 `serve` 打印 `git history: 14 commits, 9 decisions, 53 co-change pairs`（格式不变），标记恢复后静默；`git_cochange` 只在 `ace_related_files` 一处被读取，检索链路不经过它。
- 234 个测试（新增 5 个守卫）全绿；clippy `-D warnings` 零输出；`bench hot` 4.6× / fast path 21/24 / prose 0/3；`bench incremental` 8 步全 `missing=0 ghost=0`；`doctor` integrity ok；5 个 MCP 工具冒烟通过。

### 4.5 启动成本（可选，收益 2–4 ms）

`--version` 6.6 ms 含 21 MB 二进制加载与 tokio runtime 初始化。可做的只有：减小二进制、延迟创建 runtime、避免不必要的动态链接。**收益有限，不建议作为主攻方向**——它无法突破 100× 所需的数量级。

---

## 5. 为什么 100× 不可达

| 硬下限 | 值 | 说明 |
|---|---|---|
| 进程启动 | 6.6 ms | `--version` 即已付，无任何业务逻辑 |
| 目标值 | 2.19 ms | 219 / 100 |
| 结论 | 6.6 > 2.19 | 即使把会话、检索、退出全部优化为 0，也到不了 100× |

理论天花板 33×（219 / 6.6），且要求其余全部归零，实际不可实现。现实区间 15–17×。

**若把口径换成“常驻进程内的单次检索”**：当前 120 µs，再提升 100× 需 1.2 µs，低于一次 SQLite 查询的下限（tens of µs），同样不成立。

**唯一存在 100× 可能的地方是索引构建**：当前解析是串行的，tree-sitter 可按文件并行；若目标是“万级文件仓库的全量 index”，并行化 + 增量跳过理论上可达一个数量级甚至更多。但**本仓库只有 53 个文件、全量 index 17 ms，无法验证这个假设**——需要单独的大语料基准，不能拿小仓库的数字外推。

---

## 6. 可量化的验证方式

复现任何一条改动的前后对比，必须满足以下条件，否则数字不可信（本仓库的历史教训：改代码会改变被索引的语料，导致“优化”实测成回退）。

1. **固定语料**：先 `local-ace index` 让库与工作区一致，测量期间不修改任何源文件。若必须改代码来验证，先复制一份库与工作区，或接受“语料变化”并单独归因。
2. **固定二进制**：只重建被测的那一个 commit，前后使用同一 profile（release）。
3. **冷热分离**：每次测量都是新进程（天然冷）；进程内循环只用于测检索增量，二者不可混报。
4. **采样与统计**：每项 n ≥ 7，报 p50 与 max。不要用单次最快值。
5. **归因**：若指标变化，先做排除性实验——把被测改动回退后重跑，确认回到原位；对照 `--version` 与 `initialize` 基线，确认没有把启动波动算成业务变化。
6. **功能等价**：`cargo test --workspace` 全绿、`cargo clippy --workspace --all-targets -- -D warnings` 零警告；涉及检索的改动，`bench recall` 的 Hit@5 / MRR / nDCG@10 必须逐位一致（分数中性，见 AGENTS.md §8-8）。

可直接复用的测量脚本：

```python
import json, subprocess, time, statistics
init = {"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2024-11-05","capabilities":{},
        "clientInfo":{"name":"t","version":"1"}}}
call = {"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
        "name":"ace_codebase_search","arguments":{"query":"chunk hashing"}}}
payload = "".join(json.dumps(m)+"\n" for m in [init, call])
ts = []
for _ in range(9):
    t = time.perf_counter()
    subprocess.run(["./target/release/local-ace","serve"],
                   input=payload, capture_output=True, text=True)
    ts.append(time.perf_counter()-t)
print(f"p50 {statistics.median(ts)*1000:.1f} ms  max {max(ts)*1000:.1f} ms")
```

---

## 7. 建议的执行顺序

1. ~~**4.1（退出阻塞）**——一处 `Drop`，风险最低，收益最大。~~ **已完成，实测 230.6 → 13.5 ms（17.1×）。**
2. ~~**4.4（git 短路）**——与 `serve` 路径的既有判断对齐。~~ **已完成，`index` 17.3 → 13.9 ms。**
3. ~~**4.3（启动 reconcile 条件化）**——先加“walk 无变化则不写库”的最小版本。~~ **最小版本已完成，空跑 p50 −35%/−42%（两档语料），`bench incremental` 8 步无漂移。**
4. ~~**4.2（条件变量）**——把停止从“等超时”变成“被通知”。~~ **已完成，`stop()` 175.96 ms → 0.28 ms；顺带修掉 macOS 符号链接工作区事件全丢的缺陷。**

不要做：把检索算法改成近似（ANN、裁剪候选）来换速度。当前检索 120 µs 不是瓶颈，任何排序变动都要用 `bench recall` 逐位验证，收益远小于风险。

---

## 8. ≥20,000 块真实大仓 Tier B 端到端压测（N8，2026-12-13）

### 8.1 语料与测试口径

- **二进制**：`./target/release/local-ace`（macOS arm64，默认 feature `local-rten`）。
- **语料**：`/tmp/realrepo`（真实开源 Rust crates 源码集合，未入 Git），**1,556 文件 / 17,477 符号 / 24,811 块 / 55,440 边**（超过 Tier B 升档阈值 20,000 块）。
- **向量规模**：为全部 17,920 个去重 `content_only_hash` 注入确定性单位归一化 **1024 维 f16** 向量（覆盖全部 24,811 块，`model_id=bench-1024`，`outbox_events=0`），用于无网络依赖地实测 Tier A → Tier B 64 分区球面 k-means、落盘体积、降级后台重建与检索性能。
- **冷查询与内存口径**：查询压测设 `LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0`；进程内存使用 `/usr/bin/time -l` / `os.wait4` 的 `ru_maxrss`（进程峰值 RSS，严格高于稳态 RSS）。

### 8.2 实测结果（对照 PRD SLO）

| 维度 | 实测值 | PRD SLO / 门槛 | 判定 |
|---|---|---|---|
| 冷启动全量索引（lexical-only） | **4.14 s**（reconcile 4.12 s），峰值 RSS **125.9 MiB** | — | 基线建立 |
| Tier A → Tier B 自动升档（64 分区 k-means + 落盘） | **0.94 s**，峰值 RSS **184.7 MiB**，`meta_state.storage_tier=tier_b` | 自动升档 | ✓ 通过 |
| `ann_tier_b.bin` 落盘体积 / `index.db` 体积 | **48.90 MiB**（51,273,840 B）/ **148 MiB** | — | 基线建立 |
| 删 `ann_tier_b.bin` 后首次 `ace_workspace_status` | **20.29 ms**，返回 `tier_a_sqlite_simd (degraded)` + 降级原因 | < 100 ms | ✓ 通过 |
| 降级期间检索 (`ace_codebase_search`) | **23.92 ms**（正常返回，不阻塞） | < 150 ms | ✓ 通过 |
| 后台重建恢复到 `tier_b_partitioned_ann` | **350.2 ms**，峰值 RSS **187.0 MiB**，`ann_tier_b.bin` 自动落盘 | 无感切回 Tier B | ✓ 通过 |
| 稳态 Tier B `serve` 峰值 RSS（加载 + 45 次查询） | **214.1 MiB**（上界严于稳态 RSS） | ≤ 350 MB | ✓ 通过 |
| 稳态检索 P95（lexical peek，n=30，`search_cache=0`） | p50 **5.04 ms** / P95 **61.50 ms** / max 90.70 ms | ≤ 150 ms | ✓ 通过 |
| `ace_related_files`（n=15） | p50 **12.02 ms** / P95 **12.73 ms** / max 27.31 ms | ≤ 35 ms | ✓ 通过 |
| `bench hot`（24,811 块）向量扫描（20,000 × 1024） | **2.85 ms/query**（row fetch **4.8×**，fast path **22/24**） | < 6 ms | ✓ 通过 |

### 8.3 复现命令

```bash
# 1. 冷启动全量索引
rm -rf /tmp/realrepo/.local-ace
/usr/bin/time -l ./target/release/local-ace index --root /tmp/realrepo --force --allow-unmarked-root

# 2. 注入 1024-dim f16 向量缓存（略，见测试脚本）后触发 Tier A -> Tier B 升档
/usr/bin/time -l env LOCAL_ACE_EMBEDDING_PROVIDER=ollama LOCAL_ACE_EMBEDDING_MODEL=bench-1024 \
  ./target/release/local-ace index --root /tmp/realrepo --allow-unmarked-root

# 3. 24,811 块热路径与向量扫描基准
./target/release/local-ace bench hot --root /tmp/realrepo
```

