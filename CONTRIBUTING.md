# Contributing to goose

goose targets **Rust 1.98.0 (MSRV)** on edition `2021` with `unsafe_op_in_unsafe_fn = "deny"`, `allow_attributes = "deny"`, and `allow_attributes_without_reason = "deny"`. Linting runs stable Clippy (with `clippy.toml` disallowed primitives), nightly `rustfmt`, `taplo`, `typos`, `hawkeye`, `cargo-deny`, and workspace dependency/source policy checks (`xtask/src/policy.rs`).

## Tooling Setup

```sh
rustup toolchain install 1.98.0 --profile minimal
rustup toolchain install stable --profile minimal --component clippy
rustup toolchain install nightly --profile minimal --component rustfmt
cargo install --locked hawkeye cargo-deny taplo-cli typos-cli
```

## Verification Gates

Run all workspace checks before opening a pull request (CI runs these alongside C ABI packaging verification and quick benchmarks):

```sh
cargo x check
cargo x lint
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace
RUSTFLAGS="-D warnings" cargo x test
RUSTUP_TOOLCHAIN=1.98.0 RUSTFLAGS="-D warnings" cargo x check
cargo x bench --quick
cargo build --bin goose && cargo build -p goose-dataframe && ./scripts/verify-release.sh target/debug
```

Use `cargo x lint --fix` to apply safe Clippy fixes, format Rust and TOML, and update Apache-2.0 headers, then re-run `cargo x lint`. When editing the embedded Web Console under `console/`, run `npm --prefix console run build` to regenerate the committed offline bundle at `crates/goose-control/assets/console.html` (Rust builds and Docker images do not require Node.js).

## Regression Benchmarks

```sh
cargo x bench --quick
cargo x bench --save-baseline target/bench-before.json
cargo x bench --compare-baseline target/bench-before.json --max-regression-pct 10
```

Use `--query-suite suite.json` to run SQL against an immutable local dataset. Paths resolve relative to the manifest. For example, this manifest benchmarks one Parquet table.

```json
{
  "dataset": "events-2026-01-01",
  "input_rows": 100000,
  "input_bytes": 3145728,
  "memory_limit_bytes": 1073741824,
  "tables": {"events": {"format": "parquet", "files": ["events.parquet"]}},
  "queries": {"event_count": "SELECT COUNT(*) FROM events"}
}
```

For an Iceberg table, supply `{"format":"iceberg","root":"events","snapshot_id":123}` as the table entry. A suite must specify its snapshot. A Parquet table can supply a `file_sizes` object mapping its declared paths to expected byte lengths; mismatches fail before timing. The throughput columns use the declared size of the whole input. The baseline records the manifest, query checksums and timings. Compare runs with the same manifest and execution settings.

```sh
cargo x bench --query-suite suite.json --save-baseline before.json
cargo x bench --query-suite suite.json --compare-baseline before.json
```

## Crate Dependency Boundaries

Enforced mechanically across all 12 workspace crates by `xtask/src/policy.rs`:

- `goose-ir`: `stacksafe` only.
- `goose-vector`: `ahash`, `goose-ir`, `exn`, `macroweave` only.
- `goose-function`: `goose-ir`, `goose-vector`, `exn`, `macroweave`, `regex`, `stacksafe` only.
- `goose-optimizer`: `goose-function`, `goose-ir`, `goose-vector`, `stacksafe` only.
- `goose-sql`: `goose-function`, `goose-ir`, `exn`, `sqlparser`, `stacksafe` only.
- `goose-exec`: `ahash`, `goose-function`, `goose-ir`, `goose-vector`, `crossbeam-deque`, `datasketches`, `exn`, `fastant`, `parking_lot`, `stacksafe` only.
- Core crates (`goose-ir`, `goose-vector`, `goose-function`, `goose-optimizer`, `goose-exec`) forbid normal dependencies on `goose-io`, `tokio`, `serde`, `arrow-array`, `arrow-buffer`, `arrow-ipc`, `arrow-schema`, `parquet`, `cache2`, `flate2`, `lz4_flex`, `opendal`, and `zstd`.
- `goose-io`: Exclusively owns `arrow-ipc`, `cache2`, `flate2`, `lz4_flex`, `opendal`, and `zstd` (and isolates `arrow-*` and `parquet`). Must not depend on `goose-sql`, `goose-optimizer`, `goose-exec`, `goose-dataframe`, `goose-control`, or `goose-cli`.
- `goose-dataframe`: Must not depend on `goose-control` or `goose-cli`.
- `goose-control`: Must not depend on `goose-cli` or `IO_ONLY` crates.
- `goose-cli`: Must not depend on `IO_ONLY` crates, `arrow-array`, `arrow-buffer`, `arrow-ipc`, `arrow-schema`, or `parquet`.

## Nine-Pillar Engineering Charter

| Pillar | Standard | Mechanical Gate |
| --- | --- | --- |
| 1. Crate boundaries | Keep core crates pure/synchronous and isolate codecs/storage in `goose-io`. | `xtask/src/policy.rs` (`cargo x lint`) |
| 2. Foundational primitives | Use `fastant::Instant`, `fastrace`, `logforth`, `exn`, `asyncband`, and `cache2`. | `clippy.toml` (`disallowed-types` / `disallowed-methods`) |
| 3. Typed errors & purity | Preserve `goose_ir::ErrorCode` end-to-end; forbid `Result<_, String>`, `println!`, and `eprintln!` in library crates. | `xtask/src/policy.rs` source policy checks |
| 4. Single host/runtime boundary | Centralize all host OS reads (env, clock, parallelism, cgroup, host files) and shared runtime services on `goose_ir::GlobalContext`; enforce path/endpoint confinement and URI/secret redaction. | `clippy.toml` `disallowed-methods` + `xtask/src/policy.rs` `HOST_BOUNDARIES` |
| 5. Zero silent suppression | Fix warnings at the source; allow only reasoned `#[expect(..., reason = "...")]`; keep 13-line Apache-2.0 headers and clean dependencies. | `[workspace.lints.clippy]`, `hawkeye`, `cargo deny` |
| 6. Interface orthogonality & ABI | Keep CLI shorthands, SQL `OVERWRITE`/mount DDL, and protocol surfaces consistent; preserve the 11-symbol C11 ABI (`crates/goose-dataframe/include/goose.h`). | `scripts/verify-release.sh` in CI |
| 7. Principled execution | Base rewrites on relational properties and cost models; keep vector specialization under `MemoryPool`, selection-mask, deadline, and budget contracts. | Structural IDs, `MemoryPool` & spill tests |
| 8. Multi-mode verification | Validate semantics across local, distributed, spill, and protocol modes and guard regressions with deterministic benchmarks. | Differential oracle (`goose-test-utils`), `.slt`, `cargo x bench --quick` in CI |
| 9. Clean-sheet discipline | Keep code, docs, and commits self-contained without `docs/rfcs` or comparative wording. | `xtask/src/policy.rs` clean-sheet guard |

## Pull Requests

Use conventional commits matching `.github/semantic.yml` (e.g. `fix(io): preserve null rows in dictionary scans`, `feat(sql): add iceberg_scan time-travel`). Include root-cause context, regression tests at the nearest layer, and `cargo x bench --compare-baseline` results for performance changes.

### Optimizer plan snapshots

SQL fixtures in `tests/optimizer/` run through the public EXPLAIN entry point and snapshot
both logical and physical plans. Run `cargo test -p goose-dataframe sql_optimizer_plans`.
Focused optimizer rule tests compare the full indented plan, including scan projections,
pushed predicates and join keys. Run `cargo test -p goose-optimizer`. On a mismatch,
inspect the diff and the adjacent `.snap.new` file. To accept an intentional plan
change, run the affected test with `INSTA_UPDATE=always`, review the resulting
`.snap` diff, and commit it with the optimizer change.

### Cold reference comparison

An external runner can check an independently measured cold reference. Supply the intended candidate revision, query names and number of paired process blocks. Each pair uses the same dataset revision, storage profile and execution resources. The runner checks the returned rows before it sets `answers_match`.

```sh
python3 scripts/check-query-reference.py pairs.json --revision "$REVISION" --queries scan filter aggregate --blocks 5
```

The JSON envelope contains `candidate_revision`, `reference_revision`, `dataset_revision`, `storage_profile`, `"phase":"cold"` and a `pairs` array. Each entry has `query`, zero-based `block`, `candidate_seconds`, `reference_seconds` and `answers_match`. Every named query must be within 10% of its reference median by default. The command also prints the geometric mean. Missing measurements and incorrect answers fail the comparison.

The nightly SF100 workflow uses a Linux runner labeled `sf100`. Set the repository variables `GOOSE_SF100_MANIFEST` and `GOOSE_SF100_BASELINE` to the paths of the prepared dataset manifest and its historical report on that runner. The workflow runs on the default branch at eight threads and archives both the first report and any repeat for 30 days. A slowdown must exceed the percentage threshold and three times the sum of the baseline and current median absolute deviations. The same workload must cross both thresholds on an automatic second run to fail. Configuration or answer mismatches fail immediately. A maintainer promotes a report only after reviewing its input revision, answers, execution settings and timings. Preserve the prior version and record the source commit and run ID when switching the runner baseline. Nightly runs never replace it automatically. An empty manifest variable leaves the nightly job disabled.
