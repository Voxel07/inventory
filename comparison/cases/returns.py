"""Two-stage returns: a submission stays in custody until the warehouse accepts it."""

from .common import LIST, J, contract, java_item
from .data_exchange import _import_finished
from .orders import _faction_order


def _submission(c, key):
    return {"itemId": c["item_bulk"], "quantity": 1, "orderId": c["order_a"], "notes": f"{c.tag} {key}",
            "eventOccurrenceId": c["event"]}


CASES = [
    contract("returns.submit_accept", "Submit one radio for review",
             J("POST", "/api/returns", lambda c: _submission(c, "ret-1"), capture={"ret1": "id"})),
    contract("returns.pending_is_custody", "A pending return is still checked out",
             J("GET", "/api/items/{item_bulk}")),
    contract("returns.list_pending", "Pending returns",
             J("GET", "/api/returns", query={"status": "pending", **LIST}), select="[?notes~={tag}]"),
    contract("returns.list_mine", "Own submissions",
             J("GET", "/api/returns", query={"mine": True, **LIST}), select="[?notes~={tag}]"),
    contract("returns.accept", "Accept the submission",
             J("POST", "/api/returns/{ret1}/acknowledge", {"notes": "ok"})),
    contract("returns.accept_again", "A decided submission cannot be decided again",
             J("POST", "/api/returns/{ret1}/acknowledge", {"notes": "again"}, expect=409)),
    contract("returns.submit_reject", "Submit a second radio",
             J("POST", "/api/returns", lambda c: _submission(c, "ret-2"), capture={"ret2": "id"})),
    contract("returns.reject", "Reject it and keep stock in custody",
             J("POST", "/api/returns/{ret2}/reject", {"notes": "not on the shelf"})),
    contract("returns.after_review", "Stock after accept and reject",
             J("GET", "/api/items/{item_bulk}")),
    contract("returns.asset_checkout", "Check out an asset for the asset return",
             J("POST", "/api/transactions", lambda c: {
                 "itemId": c["item_ser"], "transactionType": "checkout", "quantityChanged": 1,
                 "assetInstanceId": c["asset2"], "reason": "asset return", "idempotencyKey": c.key("ret-asset-out")})),
    contract("returns.asset_submit", "Report the asset as returned",
             J("POST", "/api/returns", lambda c: {
                 "itemId": c["item_ser"], "quantity": 1, "assetInstanceId": c["asset2"], "notes": f"{c.tag} asset"},
               capture={"ret_asset": "id"})),
    contract("returns.asset_accept", "Accept the asset return",
             J("POST", "/api/returns/{ret_asset}/acknowledge", {"notes": "ok", "hoursRun": 1})),
]


def _order_contract(id, title, request):
    # These arrays represent sets of assigned or reconciled assets. The key is normalized to this fixture alias.
    return contract(id, title, request, unordered=("<return_ser>",), ignore=("history[].id",))


def _picked_up(label, item, quantity, assets=(), kind="general"):
    def prepare(c):
        return {"preparedQuantities": {c[item]: quantity}, "idempotencyKey": c.key(f"{label}-prepare"),
                "assetAssignments": {c[item]: [c[alias] for alias in assets]} if assets else {}}

    def create(c):
        if kind == "faction":
            return _faction_order(c, label, {item: quantity})
        return {"name": c.name(label), "purpose": "Return reconciliation",
                "requestedQuantities": {c[item]: quantity}, "idempotencyKey": c.key(f"{label}-create")}

    path = f"/api/orders/{kind}/{{{label}}}"
    return [
        _order_contract(f"returns.{label}.create", f"Create a {kind} order",
                        J("POST", f"/api/orders/{kind}", create, capture={label: "id"})),
        _order_contract(f"returns.{label}.submit", "Submit the order",
                        J("POST", path + "/transitions/{=submitted}", {})),
        *([_order_contract(f"returns.{label}.preparing", "Start faction preparation",
                           J("POST", path + "/transitions/{=preparing}", {}))] if kind == "faction" else []),
        _order_contract(f"returns.{label}.prepare", "Prepare the order", J("POST", path + "/prepare", prepare)),
        _order_contract(f"returns.{label}.ready", "Mark the order ready",
                        J("POST", path + "/transitions/{=ready}", {"pickupLatitude": 52.3791, "pickupLongitude": 11.8233})),
        _order_contract(f"returns.{label}.pickup", "Pick up the order",
                        J("POST", path + "/transitions/{=picked_up}", lambda c: {"idempotencyKey": c.key(f"{label}-pickup")})),
    ]


def _outcome(label, key, item, line, assets=None, command=None, **request):
    def body(c):
        value = {"returned": 0, "damaged": 0, "missing": 0, "writtenOff": 0, **line}
        return {"idempotencyKey": c.key(f"{label}-{command or key}"), "lines": {c[item]: value},
                "assets": {c[alias]: outcome for alias, outcome in (assets or {}).items()}}

    return _order_contract(f"returns.{label}.{key}", key.replace("_", " "),
                    J("POST", f"/api/orders/general/{{{label}}}/return", body, **request))


def _faction_csv_return(c):
    plan = {key: [] for key in ("parsedItems", "parsedAssemblies", "parsedEvents", "parsedGeneralOrders",
                                "parsedReturns", "parsedCheckouts", "parsedOperations", "newFactions")}
    item = c["faction_return_item"]
    plan.update(tabType="combined", parsedOrders=[{
        "index": 0, "status": "valid", "targetStatus": "partially_returned",
        "data": {**_faction_order(c, "faction_serialized", {"faction_return_item": 2}),
                 "faction": c.name("Red"), "eventDate": c.day(10)},
        "requestedItems": [{"itemId": item, "quantity": 2}],
        "returnedItems": [{"itemId": item, "quantity": 1}],
    }])
    return {"commandId": c.key("faction-return-csv"), "filename": f"{c.tag}-faction-return.csv",
            "timezone": "Europe/Berlin", "plan": plan}


_bulk = "bulk_outcomes"
_lot = "lot_outcomes"
_serial = "serialized_outcomes"

CASES += [
    contract("returns.bulk_fixture", "Create bulk stock for reconciliation",
             J("POST", "/api/items", lambda c: java_item(c, "Return radios", amount=8),
               capture={"return_bulk": "id"})),
    *_picked_up(_bulk, "return_bulk", 4),
    _outcome(_bulk, "missing_only", "return_bulk", {"missing": 2}),
    contract("returns.bulk_cannot_close", "Missing units keep the order open",
             J("POST", "/api/orders/general/{bulk_outcomes}/transitions/{=closed}", {}, expect=409)),
    _outcome(_bulk, "cannot_clear_missing", "return_bulk", {}, expect=400),
    _outcome(_bulk, "good_and_damaged", "return_bulk", {"returned": 1, "damaged": 1, "missing": 2, "notes": "Cracked case"}),
    _outcome(_bulk, "warehouse_write_off_denied", "return_bulk",
             {"writtenOff": 1, "missing": 1, "notes": "Lost"}, actor="warehouse", expect=403),
    _outcome(_bulk, "write_off_reason_required", "return_bulk", {"writtenOff": 1, "missing": 1}, expect=400),
    contract("returns.bulk_before_write_off", "Read stock before the custody write-off",
             J("GET", "/api/items/{return_bulk}"), select="stock"),
    _outcome(_bulk, "custody_write_off", "return_bulk", {"writtenOff": 1, "missing": 1, "notes": "Lost"}),
    _outcome(_bulk, "custody_write_off_replay", "return_bulk",
             {"writtenOff": 1, "missing": 1, "notes": "Lost"}, command="custody_write_off"),
    contract("returns.bulk_after_write_off", "Read stock after the custody write-off",
             J("GET", "/api/items/{return_bulk}"), select="stock"),
    contract("returns.bulk_write_off_evidence", "Read movements for the returned item",
             J("GET", "/api/transactions", query=lambda c: {"itemId": c["return_bulk"], **LIST})),
    _outcome(_bulk, "late_return", "return_bulk", {"returned": 1}),
    contract("returns.bulk_late_evidence", "Read the late return reconciliation",
             J("GET", "/api/orders/general/{bulk_outcomes}/reconciliations", query=LIST),
             select="[?outcome=returned_late]"),
    contract("returns.lot_fixture", "Create returnable lot stock at the receiving location",
             J("POST", "/api/items", lambda c: java_item(c, "Returnable lot", trackingMode="lot_tracked",
                                                         amount=4, bestBeforeDate=c.day(90)),
               capture={"return_lot": "id"})),
    contract("returns.lot_second", "Add a later lot to the same bin",
             J("POST", "/api/transactions", lambda c: {
                 "itemId": c["return_lot"], "quantityChanged": 3, "transactionType": "added",
                 "locationId": c["section"], "reason": "Additional lot", "idempotencyKey": c.key("return-lot-add"),
                 "newLot": {"lotNumber": c.sku("LATE"), "expiryDate": c.day(180), "status": "available"}})),
    contract("returns.lot_ids", "Capture lot identities in expiry order",
             J("GET", "/api/inventory-lots", query=lambda c: {"itemId": c["return_lot"], **LIST},
               capture={"return_early_lot": "[0].id", "return_late_lot": "[1].id"})),
    *_picked_up(_lot, "return_lot", 3),
    _outcome(_lot, "restore_original_lot", "return_lot", {"returned": 2, "damaged": 1}),
    contract("returns.lot_positions", "Read exact lot balances and damage at the receiving bin",
             J("GET", "/api/inventory-positions", query=lambda c: {"itemId": c["return_lot"], **LIST},
               capture={"return_early_position": "[?lotId={return_early_lot}].id",
                        "return_late_position": "[?lotId={return_late_lot}].id"}), unordered=("$",)),
    *_picked_up("split_lot_outcomes", "return_lot", 5),
    _outcome("split_lot_outcomes", "return_across_lots", "return_lot", {"returned": 4}),
    _outcome("split_lot_outcomes", "settle_last_issue", "return_lot", {"returned": 1}),
    contract("returns.split_lot_positions", "Repeated returns restore both original lot balances",
             J("GET", "/api/inventory-positions", query=lambda c: {"itemId": c["return_lot"], **LIST}), unordered=("$",)),
    contract("returns.serialized_fixture", "Create four runtime-tracked serialized assets",
             J("POST", "/api/items", lambda c: java_item(c, "Return generators", trackingMode="serialized",
                                                         amount=4, tracksRuntime=True, assetCodePrefix=c.sku("RET")),
               capture={"return_ser": "id"})),
    contract("returns.serialized_assets", "Read the serialized asset identities",
             J("GET", "/api/items/{return_ser}/assets", query=LIST,
               capture={**{f"return_asset{i}": f"[{i}].id" for i in range(4)},
                        "return_asset2_version": "[2].version"})),
    contract("returns.serialized_starting_meter", "Set a nonzero meter before issuing the asset",
             J("POST", "/api/items/{return_ser}/assets/{return_asset2}/runtime",
               lambda c: {"hours": 1, "expectedVersion": c["return_asset2_version"]})),
    *_picked_up(_serial, "return_ser", 4, tuple(f"return_asset{i}" for i in range(4))),
    _outcome(_serial, "summary_mismatch", "return_ser", {"returned": 1}, expect=400),
    _outcome(_serial, "reading_required", "return_ser", {"returned": 1},
             {"return_asset0": {"outcome": "returned_good"}}, expect=400),
    _outcome(_serial, "reading_cannot_decrease", "return_ser", {"returned": 1},
             {"return_asset2": {"outcome": "returned_good", "operatingHours": 0.5}}, expect=400),
    _outcome(_serial, "mark_asset_missing", "return_ser", {"missing": 1},
             {"return_asset0": {"outcome": "missing"}}),
    _outcome(_serial, "recover_missing_asset", "return_ser", {"returned": 1},
             {"return_asset0": {"outcome": "returned_good", "operatingHours": 2.5}}),
    contract("returns.serialized_pending_overlap", "Submit a serialized order return for review",
             J("POST", "/api/returns", lambda c: {"itemId": c["return_ser"], "quantity": 1,
                 "orderId": c[_serial], "assetInstanceId": c["return_asset1"]}, capture={"overlap": "id"})),
    _outcome(_serial, "return_pending_asset_as_damaged", "return_ser", {"damaged": 1, "notes": "Bent frame"},
             {"return_asset1": {"outcome": "returned_damaged", "operatingHours": 3}}),
    contract("returns.serialized_accept_stale", "Revalidation refuses an already reconciled asset",
             J("POST", "/api/returns/{overlap}/acknowledge", {"hoursRun": 0}, expect=409)),
    contract("returns.serialized_reject_stale", "Reject the overlapping submission after direct reconciliation",
             J("POST", "/api/returns/{overlap}/reject", {"notes": "Already reconciled"})),
    contract("returns.serialized_after_stale", "Read the asset after rejecting its stale submission",
             J("GET", "/api/items/{return_ser}/assets", query=LIST), select="[1].availabilityStatus"),
    contract("returns.serialized_pending_accept", "Submit another serialized order return",
             J("POST", "/api/returns", lambda c: {"itemId": c["return_ser"], "quantity": 1,
                 "orderId": c[_serial], "assetInstanceId": c["return_asset2"]}, capture={"ser_accept": "id"})),
    contract("returns.serialized_accept", "Accept an order asset return with a runtime reading",
             J("POST", "/api/returns/{ser_accept}/acknowledge", {"hoursRun": 4})),
    _outcome(_serial, "write_off_asset", "return_ser", {"writtenOff": 1, "notes": "Lost in transit"},
             {"return_asset3": {"outcome": "written_off"}}),
    contract("returns.serialized_runtime", "Read the accepted asset runtime entry",
             J("GET", "/api/items/{return_ser}/assets/{return_asset2}/runtime", query=LIST)),
    contract("returns.faction_asset_fixture", "Create an asset for faction return-all",
             J("POST", "/api/items", lambda c: java_item(c, "Faction return asset", trackingMode="serialized",
                                                         amount=2, assetCodePrefix=c.sku("FARET")),
               capture={"faction_return_item": "id"})),
    contract("returns.faction_asset_id", "Read the faction order asset's ID",
             J("GET", "/api/items/{faction_return_item}/assets", query=LIST, capture={"faction_return_asset": "[0].id", "faction_return_asset2": "[1].id"})),
    *_picked_up("faction_serialized", "faction_return_item", 2,
                ("faction_return_asset", "faction_return_asset2"), kind="faction"),
    contract("returns.faction_csv_partial", "Import a partial return for the picked-up serialized faction order",
             J("POST", "/api/csv-imports", _faction_csv_return, expect=202, capture={"faction_return_job": "id"})),
    contract("returns.faction_csv_result", "Read the serialized return import result",
             J("GET", "/api/csv-imports/{faction_return_job}", wait_for=_import_finished)),
    contract("returns.faction_csv_status", "Read the partially returned order",
             J("GET", "/api/orders/faction/{faction_serialized}"), ignore=("history[].id",)),
    contract("returns.faction_return_all", "Return the full serialized faction order",
             J("POST", "/api/orders/faction/{faction_serialized}/return-all",
               lambda c: {"idempotencyKey": c.key("faction-serialized-return-all")}), ignore=("history[].id",)),
    # Quarkus orders a handover's lines by insertion, and its pickup walks an unordered set of assignments.
    contract("returns.faction_handover_assets", "Read the picked-up and returned asset on each handover",
             J("GET", "/api/orders/faction/{faction_serialized}/handovers", query=LIST), unordered=("lines",)),
]
