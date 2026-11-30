"""Serialized assets. Rust implements the Quarkus asset routes except relocate, condition, recode and write-off."""

from .common import J, R, contract, rust_only

_ASSETS = {"asset1": "[0].id", "asset1_code": "[0].assetCode", "asset1_version": "[0].version",
           "asset2": "[1].id", "asset2_version": "[1].version"}


def refresh(label):
    """Re-read assets so optimistic-lock versions are current before the next change."""
    return contract(f"assets.refresh_{label}", f"Re-read assets ({label})",
                    J("GET", "/api/items/{item_ser}/assets", query={"page": 0, "size": 100}, capture=_ASSETS))


def _version(var):
    return lambda c: c[f"{var}_version"]


CASES = [
    refresh("initial"),
    contract("assets.by_code", "Resolve an asset code", J("GET", "/api/assets/by-code/{asset1_code}")),
    contract("assets.by_code_unknown", "Unknown asset code is 404",
             J("GET", "/api/assets/by-code/{=NO-SUCH-ASSET}", expect=404)),
    contract("assets.inventory_assets", "Assets at a location",
             J("GET", "/api/inventory-assets", query={"itemId": "{item_ser}", "locationId": "{section}"})),
    contract("assets.create", "Register one more asset",
             J("POST", "/api/items/{item_ser}/assets", lambda c: {
                 "assetCode": c.sku("GEN-NEW"), "currentLocationId": c["section"], "conditionStatus": "good",
                 "serialNumber": "SN-0", "manufacturer": "Acme", "model": "G1", "purchaseDate": c.day(-30),
                 "purchasePrice": 499.99, "replacementValue": 650},
               capture={"asset_new": "id", "asset_new_version": "version"})),
    contract("assets.create_duplicate", "Asset codes are unique",
             J("POST", "/api/items/{item_ser}/assets", lambda c: {"assetCode": c.sku("GEN-NEW")}, expect=409)),
    contract("assets.update", "Edit asset metadata",
             J("PATCH", "/api/items/{item_ser}/assets/{asset_new}", lambda c: {
                 "assetCode": c.sku("GEN-NEW"), "serialNumber": "SN-1", "notes": "edited",
                 "expectedVersion": c["asset_new_version"]}, capture={"asset_new_version": "version"})),
    contract("assets.update_stale", "A stale version is rejected",
             J("PATCH", "/api/items/{item_ser}/assets/{asset_new}", lambda c: {
                 "assetCode": c.sku("GEN-NEW"), "serialNumber": "SN-2", "expectedVersion": 0}, expect=409)),
    contract("assets.runtime_log", "Book operating hours",
             J("POST", "/api/items/{item_ser}/assets/{asset1}/runtime", lambda c: {
                 "hours": 2.5, "notes": "test run", "expectedVersion": c["asset1_version"]})),
    contract("assets.runtime_backwards", "Readings never go backwards",
             J("POST", "/api/items/{item_ser}/assets/{asset1}/runtime", lambda c: {
                 "reading": 1, "notes": "rollback", "expectedVersion": c["asset1_version"] + 1}, expect=(400, 409))),
    contract("assets.runtime_asset", "Asset runtime history",
             J("GET", "/api/items/{item_ser}/assets/{asset1}/runtime", query={"page": 0, "size": 20})),
    contract("assets.runtime_item", "Item runtime history",
             J("GET", "/api/items/{item_ser}/runtime", query={"page": 0, "size": 20})),
    refresh("before_relocate"),
    contract("assets.relocate", "Move an asset to a shelf",
             J("POST", "/api/items/{item_ser}/assets/{asset1}/relocate", lambda c: {
             "locationId": c["place"], "expectedVersion": c["asset1_version"], "notes": "moved"})),
    refresh("before_condition"),
    contract("assets.condition", "Change asset condition",
             J("POST", "/api/items/{item_ser}/assets/{asset1}/condition", lambda c: {
             "conditionStatus": "fair", "expectedVersion": c["asset1_version"], "notes": "scratched"})),
    contract("assets.recode", "Recode assets",
             J("POST", "/api/items/{item_ser}/assets/recode", lambda c: {
             "codePrefix": c.sku("GENX"), "startNumber": 100, "assetIds": [c["asset_new"]]})),
    refresh("before_write_off"),
    contract("assets.write_off", "Write off an asset (admin)",
             J("POST", "/api/items/{item_ser}/assets/write-off", lambda c: {"assetIds": [c["asset_new"]]})),
    contract("assets.delete", "Retire an asset", J("DELETE", "/api/items/{item_ser}/assets/{asset_new}",
                                                   expect=(200, 204, 409))),
    refresh("after_delete"),
]

RUST_ONLY = [
    rust_only("assets.serialized_list", "Serialized item list (Rust test route)",
              R("GET", "/api/serialized-items", query={"search": "{tag}", "page": 0, "size": 50})),
    rust_only("assets.serialized_create", "Serialized item create (Rust test route)",
              R("POST", "/api/serialized-items", lambda c: {
                  "sku": c.sku("PILOT-SER"), "name": c.name("Pilot serialized"), "category": "Pilot",
                  "locationId": c["section"], "initialQuantity": 1, "idempotencyKey": c.key("pilot-ser")})),
]

HEALTH = [contract("platform.health", "Readiness probe (status only)", J("GET", "/q/health/ready"))]
