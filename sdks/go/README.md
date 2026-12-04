# Brisk Go SDK

Zero-dependency Go client (`brisk.dev/sdk/go`, Go `1.22+`) for remote Brisk HTTP coordinators using only the standard library.

Set `BRISK_ENDPOINT` and optional `BRISK_TOKEN`; see [local module setup](../../docs/embed/sdks.md):

```go
package main

import (
    "context"
    "fmt"
    "log"
    "os"

    "brisk.dev/sdk/go"
)
func main() {
    db, err := brisk.Connect(os.Getenv("BRISK_ENDPOINT"), brisk.WithToken(os.Getenv("BRISK_TOKEN")))
    if err != nil { log.Fatal(err) }
    rows, err := db.Query(context.Background(), "SELECT r_name FROM sample.tpch.region WHERE r_regionkey = $key",
        brisk.WithParams(map[string]any{"key": 1}))
    if err != nil { log.Fatal(err) }
    defer rows.Close()
    for rows.Next() { fmt.Println(rows.Row()["r_name"]) }
    if err := rows.Err(); err != nil { log.Fatal(err) }
}
```

- **Typed decoding**: `INT64`/`UINT64` decode to `int64`/`uint64`, `DECIMAL(...)` returns exact `string`, and other numbers preserve `json.Number`.
- **Jobs & cancellation**: `Submit` returns a `*Job` (`ID`, `State`, `Progress`, `Wait`, `Rows`, `Cancel`); `WithHTTPClient`/`WithWorkspace`/`WithHeaders` configure transport, UUID v4 `idempotency_key`, `X-Brisk-Coordinator-Id` pinning, and `ctx` cancellation.

Run `go test ./...` (`cargo build --bin brisk` at repo root enables live coordinator integration tests).
