"""Compare rows each backend wrote during the run. Both use the same PostgreSQL baseline.

Only rows whose `created_at` is at or after the run start are compared, so the
different development seeds do not interfere. IDs are replaced by the variable names
captured through the API; other UUIDs and timestamps are masked.
"""

from __future__ import annotations

import json
import subprocess
from collections import Counter

from .compare import aliases, normalize

TABLES = [
    "items", "storage_locations", "assemblies", "assembly_items", "asset_instances", "stock_transactions",
    "inventory_positions", "inventory_lots", "stock_reservations", "inventory_transfers", "inventory_transfer_lines",
    "inventory_count_sessions", "inventory_count_lines", "orders", "order_lines", "order_history",
    "order_item_requests", "order_line_asset_assignments", "custody_handovers", "custody_handover_lines",
    "handover_evidence", "return_submissions", "return_reconciliations", "damage_reports", "repair_cases",
    "maintenance_schedules", "maintenance_records", "runtime_entries", "category_maintenance_policies",
    "loan_arrangements", "equipment_commitments", "vendors", "purchase_orders", "purchase_order_lines",
    "goods_receipts", "goods_receipt_lines", "vendor_documents", "event_occurrences", "factions",
    "event_people", "event_attendees", "event_attendee_roles", "event_timeline_entries", "planning_overrides",
    "inventory_access_policies", "inventory_access_grants", "inventory_access_groups",
    "inventory_access_group_members", "member_requests", "notifications", "action_reminders",
    "csv_import_jobs", "sync_command_audit", "domain_event_outbox",
]
IGNORED_COLUMNS = {"id", "created_at", "updated_at", "version", "revision", "access_revision", "search_vector"}


def _query(psql: list[str], dsn: str, sql: str):
    output = subprocess.run([*psql, dsn, "-X", "-q", "-At", "-v", "ON_ERROR_STOP=1", "-c", sql],
                            check=True, capture_output=True, text=True, timeout=120).stdout.strip()
    return json.loads(output or "null")


def snapshot(psql: list[str], dsn: str, since_ms: int) -> dict[str, list[dict] | str]:
    columns = _query(psql, dsn, """
        SELECT json_object_agg(table_name, cols) FROM (
          SELECT table_name, json_agg(column_name ORDER BY ordinal_position) cols
          FROM information_schema.columns WHERE table_schema = 'public' GROUP BY table_name) t""") or {}
    out: dict[str, list[dict] | str] = {}
    for table in TABLES:
        if table not in columns:
            out[table] = "<table missing>"
            continue
        if "created_at" not in columns[table]:
            out[table] = "<no created_at column>"
            continue
        out[table] = _query(psql, dsn,
                            f"SELECT coalesce(json_agg(t), '[]') FROM {table} t WHERE created_at >= {int(since_ms)}")
    return out


def diff(java_rows: dict, rust_rows: dict, java_vars: dict, rust_vars: dict) -> list[dict]:
    java_alias, rust_alias = aliases(java_vars), aliases(rust_vars)
    report = []
    for table in TABLES:
        left, right = java_rows.get(table), rust_rows.get(table)
        if isinstance(left, str) or isinstance(right, str):
            report.append({"table": table, "java": left if isinstance(left, str) else len(left or []),
                           "rust": right if isinstance(right, str) else len(right or []), "onlyJava": [], "onlyRust": []})
            continue
        def rows(data, alias):
            return Counter(json.dumps(normalize({k: v for k, v in row.items() if k not in IGNORED_COLUMNS}, alias),
                                      sort_keys=True) for row in data or [])
        java_set, rust_set = rows(left, java_alias), rows(right, rust_alias)
        if java_set == rust_set and not java_set:
            continue
        only_java, only_rust = java_set - rust_set, rust_set - java_set
        report.append({"table": table, "java": sum(java_set.values()), "rust": sum(rust_set.values()),
                       "onlyJava": [json.loads(r) for r in list(only_java)[:5]],
                       "onlyRust": [json.loads(r) for r in list(only_rust)[:5]],
                       "onlyJavaCount": sum(only_java.values()), "onlyRustCount": sum(only_rust.values())})
    return report
