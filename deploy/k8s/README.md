# Brisk Deployment Guide

Brisk ships as a single binary (`brisk`) with three subcommands: `sql`, `serve`, and `worker`.

## Local CLI

```sh
cargo build --locked --release -p brisk-cli

# Create or open a single-file .brisk database (interactive REPL or non-interactive SQL)
./target/release/brisk app.brisk -c "CREATE TABLE nums AS SELECT id FROM range(1000) AS t(id)"
./target/release/brisk app.brisk "SELECT COUNT(*) FROM nums"
./target/release/brisk app.brisk "OPTIMIZE DATABASE"

# Declare secrets and lazy mounts via a Briskfile (-w / --workspace)
./target/release/brisk sql -w Briskfile -c "SHOW DATABASES"
./target/release/brisk sql --no-workspace ./data -c "SHOW TABLES"

# Direct SQL over Parquet, Iceberg, .brisk, CSV/TSV, or JSONL
./target/release/brisk "SELECT COUNT(*) FROM 's3://bucket/events/**/*.parquet'"
./target/release/brisk "DESCRIBE 's3://bucket/events/*.parquet'"
```

## Stateless Coordinator & Workers

`brisk serve` exposes the HTTP API (`/api/v1/*`), embedded web console (`/`), health probes (`/healthz`, `/readyz`), and Prometheus `/metrics`.

Coordinators hold no shared peer election state and can scale active-active behind an HTTP load balancer; for async `/api/v1/jobs/{id}` polling, `/results` fetching, and cancellation (including remote `brisk --endpoint` job runs), enable sticky session affinity (or route on `X-Brisk-Coordinator-Id`) so follow-up requests return to the coordinator that accepted the job. Declare shared operator secrets, lazy catalog mounts (`.brisk`, directory, Iceberg REST, or `sample`), and defaults with an optional `<WAREHOUSE>` plus `-w` / `--workspace <FILE>` (`BRISK_WORKSPACE` or `[server].workspace` in TOML). Send `SIGHUP` to reload the `Briskfile` atomically without dropping active queries.

By default Brisk performs no local filesystem writes (`readOnlyRootFilesystem: true` compatible) and keeps all coordinator job state strictly in memory. Pass `--scratch-dir <DIR>` (`BRISK_SCRATCH_DIR`) to enable disposable `<DIR>/cache`, `<DIR>/spill`, and `<DIR>/results` (stale result spills are purged automatically on startup). Capacity flags accept `64MiB`, `1GiB`, `256KB`, or raw byte counts. Server configuration resolves strictly in `CLI > BRISK_* > --config TOML > defaults` order and rejects unknown TOML keys.

Binding `--http` to a non-loopback address (`0.0.0.0`, `::`, or a LAN/WAN IP) fails closed unless client/cluster auth is configured, `--dev-token` is passed (generating an ephemeral 256-bit token printed once to `stderr`), or `--insecure-no-auth` (`BRISK_INSECURE_NO_AUTH=true`) is explicitly set with a startup warning.

```sh
# Coordinator (isolated client and internal cluster credentials)
brisk serve -w /etc/brisk/Briskfile \
  --http 0.0.0.0:8080 \
  --token-file /etc/brisk-auth/token \
  --cluster-token-file /etc/brisk-auth/cluster-token \
  --shuffle-mode auto \
  --scale-out-threshold 64MiB

# Quick non-loopback trial with an ephemeral 256-bit --dev-token (printed once to stderr)
brisk serve --http 0.0.0.0:8080 --dev-token

# Stateless direct-TCP workers (default --direct-bind 0.0.0.0:0 with outbound IP auto-detect;
# set --direct-bind 0.0.0.0:9001 or --advertise <HOST:PORT> for fixed firewall/NetworkPolicy ports)
brisk worker --join http://127.0.0.1:8080 --cluster-token-file /etc/brisk-auth/cluster-token --idle-exit-secs 120 --id worker-1
brisk worker --join http://127.0.0.1:8080 --direct-bind 0.0.0.0:9001 --cluster-token-file /etc/brisk-auth/cluster-token --idle-exit-secs 120 --id worker-2

# Query remotely via CLI (stateless per-request workspace JSON + Arrow IPC /results)
brisk --endpoint http://127.0.0.1:8080 --token-file /etc/brisk-auth/token -c "SHOW DATABASES" --format jsonl
```

Built-in pool provisioners (`--provisioner`) are `manual` (default) and `webhook`.

## Docker & Kubernetes

For a 1-coordinator + 2-worker local cluster with the embedded Web Console (`http://127.0.0.1:8080`, default dev token `brisk-dev-token`), run Docker Compose:

```sh
docker compose -f deploy/compose.yaml up --build
```

The Kubernetes manifests mount `ConfigMap/brisk-workspace` (`Briskfile`) at `/etc/brisk/Briskfile` passed via `--workspace /etc/brisk/Briskfile`, mount `Secret/brisk-auth` (`0400`) with isolated `token` and `cluster-token` keys, enforce Pod Security Standards (`restricted`: non-root UID `10001`, `readOnlyRootFilesystem: true`, `capabilities.drop: [ALL]`, `RuntimeDefault` seccomp), configure `RollingUpdate` + `preStop` drains (`terminationGracePeriodSeconds: 40`), let workers inherit container cgroup CPU/memory limits automatically, and isolate worker RPC port `9001` via `networkpolicy.yaml`:

```sh
docker build -t brisk:local .

# Quick local Docker run (default CMD fails closed without auth)
docker run --rm -p 8080:8080 brisk:local serve --http 0.0.0.0:8080 --dev-token

# Kubernetes deployment with separated client and cluster credentials
kubectl create secret generic brisk-auth \
  --from-file=token=/secure/path/to/client-token \
  --from-file=cluster-token=/secure/path/to/cluster-token
kubectl apply -f deploy/k8s/coordinator.yaml -f deploy/k8s/worker.yaml -f deploy/k8s/networkpolicy.yaml
kubectl port-forward svc/brisk-coordinator 8080:8080
```

Prometheus alerting rules (`deploy/observability/prometheus-alerts.yaml`), an importable Grafana dashboard (`deploy/observability/grafana-dashboard.json`), and Day-2 procedures live in [Operations Runbook](../../docs/cluster/operations-runbook.md).

- **Workspace ConfigMap**: Edit `ConfigMap/brisk-workspace` (`Briskfile`) to declare shared `secret` and `mount` blocks (for example, Iceberg REST catalogs using `env(...)` or `file(...)`) and send `SIGHUP` or roll the coordinator Deployment to apply changes.
- **Separated Auth Secrets**: `coordinator.yaml` projects both `token` and `cluster-token` from `Secret/brisk-auth` into `/etc/brisk-auth` (`--token-file /etc/brisk-auth/token` and `--cluster-token-file /etc/brisk-auth/cluster-token`). `worker.yaml` projects **only** `cluster-token` (`--cluster-token-file /etc/brisk-auth/cluster-token`) so worker pods never receive client credentials. To switch client auth from a single static token to scoped `[[auth.tokens]]`, `HS256` HMAC JWT, or `RS256`/`ES256` OIDC+JWKS, pass `--config /etc/brisk/server.toml` or set `BRISK_OIDC_*` / `BRISK_HMAC_*` environment variables on `coordinator.yaml` while keeping `--cluster-token-file` unchanged.
- **Resource budgets**: Each pod mounts a disk-backed 8 GiB ephemeral `/scratch` volume (prefer disk-backed `emptyDir` over `Memory`-medium `tmpfs` so operator spills do not consume container RAM). On a 4 GiB memory limit, Brisk shares a 2,048 MiB (50%) container envelope across 4 query slots by default (512 MiB per slot, or up to 2,048 MiB when `--memory-limit` is set explicitly) alongside cgroup-derived worker shuffle inbox sizing (15% of container memory, ~614 MiB).
- **Autoscaling with KEDA**: `coordinator.yaml` runs `--provisioner manual` and exposes `desired_workers` at `GET /api/v1/autoscaler/metrics` (requiring a `cluster:admin` Bearer token). The included `TriggerAuthentication` reads the client token from `Secret/brisk-auth` when you apply `deploy/k8s/keda-scaledobject.yaml`. You can also switch to `--provisioner webhook --provisioner-webhook <URL>` for a custom autoscaler.

## Authentication, TLS & Session Confinement

Brisk validates client credentials statelessly per request into a verified `Principal` (`subject`, `tenant`, `roles`, `scopes`, `quota`) using one configured mode: legacy `--token`/`--token-file`, scoped `[[auth.tokens]]` (literal `token` or 64-hex `sha256` digest, `scopes` validated against `query:read`/`query:write`/`cluster:admin`, role-derived when `scopes` is omitted and `roles` is non-empty), `HS256` HMAC JWT (`[auth].hmac_*` / `BRISK_HMAC_*`), `RS256`/`ES256` OIDC+JWKS (`[auth].oidc_*` / `BRISK_OIDC_*`, `tenant_claim` / `BRISK_TENANT_CLAIM`), or ephemeral `--dev-token`:

- **Plane separation**: Internal worker HTTP (`/api/v1/internal/worker/*`) and direct worker TCP RPCs accept only `--cluster-token-file` (falling back to a legacy single static `--token`/`--token-file` only when `--cluster-token-file` is unset); client OIDC/HMAC/scoped-static/`--dev-token` credentials are rejected on worker RPCs, and cluster tokens are rejected on external routes.
- **Compute-layer AuthZ & Quotas**: `JobRecord` binds `owner_subject` and `tenant_id`, `idempotency_key` namespaces by `(tenant_id, owner_subject, idempotency_key)`, `X-Brisk-Tenant` / `X-Brisk-Tenant-Weight` overrides require `cluster:admin` (`403` otherwise), `POST /api/v1/admin/workers/{id}/drain` lets `cluster:admin` clients and the Web Console drain workers without touching cluster secrets, and `PrincipalQuota` clamps per-job `max_memory_bytes`, `max_timeout_ms`, `max_scan_bytes`, and `max_concurrency` (`429 Too Many Requests`).
- **Health & Console**: `/healthz`, `/readyz`, and `GET /` (Web Console shell) stay unauthenticated; on `401`, the Web Console opens a tab-scoped `sessionStorage` Bearer token unlock modal that verifies the credential before saving.

Keep `svc/brisk-coordinator` private. Terminate HTTPS at an Ingress or gateway in front of port `8080`, and restrict network access to the proxy-to-coordinator path and worker-to-worker / coordinator-to-worker RPC port `9001`.

For local warehouses or `.brisk` databases, mount a persistent volume at an explicit path (such as `/warehouse` or `/warehouse/app.brisk`) on the coordinator and any workers that scan it, and declare it via positional `<WAREHOUSE>` or `-w /etc/brisk/Briskfile` (set `{ read_only = true }` on the mount and a read-only volume mount for read-only workloads). `brisk serve` validates per-job `workspace` JSON under `WorkspacePosture::RemoteUntrusted`, confines runtime HTTP sessions to startup local roots (`--allow-local-paths` opens local paths only while preserving remote session SSRF and credential confinement), rejects `env(...)`/`file(...)`/`aws_chain(...)` (`400` `InvalidSql`), rejects `token_file`/`credential_path`, local mount paths, operator-secret binding, and loopback/private/CGNAT/ULA/link-local/metadata URLs (`403` `AccessDenied`), and rejects cross-request `TEMP TABLE` DDL (`400` `InvalidSql`); avoid `--allow-local-paths` in production.
