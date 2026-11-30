"""Normalization and outcome classification for one case."""

from __future__ import annotations

import re

from .jsonpath import MISSING, resolve

UUID_RE = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$", re.I)
HANDOVER_CODE = re.compile(r"^(.+-(?:IN|OUT)-)[0-9A-F]{8}$")
UUID_IN_TEXT = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", re.I)
ISO_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}")
TIME_KEY = re.compile(r"(At|Date|Time|timestamp|Due|created|updated|_at)$")
VOLATILE_KEYS = {"revision", "version", "accessRevision", "generation", "etag", "elapsedMs", "lease"}

# Outcomes, ordered from good to bad for the summary.
MATCH = "MATCH"
DIFF = "DIFF"
STATUS_DIFF = "STATUS_DIFF"
RUST_MISSING = "RUST_MISSING"
RUST_UNROUTED = "RUST_UNROUTED"
JAVA_UNEXPECTED = "JAVA_UNEXPECTED"
RUST_UNEXPECTED = "RUST_UNEXPECTED"
RUST_ONLY = "RUST_ONLY"
SKIPPED = "SKIPPED"
ERROR = "ERROR"
OUTCOMES = [MATCH, DIFF, STATUS_DIFF, RUST_MISSING, RUST_UNROUTED, RUST_ONLY, JAVA_UNEXPECTED, RUST_UNEXPECTED,
            SKIPPED, ERROR]


def aliases(ctx_vars: dict) -> dict[str, str]:
    """Map captured IDs back to their variable names so both backends compare by role."""
    out = {}
    for name, value in ctx_vars.items():
        if isinstance(value, str) and UUID_RE.match(value):
            out.setdefault(value.lower(), f"<{name}>")
    return out


# Server-generated document numbers (transfers, counts, receipts, purchase orders, handovers) differ per backend.
GENERATED_NUMBER = re.compile(r"\b(TR|COUNT|GR|PO)-\d{4}-[0-9A-F]{8}\b")


def normalize(value, alias: dict[str, str], key: str = ""):
    if isinstance(value, dict):
        return {(alias.get(k.lower(), "<uuid-key>") if UUID_RE.match(k) else k):
                ("<volatile>" if k in VOLATILE_KEYS else normalize(v, alias, k))
                for k, v in sorted(value.items())}
    if isinstance(value, list):
        return [normalize(v, alias, key) for v in value]
    if isinstance(value, str):
        if key in {"code", "handoverCode"} and (match := HANDOVER_CODE.fullmatch(value)):
            return f"{match[1]}<handover-suffix>"
        if UUID_RE.match(value):
            return alias.get(value.lower(), "<uuid>")
        if UUID_IN_TEXT.search(value):
            # Composite keys and notes embed IDs ("item:user:…", "Reversal of <id>").
            return UUID_IN_TEXT.sub(lambda m: alias.get(m.group(0).lower(), "<uuid>"), value)
        if ISO_RE.match(value):
            return "<time:iso>"
        return GENERATED_NUMBER.sub(lambda m: f"{m[1]}-<number>", value)
    if isinstance(value, bool) or value is None:
        return value
    if isinstance(value, (int, float)) and key and TIME_KEY.search(key) and abs(value) > 10_000_000:
        return "<time:ms>"
    return value


def _canonical(value):
    """Numbers compare by value (1 == 1.0); lists from [*] compare as multisets."""
    if isinstance(value, bool) or value is None or isinstance(value, str):
        return value
    if isinstance(value, (int, float)):
        return float(value)
    if isinstance(value, list):
        items = [_canonical(v) for v in value]
        try:
            return sorted(items, key=repr)
        except TypeError:
            return items
    if isinstance(value, dict):
        return {k: _canonical(v) for k, v in value.items()}
    return value


def status_class(status: int | None) -> str:
    return "none" if status is None else f"{status // 100}xx"


def expected(req_expect, status: int | None) -> bool:
    if status is None:
        return False
    if req_expect is None:
        return 200 <= status < 300
    values = req_expect if isinstance(req_expect, tuple) else (req_expect,)
    return status in values


def compare_fields(fields: dict, java, rust, java_alias, rust_alias) -> list[dict]:
    differences = []
    for name, (java_path, rust_path) in fields.items():
        if java_path is None or rust_path is None:
            continue
        left = resolve(java_path, java.body, java.headers, java.status)
        right = resolve(rust_path, rust.body, rust.headers, rust.status)
        left_n = None if left is MISSING else _canonical(normalize(left, java_alias, name))
        right_n = None if right is MISSING else _canonical(normalize(right, rust_alias, name))
        if left is MISSING or right is MISSING or left_n != right_n:
            differences.append({"field": name, "java": "<missing>" if left is MISSING else left_n,
                                "rust": "<missing>" if right is MISSING else right_n})
    return differences


def shape(body) -> list[str]:
    """Top-level keys, or the keys of the first element of a list body."""
    if isinstance(body, dict):
        return sorted(body)
    if isinstance(body, list) and body and isinstance(body[0], dict):
        return [f"[] {k}" for k in sorted(body[0])]
    return []


def sort_unordered(value, keys: frozenset, top: bool = True):
    """Sort lists stored under `keys` (by `id`, else by value) where the contract gives no order.
    `$` in `keys` also sorts a top-level list body."""
    if isinstance(value, list):
        items = [sort_unordered(item, keys, False) for item in value]
        return sorted(items, key=_order_key) if top and "$" in keys else items
    if not isinstance(value, dict):
        return value
    result = {}
    for key, item in value.items():
        item = sort_unordered(item, keys, False)
        result[key] = sorted(item, key=_order_key) if key in keys and isinstance(item, list) else item
    return result


def _order_key(value):
    """Stable order for lists without a contractual order: SKU for items, otherwise the whole normalized record."""
    if isinstance(value, dict) and isinstance(value.get("sku"), str):
        return "0" + repr(("sku", value["sku"]))
    import json
    return "1" + json.dumps(value, sort_keys=True, default=str)


def deep_diff(java, rust, path: str = "$", ignore: frozenset = frozenset(), out: list | None = None,
              limit: int = 60) -> list[dict]:
    """Path-level differences between two normalized JSON values (lists compared by position)."""
    out = [] if out is None else out
    if len(out) >= limit:
        return out
    leaf = path.rsplit(".", 1)[-1].split("[", 1)[0]
    generic = re.sub(r"\[\d+\]", "[]", path)
    if leaf in ignore or any("." in rule and generic.endswith(rule) for rule in ignore):
        return out
    if isinstance(java, dict) and isinstance(rust, dict):
        for key in sorted(set(java) | set(rust)):
            if key in ignore or any("." in rule and re.sub(r"\[\d+\]", "[]", f"{path}.{key}").endswith(rule)
                                    for rule in ignore):
                continue
            if key not in rust:
                out.append({"field": f"{path}.{key}", "java": java[key], "rust": "<missing>"})
            elif key not in java:
                out.append({"field": f"{path}.{key}", "java": "<missing>", "rust": rust[key]})
            else:
                deep_diff(java[key], rust[key], f"{path}.{key}", ignore, out, limit)
        return out
    if isinstance(java, list) and isinstance(rust, list):
        if len(java) != len(rust):
            out.append({"field": f"len({path})", "java": len(java), "rust": len(rust)})
        for index, (left, right) in enumerate(zip(java, rust)):
            deep_diff(left, right, f"{path}[{index}]", ignore, out, limit)
        return out
    if _canonical(java) != _canonical(rust):
        out.append({"field": path, "java": java, "rust": rust})
    return out


ERROR_TEXT_KEYS = {"detail", "error", "details", "message"}


def mask_error(body):
    """Error bodies compare by shape and status, not by message wording."""
    if isinstance(body, dict):
        return {k: ("<text>" if k in ERROR_TEXT_KEYS and isinstance(v, str) else v) for k, v in body.items()}
    return "<text>" if isinstance(body, str) else body
