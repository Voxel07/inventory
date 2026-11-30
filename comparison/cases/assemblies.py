"""Assemblies. Rust implements the Quarkus assembly contract, so requests are identical."""

from .common import CATEGORY, LIST, J, contract as _contract


def contract(*args, **kwargs):
    """Component order is not part of the assembly contract."""
    return _contract(*args, unordered=("itemIds",), **kwargs)


def _body(c, name, quantity, **extra):
    return {"name": c.name(name), "category": CATEGORY, "subcategory": "Comms", "description": "kit",
            "hint": "In the red box", "eventTypes": [c.tag.upper()],
            "itemQuantities": {c["item_bulk"]: quantity, c["item_cons"]: 2}, "removeImage": False, **extra}


def _kit_order(c):
    return {"eventType": c.tag.upper(), "faction": "red", "eventOccurrenceId": c["event"],
            "factionId": c["faction"], "requestedAssemblyQuantities": {c["assembly"]: 1},
            "idempotencyKey": c.key("kit-order")}


CASES = [
    contract("assemblies.create", "Create a radio kit",
             J("POST", "/api/assemblies", lambda c: _body(c, "Radio kit", 2), capture={"assembly": "id"})),
    contract("assemblies.create_second", "Create a second kit",
             J("POST", "/api/assemblies", lambda c: _body(c, "Spare kit", 1), capture={"assembly2": "id"})),
    contract("assemblies.create_empty", "A kit needs components",
             J("POST", "/api/assemblies", lambda c: {"name": c.name("Empty kit"), "itemQuantities": {}}, expect=400)),
    contract("assemblies.create_unknown_component", "Components must exist",
             J("POST", "/api/assemblies", lambda c: {
                 "name": c.name("Ghost kit"), "itemQuantities": {"00000000-0000-4000-8000-00000000dead": 1}},
               expect=(400, 404))),
    contract("assemblies.create_zero_quantity", "Component quantities must be positive",
             J("POST", "/api/assemblies", lambda c: {"name": c.name("Zero kit"), "itemQuantities": {c["item_bulk"]: 0}},
               expect=400)),
    contract("assemblies.create_denied_read_only", "Read-only accounts cannot add assemblies",
             J("POST", "/api/assemblies", lambda c: _body(c, "Denied kit", 1), actor="read_only", expect=403)),
    contract("assemblies.get", "Read the kit", J("GET", "/api/assemblies/{assembly}")),
    contract("assemblies.get_unknown", "Unknown kit is 404",
             J("GET", "/api/assemblies/{=00000000-0000-4000-8000-00000000dead}", expect=404)),
    contract("assemblies.update", "Change the recipe",
             J("PATCH", "/api/assemblies/{assembly}", lambda c: _body(c, "Radio kit", 3))),
    contract("assemblies.list", "Search kits", J("GET", "/api/assemblies", query={"search": "{tag}", **LIST})),
    contract("assemblies.list_page", "Kits, page 2 of size 1",
             J("GET", "/api/assemblies", query={"search": "{tag}", "page": 1, "size": 1})),
    contract("assemblies.list_mine", "Only my kits", J("GET", "/api/assemblies", query={"search": "{tag}",
                                                                                         "mine": True, **LIST})),
    # Kit lines follow the component rows' storage order in Quarkus; order history IDs are per-backend sequences.
    _contract("assemblies.order_kit", "Order the kit in a faction order",
              J("POST", "/api/orders/faction", lambda c: _kit_order(c), capture={"kit_order": "id"}),
              unordered=("lines", "itemIds"), ignore=("history[].id",)),
]

CLEANUP = [
    contract("assemblies.retire", "Retire the kit", J("DELETE", "/api/assemblies/{assembly2}", expect=(200, 204))),
    contract("assemblies.get_retired", "A retired kit is no longer readable",
             J("GET", "/api/assemblies/{assembly2}", expect=404)),
    contract("assemblies.component_retired", "Retiring a component hides kits that use it",
             J("GET", "/api/assemblies/{assembly}", expect=(200, 404))),
]
