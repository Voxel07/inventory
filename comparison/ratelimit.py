#!/usr/bin/env python3
"""Rate-limit parity probe: Quarkus vs. Rust.

The main harness runs with a huge limit. This probe needs both backends started with the same small
limit, for example `API_RATE_LIMIT_REQUESTS=5 API_RATE_LIMIT_WINDOW_SECONDS=4`, and passes those
values as `--limit` and `--window`. Every scenario uses its own development caller, so scenarios do
not share a budget. The anonymous scenarios charge the client address and run last. Run the probe
once more with `PROXY_ADDRESS_FORWARDING=true PROXY_ALLOW_X_FORWARDED=true` on both backends to
compare trusted-proxy handling, and with `API_RATE_LIMIT_BACKEND=redis` (one Redis database per
backend, through `REDIS_URL=redis://host:port/<db>`) to compare the shared limiter.

Each scenario sends the same sequence to both backends and compares status codes, the Retry-After
header, the 429 body and, for MCP, the JSON-RPC result or error. Retry-After values may differ by
one second because the two requests run a moment apart.

  python3 comparison/ratelimit.py --limit 5 --window 4 [--only 'mcp*'] [--out comparison/out/ratelimit]
"""

from __future__ import annotations

import argparse
import fnmatch
import json
import re
import sys
import time
import uuid
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from harness.client import send  # noqa: E402

MCP_HEADERS = {"MCP-Protocol-Version": "2025-06-18", "Accept": "application/json, text/event-stream"}
NUMBER = re.compile(r"\d+")


class Probe:
    """One backend, one scenario caller. Records a normalized step for every request."""

    def __init__(self, name: str, base_url: str, run: str, scenario: str, timeout: float):
        self.name, self.base_url, self.timeout = name, base_url, timeout
        self.actor = {"X-Actor-Id": f"rl-{run}-{scenario}", "X-Actor-Name": f"Rate {scenario}",
                      "X-Actor-Role": "admin"}
        self.steps: list[dict] = []
        self.mcp_session: str | None = None

    def call(self, label: str, method: str, path: str, *, actor: dict | None = None, anonymous: bool = False,
             body=None, headers: dict | None = None, stream: bool = False) -> dict:
        sent = {} if anonymous else dict(actor or self.actor)
        sent.setdefault("Accept", "application/json")
        sent.update(headers or {})
        exchange = send(self.base_url, method, path, headers=sent, json_body=body, timeout=self.timeout,
                        stream=stream, stream_seconds=0.15)
        step = {"step": label, "status": exchange.status, "error": exchange.error}
        retry = _header(exchange.headers, "retry-after")
        if exchange.status == 429:
            step["retryAfter"] = int(retry) if retry and retry.isdecimal() else retry
            step["contentType"] = (_header(exchange.headers, "content-type") or "").split(";")[0]
            step["body"] = _mask_body(exchange.body)
        elif retry:
            step["retryAfter"] = retry
        if path == "/mcp" and isinstance(exchange.body, dict):
            step["rpc"] = _rpc_outcome(exchange.body)
        if path == "/mcp" and exchange.status == 200 and not self.mcp_session:
            self.mcp_session = _header(exchange.headers, "mcp-session-id")
        self.steps.append(step)
        return step

    def repeat(self, label: str, times: int, method: str, path: str, **kw) -> None:
        for index in range(times):
            self.call(f"{label} #{index + 1}", method, path, **kw)

    def rpc(self, label: str, rpc_id: int, method: str, params: dict | None = None, **kw) -> dict:
        headers = dict(MCP_HEADERS)
        if self.mcp_session:
            headers["Mcp-Session-Id"] = self.mcp_session
        return self.call(label, "POST", "/mcp", headers=headers, body={
            "jsonrpc": "2.0", "id": rpc_id, "method": method, "params": params or {}}, **kw)

    def mcp_initialize(self, label: str = "mcp initialize") -> None:
        self.mcp_session = None
        self.rpc(label, 1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                         "clientInfo": {"name": "inventory-ratelimit", "version": "1"}})
        # The initialized notification completes the handshake; neither backend charges it.
        headers = dict(MCP_HEADERS)
        if self.mcp_session:
            headers["Mcp-Session-Id"] = self.mcp_session
        send(self.base_url, "POST", "/mcp", headers={**self.actor, **headers},
             json_body={"jsonrpc": "2.0", "method": "notifications/initialized"}, timeout=self.timeout)


def _header(headers: dict, name: str) -> str | None:
    return next((v for k, v in headers.items() if k.lower() == name), None)


def _mask_body(body):
    if isinstance(body, dict):
        return {k: ("<n>" if k == "retryAfterSeconds" and isinstance(v, int) else _mask_body(v))
                for k, v in sorted(body.items())}
    if isinstance(body, str):
        return NUMBER.sub("<n>", body)
    return body


def _rpc_outcome(body: dict) -> dict:
    """What the MCP client sees: a tool error, a JSON-RPC error, or success."""
    if "error" in body:
        error = body["error"] or {}
        return {"error": error.get("code"), "message": NUMBER.sub("<n>", str(error.get("message", "")))}
    result = body.get("result") or {}
    if result.get("isError"):
        text = " ".join(c.get("text", "") for c in result.get("content", []) if isinstance(c, dict))
        return {"toolError": NUMBER.sub("<n>", text)}
    return {"ok": True}


def _member_headers(probe: Probe, suffix: str, role: str) -> dict:
    return {**probe.actor, "X-Actor-Id": f"{probe.actor['X-Actor-Id']}-{suffix}", "X-Actor-Role": role}


# Scenarios. Each takes (probe, limit, window) and sends the sequence; both backends run it identically.

def exhaust(p: Probe, limit: int, window: int):
    p.repeat("me", limit, "GET", "/api/auth/me")
    p.call("over the limit", "GET", "/api/auth/me")
    p.call("still refused (refusals are not charged)", "GET", "/api/auth/me")
    p.call("other methods share the budget", "PUT", "/api/auth/me/mobile-navigation",
           body={"bottom": [], "top": [], "hidden": [], "inboxInProfile": False})


def separate_callers(p: Probe, limit: int, window: int):
    p.repeat("caller A", limit, "GET", "/api/auth/me")
    p.call("caller A refused", "GET", "/api/auth/me")
    other = _member_headers(p, "other", "admin")
    p.call("caller B has its own budget", "GET", "/api/auth/me", actor=other)


def window_expiry(p: Probe, limit: int, window: int):
    p.repeat("me", limit, "GET", "/api/auth/me")
    p.call("refused", "GET", "/api/auth/me")
    time.sleep(window + 0.3)
    p.repeat("after the window", limit, "GET", "/api/auth/me")
    p.call("refused again", "GET", "/api/auth/me")


def sliding_window(p: Probe, limit: int, window: int):
    # One request early, the rest half a window later: only the early slot frees up at the window end.
    p.call("early", "GET", "/api/auth/me")
    time.sleep(window / 2)
    p.repeat("late", limit - 1, "GET", "/api/auth/me")
    p.call("refused", "GET", "/api/auth/me")
    time.sleep(window / 2 + 0.3)
    p.call("early slot freed", "GET", "/api/auth/me")
    p.call("late slots still taken", "GET", "/api/auth/me")


def free_requests(p: Probe, limit: int, window: int):
    p.repeat("liveness", limit + 1, "GET", "/q/health/live")
    p.repeat("readiness", limit + 1, "GET", "/q/health/ready")
    preflight = {"Origin": "http://localhost:5173", "Access-Control-Request-Method": "GET",
                 "Access-Control-Request-Headers": "x-actor-id"}
    p.repeat("CORS preflight", limit + 1, "OPTIONS", "/api/auth/me", headers=preflight)
    p.repeat("charged after free calls", limit, "GET", "/api/auth/me")
    p.call("refused", "GET", "/api/auth/me")
    p.call("health stays free while refused", "GET", "/q/health/live")


def unmatched_routes(p: Probe, limit: int, window: int):
    p.repeat("unknown API route", limit + 1, "GET", "/api/rate-limit-probe/unknown")
    p.call("known route after unknown ones", "GET", "/api/auth/me")


def failures_are_charged(p: Probe, limit: int, window: int):
    reader = _member_headers(p, "reader", "read_only")
    p.call("read-only provisions", "GET", "/api/auth/me", actor=reader)
    p.repeat("forbidden", limit - 1, "GET", "/api/users", actor=reader)
    p.call("refused after forbidden calls", "GET", "/api/users", actor=reader)
    p.repeat("invalid body", limit, "POST", "/api/storage-locations", body={"name": ""})
    p.call("refused after invalid calls", "POST", "/api/storage-locations", body={"name": ""})
    p.call("not found is charged too", "GET", f"/api/items/{uuid.UUID(int=0)}")


def sse_stream(p: Probe, limit: int, window: int):
    p.repeat("open event stream", limit, "GET", "/api/events/stream",
             headers={"Accept": "text/event-stream"}, stream=True)
    p.call("stream refused", "GET", "/api/events/stream", headers={"Accept": "text/event-stream"}, stream=True)
    p.call("REST refused", "GET", "/api/auth/me")


def mcp_shared_budget(p: Probe, limit: int, window: int):
    p.call("provision", "GET", "/api/auth/me")
    p.mcp_initialize()
    p.rpc("tools/list is free", 2, "tools/list")
    p.rpc("resources/list is free", 3, "resources/list")
    p.rpc("prompts/list is free", 4, "prompts/list")
    p.rpc("ping is free", 5, "ping")
    p.repeat("REST", limit - 3, "GET", "/api/auth/me")
    p.rpc("tool call charged", 6, "tools/call", {"name": "get_operational_summary", "arguments": {}})
    p.rpc("resource read charged", 7, "resources/read", {"uri": "inventory://categories"})
    p.rpc("tool call refused", 8, "tools/call", {"name": "get_operational_summary", "arguments": {}})
    p.rpc("resource read refused", 9, "resources/read", {"uri": "inventory://categories"})
    p.rpc("prompt refused", 10, "prompts/get", {"name": "procurement_restock_plan", "arguments": {}})
    p.rpc("listing still free", 11, "tools/list")
    p.call("REST refused after MCP calls", "GET", "/api/auth/me")


def mcp_exhausts_rest(p: Probe, limit: int, window: int):
    p.call("provision", "GET", "/api/auth/me")
    p.mcp_initialize()
    for index in range(limit - 1):
        p.rpc(f"prompt #{index + 1}", 20 + index, "prompts/get",
              {"name": "event_readiness_audit", "arguments": {"eventName": "Summer"}})
    p.rpc("prompt refused", 40, "prompts/get", {"name": "event_readiness_audit", "arguments": {"eventName": "Summer"}})
    p.call("REST refused", "GET", "/api/auth/me")
    time.sleep(window + 0.3)
    p.rpc("MCP allowed after the window", 41, "tools/call", {"name": "get_operational_summary", "arguments": {}})


def anonymous_sign_in(p: Probe, limit: int, window: int):
    # Anonymous calls are charged to the peer address (127.0.0.1 for both backends here).
    time.sleep(window + 0.3)
    p.repeat("anonymous logout", limit, "POST", "/api/auth/logout", anonymous=True)
    p.call("anonymous refused", "POST", "/api/auth/logout", anonymous=True)
    p.call("signed-in caller unaffected", "GET", "/api/auth/me")
    time.sleep(window + 0.3)


def forwarded_clients(p: Probe, limit: int, window: int):
    # With PROXY_ADDRESS_FORWARDING=true a trusted proxy names the client; otherwise the headers are ignored.
    time.sleep(window + 0.3)
    first = {"Forwarded": "for=192.0.2.10;proto=https"}
    p.repeat("client A via Forwarded", limit, "POST", "/api/auth/logout", anonymous=True, headers=first)
    p.call("client A refused", "POST", "/api/auth/logout", anonymous=True, headers=first)
    p.call("client B via Forwarded", "POST", "/api/auth/logout", anonymous=True,
           headers={"Forwarded": 'for="[2001:db8::2]:4711"'})
    p.call("client C via X-Forwarded-For", "POST", "/api/auth/logout", anonymous=True,
           headers={"X-Forwarded-For": "198.51.100.3, 10.0.0.1"})
    p.call("no forwarding header", "POST", "/api/auth/logout", anonymous=True)
    time.sleep(window + 0.3)


SCENARIOS = [exhaust, separate_callers, window_expiry, sliding_window, free_requests, unmatched_routes,
             failures_are_charged, sse_stream, mcp_shared_budget, mcp_exhausts_rest, anonymous_sign_in, forwarded_clients]


def _compare(java: list[dict], rust: list[dict]) -> list[str]:
    problems = []
    for index in range(max(len(java), len(rust))):
        left = java[index] if index < len(java) else None
        right = rust[index] if index < len(rust) else None
        if left is None or right is None:
            problems.append(f"step {index + 1}: only one backend sent it")
            continue
        for key in sorted(set(left) | set(right)):
            a, b = left.get(key), right.get(key)
            if key == "step" or a == b:
                continue
            if key == "retryAfter" and isinstance(a, int) and isinstance(b, int) and abs(a - b) <= 1:
                continue
            problems.append(f"{left['step']}: {key} java={json.dumps(a)} rust={json.dumps(b)}")
    return problems


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--config", default=str(HERE / "config.json"))
    parser.add_argument("--limit", type=int, required=True, help="API_RATE_LIMIT_REQUESTS of both backends")
    parser.add_argument("--window", type=int, required=True, help="API_RATE_LIMIT_WINDOW_SECONDS of both backends")
    parser.add_argument("--only", action="append", help="glob over scenario names")
    parser.add_argument("--out", help="directory for results.json")
    args = parser.parse_args()
    if args.limit < 4:
        parser.error("--limit must be at least 4 for the MCP scenarios")
    config = json.loads(Path(args.config).read_text())
    timeout = float(config.get("timeout_seconds", 15))
    run = uuid.uuid4().hex[:10]
    results, failures = [], 0
    for scenario in SCENARIOS:
        name = scenario.__name__
        if args.only and not any(fnmatch.fnmatch(name, pattern) for pattern in args.only):
            continue
        java = Probe("java", config["java"]["base_url"], run, name, timeout)
        rust = Probe("rust", config["rust"]["base_url"], run, name, timeout)
        # Interleaving would let the slower backend see more of the window pass; run them one after the other.
        scenario(java, args.limit, args.window)
        scenario(rust, args.limit, args.window)
        problems = _compare(java.steps, rust.steps)
        failures += bool(problems)
        print(f"{'MATCH' if not problems else 'DIFF ':5}  {name}")
        for problem in problems:
            print(f"         {problem}")
        results.append({"scenario": name, "match": not problems, "problems": problems,
                        "java": java.steps, "rust": rust.steps})
    if args.out:
        out = Path(args.out)
        out.mkdir(parents=True, exist_ok=True)
        (out / "results.json").write_text(json.dumps(results, indent=2))
        print(f"\nDetails: {out / 'results.json'}")
    print(f"\n{len(results) - failures}/{len(results)} scenarios match")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
