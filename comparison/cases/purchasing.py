"""Vendors, purchase orders, goods receipts, vendor documents and procurement planning."""

from .common import same, LIST, J, R, case, contract, rust_only

_PO_UNUSED = {"status": ("status", "status"), "ordered": ("lines[0].orderedQuantity", "lines[0].orderedQuantity"),
       "received": ("lines[0].receivedQuantity", "lines[0].receivedQuantity")}


def _vendor_java(c, **extra):
    return {"name": c.name("Vendor"), "email": "sales@example.com", "phone": "+49 2", "preferredVendor": True,
            "website": "https://vendor.example.com", **extra}


def _edit_draft(c):
    return {"orderNumber": f"{c.tag}-PO1", "vendorId": c["vendor"], "orderDate": c.day(0),
            "expectedDeliveryDate": c.day(8), "notes": c.tag,
            "lines": [{"itemId": c["item_bulk"], "orderedQuantity": 10, "unitPriceCents": 1200}]}


CASES = [
    contract("vendors.create", "Create a vendor",
             J("POST", "/api/vendors", _vendor_java, capture={"vendor": "id"}, expect=(200, 201))),
    contract("vendors.create_duplicate", "Vendor names are unique",
             J("POST", "/api/vendors", _vendor_java, expect=409)),
    contract("vendors.update", "Edit the vendor",
             J("PUT", "/api/vendors/{vendor}", lambda c: _vendor_java(c, phone="+49 3", address="Yard 1"))),
    contract("vendors.list", "Vendors", J("GET", "/api/vendors", query={"search": "{tag}", **LIST})),
    contract("vendors.list_preferred", "Preferred vendors",
             J("GET", "/api/vendors", query={"search": "{tag}", "status": "preferred", **LIST})),
    contract("vendors.sources", "Item sources grouped by vendor host", J("GET", "/api/vendors/sources"),
             ignore=("changedLinks", "linkedItems", "skippedItems", "createdVendors"), select="vendors[?vendorName~={tag}]"),
    contract("vendors.sources_scan", "Scan purchase links into vendor sources", J("POST", "/api/vendors/sources/scan"),
             select="vendors[?vendorName~={tag}]"),
    contract("vendors.sources_after_scan", "Sources after the scan", J("GET", "/api/vendors/sources"),
             ignore=("lastScannedAt", "linkedItems", "skippedItems", "createdVendors")),
    contract("purchases.create", "Draft a purchase order for 10 radios",
             J("POST", "/api/purchase-orders", lambda c: {
                 "orderNumber": f"{c.tag}-PO1", "vendorId": c["vendor"], "orderDate": c.day(0),
                 "expectedDeliveryDate": c.day(7), "eventOccurrenceId": c["event"], "notes": c.tag,
                 "lines": [{"itemId": c["item_bulk"], "orderedQuantity": 10, "unitPriceCents": 1250}]},
               capture={"po": "id", "po_line": "lines[0].id"}, expect=201)),
    contract("purchases.create_duplicate_number", "Order numbers are unique",
             J("POST", "/api/purchase-orders", lambda c: {
                 "orderNumber": f"{c.tag}-PO1", "vendorId": c["vendor"],
                 "lines": [{"itemId": c["item_bulk"], "orderedQuantity": 1, "unitPriceCents": 1}]}, expect=409)),
    contract("purchases.create_invalid_dates", "Delivery cannot precede the order date",
             J("POST", "/api/purchase-orders", lambda c: {
                 "vendorId": c["vendor"], "orderDate": c.day(5), "expectedDeliveryDate": c.day(1),
                 "lines": [{"itemId": c["item_bulk"], "orderedQuantity": 1, "unitPriceCents": 1}]}, expect=400)),
    contract("purchases.update", "Edit the draft",
             J("PUT", "/api/purchase-orders/{po}", _edit_draft, capture={"po_line": "lines[0].id"})),
    contract("purchases.receive_draft", "A draft cannot be received",
             J("POST", "/api/goods-receipts", lambda c: {
                 "purchaseOrderId": c["po"], "receiptNumber": f"{c.tag}-GR1", "receivingLocationId": c["section"],
                 "receivedAt": c.at(), "idempotencyKey": c.key("gr0"),
                 "lines": [{"purchaseOrderLineId": c["po_line"], "acceptedQuantity": 6, "damagedQuantity": 1,
                            "rejectedQuantity": 1, "receivingNotes": "one dented"}]}, expect=409)),
    contract("purchases.order", "Confirm the order",
             J("POST", "/api/purchase-orders/{po}/transitions", {"status": "ordered", "notes": "sent"})),
    contract("purchases.order_again", "A confirmed order cannot be confirmed again",
             J("POST", "/api/purchase-orders/{po}/transitions", {"status": "ordered"}, expect=409)),
    case("purchases.ordered_stock", "Ordered quantity is supply, not stock",
         J("GET", "/api/items/{item_bulk}"), same(J("GET", "/api/items/{item_bulk}")),
         fields={"ordered": ("stock.ordered", "stock.ordered"), "onHand": ("stock.onHand", "stock.onHand")}),
    contract("purchases.receive_partial", "Receive 6 good, 1 damaged, 1 rejected",
             J("POST", "/api/goods-receipts", lambda c: {
                 "purchaseOrderId": c["po"], "receiptNumber": f"{c.tag}-GR1", "receivingLocationId": c["section"],
                 "receivedAt": c.at(), "idempotencyKey": c.key("gr1"),
                 "lines": [{"purchaseOrderLineId": c["po_line"], "acceptedQuantity": 6, "damagedQuantity": 1,
                            "rejectedQuantity": 1, "receivingNotes": "one dented"}]}, capture={"receipt": "id"}, expect=201)),
    contract("purchases.receive_replay", "Replaying the receipt applies once",
             J("POST", "/api/goods-receipts", lambda c: {
                 "purchaseOrderId": c["po"], "receiptNumber": f"{c.tag}-GR1", "receivingLocationId": c["section"],
                 "receivedAt": c.at(), "idempotencyKey": c.key("gr1"),
                 "lines": [{"purchaseOrderLineId": c["po_line"], "acceptedQuantity": 6, "damagedQuantity": 1,
                            "rejectedQuantity": 1, "receivingNotes": "one dented"}]}, expect=(200, 201))),
    contract("purchases.receive_too_many", "A receipt cannot exceed the remaining quantity",
             J("POST", "/api/goods-receipts", lambda c: {
                 "purchaseOrderId": c["po"], "receivingLocationId": c["section"], "idempotencyKey": c.key("gr-many"),
                 "lines": [{"purchaseOrderLineId": c["po_line"], "acceptedQuantity": 9}]}, expect=409)),
    contract("purchases.after_receipt", "Purchase order after the partial receipt",
             J("GET", "/api/purchase-orders", query={"search": "{tag}", **LIST}), select="[?id={po}]"),
    contract("purchases.receipts", "Receipts of the order",
             J("GET", "/api/goods-receipts", query={"purchaseOrderId": "{po}", **LIST})),
    contract("purchases.list", "Purchase orders", J("GET", "/api/purchase-orders", query={"search": "{tag}", **LIST})),
    contract("purchases.list_incoming", "Incoming purchase orders",
             J("GET", "/api/purchase-orders", query={"search": "{tag}", "status": "incoming", **LIST})),
    contract("purchases.cancel", "Cancel the rest of the order",
             J("POST", "/api/purchase-orders/{po}/transitions", {"status": "cancelled", "notes": "rest not needed"},
               expect=(200, 409))),
    contract("vendor_documents.attach", "Attach an invoice (needs a staged upload)",
             J("POST", "/api/vendor-documents", lambda c: {
                 "vendorId": c["vendor"], "purchaseOrderId": c["po"], "documentType": "invoice",
                 "originalFilename": "invoice.pdf", "stagedObjectKey": c["staged_pdf"], "documentDate": c.day(0),
                 "referenceNumber": f"{c.tag}-INV", "totalAmountCents": 7500, "currency": "EUR"},
               capture={"vendor_document_key": "objectStorageKey"})),
    contract("vendor_documents.attach_again", "A staged upload can be attached only once",
             J("POST", "/api/vendor-documents", lambda c: {
                 "vendorId": c["vendor"], "documentType": "invoice", "originalFilename": "invoice.pdf",
                 "stagedObjectKey": c["staged_pdf"]}, expect=404)),
    contract("vendor_documents.list", "Vendor documents",
             J("GET", "/api/vendor-documents", query={"vendorId": "{vendor}", **LIST})),
    case("vendor_documents.download", "Download the attached document",
         J("GET", "/api/media/{vendor_document_key}", accept="*/*"),
         same(J("GET", "/api/media/{vendor_document_key}", accept="*/*")),
         fields={"type": ("header:Content-Type", "header:Content-Type"),
                 "disposition": ("header:Content-Disposition", "header:Content-Disposition")}),
    # Planning and item requests.
    contract("procurement.deficits", "Demand vs supply for the event",
             J("GET", "/api/procurement/deficits", query={"eventOccurrenceId": "{event}"}),
             select="[?name~={tag}]", unordered=("$",)),
    contract("procurement.override", "Override the demand of one item",
             J("POST", "/api/procurement/overrides", lambda c: {"eventId": c["event"], "itemId": c["item_bulk"],
                                                                "quantity": 12, "reason": "two extra teams"})),
    contract("procurement.override_invalid", "An override needs a reason",
             J("POST", "/api/procurement/overrides", lambda c: {"eventId": c["event"], "itemId": c["item_bulk"],
                                                                "quantity": 12, "reason": " "}, expect=400)),
    contract("procurement.deficits_after_override", "The override drives the forecast",
             J("GET", "/api/procurement/deficits", query={"eventOccurrenceId": "{event}"}),
             select="[?name~={tag}]", unordered=("$",)),
    contract("procurement.request_order", "Order with a request for an item not in stock",
         J("POST", "/api/orders/general", lambda c: {
             "name": c.name("Requests"), "purpose": "Buy", "requestedQuantities": {},
             "itemRequests": [{"name": c.name("Headset"), "quantity": 2, "link": "https://vendor.example.com/h",
                               "note": "needed"}, {"name": c.name("Gadget"), "quantity": 1}],
             "idempotencyKey": c.key("request-order")}, capture={"request_order": "id"}), ignore=("history[].id",)),
    contract("procurement.item_requests", "Request queue",
         J("GET", "/api/procurement/item-requests", query={"includeResolved": False},
           capture={"request1": "[?request.name={tag} Headset].request.id",
                    "request2": "[?request.name={tag} Gadget].request.id"}),
         select="[?orderLabel~={tag}]"),
    contract("procurement.request_link", "Link a request to an existing item",
         J("POST", "/api/procurement/item-requests/{request1}/item", lambda c: {"itemId": c["item_bulk"]})),
    contract("procurement.request_copy", "Copy open requests and requested stock into a new draft",
         J("POST", "/api/order-copies", lambda c: {"sourceOrderId": c["request_order"], "eventId": c["event"],
                                                   "commandId": c.key("copy-request-order")}),
         ignore=("history[].id",)),
    contract("procurement.request_decline", "Decline a request with a reason",
         J("POST", "/api/procurement/item-requests/{request2}/decline", {"reason": "not needed"})),
]

CLEANUP = [
    contract("vendors.retire", "Retire the vendor", J("DELETE", "/api/vendors/{vendor}", expect=(200, 204))),
    contract("vendors.list_inactive", "Retired vendors",
             J("GET", "/api/vendors", query={"search": "{tag}", "status": "inactive", **LIST})),
]

RUST_ONLY = [rust_only("purchases.get", "Read one purchase order", R("GET", "/api/purchase-orders/{po}"))]
