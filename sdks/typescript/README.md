# Brisk TypeScript SDK

Zero-dependency TypeScript client (`Node.js 24+`) for remote Brisk coordinators using native `fetch` and `JSON.rawJSON`.

Set `BRISK_ENDPOINT` and optional `BRISK_TOKEN` alongside `brisk.ts`:

```ts
import { connect } from "./brisk.ts";

const db = connect({
  endpoint: process.env.BRISK_ENDPOINT ?? "http://127.0.0.1:8080",
  token: process.env.BRISK_TOKEN,
});

for await (const row of db.sql(
  "SELECT r_name FROM sample.tpch.region WHERE r_regionkey = $key",
  { params: { key: 1 } },
)) {
  console.log(row.r_name);
}
```

- **Typed decoding**: `INT64`/`UINT64` decode to `bigint`; `DECIMAL(...)` preserves exact strings; `bigint` parameters serialize losslessly.
- **Jobs & cancellation**: `query()` collects rows; `submit()` returns a `JobHandle` (`jobId`, `state`, `progress()`, `wait()`, `result()`, `cancel()`) with UUID idempotency, coordinator pinning, and `AbortSignal` cancellation.

```sh
node --test
```

Build `cargo build --bin brisk` at the repository root to enable the live coordinator test. See the [HTTP SDK Guide](../../docs/embed/sdks.md).
