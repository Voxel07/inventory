"""Minimal HTTP client (standard library only) that records complete exchanges."""

from __future__ import annotations

import json
import socket
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field

MAX_STORED_BODY = 512 * 1024


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


_OPENER = urllib.request.build_opener(_NoRedirect)


@dataclass
class Exchange:
    method: str
    url: str
    request_headers: dict
    request_body: object
    status: int | None = None
    headers: dict = field(default_factory=dict)
    body: object = None
    raw_size: int = 0
    elapsed_ms: float = 0.0
    error: str | None = None

    @property
    def ok(self) -> bool:
        return self.status is not None and 200 <= self.status < 300

    def as_record(self) -> dict:
        return {
            "method": self.method, "url": self.url, "requestHeaders": _redact(self.request_headers),
            "requestBody": self.request_body, "status": self.status, "headers": self.headers,
            "body": self.body, "rawSize": self.raw_size, "elapsedMs": round(self.elapsed_ms, 1),
            "error": self.error,
        }


def _redact(headers: dict) -> dict:
    hidden = {"authorization", "cookie", "x-inventory-actor"}
    return {k: ("<redacted>" if k.lower() in hidden else v) for k, v in headers.items()}


def send(base_url: str, method: str, path: str, *, query: dict | None = None, headers: dict | None = None,
         json_body=None, raw: bytes | None = None, content_type: str | None = None,
         timeout: float = 15.0, stream: bool = False, stream_seconds: float = 3.0) -> Exchange:
    url = base_url.rstrip("/") + path
    if query:
        pairs = []
        for key, value in query.items():
            if value is None:
                continue
            for item in value if isinstance(value, (list, tuple)) else [value]:
                pairs.append((key, str(item).lower() if isinstance(item, bool) else str(item)))
        if pairs:
            url += ("&" if "?" in url else "?") + urllib.parse.urlencode(pairs)
    headers = dict(headers or {})
    data = None
    if raw is not None:
        data = raw
        headers.setdefault("Content-Type", content_type or "application/octet-stream")
    elif json_body is not None:
        data = json.dumps(json_body).encode()
        headers.setdefault("Content-Type", "application/json")
    exchange = Exchange(method, url, headers, json_body if raw is None else f"<{len(raw)} raw bytes>")
    request = urllib.request.Request(url, data=data, method=method, headers=headers)
    started = time.perf_counter()
    try:
        response = _OPENER.open(request, timeout=stream_seconds if stream else timeout)
        payload = _read(response, stream, stream_seconds)
        exchange.status = response.status
        exchange.headers = dict(response.headers.items())
    except urllib.error.HTTPError as error:
        payload = error.read()
        exchange.status = error.code
        exchange.headers = dict(error.headers.items())
    except (urllib.error.URLError, socket.timeout, ConnectionError, OSError) as error:
        exchange.error = f"{type(error).__name__}: {error}"
        payload = b""
    exchange.elapsed_ms = (time.perf_counter() - started) * 1000
    exchange.raw_size = len(payload)
    exchange.body = _decode(payload, exchange.headers)
    return exchange


def _read(response, stream: bool, seconds: float) -> bytes:
    if not stream:
        return response.read()
    chunks, deadline = [], time.monotonic() + seconds
    try:
        while time.monotonic() < deadline and sum(map(len, chunks)) < 65536:
            chunk = response.read1(4096) if hasattr(response, "read1") else response.read(4096)
            if not chunk:
                break
            chunks.append(chunk)
    except (socket.timeout, TimeoutError):
        pass
    finally:
        response.close()
    return b"".join(chunks)


def _decode(payload: bytes, headers: dict):
    if not payload:
        return None
    kind = next((v for k, v in headers.items() if k.lower() == "content-type"), "")
    if "json" in kind:
        try:
            return json.loads(payload)
        except ValueError:
            pass
    if any(t in kind for t in ("text", "csv", "event-stream", "xml", "html")) or not kind:
        text = payload.decode("utf-8", "replace")
        return text if len(text) <= MAX_STORED_BODY else text[:MAX_STORED_BODY] + "…<truncated>"
    return f"<{len(payload)} bytes {kind}>"
