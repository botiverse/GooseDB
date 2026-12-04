# What is Brisk?

Brisk is an open-data SQL engine in one self-contained Rust binary and zero-dependency Python package, scaling to stateless cluster workers.

## Lighter · Faster · Stronger

- **Lighter**: `0` external runtime dependencies (`brisk` CLI and `pip install brisk` with `dependencies = []`), `0` tuning knobs, 3 subcommands (`sql`, `serve`, `worker`), and a declarative `Briskfile` over Parquet, JSONL, CSV, Iceberg, built-in `sample` datasets, and `.brisk` files.
- **Faster**: `~5 ms` CLI cold start, 64-byte aligned columnar vectors (variable-width strings/binary, binary `Variant`), three-stage RBO/CBO optimizer, two-tier RAM/NVMe object caching, and zero-copy 11-symbol Apache Arrow C Streams.
- **Stronger**: Catalog-vs-path scope isolation, `Briskfile`-scoped credentials (never reading host env or `~/.aws`), per-query memory/scan/deadline budgets with LZ4 external spill, multi-tenant weighted fair scheduling, and `0..N` stateless coordinator/worker scale-out.

## Execution Modes

| Mode | Entrypoint | Best For |
| --- | --- | --- |
| **Local CLI & REPL** | `brisk` / `brisk sql` | Project file exploration, multi-source joins, `.brisk` working sets, and `Briskfile` workflows |
| **Embedded Python, Rust & C ABI** | `pip install brisk` / `brisk-dataframe` (`brisk.h`) | In-process queries and concurrent sessions over Apache Arrow C Streams |
| **Stateless Cluster & HTTP SDKs** | `brisk serve` + `brisk worker` / Python, TS & Go clients | Shared HTTP `/api/v1/jobs` gateway, elastic worker scale-out, and Web Console |

## Next Steps

- [Quickstart](/guide/quickstart) · [Workspace DSL (`Briskfile`)](/guide/workspace-dsl) · [CLI & REPL](/guide/cli-and-repl)
- [Python](/embed/python) · [C ABI & Rust](/embed/c-abi-and-rust) · [HTTP SDKs (TS & Go)](/embed/sdks)
- [Architecture Overview](/architecture/overview)
