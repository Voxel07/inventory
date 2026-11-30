"""Operational report snapshots. Both backends define the same eight report names."""

from .common import J, contract
from harness.dsl import MissingVariable

REPORTS = ["events", "availability", "returns", "repairs", "maintenance", "purchases", "counts", "movements"]
METRICS = {
    "events": {"requested": ("rows[*].requested", "rows[*].quantity")},
    "availability": {"available": ("rows[*].available", "rows[*].quantity")},
    "returns": {"outstanding": ("rows[*].outstanding", "rows[*].quantity")},
    "repairs": {"quantity": ("rows[*].quantity", "rows[*].quantity")},
    "maintenance": {"statuses": ("rows[*].status", "rows[*].status")},
    "purchases": {"ordered": ("rows[*].ordered", "rows[*].quantity")},
    "counts": {
        "statuses": ("rows[*].status", "rows[*].status"),
        "posted_variance": ("rows[?status~=posted].variance", "rows[?status~=posted].quantity"),
    },
    "movements": {"quantity": ("rows[*].quantity", "rows[*].quantity")},
}


def _filters(c, **extra):
    return {"search": c.tag, "page": 0, "size": 100, **extra}


def _generation(c, name):
    value = c[f"gen_{name}"]
    if value is None:
        raise MissingVariable(f"{name} report generation")
    return value


def _job_finished(body):
    return isinstance(body, dict) and body.get("state") in {"completed", "failed"}


_VIEW = dict(unordered=("rows", "monthlyTotals"), ignore=("stale",))
# Count sessions get generated numbers on each backend.
_COUNT_VIEW = dict(unordered=("rows", "monthlyTotals"), ignore=("stale", "session"))


def _report_cases(name):
    params = {"name": name}
    view = _COUNT_VIEW if name == "counts" else _VIEW
    return [
        contract(f"reports.{name}.rebuild", f"Rebuild {name}", J("POST", "/api/reports/{name}/rebuild", params=params, expect=(200, 202, 409))),
        contract(f"reports.{name}.job", f"Rebuild job state of {name}",
                 J("GET", "/api/reports/{name}/job", params=params, wait_for=_job_finished)),
        contract(f"reports.{name}.read", f"Read {name} for the run tag",
                 J("GET", "/api/reports/{name}", query=_filters, params=params,
                   capture={f"gen_{name}": "generatedAt"}), **view),
        contract(f"reports.{name}.filtered", f"{name} filtered by item, location and dates",
                 J("GET", "/api/reports/{name}", params=params, query=lambda c: _filters(
                     c, itemId=c["item_bulk"], **{"from": c.day(-400), "to": c.day(400)}),
                   capture={f"gen_{name}": "generatedAt"}), **view),
        contract(f"reports.{name}.export", f"Export of {name}",
                 J("GET", "/api/reports/{name}/export", params=params,
                   query=lambda c: {"generation": _generation(c, name), "search": c.tag}), **view),
    ]


CASES = [
    contract("reports.definitions", "Report definitions", J("GET", "/api/reports")),
    *[step for name in REPORTS for step in _report_cases(name)],
    contract("reports.unknown", "Unknown report name",
             J("GET", "/api/reports/{name}", params={"name": "nope"}, expect=404)),
    contract("reports.unknown_filter", "Unknown parameters are ignored",
             J("GET", "/api/reports/{name}", params={"name": "events"}, query={"color": "red", "search": "{tag}"}),
             unordered=("rows",), ignore=("stale",)),
    contract("reports.bad_dates", "Dates must be midnight UTC",
             J("GET", "/api/reports/{name}", params={"name": "events"}, query={"from": 5}, expect=400)),
    contract("reports.export_stale_generation", "Export of a replaced generation",
             J("GET", "/api/reports/{name}/export", params={"name": "events"}, query={"generation": 1}, expect=409)),
]

RUST_ONLY = []
