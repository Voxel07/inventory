from .common import LIST, J, R, case, contract, rust_only, same

_IGNORE = ("transferNumber",)


def _create(var, key, quantity):
    return contract(f"transfers.create_{var}", f"Request a transfer of {quantity} units",
                    J("POST", "/api/transfers", lambda c: {
                        "sourceLocationId": c["section"], "destinationLocationId": c["place"],
                        "idempotencyKey": c.key(key), "notes": c.tag,
                        "lines": [{"itemId": c["item_bulk"], "quantity": quantity}]},
                      capture={var: "id", f"{var}_line": "lines[0].id"}, expect=201),
                    ignore=_IGNORE)


CASES = [
    _create("transfer", "transfer-a", 4),
    contract("transfers.dispatch", "Dispatch into transit",
             J("POST", "/api/transfers/{transfer}/dispatch", lambda c: {"idempotencyKey": c.key("dispatch")}),
             ignore=_IGNORE),
    case("transfers.in_transit_stock", "Units in transit are not on hand",
         J("GET", "/api/items/{item_bulk}"), same(J("GET", "/api/items/{item_bulk}")),
         fields={"inTransit": ("stock.inTransit", "stock.inTransit"), "onHand": ("stock.onHand", "stock.onHand")}),
    contract("transfers.receive", "Receive 3, report 1 missing",
             J("POST", "/api/transfers/{transfer}/receive", lambda c: {
                 "idempotencyKey": c.key("receive"), "notes": "partial",
                 "lines": [{"transferLineId": c["transfer_line"], "receivedQuantity": 3,
                            "discrepancyQuantity": 1, "discrepancyNotes": "lost"}]}),
             ignore=_IGNORE),
    _create("transfer2", "transfer-b", 1),
    contract("transfers.cancel", "Cancel before dispatch",
             J("POST", "/api/transfers/{transfer2}/cancel", lambda c: {"idempotencyKey": c.key("cancel")}),
             ignore=_IGNORE),
    contract("transfers.list", "Transfers of this run", J("GET", "/api/transfers", query={"search": "{tag}", **LIST}),
             ignore=_IGNORE),
    contract("transfers.list_open", "Open transfers",
             J("GET", "/api/transfers", query={"search": "{tag}", "status": "open", **LIST}), ignore=_IGNORE),
    contract("transfers.list_received", "Received transfers",
             J("GET", "/api/transfers", query={"search": "{tag}", "status": "received", **LIST}), ignore=_IGNORE),
    contract("transfers.list_cancelled", "Cancelled transfers",
             J("GET", "/api/transfers", query={"search": "{tag}", "status": "cancelled", **LIST}), ignore=_IGNORE),
]

RUST_ONLY = [rust_only("transfers.get", "Read one transfer", R("GET", "/api/transfers/{transfer}"))]
