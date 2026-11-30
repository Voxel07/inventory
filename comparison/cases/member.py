"""Member self-service: own custody, kept storage, requests and personal returns."""

from .common import LIST, J, contract


def _checkout(c):
    return {"itemId": c["item_ser"], "transactionType": "checkout", "quantityChanged": 1,
            "assetInstanceId": c["asset2"], "reason": "member custody", "idempotencyKey": c.key("member-out")}


CASES = [
    contract("member.checkout_for_member", "Check out an asset so the member has custody", J("POST", "/api/transactions", _checkout)),
    contract("member.custody", "Own custody", J("GET", "/api/member/custody", capture={"custody_key": "[0].key"})),
    contract("member.storage", "Items kept by me", J("GET", "/api/member/storage")),
    contract("member.assignment", "Assign a keeper to a storage place",
             J("PUT", "/api/member/assignments/{place}", lambda c: {"userId": c.get("me")})),
    contract("member.storage_assigned", "Kept storage after the assignment",
             J("GET", "/api/member/storage"), select="[?name~={tag}]"),
    contract("member.request_unheld", "Request for equipment the member neither holds nor keeps",
             J("POST", "/api/member/requests", lambda c: {
                 "itemId": c["item_cons"], "kind": "pickup", "quantity": 1, "notes": f"{c.tag} pickup",
                 "commandId": c.key("member-request-unheld")}, expect=(200, 403))),
    contract("member.request_create", "Request a pickup of the asset in custody",
             J("POST", "/api/member/requests", lambda c: {
                 "itemId": c["item_ser"], "assetId": c["asset2"], "kind": "pickup", "quantity": 1,
                 "notes": f"{c.tag} pickup", "commandId": c.key("member-request")})),
    contract("member.request_replay", "Replaying the request command returns the same request",
             J("POST", "/api/member/requests", lambda c: {
                 "itemId": c["item_ser"], "assetId": c["asset2"], "kind": "pickup", "quantity": 1,
                 "notes": f"{c.tag} pickup", "commandId": c.key("member-request")})),
    contract("member.requests", "Member requests",
             J("GET", "/api/member/requests", query=LIST, capture={"member_request": "[?item^={tag}].id",
                                                                   "member_request_rev": "[?item^={tag}].revision"}),
             select="[?item~={tag}]"),
    contract("member.request_decide", "Answer the request",
             J("POST", "/api/member/requests/{member_request}", lambda c: {
                 "revision": c["member_request_rev"], "response": "Collect at the gate", "resolved": True})),
    contract("member.request_decide_stale", "A resolved request cannot be answered again",
             J("POST", "/api/member/requests/{member_request}", lambda c: {
                 "revision": c["member_request_rev"], "response": "Again", "resolved": True}, expect=409)),
    contract("member.return", "Submit a personal return",
             J("POST", "/api/member/returns", lambda c: {
                 "custodyKey": c["custody_key"], "quantity": 1, "notes": "member return",
                 "commandId": c.key("member-return")})),
    contract("member.return_replay", "Replaying the return command returns the same submission",
             J("POST", "/api/member/returns", lambda c: {
                 "custodyKey": c["custody_key"], "quantity": 1, "notes": "member return",
                 "commandId": c.key("member-return")})),
]
