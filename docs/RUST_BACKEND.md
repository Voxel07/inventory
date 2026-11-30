# Rust backend

`backend/rust` is a second implementation of the inventory API. It serves the same React UI, uses the same baseline schema (`backend/src/main/resources/db/migration/V1.0.0__init.sql`) and implements the Quarkus REST, SSE and MCP contracts. [Architecture and layering rules](RUST_ARCHITECTURE.md) · [Performance against Quarkus native](../comparison/PERFORMANCE.md) · [Contract comparison harness](../comparison/README.md)

## Development

Use a disposable PostgreSQL 18 database. Development mode seeds demo stock, accepts the development header sign-in and requires a loopback bind address.

```sh
cd backend/rust
export DATABASE_URL=postgres://inventory:…@127.0.0.1:5432/inventory_rust RUST_DEV_AUTH=true
cargo run --locked -- init-db
cargo run --locked
```

Start the React app against it. The browser calls `/api` on the Vite origin, and Vite forwards to the selected backend.

```sh
INVENTORY_API_TARGET=http://127.0.0.1:8090 bun run dev   # Rust
bun run dev                                               # Quarkus on :8080 (default)
```

Integration tests create one database per test: `DATABASE_URL=postgres://…/postgres cargo test --locked`. CI runs format, clippy and these tests (`.github/workflows/rust.yml`).

## Configuration

| Variable | Default | Purpose |
| --- | --- | --- |
| `DATABASE_URL` | required | PostgreSQL connection URL |
| `DATABASE_MAX_CONNECTIONS` | `5` | Pool size |
| `DATABASE_ACQUIRE_TIMEOUT_MS` | `30000` | Pool acquire timeout |
| `RUST_BIND_ADDRESS`, `RUST_PORT` | `127.0.0.1`, `8090` | Listener. The image sets `0.0.0.0:8080`. |
| `RUST_LOG` | `info` | Log filter |
| `RUST_DEV_AUTH` | unset | `true` enables header sign-in and the demo seed. Local development only. |
| `OIDC_AUTH_SERVER_URL`, `OIDC_CLIENT_ID` | — | Authentik issuer (HTTPS, exactly as its discovery document reports it) and the audience. Required without `RUST_DEV_AUTH`. |
| `OIDC_CLIENT_SECRET`, `OIDC_REQUIRE_INTROSPECTION` | empty, `false` | Token introspection, as in Quarkus: opaque tokens are always introspected, and with `true` JWTs are too. The secret authenticates the client at the introspection endpoint. |
| `OIDC_TOKEN_CACHE_SIZE`, `OIDC_TOKEN_CACHE_TTL` | `1000`, `60S` | Cache of introspection results |
| `IMPERSONATION_ENABLED` | `false` | `true` lets administrators act as another active account with `X-Impersonate-User`. With `RUST_DEV_AUTH`, active administrators can also preview a role and factions (`X-Preview-Role`, `X-Preview-Factions`) without changing their account, as in Quarkus. |
| `INVENTORY_ACCESS_GROUP`, `INVENTORY_BOOTSTRAP_ADMINS` | `inventory`, empty | Same meaning as in Quarkus |
| `API_RATE_LIMIT_REQUESTS`, `API_RATE_LIMIT_WINDOW_SECONDS` | `300`, `60` | Requests per caller per window; values below 1 count as 1. See [Rate limiting](#rate-limiting). |
| `API_RATE_LIMIT_BACKEND` | `memory` | `redis` shares the budget across API processes through `REDIS_URL` |
| `PROXY_ADDRESS_FORWARDING`, `PROXY_ALLOW_FORWARDED`, `PROXY_ALLOW_X_FORWARDED`, `TRUSTED_PROXIES` | `false`, `true`, `false`, empty | Client address behind a reverse proxy, with the Quarkus `quarkus.http.proxy.*` meaning. `TRUSTED_PROXIES` takes addresses, CIDR ranges or host names (resolved at startup). Empty trusts every peer. |
| `API_MAX_BODY_SIZE` | `11M` | Largest request body. Media uploads use `MEDIA_MAX_UPLOAD_BYTES`. |
| `CORS_ORIGINS` | `http://localhost:5173,http://localhost:3333` | Frontend origins allowed to call the API. Same policy as Quarkus. |
| `INVENTORY_PROCESS_ROLE`, `INVENTORY_WORKER_JOBS` | `all`, `all` | `all`, `api` or `worker`. Jobs, as in Quarkus: `outbox`, `notifications`, `reminders`, `digests`, `reports`, `media`, `retention`, `sessions`, `stock-history`, `imports`. An unknown job stops startup. |
| `EVENT_BACKEND`, `REDIS_URL` | in-process, `redis://localhost:6379` | `redis` fans SSE events out across nodes |
| `EVENT_OUTBOX_DISPATCH_EVERY`, `EVENT_OUTBOX_RETENTION` | `5s`, `P30D` | Outbox poll interval (committed events also dispatch at once) and retention of published events |
| `MEDIA_MODE`, `MEDIA_LOCAL_DIRECTORY`, `S3_*`, `MEDIA_MAX_UPLOAD_BYTES`, `MEDIA_MAX_STAGED_PER_USER`, `MEDIA_STAGED_MAX_AGE` | `local`, …, `PT24H` | Media storage, same variables as Quarkus |
| `REPORT_MAX_OUTPUT_ROWS` | `25000` | Largest generated report. Rust aggregates report sources in SQL, so `REPORT_MAX_SOURCE_ROWS` does not apply. |
| `INVENTORY_RETENTION_NOTIFICATIONS_DAYS`, `…_REMINDERS_DAYS`, `…_UNLINKED_ATTENDEES_DAYS` | `180`, `180`, `730` | Personal-data expiry of the `retention` job; `0` disables a rule |
| `INVENTORY_TIMEZONE`, `INVENTORY_PUBLIC_URL`, `INVENTORY_NOTIFICATION_*` | as Quarkus | Time zone, links in notifications, ntfy and webhook delivery, and the admin topic feed (`…_NTFY_ITEMS_TOPIC`/`_ACTIONS`, `…_ASSEMBLIES_TOPIC`/`_ACTIONS`, `…_USERS_TOPIC`, `…_NTFY_TOPICS_INTERVAL`) |

Durations use the Quarkus format (`30`, `500ms`, `60s`, `5m`, `PT24H`, `P30D`). A malformed setting stops startup. Health probes are `/q/health/live` and `/q/health/ready`. OpenTelemetry export, the OpenAPI document and Swagger UI are Quarkus-only.

## Rust objects in the shared schema

Both backends use one baseline schema (`V1.0.0__init.sql`), so the database comparison and the side-by-side deployment work against identical tables. Everything the Rust API needs from the database is defined in that file, so every database, including the Quarkus ones, contains these objects. The Quarkus code never references them.

| Object | Purpose |
| --- | --- |
| `rust_dataset` (table, one row) | The readiness probe (`/q/health/ready`) reads its ID. Every database gets the row. |
| `rust_command_results` (table) | Idempotency record: the stored result of each command, so a repeated command returns the same answer. Quarkus keeps this in its own entities. Only Rust writes rows. |
| `rust_policy_visible`, `rust_actor`, `rust_actor_visible`, `rust_inventory_access`, `rust_inventory_access_policy`, `rust_location_path_visible` | Visibility rules evaluated in SQL. Quarkus checks the same rules in Java. |
| `rust_role` | Returns the previewed role while a development role preview runs (connection setting `inventory.preview`), otherwise the stored role. SQL that checks the calling account's role uses it. |
| `rust_item_stock`, `rust_fefo_positions`, `rust_history_stock` | Stock, lot allocation and availability-history values. Quarkus computes them in Java. |
| `rust_capture_stock_history` and trigger `rust_stock_snapshot` | Availability-history snapshots at commit. The trigger also fires on Quarkus databases but returns immediately unless the connection sets `inventory.backend = rust`, which only the Rust pool does. |
| `notify_outbox_committed` and trigger `outbox_committed` | Wakes the Rust outbox dispatcher when events commit (`pg_notify('inventory_outbox')`). Quarkus pays one notification per outbox insert statement but does not listen. |

`inventory.backend` and `inventory.preview` are per-connection settings, not stored data. The `local-pilot` and `local-count` accounts and the demo stock come from `backend/rust/dev-seed.sql`, which only `init-db` applies, and only with `RUST_DEV_AUTH=true`. The Rust tables are registered under the `operations` module in `backend/architecture/modules.json`.

`init-db` embeds the baseline at compile time. After changing `V1.0.0__init.sql`, rebuild the binary before recreating a Rust database.

## Rate limiting

The budget is a sliding window per caller, 300 requests per 60 seconds by default, with the same rules as Quarkus. `comparison/ratelimit.py` checks that both behave the same.

- Every matched `/api/*` request costs one, including the opening of the SSE stream. MCP `tools/call`, `resources/read` and `prompts/get` draw from the same budget. MCP discovery, `initialize`, `ping` and notifications are free, and so are health probes and CORS preflights.
- The caller is the verified OIDC subject, the development identity (`X-Actor-Id`), or, on the anonymous `/api/auth/dev-login` and `/api/auth/logout`, the client address. That address is the socket peer unless `PROXY_ADDRESS_FORWARDING` lets a trusted proxy name the client. Impersonation still charges the signed-in administrator.
- The limit applies before authorization and before any handler work. A refused request gets `429` with `Retry-After` and `{"error":"API rate limit exceeded","retryAfterSeconds":N}`, where N is rounded up and at least 1. Refused MCP calls return the tool error or JSON-RPC error `429: API rate limit exceeded; retry after N seconds`. Refused requests do not extend the window.
- With `API_RATE_LIMIT_BACKEND=memory` the counters belong to the process: they reset on restart, and each replica enforces its own quota. `redis` keeps them in Redis (`ratelimit:<caller>` keys, the Quarkus script), so replicas share one quota. While Redis is unreachable each process falls back to its own window and logs once when it fails and once when it recovers.

## Side-by-side deployment

`docker-compose.rust.yml` adds the Rust API to the normal `docker-compose.yml` stack, so you can compare both on the real system:

| Service | Port (default) | Notes |
| --- | --- | --- |
| `inventory-api-rust-init` | — | One-shot. Creates `inventory_rust` on the shared PostgreSQL and applies the baseline once. |
| `inventory-api-rust` | `127.0.0.1:8081` | Own database, media volume and ntfy admin topics. 256 MiB memory limit. |
| `inventory-app-rust` | `127.0.0.1:3334` | The same frontend build, pointed at the Rust API |

1. Tag a release. `build-and-publish.yml` publishes `ghcr.io/voxel07/inventory-backend-rust` next to the Quarkus and frontend images. If the package is private, run `docker login ghcr.io` on the server.
2. Give the Rust frontend its own public origin (for example `inventory-rust.example.com`) and its API another (for example `api-rust.example.com`). Route them in your reverse proxy to ports 3334 and 8081. Separate origins keep the browser's session storage, IndexedDB and service worker apart from the Quarkus deployment.
3. In Authentik, add the Rust frontend origin with a trailing slash as a second redirect URI of the existing provider. Both APIs accept the same access tokens.
4. Add these values to `.env`. `OIDC_AUTH_SERVER_URL`, `DB_PASSWORD` and the ntfy settings are shared with Quarkus. `DB_PASSWORD` must be URL-safe (`openssl rand -hex 32`) because it is embedded in `DATABASE_URL`.

   ```sh
   RUST_API_IMAGE=ghcr.io/voxel07/inventory-backend-rust:<version>
   RUST_VITE_API_URL=https://api-rust.example.com
   RUST_VITE_OIDC_REDIRECT_URI=https://inventory-rust.example.com/
   RUST_CORS_ORIGINS=https://inventory-rust.example.com
   RUST_PUBLIC_URL=https://inventory-rust.example.com
   # Optional: the Rust API's own rate limit (defaults 300 requests per 60 seconds)
   RUST_API_RATE_LIMIT_REQUESTS=300
   RUST_API_RATE_LIMIT_WINDOW_SECONDS=60
   ```

5. Start it:

   ```sh
   docker compose -f docker-compose.yml -f docker-compose.rust.yml pull inventory-api-rust
   docker compose -f docker-compose.yml -f docker-compose.rust.yml up -d
   ```

   Use `up -d --build` instead to build the Rust image on the server.

The two deployments do not share data. Each has its own accounts, stock, media and rate limit: a caller gets the full quota on each API. The first sign-in on the Rust side creates the account, and `INVENTORY_BOOTSTRAP_ADMINS` makes administrators as it does in Quarkus. `scripts/backup-inventory.sh` backs up only the Quarkus database and media. Remove the side-by-side deployment with `docker compose -f docker-compose.yml -f docker-compose.rust.yml rm -sf inventory-api-rust inventory-app-rust`, then drop the database.
