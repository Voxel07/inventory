"""Static route discovery from source. Reads files only; never builds or starts an app."""

from __future__ import annotations

import re
from pathlib import Path

VERBS = "GET|POST|PUT|PATCH|DELETE"
_ANNOTATION = rf"@(?:jakarta\.ws\.rs\.)?({VERBS})\b"


def template_key(method: str, path: str) -> tuple[str, str]:
    """Normalize `{id}`, `{sku:.+}` and `{kind:a|b}` placeholders so templates compare."""
    return method.upper(), re.sub(r"\{[^}]*\}", "{}", path.split("?", 1)[0].rstrip("/") or "/")


def route_covers(route: tuple[str, str], request: tuple[str, str]) -> bool:
    method, template = route
    requested_method, requested_path = request
    expected, actual = template.split("/"), requested_path.split("/")
    return method == requested_method and len(expected) == len(actual) and all(
        left == "{}" or left == right for left, right in zip(expected, actual)
    )


def java_routes(root: Path) -> list[dict]:
    routes = []
    for path in sorted((root / "backend/src/main/java/org/ash/inventory").rglob("*Resource.java")):
        source = path.read_text(encoding="utf-8")
        base = re.search(r'@Path\("([^"]+)"\)', source)
        if not base:
            continue
        for match in re.finditer(rf"{_ANNOTATION}(.*?)(?={_ANNOTATION}|\Z)", source, re.S):
            verb, chunk = match.group(1), match.group(2)
            head = chunk.split("public ")[0]
            suffix = re.search(r'@Path\("([^"]+)"\)', head)
            method = re.search(r"public\s+[\w<>,.? \[\]]+\s+(\w+)\s*\(", chunk)
            route = base.group(1).rstrip("/") + ("/" + suffix.group(1).lstrip("/") if suffix else "")
            routes.append({"method": verb, "path": route,
                           "handler": f"{path.stem}.{method.group(1) if method else '?'}"})
    return routes


def rust_routes(root: Path) -> list[dict]:
    routes = []
    for path in sorted((root / "backend/rust/src").rglob("*.rs")):
        if path.name == "tests.rs":
            continue
        source = path.read_text(encoding="utf-8")
        for match in re.finditer(r'\.route\(\s*"([^"]+)",\s*(.*?)\)\s*(?=\n\s*\.|\n\s*\}|;)', source, re.S):
            route, handlers = match.groups()
            for verb, handler in re.findall(r"\b(get|post|put|patch|delete)\(([\w:]+)\)", handlers):
                routes.append({"method": verb.upper(), "path": route, "handler": f"{path.stem}::{handler}"})
    return routes


def coverage(cases, root: Path) -> dict:
    java = java_routes(root)
    rust = rust_routes(root)
    java_cases: dict[tuple, list[str]] = {}
    rust_cases: dict[tuple, list[str]] = {}
    for case in cases:
        if case.java:
            java_cases.setdefault(template_key(case.java.method, case.java.path), []).append(case.id)
        if case.rust:
            rust_cases.setdefault(template_key(case.rust.method, case.rust.path), []).append(case.id)
    java_keys = {template_key(r["method"], r["path"]) for r in java}
    rust_keys = {template_key(r["method"], r["path"]) for r in rust}
    return {
        "java_routes": java, "rust_routes": rust,
        "java_uncovered": [r for r in java if template_key(r["method"], r["path"]) not in java_cases],
        "rust_uncovered": [r for r in rust if not any(route_covers(template_key(r["method"], r["path"]), key) for key in rust_cases)],
        "stale_java_cases": sorted(i for k, ids in java_cases.items()
                                   if k not in java_keys and k[1].startswith("/api/") for i in ids),
        "stale_rust_cases": sorted(i for k, ids in rust_cases.items() if not any(route_covers(route, k) for route in rust_keys) for i in ids),
        "rust_keys": rust_keys,
    }
