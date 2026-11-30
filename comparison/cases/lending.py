"""External-provider equipment: profiles, consent commitments and loan/rental agreements.

The provider item, its commitment and the loan are separate records. Collection and return are
evidenced by fully received transfers from and back to the agreed provider location.
"""

from .common import LIST, J, contract


def _transfer(case_id, title, source, destination, key, capture):
    return [
        contract(f"loans.{case_id}", title,
                 J("POST", "/api/transfers", lambda c: {
                     "sourceLocationId": c[source], "destinationLocationId": c[destination], "idempotencyKey": c.key(key),
                     "lines": [{"itemId": c["item_ext"], "quantity": 2}]},
                   capture={capture: "id", f"{capture}_line": "lines[0].id"}, expect=201),
                 ignore=("transferNumber",)),
        contract(f"loans.{case_id}_dispatch", f"{title}: dispatch",
                 J("POST", f"/api/transfers/{{{capture}}}/dispatch", lambda c: {"idempotencyKey": c.key(key + "-out")}),
                 ignore=("transferNumber", "dispatchedAt")),
        contract(f"loans.{case_id}_receive", f"{title}: receive in full",
                 J("POST", f"/api/transfers/{{{capture}}}/receive", lambda c: {
                     "idempotencyKey": c.key(key + "-in"), "lines": [{
                         "transferLineId": c[f"{capture}_line"], "receivedQuantity": 2, "discrepancyQuantity": 0}]}),
                 ignore=("transferNumber", "dispatchedAt", "receivedAt")),
    ]


CASES = [
    contract("equipment.get", "Equipment profile",
             J("GET", "/api/items/{item_ext}/equipment", capture={"ext_rev": "revision"})),
    contract("equipment.update_invalid", "External equipment needs an owner",
             J("PUT", "/api/items/{item_ext}/equipment", lambda c: {
                 "ownershipType": "external", "ownerName": None, "availabilityPolicy": "commitment_required",
                 "revision": c.get("ext_rev", 0), "reason": "comparison"}, expect=400)),
    contract("equipment.update", "Mark as externally owned with consent required",
             J("PUT", "/api/items/{item_ext}/equipment", lambda c: {
                 "ownershipType": "external", "ownerName": "Rental Co", "keeperName": None, "keeperContact": None,
                 "availabilityPolicy": "commitment_required", "revision": c.get("ext_rev", 0), "reason": "comparison"},
               capture={"ext_rev": "revision"})),
    contract("equipment.update_stale", "A stale revision is rejected",
             J("PUT", "/api/items/{item_ext}/equipment", {
                 "ownershipType": "external", "ownerName": "Rental Co", "availabilityPolicy": "commitment_required",
                 "revision": 0, "reason": "stale"}, expect=409)),
    contract("equipment.availability_before", "No commitment: nothing is available for the event",
             J("GET", "/api/equipment-availability", query={"eventId": "{event}"}), select="{item_ext}"),
    contract("equipment.commit_partial_event", "A commitment must cover the whole event",
             J("POST", "/api/items/{item_ext}/equipment/commitments", lambda c: {
                 "eventId": c["event"], "quantity": 2, "availableFrom": c.day(11), "availableUntil": c.day(13),
                 "returnDue": c.day(13), "pickupDetails": "Yard", "returnDetails": "Yard", "notes": "Too short",
                 "revision": c.get("ext_rev", 0)}, expect=400)),
    contract("equipment.commit", "Provider consents to lend 2 units for the event",
             J("POST", "/api/items/{item_ext}/equipment/commitments", lambda c: {
                 "eventId": c["event"], "quantity": 2, "availableFrom": c.day(0), "availableUntil": c.day(13),
                 "returnDue": c.day(14), "pickupDetails": "Yard", "returnDetails": "Yard", "notes": "Comparison consent",
                 "revision": c.get("ext_rev", 0)},
               capture={"commitment": "commitments[0].id", "ext_rev": "revision"})),
    contract("equipment.commit_overlap", "Overlapping commitments are rejected",
             J("POST", "/api/items/{item_ext}/equipment/commitments", lambda c: {
                 "eventId": c["event"], "quantity": 1, "availableFrom": c.day(1), "availableUntil": c.day(13),
                 "returnDue": c.day(14), "pickupDetails": "Yard", "returnDetails": "Yard", "notes": "Second offer",
                 "revision": c.get("ext_rev", 0)}, expect=409)),
    contract("equipment.availability", "Equipment availability for the event",
             J("GET", "/api/equipment-availability", query={"eventId": "{event}"}), select="{item_ext}"),
    contract("loans.create", "Create a rental agreement",
             J("POST", "/api/loans", lambda c: {"commitmentId": c["commitment"], "providerLocationId": c["place2"],
                                                "kind": "rental", "provider": "Rental Co", "contact": "+49 1",
                                                "terms": "50 EUR/day"}, capture={"loan": "id", "loan_rev": "revision"}),
             ignore=("history",)),
    contract("loans.create_again", "A commitment has one arrangement",
             J("POST", "/api/loans", lambda c: {"commitmentId": c["commitment"], "providerLocationId": c["place2"],
                                                "kind": "rental", "provider": "Rental Co", "contact": "+49 1",
                                                "terms": "again"}, expect=409)),
    *_transfer("collect_transfer", "Transfer from the provider into the warehouse", "place2", "section", "loan-in",
               "loan_transfer"),
    contract("loans.collect", "Collect the rented units",
             J("POST", "/api/loans/{loan}/collect", lambda c: {"transferId": c["loan_transfer"],
                                                               "revision": c["loan_rev"], "notes": "collected"},
               capture={"loan_rev": "revision"}), ignore=("history",)),
    contract("loans.collect_again", "A transfer is recorded once",
             J("POST", "/api/loans/{loan}/collect", lambda c: {"transferId": c["loan_transfer"],
                                                               "revision": c["loan_rev"], "notes": "again"}, expect=409)),
    contract("loans.extend", "Extend the rental",
             J("POST", "/api/loans/{loan}/extend", lambda c: {"availableUntil": c.day(15), "returnDue": c.day(16),
                                                              "revision": c["loan_rev"], "reason": "event extended"},
               capture={"loan_rev": "revision"}), ignore=("history",)),
    contract("equipment.cancel_held", "Collected units must go back before cancellation",
             J("POST", "/api/items/{item_ext}/equipment/commitments/{commitment}/cancel", lambda c: {
                 "revision": c.get("ext_rev", 0) + 3, "reason": "comparison"}, expect=409)),
    *_transfer("return_transfer", "Transfer back to the provider", "section", "place2", "loan-out", "loan_back"),
    contract("loans.return", "Give the units back",
             J("POST", "/api/loans/{loan}/return", lambda c: {"transferId": c["loan_back"],
                                                              "revision": c["loan_rev"], "notes": "returned"}),
             ignore=("history",)),
    contract("loans.list", "Loan agreements", J("GET", "/api/loans", query={"search": "{tag}", **LIST}),
             ignore=("history",)),
    contract("loans.list_open", "Open agreements", J("GET", "/api/loans", query={"search": "{tag}", "status": "open",
                                                                                 **LIST})),
    contract("equipment.get_after", "Profile after the loan", J("GET", "/api/items/{item_ext}/equipment",
                                                                capture={"ext_rev": "revision"})),
    contract("equipment.commit_cancel", "Cancel a commitment",
             J("POST", "/api/items/{item_ext}/equipment/commitments/{commitment}/cancel", lambda c: {
                 "revision": c.get("ext_rev", 0), "reason": "comparison"})),
]
