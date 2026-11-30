from .common import LIST, J, contract


def _create(var, blind=True):
    return contract(f"counts.create_{var}", "Create a blind count for the shelf",
                    J("POST", "/api/inventory-counts", lambda c: {"locationId": c["place"], "itemId": c["item_bulk"],
                                                                   "blindCount": blind, "notes": c.tag},
                      capture={var: "id", f"{var}_line": "lines[0].id"}, expect=(200, 201)))


CASES = [
    _create("count"),
    contract("counts.create_empty", "A scope without inventory is rejected",
             J("POST", "/api/inventory-counts", lambda c: {"locationId": c["place2"], "itemId": c["item_ser"]},
               expect=409)),
    contract("counts.start", "Start counting (already counting)",
             J("POST", "/api/inventory-counts/{count}/start", {"notes": "start"}, capture={"count_line": "lines[0].id"})),
    contract("counts.submit", "Submit 2 where 3 are expected",
             J("POST", "/api/inventory-counts/{count}/submit", lambda c: {"lines": [{"lineId": c["count_line"], "quantity": 2}]})),
    contract("counts.submit_again", "A counted session cannot be counted again",
             J("POST", "/api/inventory-counts/{count}/submit", lambda c: {"lines": [{"lineId": c["count_line"], "quantity": 2}]},
               expect=409)),
    contract("counts.recount", "Recount confirms 2",
             J("POST", "/api/inventory-counts/{count}/recount", lambda c: {"lines": [{"lineId": c["count_line"], "quantity": 2}]})),
    contract("counts.approve_self_denied", "The counting admin cannot approve their own variance",
             J("POST", "/api/inventory-counts/{count}/approve", {"notes": "self"}, expect=(403, 409))),
    contract("counts.approve", "A different admin approves",
             J("POST", "/api/inventory-counts/{count}/approve", {"notes": "ok"}, actor="admin2")),
    contract("counts.post", "Post the adjustment", J("POST", "/api/inventory-counts/{count}/post", {"notes": "post"})),
    contract("counts.post_again", "Posting is idempotent", J("POST", "/api/inventory-counts/{count}/post")),
    _create("count2"),
    contract("counts.cancel", "Cancel a count", J("POST", "/api/inventory-counts/{count2}/cancel", {"notes": "cancel"})),
    contract("counts.list", "Counts of this run", J("GET", "/api/inventory-counts", query={"search": "{tag}", **LIST})),
    contract("counts.list_open", "Open counts",
             J("GET", "/api/inventory-counts", query={"search": "{tag}", "status": "open", **LIST})),
]

RUST_ONLY = []
