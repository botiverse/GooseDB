# Brisk

**Lighter. Faster. Stronger.** — an open-data SQL engine in one self-contained binary and zero-dependency Python package.

- **Lighter**: `0` external runtime dependencies (`brisk` single binary and `pip install brisk` with `dependencies = []`), `0` tuning knobs, 3 CLI subcommands (`sql`, `serve`, `worker`), and a declarative `Briskfile` over Parquet, JSONL, CSV, Iceberg, built-in `sample` datasets, and `.brisk` files.
- **Faster**: `~5 ms` CLI cold start, 64-byte aligned columnar vectors, three-stage RBO/CBO query optimizer, two-tier RAM/NVMe object cache, and zero-copy 11-symbol Apache Arrow C Streams.
- **Stronger**: Catalog-vs-path scope isolation, `Briskfile`-scoped credentials (never reading ambient host env or `~/.aws`), per-query memory/scan/deadline budgets with LZ4 external spill, multi-tenant fair scheduling, and `0..N` stateless coordinator/worker scale-out.

## Query Local Files & Built-In Samples

Run `brisk` with no arguments for the interactive REPL, or create a scratch project:

```sh
project_dir=$(mktemp -d) && cd "$project_dir"
mkdir events logs
printf '%s\n' '{"payload":{"service":"api"}}' > logs/app.jsonl
printf '%s\n' service api > services.csv
brisk "COPY (SELECT 'api' AS service) TO './events/part.parquet' (FORMAT PARQUET)"
brisk "SELECT COUNT(*) FROM read_parquet('./events/*.parquet')"
brisk "SELECT payload ->> 'service' AS svc, COUNT(*) FROM read_json('./logs/*.jsonl') GROUP BY 1"
brisk "SELECT e.service, COUNT(*) AS rows FROM read_parquet('./events/*.parquet') e
       JOIN read_csv('./services.csv') s ON e.service = s.service GROUP BY 1"
brisk "DESCRIBE './events/*.parquet'"
brisk "SELECT COUNT(*) FROM 'events'"
brisk "CREATE ICEBERG TABLE service_counts LOCATION './ice' AS SELECT service FROM 'events'"
brisk "SELECT service FROM './ice'"
brisk "CALL tpch(6)"
brisk "SHOW CATALOGS"
brisk "SELECT table_schema, table_name FROM information_schema.tables WHERE table_catalog = 'sample' ORDER BY 1, 2"
```

Unquoted names (`FROM events`) resolve catalog tables only; single-quoted paths (`'events'`) or `read_*()` scan files explicitly.

## Persist Working Sets (`.brisk`) & Workspaces (`Briskfile`)

```sh
brisk app.brisk -c "CREATE TABLE daily_events AS SELECT * FROM read_parquet('./events/*.parquet')"
brisk app.brisk "SELECT COUNT(*) FROM daily_events"
brisk app.brisk "OPTIMIZE DATABASE"
```

Save mounts, catalogs, and scoped credentials in `./Briskfile` (loaded automatically with file-relative paths):

```hcl
use work
mount work brisk "./app.brisk"
mount raw  directory "./events" { read_only = true }
```

Run `brisk sql --init-workspace` to create a starter `Briskfile`, or pass `-w path/to/Briskfile`. [Quickstart](docs/guide/quickstart.md) · [CLI & REPL](docs/guide/cli-and-repl.md) · [Workspace DSL](docs/guide/workspace-dsl.md) · [DDL & DML](docs/sql/dml-and-ddl.md)

## Python

Install with `pip install brisk` (Python 3.10+, `dependencies = []`), sharing the same engine and `Briskfile` semantics:

```python
import brisk

with brisk.connect("app.brisk") as db:
    db.sql("SELECT r_name FROM sample.tpch.region WHERE r_regionkey < $k ORDER BY r_name", params={"k": 3}).show()

with brisk.connect(workspace="Briskfile") as db:
    db.sql("SHOW TABLES").show()
```

Inspect `result.columns` or iterate rows directly, pass zero-copy streams to `pyarrow.RecordBatchReader.from_stream(result)` or `polars.from_arrow(result)`, or connect remotely with `brisk.connect("https://brisk.example.com", token=...)`. [Python Package](python/README.md) · [Python Guide](docs/embed/python.md)

## Cluster, SDKs & Source Build

```sh
# Loopback cluster (cross-host clusters require auth and shared storage)
brisk serve app.brisk --http 127.0.0.1:8080
brisk worker --join http://127.0.0.1:8080
brisk --endpoint http://127.0.0.1:8080 "SHOW CATALOGS"

# Or launch a 1-coordinator + 2-worker Docker Compose cluster with embedded Web Console
docker compose -f deploy/compose.yaml up --build

# Build from source & run benchmarks (Rust 1.98+)
cargo build --locked --release -p brisk-cli
export PATH="$PWD/target/release:$PATH"
cargo x bench --quick
```

- **Cluster & C11/Rust**: [Coordinator & Workers](docs/cluster/coordinator-and-workers.md) · [Security & Deployment](docs/cluster/security-and-deployment.md) · [Operations Runbook](docs/cluster/operations-runbook.md) · [Kubernetes](deploy/k8s/README.md) · [C Header](crates/brisk-dataframe/include/brisk.h) (`cargo build --locked --release -p brisk-dataframe`) · [C ABI & Rust Guide](docs/embed/c-abi-and-rust.md)
- **HTTP SDKs & Site**: [TypeScript SDK](sdks/typescript/README.md) · [Go SDK](sdks/go/README.md) · [HTTP SDK Guide](docs/embed/sdks.md) · [Documentation Site](docs/) (`npm --prefix docs ci && npm --prefix docs run dev`) · [Architecture](ARCHITECTURE.md) · [Contributing](CONTRIBUTING.md) · [Changelog](CHANGELOG.md) · [Apache-2.0](LICENSE)
