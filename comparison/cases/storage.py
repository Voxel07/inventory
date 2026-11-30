"""Storage tree. Rust implements the Quarkus location contract, so requests are identical."""

from .common import CATEGORY, LIST, J, contract


def _create(var, name, code, parent=None):
    return contract(f"storage.create_{var}", f"Create {name}",
                    J("POST", "/api/storage-locations", lambda c: {
                        "name": c.name(name), "code": code(c) if callable(code) else code,
                        "parentLocationId": c[parent] if parent else None,
                        "privateResource": False}, capture={var: "id", f"{var}_code": "fullCode"}))


CASES = [
    # Top-level codes are unique across runs, so the site uses the run tag.
    _create("site", "Site", lambda c: c.tag.upper()),
    _create("section", "Section", "SE", "site"),
    _create("place", "Shelf", "R1", "section"),
    _create("place2", "Shelf two", "R2", "section"),
    contract("storage.create_duplicate_code", "Sibling codes must be unique",
             J("POST", "/api/storage-locations", lambda c: {"name": c.name("Shelf clash"), "code": "R1",
                                                            "parentLocationId": c["section"]}, expect=(400, 409))),
    contract("storage.create_derived_code", "A missing code is derived from the name",
             J("POST", "/api/storage-locations", lambda c: {"name": "Regal 7", "parentLocationId": c["section"]},
               capture={"place_derived": "id"})),
    contract("storage.create_stock_in_site_rejected", "A site cannot hold stock",
             J("POST", "/api/items", lambda c: {"name": c.name("Site stock"), "sku": c.sku("SITE"),
                                                "category": CATEGORY, "amount": 1, "storageLocation": c["site"]},
               expect=(400, 409))),
    contract("storage.list", "List the run's locations",
             J("GET", "/api/storage-locations", query={"search": "{tag}", **LIST})),
    contract("storage.list_subtree", "List one subtree",
             J("GET", "/api/storage-locations", query={"subtreeId": "{site}", **LIST})),
    contract("storage.get", "Read one location", J("GET", "/api/storage-locations/{section}")),
    contract("storage.get_place", "Read a nested place", J("GET", "/api/storage-locations/{place}")),
    contract("storage.rename", "Rename a storage place",
             J("PATCH", "/api/storage-locations/{place2}", lambda c: {
                 "name": c.name("Shelf two renamed"), "code": "R2", "parentLocationId": c["section"]})),
    contract("storage.map", "Store map coordinates and an outline",
             J("PATCH", "/api/storage-locations/{site}", lambda c: {
                 "name": c.name("Site"), "code": c.tag.upper(), "latitude": 52.37899, "longitude": 11.82328, "mapZoom": 18,
                 "mapOutline": [[52.379, 11.823], [52.379, 11.824], [52.378, 11.824]]})),
    contract("storage.cycle_rejected", "A location cannot move below its own child",
             J("PATCH", "/api/storage-locations/{section}", lambda c: {
                 "name": c.name("Section"), "code": "SE", "parentLocationId": c["place"]}, expect=(400, 409))),
    contract("storage.structure", "Save a structure with generated places",
             J("PUT", "/api/storage-locations/structure", lambda c: {
                 "id": c["site"], "name": c.name("Site"), "sections": [
                     {"id": c["section"], "name": c.name("Section"),
                      "children": [{"name": f"Regal 9 {c.tag}", "code": "R9",
                                    "children": [{"name": "Fach 1", "code": "F1"}, {"name": "Fach 2", "code": "F2"}]}]},
                     {"name": c.name("Section B"), "code": "SB", "map": {"latitude": 52.379, "longitude": 11.823}}]})),
]

CLEANUP = [
    contract("storage.retire_parent_rejected", "A location with active children cannot be retired",
             J("DELETE", "/api/storage-locations/{section}", expect=(400, 409))),
    contract("storage.retire_place2", "Retire an empty storage place",
             J("DELETE", "/api/storage-locations/{place2}", expect=(200, 204))),
    contract("storage.get_retired", "A retired place is still readable but inactive",
             J("GET", "/api/storage-locations/{place2}", expect=(200, 404))),
]

RUST_ONLY = [
]
