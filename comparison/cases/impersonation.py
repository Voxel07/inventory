"""Administrator impersonation (`X-Impersonate-User`) and development role preview (`X-Preview-Role`).

Role preview needs development authentication on both backends (the comparison setup).

Start both backends with `IMPERSONATION_ENABLED=true`; without it both answer the impersonation
cases with 400 "Impersonation is disabled" and the successful ones report JAVA_UNEXPECTED.
These run after the access suite, so the throwaway `victim` account is already deactivated.
"""

from .common import J, contract, java_item
from .data_exchange import _import_finished, _java_plan

TAGS = ("impersonation",)
_AS_WAREHOUSE = {"X-Impersonate-User": "{warehouse_id}"}
_NIL = "00000000-0000-4000-8000-000000000000"


def _as(target):
    return {"X-Impersonate-User": target}


def _preview(role):
    return {"X-Preview-Role": role}


def _preview_import(c):
    """The CSV suite's import under another command, file and SKU, submitted during a preview."""
    body = _java_plan(c)
    sku = c.sku("CSV-PREVIEW")
    body["commandId"] = c.key("csv-preview")
    body["filename"] = f"{c.tag}-preview.csv"
    body["plan"]["parsedItems"][0]["data"].update({"name": c.name("CSV preview straps"), "sku": sku})
    body["plan"]["parsedOperations"][0]["name"] = f"{c.tag}-csv-preview-stock"
    body["plan"]["parsedOperations"][0]["data"]["itemId"] = f"@item:{sku}"
    return body


CASES = [
    contract("impersonation.me", "An administrator acts as the warehouse account",
             J("GET", "/api/auth/me", headers=_AS_WAREHOUSE), tags=TAGS),
    contract("impersonation.write", "Commands run as the impersonated account (events also record the admin)",
             J("POST", "/api/items", lambda c: java_item(c, "Impersonated crate", amount=1), headers=_AS_WAREHOUSE,
               capture={"item_impersonated": "id"}), tags=TAGS, unordered=("sources",)),
    contract("impersonation.write_visible", "The item belongs to the organization catalog",
             J("GET", "/api/items/{item_impersonated}", actor="warehouse"), tags=TAGS, unordered=("sources",)),
    contract("impersonation.mcp", "MCP calls honour impersonation too",
             J("POST", "/mcp", lambda c: {"jsonrpc": "2.0", "id": 90, "method": "tools/call",
                                          "params": {"name": "search_items", "arguments": {"query": c.tag, "limit": 50}}},
               headers={**_AS_WAREHOUSE, "MCP-Protocol-Version": "2025-06-18", "Mcp-Session-Id": "{mcp_session}"},
               accept="application/json, text/event-stream"), tags=TAGS + ("mcp",), ignore=("_meta",),
             unordered=("content",)),
    contract("impersonation.not_admin", "Only administrators may impersonate",
             J("GET", "/api/auth/me", actor="warehouse", headers=_as("{me}"), expect=403), tags=TAGS),
    contract("impersonation.invalid_target", "The target must be an account ID",
             J("GET", "/api/auth/me", headers=_as("not-a-uuid"), expect=400), tags=TAGS),
    contract("impersonation.unknown_target", "Unknown accounts cannot be impersonated",
             J("GET", "/api/auth/me", headers=_as(_NIL), expect=404), tags=TAGS),
    contract("impersonation.deactivated_target", "Deactivated accounts cannot be impersonated",
             J("GET", "/api/auth/me", headers=_as("{victim_id}"), expect=409), tags=TAGS),
    contract("impersonation.with_preview", "Impersonation and role preview exclude each other",
             J("GET", "/api/auth/me", headers={**_AS_WAREHOUSE, "X-Preview-Role": "read_only"}, expect=400), tags=TAGS),
    # Development role preview: the admin keeps its account and acts with the projected role and factions.
    contract("preview.me", "A read-only preview projects the role onto the admin's own account",
             J("GET", "/api/auth/me", headers=_preview("read_only")), tags=TAGS),
    contract("preview.admin_api_refused", "The previewed role is authorized, not the stored one",
             J("GET", "/api/users", headers=_preview("read_only"), expect=403), tags=TAGS),
    contract("preview.write_refused", "A read-only preview cannot create organization locations",
             J("POST", "/api/storage-locations", lambda c: {"name": c.name("Preview shelf")},
               headers=_preview("read_only"), expect=403), tags=TAGS),
    contract("preview.tenant_hides_organization", "Tenant previews hide organization stock (SQL visibility)",
             J("GET", "/api/items/{item_bulk}", headers=_preview("tenant"), expect=(403, 404)), tags=TAGS),
    contract("preview.tenant_locations", "Tenant previews list no organization locations",
             J("GET", "/api/storage-locations", query={"search": "{tag}", "page": 0, "size": 100},
               headers=_preview("tenant")), tags=TAGS),
    contract("preview.tenant_own_private", "Tenant previews still see the admin's own private item",
             J("GET", "/api/items/{item_priv}", headers=_preview("tenant")), tags=TAGS, unordered=("sources",)),
    contract("preview.factions", "Preview factions are validated and projected",
             J("GET", "/api/auth/me", headers={**_preview("faction_leader"), "X-Preview-Factions": "{TAG}:red"}),
             tags=TAGS),
    contract("preview.unknown_role", "An unknown preview role is rejected",
             J("GET", "/api/auth/me", headers=_preview("captain"), expect=400), tags=TAGS),
    contract("preview.bad_factions", "Preview factions must be EVENT:slug keys",
             J("GET", "/api/auth/me", headers={**_preview("ash"), "X-Preview-Factions": "red"}, expect=400), tags=TAGS),
    contract("preview.unknown_faction", "Preview factions must exist",
             J("GET", "/api/auth/me", headers={**_preview("ash"), "X-Preview-Factions": "NOPE:none"}, expect=400),
             tags=TAGS),
    contract("preview.not_admin", "Only administrators may preview roles",
             J("GET", "/api/auth/me", actor="warehouse", headers=_preview("read_only"), expect=403), tags=TAGS),
    contract("preview.member_item_in_organization", "Members keep private items in organization sections",
             J("POST", "/api/items", lambda c: java_item(c, "Member crate", amount=1), headers=_preview("ash")),
             tags=TAGS, unordered=("sources",)),
    contract("preview.csv_import", "An import submitted during an `ash` preview",
             J("POST", "/api/csv-imports", _preview_import, headers=_preview("ash"), expect=202,
               capture={"csv_preview_job": "id"}),
             tags=TAGS, ignore=("status", "updatedAt", "updated", "processedRows", "processedSteps", "cursor")),
    contract("preview.csv_import_result", "The worker runs the import with the previewed role",
             J("GET", "/api/csv-imports/{csv_preview_job}", headers=_preview("ash"), wait_for=_import_finished),
             tags=TAGS),
    contract("preview.stored_role_unchanged", "The stored account keeps its role after previews",
             J("GET", "/api/auth/me"), tags=TAGS),
]
