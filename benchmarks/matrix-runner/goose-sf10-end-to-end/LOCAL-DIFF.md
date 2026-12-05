# Local differences from #39's paired.py

Two minimal changes, both only to run a **Parquet-only** cell of the robustness matrix
(#41) against a dataset produced by the repository's `tpchgen` rather than the
`prepare-sf10.py` DataFrame dump:

1. `--sources parquet,iceberg,iceberg-with-keys` (default: all three) filters the
   sources the block loop visits. The default keeps the original behaviour.
2. When `--source parquet` is selected and `<data>/iceberg.json` is absent, the
   statement is expanded by binding the eight table names to `<data>/<table>.parquet`
   with `bind_sources` (the same helper and the same `WITH <table> AS (SELECT * FROM
   read_parquet(...))` form `inputs()` produces). With `iceberg.json` present the
   original path is used unchanged.

Nothing else moved: block order, cold-then-warm phases, the eviction step, the
timing point (fetchall), thread count, memory limit, RSS reporting and the answer
verification against `<data>/oracle` are untouched.

Additional changes requested in review of the queued copy (all inert for a
three-source run):

3. `manifest.json` records `iceberg` / `iceberg_with_keys` only for the sources
   that were selected, so a Parquet-only cell does not read snapshots it will not
   use.
4. The statement-file check counts `22 × (selected sources)` instead of a fixed 66,
   and hashes only the selected sources' directories.
5. A split layout is read with `<table>-*.parquet` when `<table>.parquet` is absent,
   so the same statement works for layout A (thousands of files) and the base.
6. Each sample also records `spilled_bytes` for GooseDB (`db.progress()` after the
   timed fetchall), so a cell can show zero spill; DuckDB has no equivalent and
   records `null`.

7. **Per-cell statements.** `--statements` overrides the statements paired.py would
   bind, so pointing it at the package's `exact-direct-sql/` would execute SQL that
   reads #39's files while eviction and answer checks use this cell. `../build_statements.py`
   writes `<cell>/statements/<source>/Qnn.sql` with this cell's paths (a glob for a
   split layout), refuses to write a statement that reads outside the cell or whose
   file count disagrees with the cell's manifest, and records each statement's
   SHA-256 in `statements.json`.

8. **A load gate before every block.** The timing lock excludes other *timed* runs, but
   a compile or another benchmark that starts mid-run still pollutes the later blocks
   (the base cell's post-run load reached 21 after starting at 0.71). Each block now
   waits until the 1-minute load is below `--max-load` (default 1.0) before it starts,
   and logs every wait.
