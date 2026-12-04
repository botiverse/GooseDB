# Quickstart

Query local Parquet, JSONL, CSV, and Iceberg files, persist `.brisk` working sets, or embed in Python.

## 1. Install or Build

Prebuilt `brisk` executables require zero runtime dependencies. To build the CLI or 11-symbol Arrow C/Python library (`brisk.h`) from source (Rust 1.98+):

```sh
cargo build --locked --release -p brisk-cli
cargo build --locked --release -p brisk-dataframe
export PATH="$PWD/target/release:$PATH"
brisk --version
```

## 2. Query Local Files, Stdin & Samples

```sh
brisk "SELECT COUNT(*) FROM read_parquet('./events/*.parquet')"
brisk "SELECT payload ->> 'service' AS svc, COUNT(*) FROM read_json('./logs/*.jsonl') GROUP BY 1"
brisk "DESCRIBE './events/*.parquet'"
brisk "SELECT COUNT(*) FROM 'events'"
printf 'id,amount\n1,125\n2,340\n' | brisk sql -c "SELECT * FROM read_csv('-')" --format jsonl

# Zero-file queries over the built-in read-only sample catalog (tpch, telemetry, market; sf = 0.01)
brisk "CALL tpch(6)"
brisk "SELECT * FROM sample.market.trades LIMIT 5"
brisk "CALL sample_query('telemetry', 1)"
brisk "SHOW CATALOGS"
brisk "SELECT dataset, query_nr, title FROM sample_queries('market')"
```

Unquoted names (`FROM events`) resolve catalog tables only; use single-quoted paths (`'events'`, `'./events/*.parquet'`) or `read_*()` to scan files explicitly.

## 3. Persist a `.brisk` Database

Passing a `.brisk` file opens or creates it as the active database:

```sh
brisk app.brisk -c "CREATE TABLE daily_events AS SELECT id, NOW() AS ts FROM range(1000) AS t(id)"
brisk app.brisk "SELECT COUNT(*) AS n, MIN(id) AS first_id, MAX(id) AS last_id FROM daily_events"
brisk demo.brisk -c "CALL dbgen(sf = 0.01)"
brisk demo.brisk "SHOW TABLES"
brisk demo.brisk "OPTIMIZE DATABASE"
brisk "COPY (SELECT * FROM './raw/*.csv' WHERE amount > 100) TO './out.brisk' (TABLE 'orders', PROFILE 'compact_archive')"
```

## 4. `Briskfile` & Interactive REPL

Local `brisk` discovers `./Briskfile` automatically and resolves relative mounts from the `Briskfile` directory:

```sh
brisk sql --init-workspace
brisk
```

```sql
brisk (local:memory/default)> SHOW TABLES FROM sample.tpch;
brisk (local:memory/default)> CALL tpch(6);
brisk (local:memory/default)> .workspace init
brisk (local:memory/default)> .timer on
brisk (local:memory/default)> .quit
```

## 5. Local Python

Install the zero-dependency Python package (`dependencies = []`, Python 3.10+):

```python
import brisk

with brisk.connect("app.brisk") as db:
    db.sql("SELECT COUNT(*) AS n FROM daily_events").show()
```

Pass `workspace="config/Briskfile"` to share project mounts, or stream results zero-copy into `pyarrow.RecordBatchReader.from_stream(result)` and `polars.from_arrow(result)`. See [Python](/embed/python).

## 6. Coordinator & Web Console

```sh
brisk serve --http 127.0.0.1:8080
brisk serve --http 0.0.0.0:8080 --dev-token   # non-loopback requires auth or --dev-token
```

Open `http://127.0.0.1:8080/` for the Web Console, or connect via `brisk --endpoint http://127.0.0.1:8080 "CALL tpch(6)"`, `brisk.connect("http://127.0.0.1:8080")`, or the TypeScript and Go SDKs.

[Workspace DSL (`Briskfile`)](/guide/workspace-dsl) · [CLI & REPL](/guide/cli-and-repl) · [Sample Datasets](/guide/sample-datasets) · [Python](/embed/python) · [C ABI & Rust](/embed/c-abi-and-rust) · [HTTP SDKs (TS & Go)](/embed/sdks)
