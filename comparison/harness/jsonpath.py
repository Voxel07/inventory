"""Tiny JSON path dialect for captures and field comparison.

Supported forms:
  $                      the whole body
  a.b[0].c               keys and list indexes
  a[*].b                 every element (returns a list)
  a[?sku=VALUE].b        first element whose key equals VALUE ({tag} etc. resolved by caller)
  a[?name~=TEXT].b       every element whose key contains TEXT (returns a list)
  a[?name^=TEXT].b       first element whose key contains TEXT
  a[?$~=TEXT]            every scalar element containing TEXT ($ is the element itself)
  len(a.b)               length of a list or object
  keys(a)                sorted keys of an object
  header:X-Has-More      response header (case-insensitive)
  http:status            HTTP status code
A leading "$." is optional. Missing segments resolve to the sentinel MISSING.
"""

from __future__ import annotations

import re

MISSING = object()
_TOKEN = re.compile(r"\.?([^.\[\]]+)|\[(\*|-?\d+|\?[^\]]+)\]")


def resolve(path: str, body, headers: dict | None = None, status: int | None = None):
    if path == "http:status":
        return status
    if path.startswith("header:"):
        wanted = path[7:].lower()
        for key, value in (headers or {}).items():
            if key.lower() == wanted:
                return value
        return MISSING
    for fn in ("len", "keys"):
        if path.startswith(fn + "(") and path.endswith(")"):
            value = resolve(path[len(fn) + 1:-1], body, headers, status)
            if value is MISSING or value is None:
                return MISSING
            if fn == "len":
                return len(value)
            return sorted(value) if isinstance(value, dict) else MISSING
    if path in ("$", ""):
        return body
    if path.startswith("$"):
        path = path[1:]
    return _walk(body, [m.group(1) or m.group(2) for m in _TOKEN.finditer(path)])


def _walk(value, tokens):
    for index, token in enumerate(tokens):
        if value is MISSING or value is None:
            return MISSING
        if token == "*":
            if not isinstance(value, list):
                return MISSING
            rest = tokens[index + 1:]
            return [v for v in (_walk(item, rest) for item in value) if v is not MISSING]
        if token.startswith("?") and "^=" in token:
            key, _, needle = token[1:].partition("^=")
            if not isinstance(value, list):
                return MISSING
            value = next((item for item in value if needle in str(_field(item, key))), MISSING)
            continue
        if token.startswith("?") and "~=" in token:
            key, _, needle = token[1:].partition("~=")
            if not isinstance(value, list):
                return MISSING
            rest = tokens[index + 1:]
            matches = [item for item in value if needle in str(_field(item, key))]
            return [v for v in (_walk(item, rest) for item in matches) if v is not MISSING]
        if token.startswith("?"):
            key, _, expected = token[1:].partition("=")
            if not isinstance(value, list):
                return MISSING
            value = next((item for item in value if str(_field(item, key)) == expected), MISSING)
            continue
        if re.fullmatch(r"-?\d+", token) and isinstance(value, list):
            position = int(token)
            value = value[position] if -len(value) <= position < len(value) else MISSING
            continue
        value = value.get(token, MISSING) if isinstance(value, dict) else MISSING
    return value


def _field(item, key):
    if key == "$":
        return item
    return _walk(item, key.split("."))
