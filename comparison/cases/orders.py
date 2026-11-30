"""Faction and general orders through their lifecycle.

Order A (faction): 4 radios + 3 cable ties -> pickup -> partial returns -> return review -> close.
Order B (faction): 2 radios -> pickup -> return-all.
Order C (faction): draft editing, withdrawal and cancellation.
Order G (general): 1 radio for general use -> pickup -> return -> close.
"""

from .common import LIST, J, contract as _contract, event_type


def contract(*args, **kwargs):
    """Order history IDs are per-backend sequence numbers."""
    return _contract(*args, ignore=("history[].id",),
                     unordered=("itemIds", "lines"), **kwargs)


def _faction_order(c, label, lines, **extra):
    return {"eventType": event_type(c), "faction": "red", "eventOccurrenceId": c["event"], "factionId": c["faction"],
            "requestedPickupDate": c.day(9), "notes": c.name(label), "collectorName": "Alex",
            "requestedQuantities": {c[item]: qty for item, qty in lines.items()},
            "idempotencyKey": c.key(f"order-{label}"), **extra}


def _general_order(c, label, lines, **extra):
    return {"name": c.name(label), "purpose": "General use", "eventOccurrenceId": None,
            "requestedQuantities": {c[item]: qty for item, qty in lines.items()},
            "idempotencyKey": c.key(f"order-{label}"), **extra}


def _transition(c, key, **extra):
    return {"idempotencyKey": c.key(key), "notes": key, **extra}


def _return(c, key, item, returned, **outcome):
    line = {"returned": returned, "missing": 0, "damaged": 0, "writtenOff": 0, **outcome}
    return {"lines": {c[item]: line}, "idempotencyKey": c.key(key)}


def _step(prefix, var, kind, status, title, key, **extra):
    return contract(f"{prefix}.{status}", title,
                    J("POST", f"/api/orders/{kind}/{{{var}}}/transitions/{{={status}}}",
                      lambda c: _transition(c, f"{var}-{key}", **extra)))


def _lifecycle(prefix, var, kind, lines):
    """create -> submitted -> preparing -> prepare -> ready -> picked_up."""
    body = _faction_order if kind == "faction" else _general_order
    label = var.upper()
    steps = [
        contract(f"{prefix}.create", f"Create {kind} order {label}",
                 J("POST", f"/api/orders/{kind}", lambda c: body(c, label, lines), capture={var: "id"})),
        contract(f"{prefix}.create_replay", "Replaying the create command returns the same order",
                 J("POST", f"/api/orders/{kind}", lambda c: body(c, label, lines))),
        _step(prefix, var, kind, "submitted", "Submit", "submit"),
        # Faction orders enter preparation by transition; general orders only through POST /prepare.
        *([_step(prefix, var, kind, "preparing", "Start preparation", "preparing")] if kind == "faction" else [
            contract(f"{prefix}.preparing_denied", "General orders start preparation through POST /prepare",
                     J("POST", f"/api/orders/{kind}/{{{var}}}/transitions/{{=preparing}}",
                       lambda c: _transition(c, f"{var}-preparing"), expect=409))]),
        contract(f"{prefix}.prepare", "Reserve the requested quantities",
             J("POST", f"/api/orders/{kind}/{{{var}}}/prepare", lambda c: {
                 "preparedQuantities": {c[item]: qty for item, qty in lines.items()},
                 "idempotencyKey": c.key(f"{var}-prepare"), "acknowledgeShortages": False},
               capture={"source_b": "keys(sourceAllocations.{item_bulk})"} if var == "order_b" else {})),
        contract(f"{prefix}.prepare_again", "Replace the reservation at the explicitly selected source",
                 J("POST", f"/api/orders/{kind}/{{{var}}}/prepare", lambda c: {
                     "preparedQuantities": {c["item_bulk"]: 1},
                     "sourceAllocations": {c["item_bulk"]: {c["source_b"][0]: 1}},
                     "idempotencyKey": c.key(f"{var}-prepare-again")})) if var == "order_b" else None,
        contract(f"{prefix}.prepare_restore", "Restore the full reservation",
                 J("POST", f"/api/orders/{kind}/{{{var}}}/prepare", lambda c: {
                     "preparedQuantities": {c["item_bulk"]: 2},
                     "idempotencyKey": c.key(f"{var}-prepare-restore")})) if var == "order_b" else None,
        contract(f"{prefix}.reserved_stock", "Reservations reduce availability", J("GET", "/api/items/{item_bulk}")),
        contract(f"{prefix}.ready_without_point", "Ready needs an exact pickup point",
                 J("POST", f"/api/orders/{kind}/{{{var}}}/transitions/{{=ready}}",
                   lambda c: _transition(c, f"{var}-ready-nopoint"), expect=400)) if kind == "faction" else None,
        *([
            contract(f"{prefix}.set_group", "Assign an exact pickup location and a responsible person",
                     J("PATCH", f"/api/orders/{kind}/{{{var}}}/pickup-groups", lambda c: {
                         "assignments": {c["item_bulk"]: {"responsiblePersonId": c["me"],
                             "groupName": "Comms", "pickupLocationId": c["section"]}}})),
            contract(f"{prefix}.notify_group", "Notify the assigned person",
                     J("POST", f"/api/orders/{kind}/{{{var}}}/pickup-groups/notify")),
            _step(prefix, var, kind, "ready", "Mark ready using the group's pickup point", "ready"),
        ] if var == "order_b" else [
            _step(prefix, var, kind, "ready", "Mark ready at the gate", "ready", pickupLocation=None,
                  pickupLatitude=52.3791, pickupLongitude=11.8233),
        ]),
        _step(prefix, var, kind, "picked_up", "Pick up (reservations become custody)", "pickup", collectorName="Alex"),
        contract(f"{prefix}.pickup_replay", "Repeated pickup command does not double-apply",
                 J("POST", f"/api/orders/{kind}/{{{var}}}/transitions/{{=picked_up}}",
                   lambda c: _transition(c, f"{var}-pickup", collectorName="Alex"), expect=(200, 409))),
    ]
    return [step for step in steps if step is not None]


CASES = [
    *_lifecycle("orders.a", "order_a", "faction", {"item_bulk": 4, "item_cons": 3}),
    contract("orders.a.detail", "Faction order detail", J("GET", "/api/orders/faction/{order_a}")),
    contract("orders.a.wrong_kind", "A faction order is not readable as a general order",
             J("GET", "/api/orders/general/{order_a}", expect=404)),
    contract("orders.a.checked_out_stock", "Custody shows on the item", J("GET", "/api/items/{item_bulk}")),
    contract("orders.a.return_partial", "Return 2 radios in good condition",
             J("POST", "/api/orders/faction/{order_a}/return", lambda c: _return(c, "a-return-1", "item_bulk", 2))),
    contract("orders.a.return_too_many", "Cannot return more than was handed over",
             J("POST", "/api/orders/faction/{order_a}/return", lambda c: _return(c, "a-return-x", "item_bulk", 9),
               expect=400)),
    contract("orders.a.restock", "Restock 1 unused cable tie",
         J("POST", "/api/orders/faction/{order_a}/restock", lambda c: {
             "quantities": {c["item_cons"]: 1}, "idempotencyKey": c.key("a-restock"), "locationId": c["section"]})),
    contract("orders.a.handovers", "Handover records",
         J("GET", "/api/orders/faction/{order_a}/handovers", query=LIST, capture={"handover": "[0].id"})),
    contract("orders.a.reconciliations", "Return reconciliation records",
         J("GET", "/api/orders/faction/{order_a}/reconciliations", query=LIST)),
    contract("orders.handovers_list", "Handovers by order",
         J("GET", "/api/handovers", query={"orderId": "{order_a}", **LIST})),
    contract("orders.handover_evidence", "Record condition evidence on the handover",
         J("POST", "/api/handovers/{handover}/evidence", lambda c: {
             "commandId": c.key("evidence"), "conditionConfirmed": True, "conditionNotes": "All radios work"})),
    contract("orders.a.pickup_groups", "Pickup groups", J("GET", "/api/orders/faction/{order_a}/pickup-groups")),
    contract("orders.a.pickup_groups_save", "Assign a pickup group",
         J("PATCH", "/api/orders/faction/{order_a}/pickup-groups", lambda c: {"assignments": {
             c["item_bulk"]: {"responsiblePersonId": None, "groupName": "Comms", "pickupLocationId": c["section"]}}},
           expect=(200, 403))),
    contract("orders.a.pickup_groups_notify", "Notify responsible people",
         J("POST", "/api/orders/faction/{order_a}/pickup-groups/notify", expect=(200, 204, 403))),
    contract("orders.faction_list", "Faction orders of the event",
             J("GET", "/api/orders/faction", query={"eventId": "{event}", **LIST})),
    contract("orders.faction_list_filters", "Filter by faction and status",
             J("GET", "/api/orders/faction", query=lambda c: {"eventType": event_type(c), "faction": "red",
                                                              "status": "picked_up", **LIST})),
    contract("orders.faction_list_search", "Search faction orders", J("GET", "/api/orders/faction",
                                                                      query={"search": "{tag}", **LIST})),
    contract("orders.faction_previous", "Previous event-year order",
             J("GET", "/api/orders/faction/previous", query=lambda c: {
                 "eventType": event_type(c), "faction": c.name("Red"), "before": c.day(10), "excludeId": c["order_a"]},
               expect=204)),
    contract("orders.update_denied", "A picked-up order cannot be edited",
             J("PATCH", "/api/orders/faction/{order_a}", lambda c: _faction_order(c, "A", {"item_bulk": 1}),
               expect=409)),
    *_lifecycle("orders.b", "order_b", "faction", {"item_bulk": 2}),
    contract("orders.b.return_all", "Return everything at once",
         J("POST", "/api/orders/faction/{order_b}/return-all", lambda c: _transition(c, "b-return-all"))),
    # Draft editing, withdrawal and cancellation on order C.
    contract("orders.c.create", "Create a draft faction order",
             J("POST", "/api/orders/faction", lambda c: _faction_order(c, "C", {"item_bulk": 1}),
               capture={"order_c": "id"})),
    contract("orders.c.update", "Edit the draft",
             J("PATCH", "/api/orders/faction/{order_c}", lambda c: _faction_order(
                 c, "C", {"item_bulk": 2}, idempotencyKey=c.key("order-C-edit")))),
    _step("orders.c", "order_c", "faction", "submitted", "Submit", "submit"),
    _step("orders.c", "order_c", "faction", "draft", "Withdraw to draft", "withdraw"),
    contract("orders.c.invalid_transition", "Draft cannot jump to picked up",
             J("POST", "/api/orders/faction/{order_c}/transitions/{=picked_up}", lambda c: _transition(c, "c-jump"),
               expect=(400, 409))),
    contract("orders.c.unknown_status", "Unknown status is rejected",
             J("POST", "/api/orders/faction/{order_c}/transitions/{=shipped}", lambda c: _transition(c, "c-bad"),
               expect=404)),
    _step("orders.c", "order_c", "faction", "cancelled", "Cancel", "cancel"),
    contract("orders.copy", "Copy an earlier order as a new draft",
             J("POST", "/api/order-copies", lambda c: {"sourceOrderId": c["order_a"], "eventId": c["event"],
                                                       "commandId": c.key("copy")}, capture={"order_copy": "id"})),
    contract("orders.faction_denied_read_only", "Read-only members cannot create orders",
             J("POST", "/api/orders/faction", lambda c: _faction_order(c, "Denied", {"item_bulk": 1}),
               actor="read_only", expect=403)),
    contract("orders.faction_previous_create", "Create an order for last year's event",
             J("POST", "/api/orders/faction", lambda c: _faction_order(c, "Previous", {"item_bulk": 1},
                                                                       eventOccurrenceId=c["event_prev"]),
               capture={"order_prev": "id"})),
    contract("orders.faction_previous_found", "Find the most recent order before the requested year",
             J("GET", "/api/orders/faction/previous", query=lambda c: {
                 "eventType": event_type(c), "faction": c.name("Red"), "before": c.day(10)})),
    # General order G.
    *_lifecycle("orders.g", "order_g", "general", {"item_bulk": 1}),
    contract("orders.g.detail", "General order detail", J("GET", "/api/orders/general/{order_g}")),
    contract("orders.g.close_before_return", "Closing is only allowed after returns",
             J("POST", "/api/orders/general/{order_g}/transitions/{=closed}",
               lambda c: _transition(c, "g-close-early"), expect=409)),
    contract("orders.g.return", "Return the radio",
             J("POST", "/api/orders/general/{order_g}/return", lambda c: _return(c, "g-return", "item_bulk", 1))),
    _step("orders.g", "order_g", "general", "closed", "Close the reconciled order", "close"),
    contract("orders.g.restock", "Restock on a general order",
         J("POST", "/api/orders/general/{order_g}/restock", lambda c: {
             "quantities": {c["item_bulk"]: 1}, "idempotencyKey": c.key("g-restock")}, expect=400)),
    contract("orders.g.update_closed", "A closed general order cannot be edited",
             J("PATCH", "/api/orders/general/{order_g}", lambda c: _general_order(c, "G", {"item_bulk": 2}),
               expect=409)),
    contract("orders.g.pickup_groups", "General order pickup groups",
         J("GET", "/api/orders/general/{order_g}/pickup-groups")),
    contract("orders.g.pickup_groups_save", "Save general order pickup groups",
         J("PATCH", "/api/orders/general/{order_g}/pickup-groups", lambda c: {"assignments": {}}, expect=(200, 403, 409))),
    contract("orders.g.pickup_groups_notify", "Notify general order pickup groups",
         J("POST", "/api/orders/general/{order_g}/pickup-groups/notify", expect=(200, 204, 403, 409))),
    contract("orders.g.handovers", "General order handovers",
         J("GET", "/api/orders/general/{order_g}/handovers", query=LIST)),
    contract("orders.g.reconciliations", "General order reconciliations",
         J("GET", "/api/orders/general/{order_g}/reconciliations", query=LIST)),
    contract("orders.general_list", "General orders", J("GET", "/api/orders/general",
                                                         query={"search": "{tag}", **LIST})),
]

# Runs after the returns suite has settled order A's remaining custody.
CLOSING = [
    contract("orders.a.return_rest", "Return the last radio",
             J("POST", "/api/orders/faction/{order_a}/return", lambda c: _return(c, "a-return-rest", "item_bulk", 1))),
    _step("orders.a", "order_a", "faction", "closed", "Close order A", "close"),
    contract("orders.a.final_stock", "Stock after the full cycle", J("GET", "/api/items/{item_bulk}")),
    *_lifecycle("orders.consumables", "order_consumables", "faction", {"item_cons": 1}),
    _step("orders.consumables", "order_consumables", "faction", "closed",
          "Close a consumables-only order after pickup settles it", "close"),
]

RUST_ONLY = []
