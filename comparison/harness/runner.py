"""Executes cases against one or both backends and classifies each result."""

from __future__ import annotations

import re
import time
import urllib.parse
from dataclasses import dataclass, field

from . import compare as cmp
from .client import Exchange, send
from .dsl import Case, Ctx, MissingVariable, Req
from .jsonpath import MISSING, resolve
from .routes import route_covers, template_key

_PLACEHOLDER = re.compile(r"\{(=[^{}]+|[A-Za-z_][\w.]*)\}")


@dataclass
class Result:
    case: Case
    outcome: str
    note: str = ""
    java: Exchange | None = None
    rust: Exchange | None = None
    differences: list = field(default_factory=list)
    java_fallback: bool = False
    rust_fallback: bool = False

    def as_record(self) -> dict:
        return {
            "id": self.case.id, "title": self.case.title, "group": self.case.group,
            "tags": sorted(self.case.tags), "outcome": self.outcome, "note": self.note,
            "rustNote": self.case.rust_note, "differences": self.differences,
            "actorFallback": {"java": self.java_fallback, "rust": self.rust_fallback},
            "javaShape": cmp.shape(self.java.body) if self.java else [],
            "rustShape": cmp.shape(self.rust.body) if self.rust else [],
            "java": self.java.as_record() if self.java else None,
            "rust": self.rust.as_record() if self.rust else None,
        }


def fill(text: str, ctx: Ctx, params: dict | None = None, quote: bool = False) -> str:
    def value(match):
        name = match.group(1)
        if name.startswith("="):
            return name[1:]  # inline literal: keeps route templates generic for coverage
        if params and name in params:
            item = params[name]
            return str(item(ctx) if callable(item) else item)
        if name == "tag":
            return ctx.tag
        if name == "TAG":
            return ctx.tag.upper()
        if name == "run":
            return ctx.run_id
        return str(ctx[name])

    def encoded(match):
        return urllib.parse.quote(value(match), safe="") if quote else value(match)
    return _PLACEHOLDER.sub(encoded, text)


def send_with_rate_limit(*args, **kwargs) -> Exchange:
    for attempt in range(3):
        exchange = send(*args, **kwargs)
        if exchange.status != 429 or attempt == 2:
            return exchange
        value = next((v for k, v in exchange.headers.items() if k.lower() == "retry-after"), "")
        if not value.isdecimal() or int(value) > 60:
            return exchange
        delay = int(value) + 1
        print(f"Rate limit: waiting {delay}s before retrying {exchange.method} {exchange.url}", flush=True)
        time.sleep(delay)
    return exchange


class Backend:
    def __init__(self, name: str, config: dict, ctx: Ctx, timeout: float, rust_keys: set | None = None):
        self.name = name
        self.base_url = config["base_url"]
        self.actors = config.get("actors", {})
        self.default_actor = config.get("default_actor", "admin")
        self.fallback = config.get("actor_fallback")
        self.common_headers = config.get("headers", {})
        self.ctx = ctx
        self.timeout = timeout
        self.rust_keys = rust_keys

    def headers_for(self, actor: str | None) -> tuple[dict | None, bool]:
        name = actor or self.default_actor
        if name in self.actors:
            chosen, fallback = self.actors[name], False
        elif self.fallback and self.fallback in self.actors:
            chosen, fallback = self.actors[self.fallback], True
        else:
            return None, False
        headers = {k: fill(str(v), self.ctx) for k, v in {**self.common_headers, **chosen}.items()}
        return headers, fallback

    def execute(self, req: Req) -> tuple[Exchange | None, bool, str]:
        headers, fallback = self.headers_for(req.actor)
        if headers is None:
            return None, False, f"actor '{req.actor or self.default_actor}' is not configured for {self.name}"
        ctx = self.ctx
        path = fill(req.path, ctx, req.params, quote=True)
        query = req.query(ctx) if callable(req.query) else req.query
        if query:
            query = {k: (v(ctx) if callable(v) else fill(v, ctx) if isinstance(v, str) else v)
                     for k, v in query.items()}
        body = req.body(ctx) if callable(req.body) else req.body
        raw = req.raw(ctx) if callable(req.raw) else req.raw
        content_type = req.content_type(ctx) if callable(req.content_type) else req.content_type
        extra = {}
        for key, template in (req.headers or {}).items():
            try:
                extra[key] = fill(template, ctx)
            except MissingVariable:
                pass  # optional header, e.g. an MCP session the server never issued
        headers = {**headers, "Accept": req.accept, **extra}
        deadline = time.monotonic() + self.timeout
        while True:
            exchange = send_with_rate_limit(self.base_url, req.method, path, query=query, headers=headers,
                                            json_body=body, raw=raw, content_type=content_type,
                                            timeout=self.timeout, stream=req.stream)
            if not exchange.ok or req.wait_for is None or req.wait_for(exchange.body) or time.monotonic() >= deadline:
                break
            time.sleep(0.5)
        if exchange.ok:
            for name, capture_path in req.capture.items():
                value = resolve(fill(capture_path, ctx), exchange.body, exchange.headers, exchange.status)
                if value is not MISSING:
                    ctx.vars[name] = value
        return exchange, fallback, ""


def _decode_mcp(body):
    """MCP tool results carry JSON as text content; compare the decoded values."""
    import json
    if not isinstance(body, dict) or not isinstance(body.get("result"), dict):
        return body
    content = body["result"].get("content")
    if not isinstance(content, list):
        return body
    decoded = []
    for part in content:
        if isinstance(part, dict) and part.get("type") == "text":
            try:
                decoded.append(json.loads(part["text"]))
                continue
            except (TypeError, ValueError):
                pass
        decoded.append(part)
    result = dict(body["result"], content=decoded)
    return dict(body, result=result)


def _fill_path(path: str | None, ctx: Ctx) -> str | None:
    if path is None:
        return None
    try:
        return fill(path, ctx)
    except MissingVariable:
        return "$.__missing_variable__"


def _unrouted(backend: Backend, req: Req, exchange: Exchange) -> bool:
    if exchange.status not in (404, 405) or exchange.raw_size:
        return False
    key = template_key(req.method, req.path)
    return backend.rust_keys is None or not any(route_covers(route, key) for route in backend.rust_keys)


def run_case(case: Case, java: Backend | None, rust: Backend | None) -> Result:
    try:
        return _run_case(case, java, rust)
    except Exception as error:  # a broken case must not stop the whole run
        return Result(case, cmp.ERROR, f"harness: {type(error).__name__}: {error}")


def _run_case(case: Case, java: Backend | None, rust: Backend | None) -> Result:
    result = Result(case, cmp.MATCH)
    if java and case.java:
        try:
            result.java, result.java_fallback, note = java.execute(case.java)
        except MissingVariable as missing:
            return Result(case, cmp.SKIPPED, f"java: needs '{missing}' from an earlier case")
        if result.java is None:
            return Result(case, cmp.SKIPPED, note)
        if result.java.error:
            return Result(case, cmp.ERROR, f"java: {result.java.error}", java=result.java)
    if case.java is None:
        if not rust:
            return Result(case, cmp.SKIPPED, "Rust-only case; Rust backend not selected")
        try:
            result.rust, result.rust_fallback, note = rust.execute(case.rust)
        except MissingVariable as missing:
            return Result(case, cmp.SKIPPED, f"rust: needs '{missing}' from an earlier case")
        if result.rust is None:
            return Result(case, cmp.SKIPPED, note)
        result.outcome = cmp.ERROR if result.rust.error else cmp.RUST_ONLY
        result.note = result.rust.error or case.rust_note
        return result
    if not rust:
        if result.java and not cmp.expected(case.java.expect, result.java.status):
            result.outcome = cmp.JAVA_UNEXPECTED
        return result
    if case.rust is None:
        result.outcome, result.note = cmp.RUST_MISSING, case.rust_note or "no Rust equivalent"
        if result.java and not cmp.expected(case.java.expect, result.java.status):
            result.note += f"; java returned {result.java.status}"
        return result
    try:
        result.rust, result.rust_fallback, note = rust.execute(case.rust)
    except MissingVariable as missing:
        result.outcome, result.note = cmp.SKIPPED, f"rust: needs '{missing}' from an earlier case"
        return result
    if result.rust is None:
        result.outcome, result.note = cmp.SKIPPED, note
        return result
    if result.rust.error:
        result.outcome, result.note = cmp.ERROR, f"rust: {result.rust.error}"
        return result
    if not java or result.java is None:
        if _unrouted(rust, case.rust, result.rust):
            result.outcome = cmp.RUST_UNROUTED
        elif not cmp.expected(case.rust.expect or case.java.expect, result.rust.status):
            result.outcome = cmp.RUST_UNEXPECTED
        return result
    if not cmp.expected(case.java.expect, result.java.status):
        result.outcome = cmp.JAVA_UNEXPECTED
        result.note = f"java {result.java.status}, rust {result.rust.status}"
        return result
    if _unrouted(rust, case.rust, result.rust):
        result.outcome, result.note = cmp.RUST_UNROUTED, f"rust {result.rust.status} without body"
        return result
    exact = case.compare == "contract"
    if (result.java.status != result.rust.status) if exact else (
            cmp.status_class(result.java.status) != cmp.status_class(result.rust.status)):
        result.outcome = cmp.STATUS_DIFF
        result.note = f"java {result.java.status}, rust {result.rust.status}"
        return result
    java_alias, rust_alias = cmp.aliases(java.ctx.vars), cmp.aliases(rust.ctx.vars)
    if case.compare == "fields" and case.fields:
        fields = {name: (_fill_path(j, java.ctx), _fill_path(r, rust.ctx)) for name, (j, r) in case.fields.items()}
        result.differences = cmp.compare_fields(fields, result.java, result.rust, java_alias, rust_alias)
    elif case.compare == "contract":
        java_body, rust_body = _decode_mcp(result.java.body), _decode_mcp(result.rust.body)
        if case.select:
            java_body = resolve(_fill_path(case.select, java.ctx), java_body)
            rust_body = resolve(_fill_path(case.select, rust.ctx), rust_body)
        left = cmp.normalize(None if java_body is MISSING else java_body, java_alias)
        right = cmp.normalize(None if rust_body is MISSING else rust_body, rust_alias)
        if not result.java.ok:
            left, right = cmp.mask_error(left), cmp.mask_error(right)
        if case.unordered:
            left, right = cmp.sort_unordered(left, case.unordered), cmp.sort_unordered(right, case.unordered)
        result.differences = cmp.deep_diff(left, right, ignore=case.ignore)
    elif case.compare == "json":
        left = cmp.normalize(result.java.body, java_alias)
        right = cmp.normalize(result.rust.body, rust_alias)
        if left != right:
            result.differences = [{"field": "$", "java": left, "rust": right}]
    if result.differences:
        result.outcome = cmp.DIFF
        result.note = ", ".join(d["field"] for d in result.differences[:8]) + (
            f" (+{len(result.differences) - 8} more)" if len(result.differences) > 8 else "")
    if result.java_fallback or result.rust_fallback:
        result.note = (result.note + "; " if result.note else "") + "actor fallback used"
    return result
