"""CSV import/export and offline sync replay."""

from .common import CATEGORY, J, case, contract, same


def _java_plan(c):
    empty = {k: [] for k in ("parsedAssemblies", "parsedEvents", "parsedOrders", "parsedGeneralOrders",
                             "parsedReturns", "parsedCheckouts", "parsedOperations", "newFactions")}
    return {"commandId": c.key("csv"), "filename": f"{c.tag}.csv", "timezone": "Europe/Berlin", "plan": {
        "tabType": "items", "updateExistingItems": False, "autoCreateLocations": False, **empty,
        "parsedItems": [{"index": 0, "status": "valid", "isExisting": False, "data": {
            "name": c.name("CSV straps"), "sku": c.sku("CSV-STRAPS"), "category": CATEGORY, "amount": 4,
            "storageLocation": c["section"], "trackingMode": "bulk", "inventoryRole": "returnable"}},
            {"index": 1, "status": "error", "statusMessage": "Name is missing", "data": {}}],
        "tabType": "combined",
        "parsedOperations": [{"index": 0, "status": "valid", "operation": "stock", "name": f"{c.tag}-csv-stock",
                              "data": {"itemId": f"@item:{c.sku('CSV-STRAPS')}", "transactionType": "added",
                                       "quantityChanged": 2, "reason": "CSV top-up",
                                       "locationId": f"@location:{c['section_code']}"}}]}}


def _java_sync(c, key, **extra):
    return {"actions": [{"idempotencyKey": c.key(key), "type": "transaction", "localTimestamp": c.at(),
                         "deviceId": f"{c.tag}-device", "retryCount": 0, "payload": {
                             "itemId": c["item_bulk"], "transactionType": "added", "quantityChanged": 1,
                             "reason": "offline", "locationId": c["section"], "idempotencyKey": c.key(key)}, **extra}]}


def _bad_sync(c):
    batch = _java_sync(c, "sync-bad")
    batch["actions"][0]["payload"].update({
        "quantityChanged": -100_000, "transactionType": "adjusted",
    })
    return batch


def _queued(c, key, kind, payload):
    """One queued offline command of another type than a stock movement."""
    return {"actions": [{"idempotencyKey": c.key(key), "type": kind, "localTimestamp": c.at(),
                         "deviceId": f"{c.tag}-device", "retryCount": 0, "payload": payload}]}


def _queued_damage(c, key, **payload):
    return _queued(c, key, "damage.create", {
        "itemId": c["item_bulk"], "amount": 1, "description": f"{c.tag} {key}", "severity": "low",
        "safetyImpact": False, "occurredAt": c.at(), "positionId": c["bulk_position"], **payload})


def _import_finished(body):
    return isinstance(body, dict) and body.get("status") in {"completed", "failed", "cancelled"}


CASES = [
    contract("csv.upload", "Start an import job",
             J("POST", "/api/csv-imports", _java_plan, capture={"csv_job": "id"}, expect=202)),
    contract("csv.upload_again", "The same command returns the same job",
             J("POST", "/api/csv-imports", _java_plan, expect=202),
             ignore=("status", "updatedAt", "updated", "processedRows", "processedSteps", "cursor")),
    contract("csv.upload_invalid", "An unknown import type is rejected",
             J("POST", "/api/csv-imports", lambda c: {**_java_plan(c), "commandId": c.key("csv-bad"),
                                                      "plan": {**_java_plan(c)["plan"], "tabType": "people"}},
               expect=400)),
    contract("csv.job", "Import job state",
             J("GET", "/api/csv-imports/{csv_job}", wait_for=_import_finished)),
    contract("csv.recent", "Recent import jobs", J("GET", "/api/csv-imports"), select="[?filename~={tag}]"),
    contract("sync.replay", "Replay one queued stock adjustment", J("POST", "/api/sync", lambda c: _java_sync(c, "sync-1"))),
    contract("sync.replay_again", "The same command applies once", J("POST", "/api/sync", lambda c: _java_sync(c, "sync-1"))),
    contract("sync.after", "Balance after replay", J("GET", "/api/items/{item_bulk}")),
    contract("sync.conflict", "A rejected command is reported without applying it", J("POST", "/api/sync", lambda c: _bad_sync(c), capture={"sync_failed": "results[0].idempotencyKey"})),
    case("sync.audit", "Sync audit (staff)",
         J("GET", "/api/sync/audit", query={"page": 0, "size": 50}, capture={"sync_audit": "[?commandId={sync_failed}].commandId"}),
         same(J("GET", "/api/sync/audit", query={"page": 0, "size": 50},
                capture={"sync_audit": "[?commandId={sync_failed}].commandId"})),
         fields={"failed": ("[?commandId={sync_failed}].syncStatus", "[?commandId={sync_failed}].syncStatus")}),
    contract("sync.audit_mine", "Own sync audit", J("GET", "/api/sync/audit/mine", query={"page": 0, "size": 50})),
    contract("sync.audit_context", "Server context of a sync entry", J("GET", "/api/sync/{sync_audit}/context"),
             select="command"),
    case("sync.audit_context_item", "The context carries the item's current state",
         J("GET", "/api/sync/{sync_audit}/context"), same(J("GET", "/api/sync/{sync_audit}/context")),
         fields={"keys": ("keys($)", "keys($)"), "onHand": ("item.stock.onHand", "item.stock.onHand")}),
    case("sync.correction", "Correct the failed command with a linked command",
         J("POST", "/api/sync", lambda c: _java_sync(c, "sync-fix", supersedes=c["sync_failed"],
                                                     resolutionNote="corrected quantity")),
         same(J("POST", "/api/sync", lambda c: _java_sync(c, "sync-fix", supersedes=c["sync_failed"],
                                                          resolutionNote="corrected quantity"))),
         fields={"status": ("results[0].status", "results[0].status")}),
    case("sync.correction_twice", "A second correction of the same failure conflicts",
         J("POST", "/api/sync", lambda c: _java_sync(c, "sync-fix-2", supersedes=c["sync_failed"],
                                                     resolutionNote="again")),
         same(J("POST", "/api/sync", lambda c: _java_sync(c, "sync-fix-2", supersedes=c["sync_failed"],
                                                          resolutionNote="again"))),
         fields={"status": ("results[0].status", "results[0].status")}),
    case("sync.correction_without_note", "A correction needs a resolution note",
         J("POST", "/api/sync", lambda c: _java_sync(c, "sync-fix-3", supersedes=c["sync_failed"])),
         same(J("POST", "/api/sync", lambda c: _java_sync(c, "sync-fix-3", supersedes=c["sync_failed"]))),
         fields={"status": ("results[0].status", "results[0].status"), "error": ("results[0].error", "results[0].error")}),
    # Queued commands of the other offline types run the same domain operations as their online requests.
    contract("sync.damage", "Replay a queued damage report", J("POST", "/api/sync", lambda c: _queued_damage(c, "sync-damage"))),
    contract("sync.damage_invalid", "A queued report that does not decode is rejected",
             J("POST", "/api/sync", lambda c: _queued_damage(c, "sync-damage-bad", amount="many"))),
    contract("sync.order_create", "Replay a queued general order",
             J("POST", "/api/sync", lambda c: _queued(c, "sync-order", "order.create", {
                 "kind": "general", "name": c.name("Sync order"), "purpose": "Offline", "eventOccurrenceId": None,
                 "requestedQuantities": {c["item_bulk"]: 1}}), capture={"sync_order": "results[0].entity.id"}),
             ignore=("history[].id",)),
    contract("sync.order_submit", "Replay a queued order transition",
             J("POST", "/api/sync", lambda c: _queued(c, "sync-order-submit", "order.transition", {
                 "orderId": c["sync_order"], "status": "submitted", "notes": "offline"})),
             ignore=("history[].id",)),
    contract("sync.order_unknown_status", "A queued transition to an unknown state is rejected",
             J("POST", "/api/sync", lambda c: _queued(c, "sync-order-fly", "order.transition", {
                 "orderId": c["sync_order"], "status": "flying"}))),
    contract("sync.order_prepare", "Replay a queued order preparation",
             J("POST", "/api/sync", lambda c: _queued(c, "sync-order-prepare", "order.prepare", {
                 "orderId": c["sync_order"], "input": {"preparedQuantities": {c["item_bulk"]: 1}}})),
             ignore=("history[].id",)),
    contract("sync.transfer_setup", "Request a transfer for an offline receipt",
             J("POST", "/api/transfers", lambda c: {
                 "sourceLocationId": c["section"], "destinationLocationId": c["place"],
                 "idempotencyKey": c.key("sync-transfer"), "notes": c.tag,
                 "lines": [{"itemId": c["item_bulk"], "quantity": 1}]},
               capture={"sync_transfer": "id", "sync_transfer_line": "lines[0].id"}, expect=201),
             ignore=("transferNumber",)),
    contract("sync.transfer_dispatch", "Dispatch it",
             J("POST", "/api/transfers/{sync_transfer}/dispatch", lambda c: {"idempotencyKey": c.key("sync-dispatch")}),
             ignore=("transferNumber",)),
    contract("sync.transfer_receive", "Replay a queued transfer receipt",
             J("POST", "/api/sync", lambda c: _queued(c, "sync-receive", "transfer.receive", {
                 "transferId": c["sync_transfer"], "input": {"notes": "offline", "lines": [
                     {"transferLineId": c["sync_transfer_line"], "receivedQuantity": 1, "discrepancyQuantity": 0}]}})),
             ignore=("transferNumber",)),
    contract("sync.audit_mine_after", "Own sync audit after the correction",
             J("GET", "/api/sync/audit/mine", query={"page": 0, "size": 50}),
             select="[?deviceId~={tag}]", ignore=("serverResult",)),
]

RUST_ONLY = []
