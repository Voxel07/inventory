"""Stock movements, positions, lots and custody. Rust implements the Quarkus transaction contract."""

from .common import LIST, J, R, contract, rust_only
from .assets import refresh


def _tx(c, key, item="item_bulk", kind="added", quantity=1, **extra):
    body = {"itemId": c[item], "transactionType": kind, "quantityChanged": quantity, "reason": f"{c.tag} {key}",
            "locationId": c["section"], "idempotencyKey": c.key(key)}
    body.update(extra)
    return body


CASES = [
    contract("stock.add", "Add 5 units at the section",
             J("POST", "/api/transactions", lambda c: _tx(c, "add", quantity=5), capture={"tx_add": "id"})),
    contract("stock.add_replay", "Replaying the same command applies once",
             J("POST", "/api/transactions", lambda c: _tx(c, "add", quantity=5))),
    contract("stock.add_conflicting_replay", "A reused command key returns the recorded movement",
             J("POST", "/api/transactions", lambda c: _tx(c, "add", quantity=6))),
    contract("stock.checkout_bulk", "Check out 3 radios for general use",
             J("POST", "/api/transactions", lambda c: _tx(c, "remove", kind="checkout", quantity=3),
               capture={"tx_last": "id"})),
    contract("stock.checkout_too_much", "Cannot take more than is available",
             J("POST", "/api/transactions", lambda c: _tx(c, "remove-all", kind="checkout", quantity=10_000),
               expect=(400, 409))),
    contract("stock.negative_quantity", "Quantities are positive; the type gives the direction",
             J("POST", "/api/transactions", lambda c: _tx(c, "negative", kind="adjusted", quantity=-3), expect=400)),
    contract("stock.zero_quantity", "A zero quantity is rejected",
             J("POST", "/api/transactions", lambda c: _tx(c, "zero", quantity=0), expect=400)),
    contract("stock.item_after_adjustments", "Balance after adding 5 and checking out 3",
             J("GET", "/api/items/{item_bulk}")),
    contract("stock.reversal", "Reverse the latest direct movement (admin)",
             J("POST", "/api/transactions/{tx_last}/reversal", lambda c: {"commandId": c.key("reverse"),
                                                                          "reason": "comparison reversal"})),
    contract("stock.reversal_again", "A reversed movement cannot be reversed twice",
             J("POST", "/api/transactions/{tx_last}/reversal", lambda c: {"commandId": c.key("reverse-2"),
                                                                          "reason": "again"}, expect=409)),
    contract("stock.batch", "Post several transactions in one batch",
             J("POST", "/api/transactions/batch", lambda c: [_tx(c, "batch-1", quantity=1),
                                                             _tx(c, "batch-2", quantity=1)])),
    contract("stock.history", "Movement history for the item",
             J("GET", "/api/transactions", query=lambda c: {"itemId": c["item_bulk"], **LIST})),
    contract("stock.history_filters", "Movement history by type and date",
             J("GET", "/api/transactions", query=lambda c: {"transactionType": "added", "startDate": c.day(-1),
                                                            "endDate": c.day(1), "search": c.tag, **LIST})),
    contract("stock.positions", "Stock positions of an item",
             J("GET", "/api/inventory-positions", query=lambda c: {"itemId": c["item_bulk"], **LIST},
               capture={"bulk_position": "[?locationId={section}].id"})),
    contract("stock.positions_location", "Stock positions at a location",
             J("GET", "/api/inventory-positions", query=lambda c: {"locationId": c["section"], **LIST})),
    # Direct checkout of a consumable and restock of the unused part.
    contract("stock.checkout_consumable", "Issue 4 consumables for general use",
             J("POST", "/api/transactions", lambda c: _tx(c, "issue-cons", item="item_cons", kind="checkout",
                                                         quantity=4), capture={"tx_issue": "id"})),
    contract("stock.restockable", "Checkouts that can be restocked",
             J("GET", "/api/transactions/restockable", query={"itemId": "{item_cons}"})),
    contract("stock.restock", "Restock 1 unused consumable",
             J("POST", "/api/transactions/{tx_issue}/restock", lambda c: {
                 "quantity": 1, "idempotencyKey": c.key("restock"), "locationId": c["section"]})),
    contract("stock.restock_replay", "Replaying the restock returns the first result",
             J("POST", "/api/transactions/{tx_issue}/restock", lambda c: {
                 "quantity": 1, "idempotencyKey": c.key("restock"), "locationId": c["section"]})),
    contract("stock.restock_too_much", "Cannot restock more than was issued",
             J("POST", "/api/transactions/{tx_issue}/restock", lambda c: {
                 "quantity": 10, "idempotencyKey": c.key("restock-2"), "locationId": c["section"]}, expect=400)),
    contract("stock.restockable_after", "Remaining restockable quantity",
             J("GET", "/api/transactions/restockable", query={"itemId": "{item_cons}"})),
    # Serialized direct checkout and check-in.
    refresh("before_checkout"),
    contract("stock.checkout_asset", "Check out one serialized asset",
             J("POST", "/api/transactions", lambda c: _tx(c, "asset-out", item="item_ser", kind="checkout",
                                                         assetInstanceId=c["asset2"], locationId=None))),
    contract("stock.checkout_asset_twice", "An asset in custody cannot be checked out again",
             J("POST", "/api/transactions", lambda c: _tx(c, "asset-out-2", item="item_ser", kind="checkout",
                                                         assetInstanceId=c["asset2"], locationId=None),
               expect=(400, 409))),
    contract("stock.custody", "Outstanding custody (this run's rows)", J("GET", "/api/custody-balances"),
             select="[?name~={tag}]"),
    contract("stock.custody_mine", "Own custody balances", J("GET", "/api/custody-balances", query={"mine": True})),
    refresh("before_checkin"),
    contract("stock.checkin_asset", "Check the asset back in",
             J("POST", "/api/transactions", lambda c: _tx(c, "asset-in", item="item_ser", kind="checkin",
                                                         assetInstanceId=c["asset2"]))),
    # Lots and percentage consumables.
    contract("stock.lot_receive", "Add lot stock with expiry",
             J("POST", "/api/transactions", lambda c: _tx(c, "lot-add", item="item_lot", quantity=6,
                                                         newLot={"lotNumber": f"{c.tag}-L1", "expiryDate": c.day(90),
                                                                 "status": "available"}))),
    contract("stock.lots", "List lots",
             J("GET", "/api/inventory-lots", query=lambda c: {"itemId": c["item_lot"], **LIST},
               capture={"lot": "[0].id"})),
    contract("stock.lot_hold", "Put a lot on hold",
             J("PUT", "/api/inventory-lots/{lot}", lambda c: {"lotNumber": f"{c.tag}-L1", "expiryDate": c.day(90),
                                                              "status": "hold"})),
    contract("stock.percentage_use", "Issue 56% of a canister",
             J("POST", "/api/transactions", lambda c: _tx(c, "pct-use", item="item_pct", kind="checkout",
                                                         quantity=56))),
    contract("stock.percentage_item", "Remaining percentage stock", J("GET", "/api/items/{item_pct}")),
]

RUST_ONLY = [
    rust_only("stock.adjustments", "Adjustment list (Rust test route)", R("GET", "/api/items/{item_bulk}/adjustments")),
]
