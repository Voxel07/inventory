"""Shared helpers for case files.

Variable names used across suites (each backend keeps its own values):
  site, section, place, place2      storage tree created by the storage suite
  item_bulk, item_cons, item_ser    returnable bulk, consumable bulk and serialized items
  item_lot, item_pct, item_ext      lot-tracked, percentage consumable and external equipment (Java only)
  event, faction                    event occurrence and faction of the run's event type
Names and SKUs carry the run tag, so list endpoints can be filtered to this run.
"""

from harness.dsl import J, R, case, contract, rust_only, same  # noqa: F401  (re-exported for case files)

LIST = {"page": 0, "size": 100}
CATEGORY = "Comparison equipment"


def event_type(c) -> str:
    return c.tag.upper()


def tagged(**extra):
    """Query helper: search for the run tag plus paging."""
    return {"search": "{tag}", **LIST, **extra}


def java_item(c, label, **overrides):
    body = {"name": c.name(label), "sku": c.sku(label), "category": CATEGORY, "minStock": 1,
            "trackingMode": "bulk", "inventoryRole": "returnable", "storageLocation": c["section"]}
    body.update(overrides)
    return body


def rust_item(c, label, quantity, **overrides):
    item = {"sku": c.sku(label), "name": c.name(label), "category": CATEGORY,
            "storageLocationId": c["section"], "description": None}
    item.update(overrides)
    return {"item": item, "initialQuantity": quantity}


# Field comparisons reused by several cases.
ITEM_FIELDS = {
    "name": ("name", "name"), "sku": ("sku", "sku"), "category": ("category", "category"),
    "onHand": ("stock.onHand", "onHand"), "reserved": ("stock.reserved", "reserved"),
    "checkedOut": ("stock.checkedOut", "checkedOut"), "inTransit": ("stock.inTransit", "inTransit"),
    "damaged": ("stock.damaged", "damaged"),
}
