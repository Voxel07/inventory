"""MCP over Streamable HTTP at /mcp.

Each request is a stateless JSON-RPC call. Servers that require a session reply to
the first call with Mcp-Session-Id; the runner keeps it in `mcp_session`.
"""

from .common import J, contract

_IGNORE = ("_meta",)
_HEADERS = {"MCP-Protocol-Version": "2025-06-18", "Mcp-Session-Id": "{mcp_session}"}


def _rpc(id_, method, params=None):
    return {"jsonrpc": "2.0", "id": id_, "method": method, "params": params or {}}


def _call(id_, name, title, arguments, **options):
    return contract(f"mcp.{name}", title,
                    J("POST", "/mcp", lambda c: _rpc(id_, "tools/call", {"name": name, "arguments": arguments(c)}),
                      headers=_HEADERS, accept="application/json, text/event-stream"),
                    tags=("mcp",), **options)


def _list(id_, method, title):
    return contract(f"mcp.{method.split('/')[0]}_list", title,
                    J("POST", "/mcp", _rpc(id_, method), headers=_HEADERS, accept="application/json, text/event-stream"),
                    tags=("mcp",), ignore=_IGNORE)


def _call_named(id_, case_name, tool, title, arguments, **options):
    return contract(f"mcp.{case_name}", title,
                    J("POST", "/mcp", lambda c: _rpc(id_, "tools/call", {"name": tool, "arguments": arguments(c)}),
                      headers=_HEADERS, accept="application/json, text/event-stream"),
                    tags=("mcp",), **options)


CASES = [
    contract("mcp.initialize", "Initialize a session",
             J("POST", "/mcp", _rpc(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                                      "clientInfo": {"name": "inventory-comparison", "version": "1"}}),
               accept="application/json, text/event-stream", capture={"mcp_session": "header:Mcp-Session-Id"}),
             tags=("mcp",)),
    _list(2, "tools/list", "List tools"),
    _list(3, "resources/list", "List resources"),
    _list(4, "prompts/list", "List prompts"),
    contract("mcp.prompt_get", "Render a prompt",
             J("POST", "/mcp", _rpc(5, "prompts/get", {"name": "event_readiness_audit",
                                                       "arguments": {"eventName": "Summer", "focusArea": "Comms"}}),
               headers=_HEADERS, accept="application/json, text/event-stream"), tags=("mcp",), ignore=_IGNORE),
    _call(10, "search_items", "Search items", lambda c: {"query": c.tag, "limit": 20}, ignore=_IGNORE,
          unordered=("content",)),
    _call(11, "get_item_details", "Item details", lambda c: {"itemId": c["item_bulk"]}, ignore=_IGNORE),
    _call(12, "list_assemblies", "Assemblies", lambda c: {"page": 0, "limit": 20}, ignore=_IGNORE,
          select="result.content[?name~={tag}]", unordered=("$", "itemIds")),
    _call(13, "list_events", "Events", lambda c: {"page": 0, "limit": 100}, ignore=_IGNORE,
          select="result.content[?name~={tag}]", unordered=("$", "itemIds")),
    _call(14, "get_event_details", "Event details", lambda c: {"eventId": c["event"]}, ignore=_IGNORE,
          unordered=("itemIds",)),
    _call(15, "list_storage_locations", "Locations", lambda c: {"locationId": c["site"], "page": 0, "limit": 20},
          ignore=_IGNORE),
    _call(16, "get_inventory_positions", "Positions", lambda c: {"itemId": c["item_bulk"]}, ignore=_IGNORE,
          unordered=("content",)),
    _call(17, "list_asset_instances", "Assets", lambda c: {"itemId": c["item_ser"], "page": 0, "limit": 20},
          ignore=_IGNORE),
    _call(18, "check_low_stock_items", "Low stock", lambda c: {"threshold": 0, "page": 0, "limit": 20},
          select="result.isError"),
    _call(19, "get_operational_summary", "Summary", lambda c: {}, select="result.isError"),
    _call(20, "get_maintenance_alerts", "Maintenance alerts", lambda c: {"page": 0, "limit": 20},
          select="result.isError"),
    _call(21, "get_order_details", "Order details", lambda c: {"orderId": c["order_a"]},
          ignore=_IGNORE + ("history",), unordered=("itemIds", "lines")),
    _call(22, "list_custody", "Custody", lambda c: {"page": 0, "limit": 100}, ignore=_IGNORE,
          select="result.content[0][?name~={tag}]"),
    # Availability snapshots: Quarkus takes some mid-operation (see FULL_FINDINGS.md); final stock is compared elsewhere.
    # Quarkus orders same-instant movements by random id, so the page stops before the transfer receipt's pair.
    _call(23, "list_movements", "Movements", lambda c: {"itemId": c["item_bulk"], "page": 0, "limit": 15},
          ignore=_IGNORE + ("availabilityBefore", "availabilityAfter")),
    _call_named(24, "get_item_unknown", "get_item_details", "Unknown item is a tool error",
          lambda c: {"itemId": "00000000-0000-4000-8000-000000000000"}, ignore=_IGNORE),
]
