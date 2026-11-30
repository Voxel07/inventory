"""Writes results.jsonl, coverage.md and summary.md for one run."""

from __future__ import annotations

import json
from collections import Counter, defaultdict
from pathlib import Path

from .compare import OUTCOMES


def _cell(text) -> str:
    return str(text).replace("|", "\\|").replace("\n", " ")[:160]


def write_results(out: Path, results) -> None:
    with (out / "results.jsonl").open("w", encoding="utf-8") as handle:
        for result in results:
            handle.write(json.dumps(result.as_record(), ensure_ascii=False, default=str) + "\n")


def coverage_markdown(info: dict) -> str:
    lines = ["# Endpoint coverage", "",
             f"- Quarkus routes in source: {len(info['java_routes'])}; without a case: {len(info['java_uncovered'])}",
             f"- Rust routes in source: {len(info['rust_routes'])}; without a case: {len(info['rust_uncovered'])}", ""]
    for title, rows in (("Quarkus routes without a case", info["java_uncovered"]),
                        ("Rust routes no case maps to", info["rust_uncovered"])):
        lines += [f"## {title}", ""]
        lines += [f"- `{r['method']} {r['path']}` ({r['handler']})" for r in rows] or ["- none"]
        lines.append("")
    for title, ids in (("Cases whose Quarkus route no longer exists", info["stale_java_cases"]),
                       ("Cases whose Rust route no longer exists", info["stale_rust_cases"])):
        lines += [f"## {title}", ""] + ([f"- `{i}`" for i in ids] or ["- none"]) + [""]
    return "\n".join(lines)


def write_summary(out: Path, results, meta: dict, coverage: dict | None, db_report: list | None) -> None:
    counts = Counter(r.outcome for r in results)
    lines = ["# Quarkus vs Rust API comparison", "",
             f"Run `{meta['run_id']}` started {meta['started']}. Java: `{meta['java']}`. Rust: `{meta['rust']}`.", "",
             "| Outcome | Cases |", "|---|---:|"]
    lines += [f"| {o} | {counts[o]} |" for o in OUTCOMES + sorted(set(counts) - set(OUTCOMES)) if counts[o]]
    lines += ["", "Outcomes: MATCH = same status class and compared fields; DIFF = compared fields differ; "
              "STATUS_DIFF = different status class; RUST_MISSING = no Rust equivalent defined; "
              "RUST_UNROUTED = Rust returned an empty 404/405; JAVA_UNEXPECTED = Quarkus did not return the "
              "expected status (fix the case or its preconditions first); SKIPPED = a dependency or actor was "
              "missing.", ""]
    by_group = defaultdict(list)
    for result in results:
        by_group[result.case.group].append(result)
    for group, rows in by_group.items():
        lines += [f"## {group}", "", "| Case | Java | Rust | Outcome | Note |", "|---|---|---|---|---|"]
        for r in rows:
            lines.append(f"| `{r.case.id}` | {r.java.status if r.java else '-'} | {r.rust.status if r.rust else '-'} "
                         f"| {r.outcome} | {_cell(r.note)} |")
        lines.append("")
    shapes = [r for r in results if r.java and r.rust and r.java.ok and r.rust.ok]
    if shapes:
        lines += ["## Response shape differences", "",
                  "Top-level keys of successful responses (list bodies use their first element).", "",
                  "| Case | Only Java | Only Rust |", "|---|---|---|"]
        for r in shapes:
            record = r.as_record()
            java_keys, rust_keys = set(record["javaShape"]), set(record["rustShape"])
            if java_keys != rust_keys:
                lines.append(f"| `{r.case.id}` | {_cell(', '.join(sorted(java_keys - rust_keys)))} "
                             f"| {_cell(', '.join(sorted(rust_keys - java_keys)))} |")
        lines.append("")
    if db_report is not None:
        lines += ["## Database rows written during the run", "",
                  "| Table | Java rows | Rust rows | Only Java | Only Rust |", "|---|---:|---:|---:|---:|"]
        for row in db_report:
            lines.append(f"| {row['table']} | {row['java']} | {row['rust']} | {row.get('onlyJavaCount', '-')} "
                         f"| {row.get('onlyRustCount', '-')} |")
        lines += ["", "Row samples are in `db-diff.json`.", ""]
    if coverage:
        lines += [f"Coverage: {len(coverage['java_routes']) - len(coverage['java_uncovered'])}/"
                  f"{len(coverage['java_routes'])} Quarkus routes have a case; see `coverage.md`.", ""]
    (out / "summary.md").write_text("\n".join(lines), encoding="utf-8")
