# ADR-0001：Tier B 保留自研 f16 分区索引，不引入 USearch / Tantivy

- 状态：已采纳（2026-12）
- 决策范围：PRD §1.4（分规模 SLO 表）、§2.1 第四层 Tier B、§4.4 升档状态机、§12 里程碑中 Tier B 的实现选型
- 关联：`docs/todo-p1-p2.md` §A5、`docs/prd-audit-v2.3.md` §4.12、实现 `crates/ace-engine/src/storage/ann_tier_b.rs`

## 背景

PRD v2.3 原文为 Tier B（有效块数 ≥ 20 000 的自动升档）指定了 `USearch`（i8/BF16 量化 + mmap 视图）与 `Tantivy` 两个引擎，论证是"用 USearch 所以得到 i8 量化与 mmap 内存占用保证"。实现核查（prd-audit-v2.3 §4.12）证实两者从未进代码：Tier B 实际是**自研 f16 分区索引**——

- 球面 k-means 将归一化 f16 向量划入 `storage_tier.tier_b_partitions`（默认 64）个分区；
- 查询时取与查询向量点积最高的 `tier_b_probe`（默认 6）个质心，只在这几个分区内做**精确 f16 点积**重排（召回无量化损失）；
- 落盘 `.local-ace/ann_tier_b.bin`（魔数 `ACEANNB2`，tmp + rename 原子替换），启动整文件读入内存，非 mmap；
- 词法检索在两个 Tier 上都是 FTS5，无 Tantivy；
- 升/降档阈值 20 000 / 15 000 带迟滞；崩溃自愈与 outbox > 5000 降级见 A4 执行记录。

原 PRD 表述使评审者相信存在"i8/BF16"与"mmap"两项保证，而实现里没有。本 ADR 把这一偏离变成**有记录的决策**，而不是待修的缺陷。

## 决策

**保留自研 f16 分区索引（选项 a），修正 PRD 表述；不引入 USearch 与 Tantivy（选项 b 否决）。**

## 理由

1. **单二进制与确定性构建是硬承诺，USearch 直接冲突。** USearch 的 Rust 绑定携带 C++ 扩展，PRD §1.3 自己就写了"默认包不捆绑 C++ ML 运行时"；引入它意味着 cargo-dist 的全平台静态包要为每个目标平台维护 C++ 工具链矩阵，`cargo build --release` 不再是自包含命令。本仓库 CI（§6.1）是纯 `cargo` 三连，这个性质值得保。
2. **mmap 解决的内存问题在本项目规模下不存在。** mmap 视图的卖点是 RSS 受控。实测（bench hot，release）：20 000 × 1 024 维 f16 全量 ≈ 41 MB，分区索引整文件常驻内存后查询 2.63 ms/query，远低于大仓 SLO 的 350 MB RSS 与 < 6 ms 查询。而 mmap 的缺页是首次访问才发生，把页入延迟摊进前几次查询，与 P95 SLO 的可预测性相悖；整文件读入后每查询成本确定。
3. **i8/BF16 量化是召回损失换内存，而内存不紧张。** 量化索引的召回需要调参（量化位数、重取数），调参本身是持续维护负担。自研方案分区内走精确 f16 点积，召回可测且稳定（`bench hot`、`bench recall` 可复验）；若未来需要压缩，量化属于 `ann_tier_b.rs` 内部优化，不需要换库。
4. **Tantivy 是第二个词法引擎，只有成本没有收益。** FTS5 在 Tier B 上限（约 150 000 块）内 bm25 打分仍是毫秒级（perf-analysis：bm25 打分约占单查询 73%，总耗时毫秒级）。引入 Tantivy 意味着两份词法索引、两套同步、两倍 outbox 漂移面，换取的是当前规模下测不出来的打分差异。
5. **体积。** 当前 release 二进制 20 MB（SLO 18–25 MB）。USearch + Tantivy 连同依赖树会把体积推向 SLO 上限。

## 后果与修正

- **PRD 修正**（AGENTS §3-B-7，经维护者批准后执行）：§1.4 表、§2.1 Tier B、§4.4 升档触发/崩溃自愈、§12 里程碑中的 `USearch (i8/BF16)`、`Tantivy`、`ann.usearch.tmp`、`tier_b_tiered_ann` 表述改为自研 f16 分区索引、`ann_tier_b.tmp`、`meta_state.storage_tier='tier_b'`，并引用本 ADR。
- **不变量不变**：350 MB RSS 上限、< 6 ms 语义查询 SLO、20 000/15 000 迟滞阈值、outbox 5000 降级阈值全部保留且已被实测覆盖。
- **重新评估的触发条件**（写明，避免变成永久承诺）：当有效块数使 f16 全量内存逼近 RSS 预算（按 1 024 维估算约 40 万块，41 MB × 20），或分区索引 P95 超 6 ms SLO 且分区内优化（SIMD 批量、量化重排）无法满足时，重新评估 HNSW 系外部库；评估必须先在 ≥ 20 000 块真实语料上对拍召回与延迟（AGENTS §6.2）。
- **不做成**：不为"和 PRD 原文一致"而引入两个无人维护使用路径的依赖。PRD 跟随实现走，评审依据以本 ADR 为准。
