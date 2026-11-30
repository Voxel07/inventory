"""Ordered suite list. Later cases use IDs captured by earlier ones, so order matters."""

from . import (access, assemblies, assets, catalog, counts, data_exchange, event_logistics, events, impersonation,
               lending, lifecycle, mcp, member, notifications, orders, platform, purchasing, reports, returns, session,
               stock, storage, transfers)

_MEDIA = [c for c in platform.CASES if c.id.startswith("media.")]
_PLATFORM = [c for c in platform.CASES if not c.id.startswith("media.")]

ALL = [
    *session.CASES,
    *access.SETUP,
    *storage.CASES,
    *catalog.CASES,
    *assets.CASES,
    *stock.CASES,
    *transfers.CASES,
    *counts.CASES,
    *events.CASES,
    *assemblies.CASES,
    *event_logistics.CASES,
    *orders.CASES,
    *returns.CASES,
    *orders.CLOSING,
    *member.CASES,
    *lifecycle.CASES,
    *lending.CASES,
    *_MEDIA,
    *purchasing.CASES,
    *access.CASES,
    *notifications.CASES,
    *data_exchange.CASES,
    *reports.CASES,
    *_PLATFORM,
    *mcp.CASES,
    # After MCP (reuses its session) and the access suite (the victim account is deactivated).
    *impersonation.CASES,
    # Rust-only routes are recorded so the report lists everything Rust exposes.
    *assets.HEALTH,
    *storage.RUST_ONLY, *catalog.RUST_ONLY, *assets.RUST_ONLY, *stock.RUST_ONLY, *transfers.RUST_ONLY,
    *counts.RUST_ONLY, *event_logistics.RUST_ONLY, *orders.RUST_ONLY, *data_exchange.RUST_ONLY,
    *reports.RUST_ONLY, *notifications.RUST_ONLY, *purchasing.RUST_ONLY, *session.RUST_ONLY,
    # Retirement and deletion last, so earlier cases can still use the records.
    *assemblies.CLEANUP, *lifecycle.CLEANUP, *events.CLEANUP, *event_logistics.CLEANUP, *catalog.CLEANUP,
    *purchasing.CLEANUP, *storage.CLEANUP, *session.CLEANUP,
]

_ids = [c.id for c in ALL]
_duplicates = sorted({i for i in _ids if _ids.count(i) > 1})
if _duplicates:
    raise RuntimeError(f"Duplicate case ids: {', '.join(_duplicates)}")
