# Quarkus ↔ Rust parity findings (2026-11-29)

Sorted by priority. Status: ✅ fixed · 🔧 in progress · ⏳ open · ➖ out of scope

## P1: Rate limiting

| # | Finding | Side | Status |
|---|---|---|---|
| 1 | In header-auth mode, MCP calls were charged to `actor:<account-uuid>` and REST to `actor:<X-Actor-Id>`. MCP and REST had separate budgets. `ApiBudget` now derives the key for both. | Quarkus | ✅ |
| 2 | A refused MCP `resources/read` / `prompts/get` returned `-32603 Internal error`. It now returns `-32603 429: API rate limit exceeded; retry after N seconds`, like Rust. | Quarkus | ✅ |
| 3 | No distributed limiter. Added `API_RATE_LIMIT_BACKEND=redis` with the same Lua sliding window and `ratelimit:<caller>` keys, plus in-memory fallback and recovery logging. | Rust | ✅ |
| 4 | `PROXY_ADDRESS_FORWARDING`, `PROXY_ALLOW_FORWARDED`, `PROXY_ALLOW_X_FORWARDED` and `TRUSTED_PROXIES` (IP, CIDR or host) were ignored for the anonymous caller key | Rust | ✅ |
| 5 | A limit/window ≤ 0 aborted startup. It is now clamped to 1, as in Quarkus. | Rust | ✅ |
| 6 | No rate-limit parity test existed. Added `comparison/ratelimit.py` (12 scenarios), passing in memory, Redis, Redis-down and forwarding modes. | harness | ✅ |

## P1: Contract differences found by the harness

| # | Finding | Side | Status |
|---|---|---|---|
| 7 | Offline `transfer.receive` / `member.return` validated the input before injecting the action's command ID, so a queued receipt without its own key was rejected | Quarkus | ✅ |
| 8 | Offline `order.transition` to an unknown status gave `Resource not found`, and undecodable input gave `Validation failed` (Quarkus: `Invalid order status: X`, `Invalid action input fields`) | Rust | ✅ |
| 9 | The sync audit stored the domain command kind (`transfer.received`, `order.created`, `order.prepared`) instead of the queued action type, which also broke replay checks | Rust | ✅ |
| 10 | Active reservations had no `active_asset_key = 'ACTIVE'` (cleared on release) | Rust | ✅ |
| 11 | Sync order cases compared per-backend `order_history` sequence IDs; `csv.upload_again` raced the import worker | harness | ✅ |

## P1: Domain events (integration feed, SSE, admin ntfy feed)

| # | Finding | Status |
|---|---|---|
| 12 | Group, policy and ownership changes were `user.changed`. They are now `access.changed` / `access.owner_transferred` with the Quarkus payloads. `user.changed` and `user.created` now carry Quarkus payloads, and sign-ins no longer emit `user.changed`. | ✅ |
| 13 | Order events were `order.transition`/`order.created {id,status}`. They are now `order.<status>` (including the implicit `order.preparing`, consumables-only `order.picked_up` + `order.returned`, and return reviews) with `{kind,orderCode,orderId,status}`. | ✅ |
| 14 | Stock events were `stock.changed {itemId,transactionId}`, the Rust-only `asset.checked_in/out`, and `stock.reversed {itemId,transactionId}`. They now carry the Quarkus payloads. | ✅ |
| 15 | Transfers, lots, repairs (`status`, `unresolvedQuantity`), goods receipts, item requests, event logistics (`event` aggregate, `section`), `asset.created` (item aggregate) and vendors (no extra `catalog.changed`) are aligned | ✅ |
| 16a | Storage-location events used resource `storage_locations`, which the SSE allow-list drops, so browsers got an unscoped `catalog.changed`. Structure saves now announce the root once. | ✅ |
| 16b | `runtime.recorded` was emitted only for manual entries, with numeric hours. It is now emitted for every source (return check, maintenance, correction) with Quarkus's two-decimal string. Repair cases now emit `damage.resolved`. | ✅ |

## P2: Features missing in Rust

| # | Finding | Status |
|---|---|---|
| 0 | Order return reconciliation covers good, damaged, missing and written-off units, operating hours, notes, and serialized asset outcomes. Custody write-offs leave shelf stock intact, and lot-tracked returns settle the original issues. [Findings and verification](ORDER_RETURN_FINDINGS.md) | ✅ |
| 0b | The item form's `currentOperatingHours` was ignored on update and written without a runtime entry on create. It is now booked as a `correction` entry. | ✅ |
| 16 | Admin ntfy topic feed (items / assemblies / users, `*_ACTIONS`, `*_TOPICS_INTERVAL`). Both backends post identical lines. | ✅ |
| 17 | Daily action digest notifications (`digests` job) | ✅ |
| 18 | Personal-data retention job (`retention`) | ✅ |
| 19 | Stock history snapshots for clock-driven changes (`stock-history` job) | ✅ |
| 20 | Admin impersonation (`IMPERSONATION_ENABLED`, `X-Impersonate-User`), including `impersonator_id` on events, CSV imports, SSE and MCP | ✅ |
| 21 | Development role preview (`X-Preview-Role`, `X-Preview-Factions`) with the Quarkus checks and messages. Preview requests run on a dedicated pool whose connections set `inventory.preview`, so the SQL helpers (`rust_role`) and the projected `Ctx` both apply the role. `/api/auth/me` shows the projection, and CSV imports submitted during a preview run with it. | ✅ |
| 21a | `/api/csv-imports` was limited to warehouse crew. Quarkus lets everyone who creates inventory import (tenants, members, faction leaders), and the worker authorizes each row. | ✅ |
| 21b | Members could not create private items in organization sections ("You cannot edit stock or resources in this location"). As in Quarkus, private commands now need only organization visibility for organization locations; new locations still need edit rights on their parent. | ✅ |
| 21c | Availability history snapshots ignored the availability policy: commitment-gated and external organization stock recorded its raw availability (Quarkus: 0) | ✅ |
| 21d | Opening lots of new lot-tracked items emitted `inventory_lot.created`; Quarkus records them silently | ✅ |
| 21e | The order-return work had removed `listChanged` from Rust's MCP capabilities, but Quarkus advertises `listChanged: true`. Restored. | ✅ |
| 22 | Worker job names now match Quarkus (`imports`, `digests`, `retention`, `stock-history`) and are validated at startup | ✅ |
| 23 | Settings now read: `EVENT_OUTBOX_DISPATCH_EVERY`, `EVENT_OUTBOX_RETENTION`, `REPORT_MAX_OUTPUT_ROWS`, `MEDIA_STAGED_MAX_AGE` (was `…_HOURS`), `API_MAX_BODY_SIZE` (axum defaulted to 2 MB) | ✅ |
| 24 | The outbox dispatched only on a 2 s poll. It now wakes on commit (`pg_notify` trigger in the baseline), like the Quarkus wake-up. | ✅ |
| 25 | OIDC token introspection (`OIDC_REQUIRE_INTROSPECTION`, opaque tokens, `OIDC_CLIENT_SECRET`, `OIDC_TOKEN_CACHE_SIZE/TTL`) | ✅ (not exercised) |
| 26 | `REPORT_MAX_SOURCE_ROWS`: Rust aggregates in SQL and never materializes sources | ➖ |
| 27 | OpenAPI document / Swagger UI (development tooling, disabled in Quarkus production) | ➖ |
| 28 | OpenTelemetry traces, metrics and logs export | ➖ (excluded) |

## Test runs

| Run | Result |
|---|---|
| `run.py run --db-diff` baseline | 552 MATCH, 15 DIFF, 6 RUST_ONLY, 2 SKIPPED |
| `run.py run --db-diff` after fixes (`out/parity-final`) | 573 MATCH, 3 DIFF (`ntfyServer`, which differs only because each backend got its own test sink), 1 RUST_MISSING (#21) |
| `run.py run --db-diff` after order return reconciliation | 648 MATCH, 6 RUST_ONLY, 2 SKIPPED, 1 RUST_MISSING (#21). All 84 return cases matched. |
| `run.py run --db-diff` with role preview (`out/parity-complete`, 2026-11-30) | 663 MATCH, 6 RUST_ONLY, 2 SKIPPED, no differences. `returns.faction_handover_assets` now compares lines unordered: Quarkus's pickup walks an unordered set. |
| Domain event shapes (type, aggregate, payload keys) in the run window | 68 differing shapes before, 0 differing payloads after. The remaining count differences come from Rust-only routes and one Quarkus dev-seed item. |
| Latest availability snapshot per run item | identical, except the item created by a Rust-only route |
| `ratelimit.py --limit 5 --window 4` | 12/12 (memory, Redis, Redis down, forwarding on/off) |
| Admin ntfy feed (sink per backend) | identical message lines |
