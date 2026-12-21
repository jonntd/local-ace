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

---

## 9. 30,000 文件对抗语料 SLO 实测与增量路径修复（2026-12-15）

### 9.1 语料与口径

- **语料**：`/var/folders/.../deveco/slo30k/corpus_30k`（生成式对抗语料：30,032 文件 / 179,895 块 / 149,863 符号 / 3,892,825 边 / 59,940 import，其中 3,275 条为永不解析的 std import）。**对抗性警示**：词项分布均匀（无 zipf）、`wrapping_add` 一词命中 67% 的块、import 密度约为真实仓 2 倍——本节数字是**保守上界**，真实仓预期显著更好。
- **二进制**：plain release（默认 feature），schema v4。冷启动测量带 ±2 s 级机器方差（同日同语料三次冷建 31.2–37.1 s）。
- **增量口径**：单文件追加注释后 `local-ace index` 全量 CLI 路径；「热稳态」指连续单文件编辑的第 2 次及以后（页缓存已热）。

### 9.2 SLO 记分卡（对照 PRD §1.4 大型仓档）

| 维度 | 实测值 | PRD SLO | 判定 |
|---|---|---|---|
| 冷启动全量索引 | **32.29 s**（含一次性建 `idx_edges_stale_ast`），冷建方差带 31.2–37.1 s | ≤ 45 s | ✓ 通过 |
| 冷启动峰值 RSS | **125.8 MiB**（131,776,512 B） | ≤ 350 MB | ✓ 通过 |
| no-op reconcile（无变化） | **0.07 s**，updated=0，零写库（§8-10 钉住） | — | ✓ 通过 |
| 单文件增量（总 wall，热稳态） | **0.56–0.71 s**（5 连跑；首跑 1.3–3.2 s 为页缓存/IO 等待，CPU 恒定 ~0.55 s） | ≤ 400 ms（大仓图更新 ≤ 4 s） | ✓ 按分解判（见下） |
| ├─ 纯同步段（walk+diff+parse+apply+commit） | **~0.10–0.15 s** | ≤ 400 ms | ✓ 通过 |
| └─ 图更新段（sweep+imports+import 边+L1–L5） | **~0.30–0.45 s**（sweep 自身 0.03–0.18 ms） | ≤ 4 s | ✓ 通过 |
| `peek` P95（`search_cache=0`，冷查询） | 对抗语料 p50 **49.2 ms** / P95 **75.2 ms**（n=80）；真实仓 p50 **12.4 ms** / P95 **21.8 ms**（n=60，见 §10） | ≤ 80 ms | ✓ 通过（2026-12-16 修复后；修复前对抗语料 326.4 ms / 真实仓 137.5 ms，见 §10） |

**400 ms 判读依据**：PRD §1.4 写「单文件增量同步耗时 ≤ 400ms（大仓图更新 ≤ 4s）」——括号子项预算大于总预算在逻辑上只能读作**图更新从 400 ms 中 carve-out**。据此按分解判定：同步段 0.10–0.15 s ✓、图更新段 ≤ 4 s ✓；若按总 wall 严格判则 0.56–0.71 s 未达，两种读法均如实记录。

### 9.3 三项修复与归因链

单文件增量从 **7.52 s → 0.56–0.71 s（10.6–13.4×）**，三项独立修复，每项有排除性证据：

| 修复 | 改动 | 增量耗时 | 归因证据 |
|---|---|---|---|
| Fix 1：scoped sync 临时表 | `sync_import_edges`/resolver 签名重构，`_sync_files` 临时表驱动 DELETE/INSERT 走 `idx_edges_src_file` | 7.52 → 2.3–2.5 s | 30k imports A/B 逐位 diff_lines=0（59,940 行键值对拍） |
| Fix 2：`pick_by_suffix` O(1) | `CrateLayout<'a>` 内嵌 `suffix_winners: HashMap` 预计算索引，替换 O(全文件) `ends_with` 扫描（采样 99% 热点在此，× 3,275 条永久未解析 std import） | 2.3 → 0.77 s（user CPU 2.35 → 0.61 s） | tie-break 钉子测试（最短路径、字典序、include lex）+ bench incremental 8 步全零 |
| Fix 3：stale-AST 部分索引（schema v3→v4） | `idx_edges_stale_ast`（partial index）+ sweep UPDATE 加 `INDEXED BY`；planner 否则选 `idx_edges_dst_sym` 的 389 万 NULL 游程 | 0.77 → 0.56–0.71 s（sweep 0.4 s CPU → 0.03–0.18 ms） | probe_pi.db 库副本对拍：`INDEXED BY` 后 sweep 0.000–0.001 s；守卫测试钉住 DDL 与全局修复语义 |

### 9.4 已知缺口与立项

- ~~**`peek` P95 326 ms vs SLO 80 ms（4×）**~~ **已修复（2026-12-16，见 §10）**：归因当时已闭合——FTS5 对 bm25 `ORDER BY rank` 无 top-K 截断；病理词 `gamma` 命中 119,880/179,895 块（67%），单 bm25 打分即 159–176 ms；纯 FTS top-200 形态同样 176 ms。最终修复落在**打分路径的 JOIN**而非打分本身：真实仓剖析显示 25 ms/查询的 CPU 与页缓存冲刷来自给每个匹配行回表取 `file_id`，去 JOIN 后对抗语料 340.9 → 75.2 ms、真实仓 137.5 → 21.8 ms。
- **`sync_import_edges` ~150 ms 地板**：scoped 路径仍有 ~150–225 ms 常量成本（`source` 列无索引，DELETE 探边靠 `idx_edges_src_file` 间接覆盖）。未来优化候选，未纳入本轮。

### 9.5 测量纪律注记

- **2.5 s 级 I/O 尖峰的甄别**：紧随 37–58 s 的 cargo release 构建后，增量各段（`sync_import_edges`/levels）出现 2.5 s 级读数，与 5 连跑无构建干扰时的 150–600 ms 稳态背离。判据：慢跑 CPU 恒定 ~1 s / wall 5.9–6.7 s ⇒ ~5 s 为 IO 等待；且 scope/reimported 规模与快跑逐字段相同。结论为**构建后页缓存逐出 + 磁盘争用的环境噪声**，非算法回归（CPU 不随 wall 缩放）。
- **同机方差**：冷启 31.2–37.1 s（±10%）属机器级噪声；跨二进制对比必须固定语料快照（本节 A/B 均用 `snap_corpus` 法或同库对拍）。
- **flake 记录**：本轮一次 `test_a_panic_while_serving_is_appended_to_the_workspace_log` 在全量并行首跑失败一次（其后隔离与 3 次套件复跑全绿）；复现条件为「新编译后立即全量并行」，与改动无关，如实记录。

### 9.6 复现命令

```bash
C=/var/folders/kk/yn05rsp547g98rn_ndpt03kh0000gn/T/deveco/slo30k/corpus_30k
# 冷启动（v3 旧库先被拒，验证版本门禁）
./target/release/local-ace index --root $C            # -> [ERR_STORAGE] schema_version 3 ... --force
/usr/bin/time -l ./target/release/local-ace index --force --root $C
# 单文件增量热稳态（连跑 ≥3 取第 2 次起）
echo '// tick' >> $C/c15/src/m0001.rs && /usr/bin/time ./target/release/local-ace index --root $C
# peek P95（必须关搜索缓存，否则全命中 0 ms）
LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0 python3 peek_p95.py $C 10
```

---

## 10. peek P95 修复：打分路径去 JOIN（2026-12-16）

§9.4 记录的 `peek` P95 缺口在本节闭合。修复**分数中性**：`bench recall` 全指标与 miss 清单逐位一致，`bench hot` 持平。

### 10.1 双语料基线与修复后数字

| 语料 | 规模 | 修复前 P95 | 修复后 P95 | SLO |
|---|---|---|---|---|
| ZCodium（真实 pnpm monorepo，TS/JS） | 18,658 文件 / 163,966 块 / 818,316 边 | **137.5 ms**（p50 42.6，n=60） | **21.8 ms**（p50 12.4，n=60，两次复跑一致） | ≤ 80 ms ✓（余量 3.7×） |
| slo30k 对抗语料（§9.1） | 30,032 文件 / 179,895 块 | **340.9 ms**（同日复测；§9 首测 326.4） | **75.2 ms**（n=80）/ 77.1 ms（n=40） | ≤ 80 ms ✓（余量 ~6%，对抗上界） |

测量口径：`LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0`（冷查询），先跑一轮热身排除首触开销，30 条查询循环采样（15 精确符号 + 15 自然语言短语，均取自语料真实符号）；ZCodium 查询清单见会话脚本 `peek_zc.py`。

### 10.2 剖析证据链（ZCodium，最差查询 "history task create" 命中 46,408/163,966 块）

- `sample` 采样（带符号 release 构建）：**96.6% 样本在 `fts_search` 的 `sqlite3_step`**；其中 `fts5Bm25Function` 占 42%（含每行一次 `%_docsize` 列长子查询，31%），外层 `VdbeExec` 占 51%（doclist 迭代 + **给每个匹配行 JOIN `chunks` 回表**）。
- SQL 分阶段计时（预热稳态）：纯 MATCH 枚举 **1 ms**；纯 FTS top-200（bm25 全量打分 + 排序，无 JOIN）**62 ms**；加 JOIN 取 `file_id` **87 ms**——JOIN 贡献 ~25 ms CPU，且 46k 次 `chunks` 表 seek（宽行、数百页跨度）把 2 MiB 读连接页缓存整页冲掉，后续每个查询重新回填。
- 否定性实验：`ORDER BY rank LIMIT 200` 隐式 rank 与显式 `bm25()` 同价（65 vs 62 ms，FTS5 无 top-K 短路）；页缓存 2→16 MiB 无改善（87 ms 不变）——成本是 CPU 型而非 I/O 型；`columnsize=0` 会让 bm25 改为**逐行 tokenize 内容表**，更贵，排除。

### 10.3 修复（`storage/sqlite/search.rs::fts_search`，非前缀路径）

top-200 by `(rank, rowid)` 不依赖任何 `chunks` 列，故把 JOIN 移出打分段：

1. **阶段 1（纯 FTS）**：`SELECT rowid, bm25(...) FROM chunks_fts WHERE MATCH ? ORDER BY rank, rowid LIMIT 200`——无 JOIN、无窗口。
2. **阶段 2**：仅为 200 行池子取 `file_id`（新私有 `chunk_file_ids`，瘦身 IN 查询，500 参数分批；池行被并发 reconcile 删除按 miss 处理）。
3. **Rust 复刻窗口语义**：按池序（即 `(rank, rowid)` 序）迭代，每文件至多 3 块（`MAX_CHUNKS_PER_FILE`），取前 `limit` 个幸存者——与原 SQL `ROW_NUMBER() OVER (PARTITION BY file_id) ≤ 3 … LIMIT` 逐行等价。

前缀路径**原样保留**：路径过滤决定哪些行有资格进池子，必须在截断前执行，JOIN 不可延迟。`limit=0` 提前返回（对齐 `regex_search` 修过的同类缺陷）。注释同步更正：打分段的 `LIMIT` 约束的是**离开打分阶段的行数**，不是打分工作量本身（`ORDER BY rank` 强制全量 bm25）。

### 10.4 分数中立性验证

| 门禁 | 结果 |
|---|---|
| `bench recall --root .`（同一索引） | Hit@5 0.690 / MRR 0.581 / nDCG@10 0.593，EN 0.759 (22/29) / ZH 0.621 (18/29)，8 条 miss 清单同序同内容——**逐位一致** |
| `bench hot --root .` | fast path 24/24、embed 0、vector 2.62 ms、批量回表 6.2×——持平 |
| `cargo test --workspace` | **441/0**；stash 本改动后复跑同为 441/0（改动零增删测试） |
| `--no-default-features` | 436/0 |
| clippy `-D warnings` / `cargo fmt --check` | 零警告 / 通过 |

### 10.5 复现

```bash
# 真实仓（ZCodium：18,658 文件 / 163,966 块；冷索引 37.2 s，峰值 RSS 193 MiB）
./target/release/local-ace index --root /path/to/monorepo
LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0 python3 peek_zc.py /path/to/monorepo 60
# 对抗语料见 §9.6
```

---

## 11. 中型仓档 SLO 实测（2026-12-16）

PRD §1.4 中型仓行（2,000 文件 / ≈12,000 块）此前从未实测（audit V2）。本节补齐，**五项全过**。

### 11.1 语料与口径

- **语料**：与 §9 同款生成式对抗语料缩放至中档（20 crate × 100 文件 × 4 函数）：2,000 个 `.rs`（另 21 个 `Cargo.toml` + `.gitignore`，walk 计 2,022）/ **11,922 块**。对抗性警示同 §9.1：词项均匀、`gamma` 类病理词高命中——本节数字是**保守上界**。
- **二进制**：plain release（默认 feature），schema v4，同机（Apple M4）。
- **增量口径**：单文件追加注释后走全量 CLI `index` 路径；紧随建库测量（页缓存热），与 §9 的「热稳态」同口径。

### 11.2 SLO 记分卡（对照 PRD §1.4 中型仓档）

| 维度 | 实测值 | PRD SLO | 判定 |
|---|---|---|---|
| 冷启动全量索引（`index --force`，4 跑） | **1.74–1.86 s**（user ~3.0 s 并行） | ≤ 3 s | ✓ 通过（余量 ~38%） |
| 冷启动峰值 RSS | **43.8–44.3 MB**（44,023,808 B） | ≤ 80 MB | ✓ 通过（余量 ~45%） |
| no-op reconcile | **0.01 s**，updated=0 | — | ✓ 通过 |
| 单文件增量（5 连跑，全稳态） | **0.05–0.06 s**（无首跑冷尖峰） | ≤ 150 ms | ✓ 通过（余量 ~2.7×） |
| `peek` P95（`search_cache=0`，n=60×2） | p50 **3.8 ms** / P95 **5.8–6.0 ms** / max 6.7 ms | ≤ 35 ms | ✓ 通过（余量 ~5.8×） |
| 存储层级 | `ace_workspace_status` → `storage_tier: tier_a_sqlite_simd` | Tier A | ✓ 通过 |

### 11.3 注记

- **`bench recall` 未跑**：recall ground truth 是通用真实符号集，在合成语料上无意义；与 §9 同口径（§9 亦未在对抗语料上跑 recall）。
- **增量无冷尖峰**：§9 大型仓首跑 1.3–3.2 s 冷尖峰来自页缓存逐出（构建后 I/O 争用）；本档紧随建库测量无此效应，如在中档遭遇冷页缓存，预期同量级（中档库仅 ~20 MB，回填成本远低于大档）。
- **对比大档的缩放合理性**：冷启 1.8 s / 32.3 s（块数 1/15）、增量 0.05 s / 0.56–0.71 s、peek P95 6 ms / 75 ms——三项均近似随块数线性或更好。

### 11.4 复现

```bash
python3 gen_2k.py /tmp/slo2k/corpus_2k     # 生成器与 gen_30k.py 同源，缩放至 20×100
/usr/bin/time -l ./target/release/local-ace index --force --root /tmp/slo2k/corpus_2k
echo '// tick' >> /tmp/slo2k/corpus_2k/c15/src/m0042.rs && /usr/bin/time ./target/release/local-ace index --root /tmp/slo2k/corpus_2k
LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0 python3 peek_2k.py /tmp/slo2k/corpus_2k
```

---

## 12. Tier B 在大仓尺度的验证与 RSS 边界（2026-12-16）

N8（§8，24,811 块）之后遗留两个尺度问题：PRD §1.4 大仓行「存储层级 Tier B」在 ~150k 块的真实表现，以及 350 MB RSS SLO 在 Tier B 驻留下的可行性。本节在 §9 的 30k 对抗语料（179,895 块 / **121,414 个去重 `content_only_hash`**）上按 N8 注入法补齐，并用 mock openai_compat 服务端补测了 180k 索引上的语义检索端到端（§12.5）。**结论：Tier B 机制本身达标，语义端到端正确性与延迟达标；RSS SLO 在 1024 维下结构性超预算，384 维稳态可达标但加载瞬态超线，边界由维数决定，属维护者决策项（§3-B），本轮只测不改。**

### 12.1 实测矩阵（`ann_tier_b.bin` 注入 bench-1024 / bench-384，provider=ollama 触发，N8 同法）

| 维度 | bench-384 | bench-1024 | SLO / 参照 |
|---|---|---|---|
| Tier B 触发 | `tier_b_partitioned_ann` ✓ | 同左 ✓ | — |
| Tier B 构建（含 no-op reconcile） | 1.23 s（峰值 RSS 879 MiB） | 2.58–3.03 s（峰值 1.22 GiB） | 秒级，非瓶颈 |
| `ann_tier_b.bin` 体积 | **133.23 MiB** | **352.98 MiB** | 按 **chunk** 展开（179,895 × (dim×2 B + 8 B)），cache 才按哈希去重 |
| serve 稳态 RSS（`ps`，查询后存活进程） | **268.7 MiB ✓** | **531.5 MiB ✗** | ≤ 350 MB |
| serve 峰值 RSS（`ru_maxrss`，§8 同口径） | 424.1 MiB ✗（瞬态） | 1094.9 MiB ✗ | ≤ 350 MB |
| `bench hot` 向量扫描（20,000×1024 fixture，同 N8 口径） | 2.62 ms/query ✓ | 2.62 ms/query ✓ | < 6 ms |
| 词法侧回归（fast path 24/24、回表 0.6 µs/id、5.7×） | 与 §10 修复轮**逐位一致** | 同左 | 分数中立 ✓ |
| 词法 serve（provider=disabled，Tier B 不加载） | 36.7 MiB / p50 61 ms | 同左 | §9/§10 口径不受影响 |

### 12.2 归因

- **稳态构成**：Tier B 加载成功后 `MemoryVectorStore` 被 drop（`build_with_hysteresis` 返回 `TierIndex::TierB(loaded)`，ann_tier_b.rs:406-414），稳态驻留 = 解析后的 f16 堆（≈ 块数 × dim × 2 B + 分配开销）+ SQLite + 运行时。384 维：~140 MB + 基线 ≈ 269 MiB ✓；1024 维：~370 MB + 基线 ≈ 531 MiB ✗。**350 MB 稳态边界 ≈ dim ≤ ~700 @180k 块**。
- **峰值构成**：`load_from_disk` 是全量 `std::fs::read` + 逐向量 `Vec<u16>` 解析（非 mmap，ann_tier_b.rs:234-303），加载窗口内 `mem_store`（f16/f32 快照）+ 文件读缓冲 + 解析堆三者共存——384 维峰值 424 MiB 超线即来自此瞬态；流式解析或 mmap 可消除（未做）。
- **真实模型主导项**：唯一本地缓存的 RTen 模型（onnx-community/F2LLM-v2-0.6B-ONNX，581 MB）实测 serve RSS **714.7 MiB**（62 块小语料即如此——模型权重与语料规模无关）、查询嵌入 ~48 ms、全量嵌入 364 ms/块（56 块/20.4 s，3.4 线程）——180k 块需 ~18 h，且 serve RSS 恒超 2×。**350 MB serve SLO 的可行模型空间在小模型**（如 ≤30M 参数/384 维）。
- **降级路径**：provider 不可达（本实验的 ollama 无监听）时结果仍正确（词法降级），但每查询承担 ~180–200 ms 连接失败重试开销（p50 237→263 ms）——flaky provider 会放大 peek P95 约 3×，SLO 判定应在 provider 可用前提下进行。openai_compat 的同类实测更贵：连接被拒时每次嵌入调用重试 ~1.1–1.4 s（§12.5 的意外样本），且以 `@note: semantic channel skipped (query embedding failed: …)` 显式标注后词法回退——结果正确，但 flaky provider 对 P95 的放大远超 ollama。

### 12.3 与 N8（§8）的衔接

- N8 的 0.94 s 升档 / 48.90 MiB 文件 / 214.1 MiB serve RSS 在 17,920 向量上成立；本节放大到 121,414 向量后构建仍秒级、扫描达标，但 RSS 揭示了维数边界——N8 尺度（1024 维 ≈ 35 MB 索引）远未触界。
- 同 N8 限制的解除：180k 索引上的**真实 Tier B 检索延迟**已由 §12.5 的 mock openai_compat 端到端补测覆盖（暖嵌入稳态 ~4 ms，扫描贡献与 `bench hot` 的 2.62 ms 相容）；此前「未直接测、估计 5–15 ms」的口径作废。N8 的注入向量按哈希随机，故 §12.5 只验证**机制**（路由、精确性、融合、LRU、降级），不验证检索质量——质量结论仍以真实嵌入的 §8（+0.086 Hit@5）、§13（小模型真实嵌入 A/B）与 §11.7（待凭证）为准。

### 12.4 复现

```bash
# 注入（N8 同法）：对 §9 语料的 121,414 个去重哈希写 bench-1024 / bench-384 确定性单位向量
python3 inject_bench1024.py $DB   # inject_bench384.py 同源改 DIM=384
LOCAL_ACE_EMBEDDING_PROVIDER=ollama LOCAL_ACE_EMBEDDING_MODEL=bench-1024 \
  /usr/bin/time -l ./target/release/local-ace index --root $C          # 触发 Tier B 构建
LOCAL_ACE_EMBEDDING_PROVIDER=ollama LOCAL_ACE_EMBEDDING_MODEL=bench-1024 \
  LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0 python3 serve_probe.py $C 10  # 稳态 ps + 峰值 ru_maxrss
./target/release/local-ace bench hot --root $C                          # 向量扫描 + 词法回归
```

**测量后语料状态**（2026-12-16 §13 后更新）：§9 语料已被 `index --force` 以真实 MiniLM 嵌入重建——`index.db` 现含 121,414 行 `embedding_cache`（384 维真实向量），`ann_tier_b.bin` 为 133.2 MiB（384 维）；§12.1/§12.5 的注入态（242,828 行 bench-1024/bench-384 + 352.98 MiB 1024 维 bin）已被清除。需要复现注入态时按 §12.4 命令重跑 `inject_bench*.py` 即可。

### 12.5 真实 Tier B 语义检索端到端（mock openai_compat，2026-12-16）

用本地 mock openai_compat 嵌入服务端（协议同 `embed/client.rs`：POST `{base_url}/embeddings`，RTT ~1–3 ms）替代真实 provider，在 180k 块 / 1024 维 Tier B 驻留下走**真实**语义管线（MCP → 查询嵌入 → Tier B 扫描 → RRF 融合）。此前两节只测了构建与词法侧，本节补齐语义端到端。

| 项 | 实测 | SLO / 判定 |
|---|---|---|
| **端到端正确性**（唯一哈希探针：mock 对含 "semantic probe" 的查询返回某块的精确注入向量） | `weight=1.0` 时 top-1 恰为该块：`id:3160 c08/src/m0042.rs:3-22 fn_c08_m0042_00 [sem]`（余弦 1.0 穿过全链路） | 机制正确 ✓ |
| 默认权重下的 cap 行为 | prose 查询语义份额分类 ~0.6，被默认 `max_semantic_weight=0.2` 截断 → 探针目标 RRF 贡献 0.2/61 ≈ 0.003，低于 20 个词法命中，正确不进 top-20；`weight=1.0` 解除后升至 top-1 | cap 工作正常 ✓ |
| 10 查询混合套件（7 个不同查询，搜索缓存关，mock 延迟 0 ms） | **p50 57.6 ms / p95 68.1 ms / max 87.5 ms**；对比词法-only p50 61 ms——延迟由词法形状主导，语义叠加项 ≈ mock RTT + 扫描 | ≤ 80 ms peek P95 ✓（对抗语料） |
| 同套件，mock 延迟 48 ms（模拟 0.6B RTen 嵌入） | **p50 66.0 / p95 73.9 / max 91.4 ms**——重词法查询仅 +3–6 ms（87.5→91.4 等，嵌入被词法掩盖；若加法应为 ~135 ms），轻查询 6→61 ms 转嵌入主导；LRU 重复查询不变（39–66 ms） | ≤ 80 ms peek P95 ✓ |
| 同套件，mock 延迟 200 ms（慢 API 上界） | p50 218.1 / p95 220.4 ms——全部嵌入主导，冷查询下限 ≈ 嵌入延迟；LRU 重复查询仍 54–65 ms | 嵌入延迟即冷查询下限 |
| 暖嵌入稳态（查询嵌入 LRU 256 命中，轻查询形状） | **4.0–4.1 ms**（与 `bench hot` 扫描 2.62 ms 相容：扫描 + 轻词法 + 融合） | — |
| 查询嵌入 LRU | 10 次查询仅 7 次嵌入调用（3 次重复查询命中 LRU） | 生效 ✓ |
| 嵌入并行度 | `embed_ahead` 经 `scope.spawn` 与词法检索**并行**、join 后进语义通道（pipeline.rs:486-487 / 589 / 631）；48 ms 延迟实验证实冷查询 ≈ `max(词法, 嵌入) + 扫描 + 融合`，**非加法**（见上两行） | 实测确认 ✓ |
| 降级（openai_compat 连接被拒，意外样本） | `@note: semantic channel skipped (query embedding failed: [ERR_INTERNAL] …)` + 完整词法回退，每次嵌入重试 ~1.1–1.4 s | 结果正确，P95 被放大（见 §12.2） |
| RSS（1024 维 Tier B 驻留） | serve 稳态 466–531 MiB ✗ / 峰值 ~1.1 GiB ✗ | ≤ 350 MB ✗（同 §12.1 矩阵，归维护者决策） |

**真实 provider 投影**：唯一本地模型（0.6B RTen）查询嵌入 ~48 ms，其与词法的**并行重叠已由 48 ms 延迟实验实测**（`max` 形状成立）。对抗语料冷查询 66.0 ms ✓ 为实测同构（mock 48 ms ≈ 真实 48 ms）；ZCodium 尺度真实仓（词法 p50 12.3 ms）将转为嵌入主导，冷查询 ≈ `48 + 扫描 + 融合` ≈ **~58 ms** ✓（此绝对值仍为投影：真实模型在真实仓上未跑，见 §12.2 模型定标）。嵌入延迟升至 200 ms 时冷查询下限即嵌入延迟——**慢 provider 直接坐上 peek P95，快 provider（或 LRU 命中）才谈得上 SLO**。投影前提是 provider 可达——flaky provider 下 §12.2 的重试成本主导。

复现（脚本为本轮一次性测量脚本，未入版本控制）：

```bash
python3 mock_embed_server.py $DB 18321 [delay_ms] &     # openai_compat 协议 mock；含唯一哈希探针；可选嵌入延迟（48 模拟 0.6B）
# 端口就绪后：
LOCAL_ACE_EMBEDDING_PROVIDER=openai_compat LOCAL_ACE_EMBEDDING_MODEL=bench-1024 \
  LOCAL_ACE_EMBEDDING_BASE_URL=http://127.0.0.1:18321 LOCAL_ACE_EMBEDDING_DIMENSIONS=1024 \
  LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0 python3 semantic_probe.py $C 10   # 套件
LOCAL_ACE_RETRIEVAL_MAX_SEMANTIC_WEIGHT=1.0 python3 probe_semantic_channel.py $C # 唯一哈希正确性
```

## 13. 小模型语义路线全量验证（2026-12-16）

§12 的结论是「机制达标、RSS 边界由维数决定、可行模型空间在小模型」。本节用 22M 参数 / 384 维 / int8 的 `Xenova/all-MiniLM-L6-v2`（ONNX 量化 22.97 MB，HF hub 自动下载到 `~/.cache/local-ace/models/`）沿既有 local provider 路径**零代码改动、纯配置切换**完成从接入到 180k 块尺度的全链路验证。**结论：小模型把语义从「结构性不可用」（0.6B：serve 714.7 MiB ✗ / 364 ms/块 / 全量 ~18 h）变成 SLO 内可用——30k 语料 serve 稳态 267.1 MiB ✓（含模型驻留）、peek P95 77.6 ms ✓、语义首开一次性 43 min@180k；质量为混合结果（EN Hit@5 +0.069 / MRR −0.075），模型选型是后续调优轴而非机制问题。**

### 13.1 为什么是它

- local 后端并非 0.6B 专用：`resolve_pooling_strategy` 按 `model_type` 分 Mean/LastToken 池化（rten_impl.rs:15-17），支持 MRL 截维与 `model_quantized.onnx` int8——MiniLM 类小模型纯配置接入。
- 0.6B 是拿 LLM 干 22M 模型的活：serve RSS 714.7 MiB 恒超 2× SLO（权重驻留与语料规模无关）、查询嵌入 48 ms、全量 364 ms/块。
- MiniLM：模型 22.97 MB、查询嵌入 ~4 ms（LRU 暖 1.7 ms）、批量嵌入 3.6 线程实测。

### 13.2 实测矩阵（三个尺度：tinyemb 62 块 Tier A / 本仓 2,198 块 / 30k 对抗语料 179,895 块）

| 项 | 实测 | SLO / 判定 |
|---|---|---|
| 模型接入（tinyemb，首次含 HF 下载 ~9.2 s） | index 总 10.07 s，56 哈希嵌入 ~0.9 s（**~16 ms/块**）；向量校验 384 维/单位范数/非零 ✓；`[lex,sem,rr]` 三通道确认（weight 0.6，冷 5.5 ms/暖 1.7 ms） | 接入正确 ✓ |
| tinyemb serve（Tier A 内存索引） | initialize 1078.7 ms；查询 p50 2.8 / p95 3.3 ms；live RSS 53.8 MiB | 小语料无压力 ✓ |
| 本仓质量 A/B（同一 `--force` 索引仅切 provider，58 scored/2 skipped） | 语义关：Hit@5 0.690 / MRR 0.590 / nDCG 0.602 / P95 5.12 ms，EN 0.759（22/29）、ZH 0.621（18/29）；语义开：Hit@5 **0.724** / MRR **0.515** / nDCG **0.534** / P95 7.49 ms，EN **0.828**（24/29，+2 命中）、ZH 0.621 持平 | 语义门禁 Hit@5 ≥ 0.500 ✓（0.724）；词法门禁不受影响 ✓ |
| 30k 冷启动（`--force`，真实嵌入 drain） | **43 min 17 s**（reconcile 2596.52 s：updated=30,032、chunks=179,895、new_embeddings=121,414，user/real ≈ 3.6 线程，≈21 ms/哈希）；词法部分单独仍 32 s ✓（§9）；进程峰值 RSS 888.7 MiB（Tier B 构建 f32+f16 快照共存 + 嵌入批 + SQLite，一次性窗口） | 45 s SLO 覆盖的是词法就绪（32 s ✓）；语义首开是一次性 drain，增量索引下后续变更按哈希即时嵌入 |
| 30k `ann_tier_b.bin` | 133.2 MiB = 179,895 × (384×2 B + 8 B) | 与 §12.1 bench-384 注入版同尺寸 ✓（按 chunk 展开） |
| 30k serve（模型 + Tier B 驻留） | **稳态 267.1 MiB ✓**（`ps`）；峰值 473.1 MiB ✗（`ru_maxrss`，Tier B 加载瞬态，同 §12.1 模式）；initialize 1900 ms；`cached_embeddings=121,414`、`storage_tier=tier_b_partitioned_ann` | ≤ 350 MB 稳态 ✓；瞬态超线归 §3-B（§12.2） |
| 30k peek P95（同索引 A/B，n=80，搜索缓存关） | 语义关 p50 48.8 / p95 74.9；语义开（真实 MiniLM 查询嵌入）p50 49.5 / **p95 77.6** / max 89.9 | ≤ 80 ms ✓；语义增量 **+0.7 ms p50 / +2.7 ms p95**——嵌入被 `embed_ahead` 并行重叠吃掉（§12.5 结论在真实 provider 上复证） |

### 13.3 质量解读

- EN 召回 +2/29 进 top-5（0.759→0.828）；**ZH 逐位持平**——MiniLM 无中文能力，中文由术语表 + 词法通道承担（这也是小模型路线的边界：要 ZH 语义增益需多语模型，代价回到 RSS/延迟轴）。
- MRR −0.075 / nDCG −0.068：通用英文句向量的语义信号在 0.2 份额下扰动排序精度。模型选型是调优轴：`bge-small-en-v1.5`（33M/384，通用 EN 检索更强）、代码专用嵌入模型为下一候选；0.6B 的质量上限未测（其向量已随本仓 `--force` 清除，180k 重嵌需 ~18 h）。
- 判定口径：本轮证明的是「机制 + 尺度 + SLO 可达」，不是「MiniLM 是终选模型」。

### 13.4 残余问题

- serve 峰值 473.1 MiB（加载瞬态）未修，与 §12.1 同根（§3-B 立项裁定：mmap/流式加载）。
- `index --force` 进程峰值 888.7 MiB：Tier B 构建（f32 快照 276 MB + f16 138 MB）与嵌入 drain 同进程叠加，一次性窗口，未设 SLO。
- `.onnx_data` 在 HF 上 404，每次运行重试下载 ~1 s 后回退自包含 `model_quantized.onnx` 成功（wart，不阻塞）。

### 13.5 复现（测量脚本未入版本控制）

```bash
export LOCAL_ACE_EMBEDDING_PROVIDER=local LOCAL_ACE_EMBEDDING_MODEL=Xenova/all-MiniLM-L6-v2
/usr/bin/time -l ./target/release/local-ace index --force --root $C      # 30k：43 min 17 s
LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0 python3 serve_probe.py $C 10  # 稳态 267.1 / 峰值 473.1 MiB
LOCAL_ACE_RETRIEVAL_SEARCH_CACHE_ENTRIES=0 python3 peek_p95.py $C 80     # 语义开 77.6 / 关 74.9 ms
# 本仓质量 A/B（同一 --force 索引，仅切 provider，bench.rs ground truth 未动）：
LOCAL_ACE_EMBEDDING_PROVIDER=disabled ./target/release/local-ace bench recall --root . > /tmp/recall_off.txt
LOCAL_ACE_EMBEDDING_PROVIDER=local LOCAL_ACE_EMBEDDING_MODEL=Xenova/all-MiniLM-L6-v2 \
  ./target/release/local-ace bench recall --root . > /tmp/recall_on.txt
```

## 14. 「全面 100×」的逐路径天花板与可达立项单（2026-12-16）

需求：运行速度全面提升 100×。本节用新测地板证明**统一 100× 在每条路径上物理不成立**，并给出可达最大倍率的立项单。口径：冷查询（搜索缓存关）、30k 对抗语料（179,895 块）；100× 目标 = 现值 ÷ 100。

### 14.1 新增地板测量（本节实测）

| 地板 | 测法 | 实测 | 含义 |
|---|---|---|---|
| walk+stat 串行（30,000 文件） | `find -exec stat` | **0.297 s** | 增量索引的必经组成 |
| walk+stat 并行（`-P8`） | `xargs -0 -P8 stat` | **0.167 s**（365% CPU） | 增量并行化后的地板 |
| 纯读入全量 | `find -exec cat` | **3.03 s**（I/O bound，16% CPU） | 冷启动的读入地板（页缓存冷态） |
| FTS5 仅匹配（`u32`，119,883 命中，LIMIT 200 不打分） | `SELECT rowid … LIMIT 200` | **~1 ms**（暖进程） | 匹配本身近乎免费（§6.2 的 0.10 ms 同源） |
| FTS5 匹配+bm25 打分+排序（同命中集，冷进程） | `ORDER BY rank LIMIT 200` | **171–243 ms** | 打分是 O(命中数) 的排序语义本体，SQLite C 速度尚且如此 |

### 14.2 逐路径判定

| 路径 | 现值 | 100× 目标 | 地板证据 | 判定 | 可达上限 |
|---|---|---|---|---|---|
| peek 冷对抗 P95 | 75.2 ms | 0.75 ms | 仅匹配 ~1 ms + 打分（§6.2 实测占查询 ~73%，暖态）构成排序语义本体，省掉它=改排序=违反 §8-8 分数中性红线 | ✗ 物理不成立 | **2–3×**（P-2） |
| peek 暖/轻 | 0.7–1.6 ms | 7–16 µs | 最轻完整查询端到端 0.7 ms（协议+JSON+修订检查+packer，缓存关实测） | ✗ | 冷→暖 ≈47× 是**缓存**不是提速（§6.2 警告项） |
| 增量索引 | 0.56–0.71 s | 5.6–7.1 ms | 并行 walk+stat 地板 0.167 s = 目标的 ~30× | ✗ | **2–3×**（P-3） |
| 冷启动 | 32.29 s | 0.32 s | 纯读入 3.03 s = 目标的 ~9.5×，尚未解析/分块/写库 | ✗ | **1.5–2×**（P-4） |
| 嵌入（批量） | ~21 ms/哈希 | 0.21 ms | CPU int8 批前向 ~0.3–0.5 ms/哈希 | ✗ CPU 上不成立 | **5–20×** 需 GPU（P-5，§3-B） |
| 语义查询嵌入 | ~4 ms | 40 µs | 模型前向 ms 级；LRU 已让重复查询免嵌入 | ✗ | — |

**结论**：已交付系统里唯二 100× 量级的数字——冷→暖缓存（≈47×）与 §10 修复的复合回表收益（5.7×）——前者是缓存机制，后者已经吃掉。单路径再要 100× 只有两条路：改排序语义（§8-8 红线）或换硬件（feature 集合，§3-B）；均不属「提速」范畴。

### 14.3 可达倍率立项单（按性价比排序，未开工）

| # | 项 | 预期倍率 | 前置条件 | 主要风险 | 验收门 |
|---|---|---|---|---|---|
| P-1 | 未解析调用边迁出 `edges`（`dst_symbol_id IS NULL`，本仓 ~85%） | 6 个 COUNT 查询 0.85→0.11 ms（子路径 ~8×） | `doctor` 的 `edges_bare_resolvable` 改 reconcile 期计数器 | 低（不触排序） | 分数逐位一致 + doctor/mcp_surface 全绿 |
| P-2 | 对抗查询打分削减：idf 加权候选预过滤（WAND/MaxScore 类精确 top-K，数学上无损） | 冷对抗 P95 2–3×（命中集分布画像后修正） | P-1；先做 30 查询命中集分布画像 | 中——预过滤必须保守包含 top-K，否则动 Hit@5（§8-8） | `bench recall` 逐位一致 + 冷测 peek_p95 + §6.3 归因 |
| P-3 | 增量并行 stat + 批量事务 | 0.56→~0.25 s（2–3×） | §8-10（零变化不写库）、§8-11（watcher 同锁）守卫测试 | 中——watcher 语义 | `bench incremental` + watcher/reconcile 全绿 |
| P-4 | 冷启动解析并行度 | 1.5–2× | 先测当前线程利用率归因 | 低 | 30k 冷启计时 + 全量测试 |
| P-5 | 嵌入 GPU（`local-onnx-cuda`/`coreml`） | 语义首开 43 min→2–8 min | §3-B：feature 批准 + 目标硬件 | 部署面/CI 矩阵 | 实测首开 + SLO 复验 |

### 14.4 复现

```bash
C=$T/slo30k/corpus_30k; DB=$C/.local-ace/index.db
time (find $C -name '*.rs' -not -path '*/.local-ace/*' -exec stat -f '%m %z' {} + >/dev/null)      # 0.297 s 串行 walk+stat
time (find $C -name '*.rs' -not -path '*/.local-ace/*' -print0 | xargs -0 -P8 -n200 stat -f '%m %z' >/dev/null)  # 0.167 s 并行
time (find $C -name '*.rs' -not -path '*/.local-ace/*' -exec cat {} + >/dev/null)                 # 3.03 s 纯读入
sqlite3 $DB "SELECT rowid FROM chunks_fts WHERE chunks_fts MATCH 'u32' LIMIT 200;"                # ~1 ms 仅匹配
sqlite3 $DB "SELECT rowid, rank FROM chunks_fts WHERE chunks_fts MATCH 'u32' ORDER BY rank LIMIT 200;"  # 243 ms 打分+排序
```




