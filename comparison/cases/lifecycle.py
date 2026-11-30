"""Damage reports, repair cases, maintenance schedules, inspections and category defaults."""

from .common import CATEGORY, LIST, J, case, contract, same

_DAMAGE = {"status": ("status", "status"), "amount": ("amount", "quantity"),
           "repaired": ("repairedAmount", "repaired"), "writtenOff": ("writtenOffAmount", "writtenOff")}


def _java_damage(c, key, amount):
    return {"itemId": c["item_bulk"], "amount": amount, "description": f"{c.tag} {key}", "severity": "medium",
            "idempotencyKey": c.key(key), "safetyImpact": False, "occurredAt": c.at(), "positionId": c["bulk_position"]}


def _schedule_java(c, **extra):
    return {"itemId": c["item_bulk"], "maintenanceType": "dguv_v3", "intervalType": "date", "intervalValue": 365,
            "nextDueAt": c.at(days=30), "warningWindow": 14, "requiredChecklist": "Visual check",
            "checkoutBlocking": False, **extra}


CASES = [
    # Damage with quick resolution.
    contract("damage.create", "Report 3 damaged radios",
             J("POST", "/api/damage-reports", lambda c: _java_damage(c, "damage-1", 3), capture={"damage": "id"})),
    contract("damage.create_replay", "Replaying the report returns it",
             J("POST", "/api/damage-reports", lambda c: _java_damage(c, "damage-1", 3))),
    contract("damage.create_invalid", "Item or kit, not both",
             J("POST", "/api/damage-reports", lambda c: {"itemId": c["item_bulk"], "assemblyId": c["assembly"],
                                                         "amount": 1, "description": "x", "severity": "low"}, expect=400)),
    case("damage.blocks_stock", "Damaged units are not available",
         J("GET", "/api/items/{item_bulk}"), same(J("GET", "/api/items/{item_bulk}")),
         fields={"damaged": ("stock.damaged", "stock.damaged"), "available": ("stock.available", "stock.available")}),
    contract("damage.repair_partial", "Repair 1 unit",
             J("PATCH", "/api/damage-reports/{damage}", lambda c: {"status": "repaired", "amount": 1, "notes": "Fixed connector", "idempotencyKey": c.key("dmg-repair")})),
    contract("damage.write_off_denied", "Warehouse crew cannot write off",
             J("PATCH", "/api/damage-reports/{damage}", lambda c: {"status": "written_off", "amount": 1, "notes": "x", "idempotencyKey": c.key("dmg-wo-denied")}, actor="warehouse", expect=403)),
    contract("damage.write_off", "Admin writes off 1 unit",
             J("PATCH", "/api/damage-reports/{damage}", lambda c: {"status": "written_off", "amount": 1, "notes": "Broken", "idempotencyKey": c.key("dmg-wo")})),
    contract("damage.too_much", "Cannot resolve more than unresolved",
             J("PATCH", "/api/damage-reports/{damage}", lambda c: {"status": "repaired", "amount": 5, "notes": "x", "idempotencyKey": c.key("dmg-too-much")}, expect=400)),
    contract("damage.list_open", "Open damage reports",
             J("GET", "/api/damage-reports", query={"search": "{tag}", "status": ["reported", "triaged",
                                                                                 "awaiting_repair", "in_review",
                                                                                 "in_repair"], **LIST})),
    contract("damage.list_history", "Damage history",
             J("GET", "/api/damage-reports", query={"search": "{tag}", "status": ["repaired", "verified",
                                                                                 "returned_to_service", "written_off",
                                                                                 "resolved"], **LIST})),
    # Tracked repair case.
    contract("damage.create_for_repair", "Report a unit for a tracked repair",
             J("POST", "/api/damage-reports", lambda c: _java_damage(c, "damage-2", 1), capture={"damage2": "id"})),
    contract("repairs.create", "Open a repair case",
         J("POST", "/api/repairs", lambda c: {"damageReportId": c["damage2"], "notes": "send to vendor"},
           capture={"repair": "id"}, expect=201)),
    *[contract(f"repairs.{stage}", f"Move repair to {target}",
         J("POST", "/api/repairs/{repair}/transitions", lambda c, target=target, extra=extra: {
             "status": target, "idempotencyKey": c.key(f"repair-{target}"), **extra}))
      for stage, target, extra in [
          ("triage", "triaged", {}), ("queue", "awaiting_repair", {}), ("start", "in_repair", {}),
          ("repaired", "repaired", {"amount": 1}), ("verify", "verified", {"verificationResult": "ok"}),
      ]],
    contract("damage.quick_resolution_blocked", "Quick resolution is blocked while a repair case exists",
             J("PATCH", "/api/damage-reports/{damage2}", lambda c: {"status": "repaired", "amount": 1, "notes": "x",
                                                                   "idempotencyKey": c.key("dmg2-quick")}, expect=409)),
    contract("repairs.release", "Release the verified quantity back to stock",
         J("POST", "/api/repairs/{repair}/transitions", lambda c: {
             "status": "returned_to_service", "idempotencyKey": c.key("repair-release")})),
    contract("repairs.list", "Repair cases of this run", J("GET", "/api/repairs", query=LIST),
         select="[?damageDescription~={tag}]"),
    # Maintenance schedules and inspections.
    contract("maintenance.schedule_create", "Create a yearly inspection plan",
             J("POST", "/api/maintenance-schedules", _schedule_java, capture={"schedule": "id"}, expect=201)),
    contract("maintenance.schedule_invalid", "Date plans need a due date",
             J("POST", "/api/maintenance-schedules", lambda c: _schedule_java(c, nextDueAt=None), expect=400)),
    contract("maintenance.schedule_update", "Make the plan checkout-blocking",
             J("PUT", "/api/maintenance-schedules/{schedule}", lambda c: _schedule_java(c, checkoutBlocking=True))),
    contract("maintenance.schedules", "Plans of the item",
             J("GET", "/api/maintenance-schedules", query=lambda c: {"itemId": c["item_bulk"], **LIST})),
    contract("maintenance.inspect_scheduled", "Record a passed inspection for the plan",
             J("POST", "/api/maintenance", lambda c: {"itemId": c["item_bulk"], "type": "dguv_v3", "performedAt": c.at(),
                                                      "result": "passed", "certificateNumber": f"{c.tag}-CERT",
                                                      "notes": "inspect", "scheduleId": c["schedule"]})),
    contract("maintenance.schedule_advanced", "The passed inspection moved the due date",
             J("GET", "/api/maintenance-schedules", query=lambda c: {"itemId": c["item_bulk"], **LIST})),
    contract("maintenance.inspect_unscheduled", "Record an inspection without a plan",
             J("POST", "/api/maintenance", lambda c: {"itemId": c["item_ser"], "assetInstanceId": c["asset1"],
                                                      "type": "generator_service", "performedAt": c.at(),
                                                      "result": "advisory", "operatingHours": 12, "notes": "service"})),
    contract("maintenance.records", "Inspection records",
             J("GET", "/api/maintenance", query=lambda c: {"itemId": c["item_bulk"], **LIST})),
    contract("maintenance.category_save", "Category default interval",
             J("PUT", "/api/category-maintenance", {"category": CATEGORY, "intervalDays": 180})),
    contract("maintenance.categories", "Category defaults", J("GET", "/api/category-maintenance"),
             select=f"[?category={CATEGORY}]"),
    contract("maintenance.category_clear", "Clear the category default",
             J("PUT", "/api/category-maintenance", {"category": CATEGORY, "intervalDays": 0})),
]

CLEANUP = [
    contract("maintenance.schedule_retire", "Retire the plan",
             J("DELETE", "/api/maintenance-schedules/{schedule}", expect=(200, 204))),
]
