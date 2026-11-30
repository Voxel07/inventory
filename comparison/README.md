# Quarkus vs. Rust API comparison

This harness sends the same workflows to the Quarkus backend and to the Rust rewrite, then compares the results. It covers every Quarkus REST route, the SSE stream and the MCP endpoint, plus the few Rust-only routes. The coverage command lists unmapped routes.

It uses only the Python 3.11+ standard library. `psql` is needed only for the optional database diff.

## HTTP performance comparison

Use two fresh disposable databases on the same PostgreSQL instance. Apply the baseline schema and these fixtures in order to each database.

1. `backend/rust/dev-seed.sql`
2. `tests/fixtures/rust-benchmark.sql`
3. `comparison/benchmark-fixture.sql`

Start both backends on loopback with development header authentication and `INVENTORY_PROCESS_ROLE=api`. Use five database connections per backend and set `API_RATE_LIMIT_REQUESTS` to `1000000` on both, so the benchmark measures the workload instead of the configured rate limit (300 requests per caller per 60 seconds by default on each). With the baseline already applied, start Quarkus with `QUARKUS_FLYWAY_MIGRATE_AT_START=false`.

```sh
mkdir -p comparison/out/performance
python3 comparison/benchmark.py --java http://127.0.0.1:18084 --rust http://127.0.0.1:18094 \
  --seconds 2.5 --output comparison/out/performance/results.jsonl
```

The benchmark checks equivalent results before timing six workloads at 1, 10 and 32 clients. The two stock workloads write to the disposable databases. One distributes additions across different items and the other targets a single item. Use fresh data for each run. Benchmark production builds (the Quarkus native image and the Rust release image), not dev mode or debug builds. [Final benchmark](PERFORMANCE.md)

## Rate-limit comparison

`ratelimit.py` sends the same request sequences to both backends and compares status codes, `Retry-After`, the 429 body and the MCP error. Its 12 scenarios cover exhaustion, separate callers, window expiry, the sliding window, free health checks and CORS preflights, unmatched routes, charged failures, the SSE stream, the MCP budget shared with REST, and anonymous and proxied callers. Start both backends with the same small limit, then pass it to the probe:

```sh
# both backends: API_RATE_LIMIT_REQUESTS=5 API_RATE_LIMIT_WINDOW_SECONDS=4
python3 comparison/ratelimit.py --limit 5 --window 4 --out comparison/out/ratelimit
```

Repeat it with `API_RATE_LIMIT_BACKEND=redis` (give each backend its own database, for example `REDIS_URL=redis://127.0.0.1:6379/1` and `/2`), with Redis stopped (in-memory fallback), and with `PROXY_ADDRESS_FORWARDING=true PROXY_ALLOW_X_FORWARDED=true`.

[Parity findings and their status](PARITY.md)

## How it works

- Each backend uses its **own disposable database** and its **own variables**. IDs captured from one backend are never sent to the other.
- Cases run in workflow order: storage → catalog → stock → transfers/counts → events → orders → returns → lifecycle → purchasing → access → platform → cleanup. Later cases use IDs captured by earlier ones.
- Every name and SKU contains a run tag (`cmp1a2b3c4d`). List endpoints are filtered by that tag, so seed data does not matter.
- Command UUIDs come from the run ID and the step name. Both backends receive the same keys, so replay cases test idempotency.
- Comparison uses mapped fields such as `stock.onHand` ↔ `onHand`, because the two contracts differ. Before comparing:
  - captured IDs are replaced by their variable names
  - other UUIDs and timestamps are masked
  - lists collected with `[*]` compare as multisets
- With `--db-diff`, the rows each backend wrote during the run are compared table by table. This works because both use the same baseline schema.

## Layout

| Path | Contents |
|---|---|
| `run.py` | CLI: `run`, `list`, `coverage` |
| `ratelimit.py` | Rate-limit parity probe (needs both backends on the same small limit) |
| `PARITY.md` | Parity findings, sorted by priority, with their status |
| `benchmark.py`, `benchmark-fixture.sql` | HTTP benchmark: preflight check and timed workloads |
| `benchmark_containers.py` | The same workloads against two containers, with cgroup CPU and memory sampling and a mixed soak |
| `PERFORMANCE.md`, `results/` | Final benchmark of the production images and its raw results |
| `harness/` | HTTP client, JSON paths, normalization, outcome rules, route discovery, database diff, report |
| `cases/` | One module per domain. `cases/__init__.py` sets the execution order |
| `config.example.json` | Backend URLs, database DSNs and actors |
| `out/<timestamp>/` | `summary.md`, `results.jsonl` (full exchanges), `coverage.md`, `variables.json`, `db-diff.json` |

## Before running

The repository's `AGENTS.md` forbids running the apps and their tests without explicit approval. Only run this after that approval.

1. Create two fresh PostgreSQL 18 databases. Recreate both after a baseline change.
2. Start Quarkus in the development profile against its database; header authentication is on by default there:
   `QUARKUS_DATASOURCE_JDBC_URL=jdbc:postgresql://127.0.0.1:55441/inventory_cmp_java QUARKUS_DATASOURCE_USERNAME=… QUARKUS_DATASOURCE_PASSWORD=… QUARKUS_DATASOURCE_DEVSERVICES_ENABLED=false mvn quarkus:dev -Dquarkus.http.port=18080 -Dquarkus.console.enabled=false` (from `backend/`)
3. Build Rust in `backend/rust`, then initialize and start it with development authentication:
   `cargo build --locked`, then `DATABASE_URL=postgres://…/inventory_rust RUST_DEV_AUTH=true target/debug/inventory-backend init-db`, then the same with `RUST_PORT=18090 API_RATE_LIMIT_REQUESTS=1000000` and without `init-db`. The harness sends more than 300 requests a minute per actor.
   Start both backends with `IMPERSONATION_ENABLED=true` (and Quarkus with `API_RATE_LIMIT_REQUESTS=1000000` too) so the `impersonation.*` cases can run.
4. `cp config.example.json config.json` and fill in the URLs and DSNs. `config.json` and `out/` are git-ignored. If `psql` only exists inside a container, point `psql` in the config at a small wrapper that runs `docker exec -i <container> psql -d <database>`; the wrapper receives the DSN as its first argument.

## Commands

```sh
python3 comparison/run.py coverage                 # source-only route check, no network
python3 comparison/run.py list --only 'orders.*'   # show cases in order
python3 comparison/run.py run --db-diff -v         # full comparison
python3 comparison/run.py run --backend java       # validate the Quarkus cases alone first
python3 comparison/run.py run --skip-tag auth --skip-tag mcp
```

Recommended first run: `--backend java --stop-on-error -v`. Fix any `JAVA_UNEXPECTED` cases, then compare both backends.

## Outcomes

| Outcome | Meaning |
|---|---|
| `MATCH` | Same status class, and the compared fields are equal |
| `DIFF` | Same status class, but the compared fields differ (see `differences` in `results.jsonl`) |
| `STATUS_DIFF` | Different status class (for example 200 vs 409) |
| `RUST_MISSING` | No Rust equivalent is defined; the note says what is missing |
| `RUST_UNROUTED` | Rust returned an empty 404/405 for a route it does not have |
| `RUST_ONLY` | Rust route without a Quarkus counterpart; recorded for completeness |
| `JAVA_UNEXPECTED` / `RUST_UNEXPECTED` | The backend did not return the expected status. Fix the case or its precondition first |
| `SKIPPED` | A variable from an earlier case or a configured actor was missing |
| `ERROR` | Transport failure, or an exception inside a case |

`summary.md` also lists top-level response keys that only one backend returns. Use it as a checklist for aligning the contracts.

## Actors and authorization

Both backends accept the development headers `X-Actor-Id`, `X-Actor-Name`, `X-Actor-Role` and `X-Actor-Factions` (Rust with `RUST_DEV_AUTH=true` and no identity provider). Each actor (`admin`, `admin2`, `warehouse`, `read_only`, `tenant`, `victim`) becomes its own account; headers set roles and factions for new identities only. `actor_fallback` maps unconfigured actors to one configured actor, and the report marks those cases with "actor fallback used".

## Contract cases

Where Rust implements the Quarkus contract, a case uses `contract(...)`. The identical request goes to both backends, the status must match exactly, and the full normalized response is diffed path by path. Error bodies compare by shape, with message text masked.

## Adding or changing cases

```python
case("domain.step", "What it checks",
     J("POST", "/api/java/path/{var}", lambda c: {...}, capture={"new_var": "id"}, expect=201),
     R("POST", "/api/rust/path/{var}", lambda c: {...}, capture={"new_var": "id"}),
     fields={"label": ("java.json.path", "rust.json.path")})
```

- `{var}` in paths and query strings resolves from captured variables or `params`. `{tag}`, `{TAG}` and `{run}` are built in. `{=literal}` inserts a fixed segment such as a status while keeping the route template generic for coverage.
- Bodies and queries can be callables that receive the backend's context: `c["var"]`, `c.key(name)`, `c.day(offset)` (midnight-UTC epoch ms), `c.at(days, hours)`, `c.name(label)`, `c.sku(label)`.
- Path syntax: `a.b[0]`, `a[*].b`, `a[?id={var}].b` (first match), `a[?name~={tag}].b` (all matches), `a[?name^={tag}].b` (first containing match), `len(a)`, `keys(a)`, `header:X-Has-More`, `http:status`.
- For a job status GET, `wait_for` polls until the response reaches the requested state or the request timeout elapses. Requests also honor the server’s `Retry-After` header.
- `unordered=("key", "$")` sorts lists under `key` (and a top-level list for `$`) before the diff. MCP tool results are decoded from their text content before comparison.
- `missing="reason"` marks a Quarkus endpoint with no Rust counterpart. `rust_only(...)` records a Rust-only route.
- `python3 comparison/run.py coverage` fails when a Quarkus route has no case, or when a case points at a route that no longer exists. Run it after changing either backend.
