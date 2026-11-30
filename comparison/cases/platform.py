"""Media uploads, live change stream, outbox and the durable integration feed."""

import base64
import uuid

from .common import J, case, contract, same

# Smallest valid PNG (1x1, transparent) and a minimal PDF for staged uploads.
PNG = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAX+XDSwAAAABJRU5ErkJggg==")
PDF = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj 2 0 obj<</Type/Pages/Count 0/Kids[]>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n"


def multipart(filename: str, content: bytes, mime: str, field: str = "file"):
    boundary = f"cmp{uuid.uuid4().hex}"
    body = (f"--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\n"
            f"Content-Type: {mime}\r\n\r\n").encode() + content + f"\r\n--{boundary}--\r\n".encode()
    return body, f"multipart/form-data; boundary={boundary}"


_PNG_BODY, _PNG_TYPE = multipart("photo.png", PNG, "image/png")
_PDF_BODY, _PDF_TYPE = multipart("invoice.pdf", PDF, "application/pdf")
_BAD_BODY, _BAD_TYPE = multipart("evil.png", b"<script>alert(1)</script>", "image/png")

CASES = [
    case("media.upload_png", "Stage an image",
         J("POST", "/api/media", raw=_PNG_BODY, content_type=_PNG_TYPE, capture={"staged_png": "key"}, expect=(200, 201)),
         same(J("POST", "/api/media", raw=_PNG_BODY, content_type=_PNG_TYPE, capture={"staged_png": "key"},
                expect=(200, 201))), fields={"keys": ("keys($)", "keys($)"), "url": ("url", "url")}),
    case("media.upload_pdf", "Stage a PDF for vendor documents",
         J("POST", "/api/media", raw=_PDF_BODY, content_type=_PDF_TYPE, capture={"staged_pdf": "key"}, expect=(200, 201)),
         same(J("POST", "/api/media", raw=_PDF_BODY, content_type=_PDF_TYPE, capture={"staged_pdf": "key"},
                expect=(200, 201))), fields={"keys": ("keys($)", "keys($)")}),
    contract("media.upload_rejected", "Content that is not an image is rejected",
             J("POST", "/api/media", raw=_BAD_BODY, content_type=_BAD_TYPE, expect=(400, 415))),
    case("media.get", "Read a staged object", J("GET", "/api/media/{staged_png}", accept="*/*"),
         same(J("GET", "/api/media/{staged_png}", accept="*/*")),
         fields={"type": ("header:Content-Type", "header:Content-Type"), "nosniff": (
             "header:X-Content-Type-Options", "header:X-Content-Type-Options")}),
    contract("media.get_unknown", "Unknown objects are not found",
             J("GET", "/api/media/{=2026-00000000-0000-4000-8000-000000000000-x.png}", accept="*/*", expect=404)),
    contract("media.delete_staged", "Delete a staged upload", J("DELETE", "/api/media/{staged_png}", expect=(200, 204))),
    contract("media.get_deleted", "A deleted upload is gone",
             J("GET", "/api/media/{staged_png}", accept="*/*", expect=404)),
    case("realtime.stream", "Live change stream (reads for three seconds)",
         J("GET", "/api/events/stream", accept="text/event-stream", stream=True),
         same(J("GET", "/api/events/stream", accept="text/event-stream", stream=True))),
    case("outbox.status", "Outbox delivery state", J("GET", "/api/outbox/status"),
         same(J("GET", "/api/outbox/status")), fields={"states": ("keys(counts)", "keys(counts)")}),
    contract("outbox.dead_letters", "Outbox dead letters",
             J("GET", "/api/outbox/dead-letters", query={"page": 0, "size": 20}, capture={"dead_letter": "[0].id"})),
    contract("outbox.retry", "Retry a dead letter (skipped when none exist)",
             J("POST", "/api/outbox/dead-letters/{dead_letter}/retry", expect=(200, 204))),
    contract("outbox.retry_unknown", "Retrying an unknown event",
             J("POST", "/api/outbox/dead-letters/{=00000000-0000-4000-8000-000000000000}/retry", expect=404)),
    contract("integration.register", "Register a durable consumer",
             J("PUT", "/api/integration/consumers/{consumer}", lambda c: {"prefixes": ["stock.", "order."],
                                                                          "since": c.at(hours=-1)},
               params={"consumer": lambda c: f"{c.tag}-feed"})),
    contract("integration.register_again", "A consumer name cannot be registered twice",
             J("PUT", "/api/integration/consumers/{consumer}", lambda c: {"prefixes": ["stock."],
                                                                          "since": c.at(hours=-1)},
               params={"consumer": lambda c: f"{c.tag}-feed"}, expect=409)),
    contract("integration.register_invalid", "Invalid prefixes are rejected",
             J("PUT", "/api/integration/consumers/{consumer}", lambda c: {"prefixes": ["Stock"], "since": c.at()},
               params={"consumer": lambda c: f"{c.tag}-bad"}, expect=400)),
    case("integration.poll", "Lease events",
         J("POST", "/api/integration/consumers/{consumer}/poll", query={"limit": 5},
           params={"consumer": lambda c: f"{c.tag}-feed"},
           capture={"feed_event": "deliveries[0].event.eventId", "feed_lease": "deliveries[0].lease"}),
         same(J("POST", "/api/integration/consumers/{consumer}/poll", query={"limit": 5},
                params={"consumer": lambda c: f"{c.tag}-feed"},
                capture={"feed_event": "deliveries[0].event.eventId", "feed_lease": "deliveries[0].lease"})),
         fields={"count": ("len(deliveries)", "len(deliveries)"), "attempts": ("deliveries[*].attempt", "deliveries[*].attempt"),
                 "keys": ("keys(deliveries[0].event)", "keys(deliveries[0].event)")}),
    contract("integration.ack", "Acknowledge a leased event",
             J("POST", "/api/integration/consumers/{consumer}/ack", lambda c: {"eventId": c["feed_event"],
                                                                               "lease": c["feed_lease"]},
               params={"consumer": lambda c: f"{c.tag}-feed"}, expect=(200, 204))),
    contract("integration.ack_stale", "A second acknowledgement with another lease is rejected",
             J("POST", "/api/integration/consumers/{consumer}/ack", lambda c: {"eventId": c["feed_event"],
                                                                               "lease": str(uuid.uuid4())},
               params={"consumer": lambda c: f"{c.tag}-feed"}, expect=409)),
    contract("integration.status", "Consumer delivery counts",
             J("GET", "/api/integration/consumers/{consumer}/status", params={"consumer": lambda c: f"{c.tag}-feed"})),
    contract("integration.dead_letters", "Consumer dead letters",
             J("GET", "/api/integration/consumers/{consumer}/dead-letters", query={"limit": 10},
               params={"consumer": lambda c: f"{c.tag}-feed"}, capture={"feed_dead": "[0]"})),
    contract("integration.retry", "Retry a consumer dead letter (skipped when none exist)",
             J("POST", "/api/integration/consumers/{consumer}/dead-letters/{feed_dead}/retry", expect=(200, 204),
               params={"consumer": lambda c: f"{c.tag}-feed"})),
    contract("integration.remove", "Remove the consumer",
             J("DELETE", "/api/integration/consumers/{consumer}", params={"consumer": lambda c: f"{c.tag}-feed"},
               expect=(200, 204))),
    contract("integration.poll_removed", "Polling a removed consumer",
             J("POST", "/api/integration/consumers/{consumer}/poll", params={"consumer": lambda c: f"{c.tag}-feed"},
               expect=404)),
]
