# Rust backend architecture

The Rust API (`backend/rust`, a standalone crate) mirrors the Quarkus module boundaries: `operations`, `integration`, `notification`, `platform`, `reporting` and `blobs`. Other modules are reached only through their `api` facade. [Module boundaries](MODULAR_BOUNDARIES.md)

`operations` holds the domains. Each domain separates its HTTP adapter from its services.

```
operations/
  mod.rs            router composition, background workers, health probes
  contracts/        typed request and response shapes shared by the domains
  kernel/           shared by every domain
    context.rs      Ctx (caller + offline-replay evidence) and Actor
    error.rs        Failure, the domain error
    commands.rs     command idempotency and the sync audit
    paging.rs       Page, Paged<T>, CatalogQuery
    input.rs        request value validation, decode
    output.rs       Download, redact
    http.rs         adapter kernel: Ctx extraction, Body, responses, the error contract
  auth/             sign-in, token validation, session middleware
  stock/            ledger, levels, movements, lots, transfers, counts, damage, repairs, custody
  catalog/ storage/ orders/ events/ purchasing/ maintenance/ access/ accounts/ data_exchange/
  lending/ media/ members/ notifications/ reports/ offline_sync/
    http/ or http.rs   routes and handlers for the domain
    <resource>.rs      services (single-service domains: service.rs, re-exported from mod.rs)
  mcp.rs, feeds.rs  protocol adapters (MCP JSON-RPC, SSE and integration feeds)
```

## Layers

| Layer | Does | Does not |
| --- | --- | --- |
| HTTP adapter (`<domain>/http`) | Declares routes. Extracts the path, query and body, and parses HTTP-only input such as multipart or repeated query keys. Calls one service and renders its result. | Run SQL or apply business rules. |
| Service (`<domain>/<resource>.rs`) | Takes `&Ctx`, `&PgPool` and typed inputs. Checks permissions, runs the transaction and returns data: a domain type, `Paged<T>`, `Download`, `()`, or `serde_json::Value` for SQL-built projections. | Use axum or `kernel::http`. |
| Stock ledger (`stock/ledger.rs`) | Writes all `stock_transactions` and `inventory_positions` rows through `record`, `reverse` and the position operations. | Decide what moves; workflows do that. |

`Ctx` is an explicit parameter. Authentication puts it on the request, and handlers receive it as an extractor. Workers build it for the account a job runs as, and offline replay derives it with `Ctx::replaying`, which adds the sync evidence that the command log records. There is no task-local state.

MCP tools (`mcp.rs`), offline replay (`offline_sync`) and CSV import (`data_exchange/csv_api.rs`) call services directly. They decode their JSON input with `kernel::decode`, redact results with `kernel::output::redact`, and report failures with the REST status and message. Nothing dispatches requests in-process.

## Enforced rules

`python3 scripts/check-architecture.py` checks these rules besides the module and table ownership rules.

- Only `stock/ledger.rs` writes `stock_transactions` or `inventory_positions`.
- HTTP adapters run no SQL. They may name `PgPool` as state.
- Services do not reference axum or `kernel::http`. `auth`, `kernel`, `mcp.rs`, `feeds.rs` and `operations/mod.rs` are adapters and are exempt.
- No `tokio::task_local!` and no in-process `oneshot` dispatch.
- SQL-built JSON (`jsonb_build_object`) may not grow. `backend/architecture/rust-json-projections.json` holds the remaining budget per file. Lower it whenever you replace a projection.

## Patterns

- **Typed read models.** Select into `#[derive(sqlx::FromRow, Serialize)]` rows. Load child rows with a second query (`= ANY($1)`), and apply view rules such as blind-count masking in Rust. `stock/counts.rs` is the reference.
- **Listings.** Accept `Page`, query with `page.bounds()` (one look-ahead row) and return `page.paged(rows)`. The adapter returns the `Paged<T>`, which renders `x-has-more` and the private-inventory header.
- **Created resources.** The service returns the view. The adapter answers with `http::created(view, location)`.
- **Errors.** Return `Failure`. `kernel/http.rs` maps it to the problem response. Workers log failures with `tracing`.

- **Role preview.** Development role previews (`auth/preview.rs`) run on a small pool of their own whose connections set `inventory.preview = <account>|<role>`. The SQL helpers read the actor's role through `rust_role`, so new SQL that checks the calling account's role must use `rust_role(id, role)` instead of `role`. Factions and other permissions come from the projected `Ctx`.

SQL stays as runtime-composed strings, because visibility scopes are shared fragments. The compile-time checked `query!` macros cannot cover them, so they are not used.

## Configuration

The environment variables are listed in [Rust backend](RUST_BACKEND.md#configuration). `init-db` creates the database when it is missing and applies the shared baseline (and, in development mode, `dev-seed.sql`) to an empty schema. On an initialized database it does nothing.

## Open items

| Priority | Item |
| --- | --- |
| Low | 126 SQL-built JSON projections remain in 32 files. Convert them domain by domain with the typed read model pattern and lower the budget. |
| Low | 17 transaction helpers take more than seven arguments (clippy `too_many_arguments`). Group their parameters when you touch them. |
| Low | `/api/serialized-items`, `/api/items/{id}/detail`, `/api/items/{id}/adjustments` and `GET /api/transfers/{id}` have no Quarkus counterpart. The React UI does not call them. Only the Rust integration tests use them. |
