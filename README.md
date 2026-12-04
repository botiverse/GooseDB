# GooseDB

**One SQL engine from your laptop to a cluster.** GooseDB is an open-source analytical database built from scratch in Rust. Query a file in your Python process, then run the same SQL on a cluster. Both use the same operators and SQL semantics.

- **Embedded first.** Run your first local query with zero configuration or server processes. The Python package declares `dependencies = []` and exposes query results through Apache Arrow C Streams.
- **Scale out without a rewrite.** The binary runs three commands, `sql`, `serve` and `worker`. Add coordinators and workers as needed. Workers exchange data directly over TCP by default, with credits bounding the data in flight. Object-storage exchange is also available.
- **Query data where it lives.** Read Parquet, JSONL, CSV and Iceberg on local disk or object storage. Keep working sets in a `.goose` file.
- **Bound query costs.** Set memory and scan budgets and deadlines per query. Operators can spill to scratch under memory pressure, and weighted scheduling shares resources across tenants.
- **Scope access by default.** A `Goosefile` binds credentials to individual mounts. Catalog names and file paths resolve in separate scopes.

GooseDB is pre-1.0. Its native format and wire protocol are at version 1 and may change before release.

## Quick Start

After [building the CLI](#build-from-source), run `goose` with no arguments for the interactive REPL. To query a few local files, start in a scratch directory.

```sh
project_dir=$(mktemp -d) && cd "$project_dir"
mkdir events logs
printf '%s\n' '{"payload":{"service":"api"}}' > logs/app.jsonl
printf '%s\n' service api > services.csv
goose "COPY (SELECT 'api' AS service) TO './events/part.parquet' (FORMAT PARQUET)"
goose "SELECT COUNT(*) FROM read_parquet('./events/*.parquet')"
goose "SELECT payload ->> 'service' AS svc, COUNT(*) FROM read_json('./logs/*.jsonl') GROUP BY 1"
goose "SELECT e.service, COUNT(*) AS rows FROM read_parquet('./events/*.parquet') e
       JOIN read_csv('./services.csv') s ON e.service = s.service GROUP BY 1"
goose "DESCRIBE './events/*.parquet'"
goose "CREATE ICEBERG TABLE service_counts LOCATION './ice' AS SELECT service FROM 'events'"
goose "SELECT service FROM './ice'"
goose "CALL tpch(6)"
goose "SHOW CATALOGS"
```

Unquoted names (`FROM events`) resolve catalog tables only; single-quoted paths (`'events'`) or `read_*()` scan files explicitly. Built-in `sample` datasets are listed in `information_schema.tables` under the `sample` catalog.

## Python

With Python 3.10 or newer, build the engine and install the package from the repository root.

```sh
cargo build --release --locked -p goose-dataframe
python -m pip install ./python
```

```python
import goose

with goose.connect("app.goose") as db:
    db.sql("SELECT r_name FROM sample.tpch.region WHERE r_regionkey < $k ORDER BY r_name", params={"k": 3}).show()

with goose.connect(workspace="Goosefile") as db:
    db.sql("SHOW TABLES").show()
```

For embedded queries, pass a result to `pyarrow.RecordBatchReader.from_stream(result)` or `polars.from_arrow(result)`. To run SQL on a cluster, open a remote session with `goose.connect("https://goose.example.com", token=...)` and call `db.sql(...)`. [Python Package](python/README.md) · [Python Guide](docs/embed/python.md)

## From Laptop to Cluster

```sh
# Run each command in a separate terminal. For cross-host deployments, configure authentication and shared storage.
goose serve app.goose --http 127.0.0.1:8080
goose worker --join http://127.0.0.1:8080
goose --endpoint http://127.0.0.1:8080 "SHOW CATALOGS"

# Or a 1-coordinator + 2-worker Docker Compose cluster with the embedded Web Console
docker compose -f deploy/compose.yaml up --build
```

[Coordinator & Workers](docs/cluster/coordinator-and-workers.md) · [Security & Deployment](docs/cluster/security-and-deployment.md) · [Operations Runbook](docs/cluster/operations-runbook.md) · [Kubernetes](deploy/k8s/README.md)

## Working Sets (`.goose`) & Workspaces (`Goosefile`)

```sh
goose app.goose -c "CREATE TABLE daily_events AS SELECT * FROM read_parquet('./events/*.parquet')"
goose app.goose "SELECT COUNT(*) FROM daily_events"
goose app.goose "OPTIMIZE DATABASE"
```

Save mounts, catalogs and scoped credentials in `./Goosefile` (loaded automatically, paths relative to the file):

```hcl
use work
mount work goose "./app.goose"
mount raw  directory "./events" { read_only = true }
```

Run `goose sql --init-workspace` for a starter `Goosefile`, or pass `-w path/to/Goosefile`. [Quickstart](docs/guide/quickstart.md) · [CLI & REPL](docs/guide/cli-and-repl.md) · [Workspace DSL](docs/guide/workspace-dsl.md) · [DDL & DML](docs/sql/dml-and-ddl.md)

## Why From Scratch

GooseDB implements the SQL binder, optimizer, vectorized execution engine, native file format, scheduler and exchange protocol in one Rust workspace. The local executor and the cluster workers use the same operator implementations.

- **Inspect a plan.** Use `EXPLAIN` to see the plan and `EXPLAIN ANALYZE` to see what happened during execution.
- **Review optimizer changes.** Text fixtures check filter pushdown, join rewrites and properties of the generated plans. [Optimizer tests](tests/sqllogictest/rbo.slt)
- **Compare execution modes.** The SQL test suite runs queries locally, in parallel, with forced spill and over TCP. Differential tests compare values against a reference evaluator. [SQL test harness](crates/goose-test-utils/tests/sql_logic.rs)

For performance work, track bytes read, exchange traffic, intermediate row counts and elapsed time. [Architecture](ARCHITECTURE.md) · [Contributing](CONTRIBUTING.md)

## Build From Source

```sh
# Rust 1.98+
cargo build --locked --release -p goose-cli
export PATH="$PWD/target/release:$PATH"
cargo x bench --quick
```

- **C & Rust embedding**: [C Header](crates/goose-dataframe/include/goose.h) (`cargo build --locked --release -p goose-dataframe`) · [C ABI & Rust Guide](docs/embed/c-abi-and-rust.md)
- **HTTP SDKs**: [TypeScript SDK](sdks/typescript/README.md) · [Go SDK](sdks/go/README.md) · [HTTP SDK Guide](docs/embed/sdks.md)
- **Project**: [Documentation Site](docs/) (`npm --prefix docs ci && npm --prefix docs run dev`) · [Architecture](ARCHITECTURE.md) · [Contributing](CONTRIBUTING.md) · [Changelog](CHANGELOG.md) · [Apache-2.0](LICENSE)
