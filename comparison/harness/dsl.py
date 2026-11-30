"""Case definitions shared by every suite.

A case sends one request to the Quarkus backend and, when the Rust rewrite has an
equivalent, one request to Rust. Both backends run against their own database and
keep their own captured variables, so IDs never cross between them.
"""

from __future__ import annotations

import datetime as _dt
import uuid
from dataclasses import dataclass, field
from typing import Any, Callable

Body = Any  # JSON value, or callable(ctx) -> JSON value


class MissingVariable(Exception):
    """A case depends on a value an earlier case did not capture."""


@dataclass
class Req:
    method: str
    path: str
    query: dict | Callable | None = None
    body: Body = None
    actor: str | None = None
    headers: dict | None = None
    params: dict | None = None
    capture: dict[str, str] = field(default_factory=dict)
    expect: int | tuple[int, ...] | None = None
    raw: bytes | Callable | None = None
    content_type: str | None = None
    stream: bool = False
    accept: str = "application/json"
    wait_for: Callable[[Any], bool] | None = None


@dataclass
class Case:
    id: str
    title: str
    java: Req | None
    rust: Req | None = None
    rust_note: str = ""
    fields: dict[str, tuple[str | None, str | None]] | None = None
    compare: str = "fields"  # fields | status | json | contract
    tags: frozenset[str] = frozenset()
    ignore: frozenset[str] = frozenset()  # keys skipped by the contract diff
    unordered: frozenset[str] = frozenset()  # keys whose lists have no contractual order
    select: str | None = None  # JSON path applied to both bodies before the contract diff

    @property
    def group(self) -> str:
        return self.id.split(".", 1)[0]


def J(method: str, path: str, body: Body = None, **kw) -> Req:
    return Req(method, path, body=body, **kw)


R = J  # Rust request; the alias keeps case files readable


def same(req: Req, **overrides) -> Req:
    """Use the identical request for Rust, optionally changing selected attributes."""
    values = dict(req.__dict__)
    values.update(overrides)
    return Req(**values)


def case(id: str, title: str, java: Req | None, rust: Req | None = None, *, missing: str = "",
         fields: dict | None = None, compare: str | None = None, tags=(), ignore=()) -> Case:
    mode = compare or ("fields" if fields else "status")
    if java is None and rust is None:
        raise ValueError(f"{id}: a case needs at least one request")
    return Case(id, title, java, rust, missing, fields, mode, frozenset(tags), frozenset(ignore))


def contract(id: str, title: str, req: Req, *, ignore=(), unordered=(), select=None, tags=(),
             **rust_overrides) -> Case:
    """Rust implements the Quarkus contract: send the identical request and diff the full response.

    `select` narrows both bodies first, e.g. `[?itemName~={tag}]` keeps this run's rows of a global list."""
    result = case(id, title, req, same(req, **rust_overrides), compare="contract", tags=tags, ignore=ignore)
    result.unordered = frozenset(unordered)
    result.select = select
    return result


class Ctx:
    """Per-backend variable store used by request templates and body callables."""

    def __init__(self, backend: str, run_id: str, started: _dt.datetime):
        self.backend = backend
        self.run_id = run_id
        self.tag = f"cmp{run_id[:8]}"
        self.started = started
        self.vars: dict[str, Any] = {}
        self._namespace = uuid.uuid5(uuid.NAMESPACE_URL, f"inventory-comparison:{run_id}")

    def __getitem__(self, name: str) -> Any:
        if name not in self.vars or self.vars[name] is None:
            raise MissingVariable(name)
        return self.vars[name]

    def get(self, name: str, default=None):
        return self.vars.get(name, default)

    def key(self, name: str) -> str:
        """Stable command UUID. Both backends receive the same key for the same case step."""
        return str(uuid.uuid5(self._namespace, name))

    def day(self, offset: int = 0) -> int:
        """Calendar date as midnight-UTC epoch milliseconds."""
        day = self.started.date() + _dt.timedelta(days=offset)
        return int(_dt.datetime(day.year, day.month, day.day, tzinfo=_dt.timezone.utc).timestamp() * 1000)

    def at(self, days: float = 0, hours: float = 0) -> int:
        """Instant as epoch milliseconds relative to the run start."""
        moment = self.started + _dt.timedelta(days=days, hours=hours)
        return int(moment.timestamp() * 1000)

    def name(self, label: str) -> str:
        return f"{self.tag} {label}"

    def sku(self, label: str) -> str:
        return f"{self.tag.upper()}-{label}"


def rust_only(id: str, title: str, rust: Req, note: str = "Rust-only endpoint", tags=()) -> Case:
    """A Rust route without a Quarkus counterpart. It is called so its status is recorded."""
    return case(id, title, None, rust, missing=note, tags=tags)
