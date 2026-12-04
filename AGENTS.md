# goose Agent & Engineering Guide

## North Star

Build a high-performance, robust, easy-to-use analytical SQL engine reaching top-tier single-node and distributed execution efficiency. Iterate rapidly via empirical measurement, root-cause reflection, and Pareto-optimal algorithm combinations across latency, throughput, memory, network bytes, and operational simplicity.

## Core Constraints

1. **General Optimization Only (Zero Overfitting)**: Every planner rule and execution optimization must derive from general relational properties (`LogicalProperties`), physical data layouts, and shared cost models. Never hardcode query templates, AST shapes, table names, or benchmark-specific shortcuts.
2. **Correctness & Pure Declarative SQL First**: Preserve exact type/NULL/overflow/NaN/decimal semantics, deterministic cancellation, and crash-safe recovery across all execution modes. Keep SQL strictly pure (`SELECT`/DML/DDL/`COPY`/`OPTIMIZE`); session mounts, secrets, settings, and `stage_execution_mode` (`auto | interactive | batch`) belong exclusively in `WorkspaceSpec`, `JobRequest`, and SDKs—never imperative SQL `SET`.
3. **Full Vectorization & Minimal Readable LOC**: Execute over 64-byte aligned vectors (`AlignedBuffer`, `SelectivityVector`, `GooseFrame`), compact width/macro-dispatched kernels (`macroweave`), and compiler auto-vectorization without hand-written CPU-specific intrinsics unless explicitly justified. Consolidate shared abstractions and prefer net-smaller, readable code over duplicated fast paths.
4. **Strict Crate DAG (`cargo x policy`)**:
   - `goose-ir` (`LogicalPlan`, `Expr`, `ErrorCode`, `Variant`, `GlobalContext`) -> `goose-vector` (columns, `GooseFrame`, storage traits) -> `goose-function` (registry, `type_check`, kernels) -> `goose-sql` | `goose-optimizer` | `goose-exec` (morsel engine, `MemoryPool`, WFQ, shuffle/AQE).
   - `goose-io` exclusively owns `IO_ONLY` (`opendal`, `cache2`, `parquet`, `apache-avro`, `arrow-ipc`, codecs, `.goose`, LZ4 spill). Core crates and `goose-cli` never depend on `IO_ONLY`, `arrow-*`, or `parquet`.
   - `goose-dataframe` exposes embedded `Database`/`Session` and the 11-symbol C11 ABI; `goose-control` runs stateless HTTP coordinators, active-active workers, and the single-file air-gapped Console; `goose-cli` provides the single `goose` binary.
5. **Single Host Boundary & Foundational Stack**: Route all OS/env/clock/parallelism/cgroup reads through `goose_ir::GlobalContext` (`crates/goose-ir/src/global.rs`). Use `fastant::Instant`, `fastrace`, `logforth`, `exn::Result<T, CrateError>`, `asyncband`, `parking_lot`, and `cache2` (`std::time::Instant`, `tokio::sync::*`, library `println!`/`eprintln!`, `Result<_, String>`, and `#[allow(...)]` are denied; use `#[expect(..., reason = "...")]` only when unavoidable).
6. **Strict Resource & Failure Governance**: Account every operator, exchange, and cache under `MemoryPool`, `ScanByteBudget`, `QueryDeadline`, 3-layer WFQ (`TenantTag`), and `DiskSpillRuntime`. Distinguish pipelined `interactive` pre-publication whole-query retry (`ScanCheckpoint`) from materialized `batch` stage-fragment replay.
7. **Clean-Sheet Repository Discipline**: Keep source, docs, tests, and commit messages self-contained—zero external engine/product names, comparative wording, `"inspired"` phrasing, or `docs/rfcs`. Keep external cross-engine harnesses outside the repository.

## Mandatory Gates

Verify parity across single-thread, multi-thread, distributed TCP, and tight-memory spill paths:
`cargo x policy && cargo x check && cargo x lint && cargo x test && RUSTUP_TOOLCHAIN=1.98.0 RUSTFLAGS="-D warnings" cargo x check && cargo x bench --quick`

See [ARCHITECTURE.md](ARCHITECTURE.md) and [CONTRIBUTING.md](CONTRIBUTING.md) for module details.
