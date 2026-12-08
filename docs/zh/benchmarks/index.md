---
title: SF100 基准测试
description: GooseDB 与 DuckDB 2.0.1 在 121 条 TPC-H 与 TPC-DS SF100 查询上的单机冷启动对比，包含历史运行、接近持平的查询、内存更高的查询与测试方法。
source: /benchmarks/index
---

<script setup>
import BenchmarkChart from '../../.vitepress/theme/components/BenchmarkChart.vue'
import BenchmarkHistory from '../../.vitepress/theme/components/BenchmarkHistory.vue'
import BenchmarkTable from '../../.vitepress/theme/components/BenchmarkTable.vue'
</script>

# SF100 基准测试

单机环境下对比 **TPC-H（22 条）与 TPC-DS（99 条）共 121 条 SF100 查询**，数据为本地 Zstandard 压缩 Parquet 文件；测试日期 **2026-12-08**，对比对象为 GooseDB（`259eb758`）与 DuckDB `2.0.1`。

对同一 DuckDB 基线的每次完整 121 条运行都会保留。历史图表按 GooseDB 提交顺序展示各次运行；选择一次运行，下方的汇总与逐条表格会切换到该次结果。默认显示最新一次运行，本页文字部分也以最新一次为准。

<BenchmarkHistory lang="zh" />

<BenchmarkChart lang="zh" :show-table-link="false" follow-history />

## 哪些查询优势很小

在最新一次运行（`259eb758`）中，按中位数计，GooseDB 在全部 121 条查询上都快于 DuckDB 2.0.1（TPC-H 22/22，TPC-DS 99/99）。总耗时为 **139.0 s 对 201.7 s**（`0.69×`），逐条耗时比的几何平均为 `0.67×`。

但这并不是全面领先。有 1 条查询的中位数差距不到 1%，处于运行间噪声范围内，应视为持平：

| 查询 | GooseDB 中位数 | DuckDB 中位数 | 配对比值 |
| --- | ---: | ---: | ---: |
| `DS11` | 1,550.9 ms | 1,565.6 ms | `0.991×` |

按单组配对计，367 组中有 2 组 GooseDB 慢于 DuckDB：`DS97` 1 组（`1.12×`）、`DS11` 1 组（`1.01×`）。在下方表格中点击 **接近持平** 即可查看该持平查询。

## 哪些查询内存更高

整体峰值内存更低（几何平均为 DuckDB 的 `0.47×`），但有 1 条查询的 GooseDB 峰值 RSS 中位数高于 DuckDB：

| 查询 | GooseDB 峰值 RSS | DuckDB 峰值 RSS |
| --- | ---: | ---: |
| `DS75` | 4.31 GiB | 2.94 GiB |

在下方表格中点击 **内存更高** 即可列出这些查询。

## 测试方法

- **引擎版本**：GooseDB 修订版 `259eb758dc2e57aeba5468b6d3d02b9b3b93c34c`（`pygoose`）对比 DuckDB `2.0.1`（`duckdb==2.0.1`）。
- **主机与资源上限**：单台 Linux 主机绑定 16 个物理核心（`taskset -c 0-30:2`），96 GiB cgroup `MemoryMax`，关闭 swap。两个引擎均配置 16 线程与 96 GiB 内存上限，全部 121 条查询均以 **0 字节落盘** 完成。
- **冷启动配对协议**：由 `scripts/bench/paired_cold.py` 驱动。每条查询在独立新建的隔离进程中跑 3 组交替冷启动配对（`goose → duck`、`duck → goose`、`goose → duck`）。每次执行前通过 `scripts/bench/cache_state.py` 调用 `posix_fadvise(POSIX_FADV_DONTNEED)` 驱逐全部输入 Parquet 页缓存，并用 `mincore()` 断言 `resident_input_bytes = 0`。`DS67` 与 `DS97` 跑了 5 组配对而非 3 组。单条查询耗时取该查询全部配对的中位数；总耗时为各查询中位数之和。
- **结果逐行校验**：全部 121 条查询经 `scripts/bench/check.py` 逐行核对输出一致（两个引擎均 `367/367` 组配对通过）。
- **测试边界**：仅覆盖单机本地 Zstandard Parquet；分布式集群基准尚未发布。

更早的运行使用相同的主机、资源上限与协议，每条查询 3 组配对（每次均 `363/363` 组通过校验），直至 `fe142524`；`50f6c53c` 的 `DS97` 跑了 5 组配对（`365/365`）。`a80c653d` 一次没有记录测试日期，历史图表中显示的是其提交日期。

如需使用完全一致的脚本复现，并把结果加入 `docs/.vitepress/data/sf100-history/`，请参阅 [复现指南](/zh/benchmarks/reproduce)。

## 全部 121 条查询

表格跟随历史图表中选中的运行。展开某条查询的“历史”单元格，可查看它在每次运行中的耗时。

<BenchmarkTable lang="zh" />
