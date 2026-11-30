#!/usr/bin/env python3
"""Differential API harness: Quarkus backend vs. Rust rewrite.

Commands:
  run        execute the cases against the configured backends and write a report
  list       print the cases in execution order (no network)
  coverage   check that every Quarkus route has a case, using source files only (no network)

Uses only the Python standard library (3.11+). See README.md before running: the
cases create, change and delete data, so point both backends at disposable databases.
"""

from __future__ import annotations

import argparse
import datetime as dt
import fnmatch
import json
import sys
import uuid
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
sys.path.insert(0, str(HERE))

from cases import ALL  # noqa: E402
from harness import dbdiff, report  # noqa: E402
from harness.dsl import Ctx  # noqa: E402
from harness.routes import coverage  # noqa: E402
from harness.runner import Backend, run_case  # noqa: E402


def _selected(args) -> list:
    chosen = []
    for case in ALL:
        if args.only and not any(fnmatch.fnmatch(case.id, pattern) for pattern in args.only):
            continue
        if args.skip and any(fnmatch.fnmatch(case.id, pattern) for pattern in args.skip):
            continue
        if args.skip_tag and case.tags & set(args.skip_tag):
            continue
        chosen.append(case)
    return chosen


def cmd_list(args) -> int:
    for case in _selected(args):
        java = f"{case.java.method} {case.java.path}" if case.java else "-"
        rust = f"{case.rust.method} {case.rust.path}" if case.rust else f"- ({case.rust_note})"
        tags = f" [{', '.join(sorted(case.tags))}]" if case.tags else ""
        print(f"{case.id:45} java: {java:60} rust: {rust}{tags}")
    print(f"\n{len(_selected(args))} cases")
    return 0


def cmd_coverage(args) -> int:
    info = coverage(ALL, ROOT)
    text = report.coverage_markdown(info)
    if args.out:
        Path(args.out).write_text(text, encoding="utf-8")
    print(text)
    return 1 if info["java_uncovered"] or info["stale_java_cases"] else 0


def cmd_run(args) -> int:
    config = json.loads(Path(args.config).read_text(encoding="utf-8"))
    started = dt.datetime.now(dt.timezone.utc)
    run_id = uuid.uuid4().hex
    out = Path(args.out or HERE / "out" / started.strftime("%Y%m%dT%H%M%SZ"))
    out.mkdir(parents=True, exist_ok=True)
    timeout = float(config.get("timeout_seconds", 15))
    psql = config.get("psql", ["psql"])
    info = coverage(ALL, ROOT)

    backends = {}
    for name in ("java", "rust"):
        if args.backend in (name, "both"):
            ctx = Ctx(name, run_id, started)
            backends[name] = Backend(name, config[name], ctx, timeout,
                                     rust_keys=info["rust_keys"] if name == "rust" else None)
    java, rust = backends.get("java"), backends.get("rust")

    cases = _selected(args)
    print(f"Run {run_id[:8]} (tag {Ctx('x', run_id, started).tag}): {len(cases)} cases -> {out}")
    results = []
    for index, case in enumerate(cases, 1):
        result = run_case(case, java, rust)
        results.append(result)
        java_status = result.java.status if result.java else "-"
        rust_status = result.rust.status if result.rust else "-"
        print(f"[{index:3}/{len(cases)}] {result.outcome:16} {case.id:45} java={java_status} rust={rust_status}"
              f"{'  ' + result.note if result.note and args.verbose else ''}")
        if args.stop_on_error and result.outcome in ("ERROR", "JAVA_UNEXPECTED"):
            break

    db_report = None
    if args.db_diff:
        java_dsn, rust_dsn = config.get("java", {}).get("db"), config.get("rust", {}).get("db")
        if not (java_dsn and rust_dsn):
            print("--db-diff needs java.db and rust.db in the config", file=sys.stderr)
        else:
            since = int(started.timestamp() * 1000)
            java_rows = dbdiff.snapshot(psql, java_dsn, since)
            rust_rows = dbdiff.snapshot(psql, rust_dsn, since)
            db_report = dbdiff.diff(java_rows, rust_rows, java.ctx.vars if java else {}, rust.ctx.vars if rust else {})
            (out / "db-diff.json").write_text(json.dumps(db_report, indent=2, default=str), encoding="utf-8")

    meta = {"run_id": run_id, "started": started.isoformat(), "java": config.get("java", {}).get("base_url"),
            "rust": config.get("rust", {}).get("base_url")}
    (out / "meta.json").write_text(json.dumps({**meta, "cases": len(results)}, indent=2), encoding="utf-8")
    (out / "variables.json").write_text(json.dumps({n: b.ctx.vars for n, b in backends.items()}, indent=2,
                                                   default=str), encoding="utf-8")
    (out / "coverage.md").write_text(report.coverage_markdown(info), encoding="utf-8")
    report.write_results(out, results)
    report.write_summary(out, results, meta, info, db_report)
    print(f"\nSummary: {out / 'summary.md'}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    for name in ("run", "list"):
        p = sub.add_parser(name)
        p.add_argument("--only", action="append", help="glob on case ids, e.g. 'orders.*' (repeatable)")
        p.add_argument("--skip", action="append", help="glob on case ids to leave out (repeatable)")
        p.add_argument("--skip-tag", action="append", help="leave out tagged cases: auth, mcp (repeatable)")
    run = sub.choices["run"]
    run.add_argument("--config", default=str(HERE / "config.json"))
    run.add_argument("--backend", choices=("both", "java", "rust"), default="both")
    run.add_argument("--out", help="output directory (default comparison/out/<timestamp>)")
    run.add_argument("--db-diff", action="store_true", help="compare rows written during the run (needs psql)")
    run.add_argument("--stop-on-error", action="store_true")
    run.add_argument("--verbose", "-v", action="store_true")
    cov = sub.add_parser("coverage")
    cov.add_argument("--out", help="write the coverage markdown to this file")
    args = parser.parse_args()
    return {"run": cmd_run, "list": cmd_list, "coverage": cmd_coverage}[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
