#!/usr/bin/env python3
"""benchmark.py workloads against two containers, plus cgroup CPU/memory sampling and a mixed soak (see PERFORMANCE.md)."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import sys
from statistics import median
from threading import Barrier, Event, Thread
from time import perf_counter, sleep
from urllib.parse import urlsplit
from http.client import HTTPException

sys.path.insert(0, str(Path(__file__).resolve().parent))
import benchmark as b  # noqa: E402

MIX = ["item"] * 8 + ["movements"] * 5 + ["catalog"] * 2 + ["search"] * 2 + ["add_stock"] * 3


class Cgroup:
    def __init__(self, path):
        self.path = Path(path)

    def cpu_usec(self):
        for line in (self.path / "cpu.stat").read_text().splitlines():
            key, value = line.split()
            if key == "usage_usec":
                return int(value)

    def memory(self):
        """Working set (current - inactive_file) and anon, MiB."""
        current = int((self.path / "memory.current").read_text())
        stat = dict(line.split() for line in (self.path / "memory.stat").read_text().splitlines())
        return (current - int(stat["inactive_file"])) / 2**20, int(stat["anon"]) / 2**20


class Sampler:
    def __init__(self, cgroup):
        self.cgroup, self.stop, self.peak = cgroup, Event(), 0.0
        self.thread = Thread(target=self.run, daemon=True)

    def run(self):
        while not self.stop.is_set():
            self.peak = max(self.peak, self.cgroup.memory()[0])
            sleep(0.2)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.stop.set()
        self.thread.join()


def observed(cgroup, fn, *args):
    before = cgroup.cpu_usec()
    with Sampler(cgroup) as sampler:
        metrics = fn(*args)
    cpu_ms = (cgroup.cpu_usec() - before) / 1000
    return {**metrics, "cpu_ms": cpu_ms, "cpu_ms_per_req": cpu_ms / metrics["success"],
            "cpu_cores": cpu_ms / 1000 / metrics["elapsed_s"], "peak_ws_mib": sampler.peak}


def mixed(url, clients, seconds):
    gate = Barrier(clients + 1)
    deadline = 0.0

    def worker(worker_id):
        durations, statuses, sequence = [], Counter(), worker_id
        conn = b.connection(url)
        try:
            gate.wait()
            while (started := perf_counter()) < deadline:
                workload = MIX[sequence % len(MIX)]
                number = (5001 if workload == "add_stock" else 1) + (sequence // len(MIX)) % 4999
                sequence += clients
                try:
                    status, _ = b.exchange(conn, workload, number)
                except (OSError, HTTPException) as error:
                    conn.close()
                    statuses[type(error).__name__] += 1
                    continue
                statuses[str(status)] += 1
                if status == 200:
                    durations.append((perf_counter() - started) * 1000)
        finally:
            conn.close()
        return durations, statuses

    with ThreadPoolExecutor(max_workers=clients) as pool:
        futures = [pool.submit(worker, i) for i in range(clients)]
        started = perf_counter()
        deadline = started + seconds
        gate.wait()
        results = [f.result() for f in futures]
        elapsed = perf_counter() - started
    latencies = sorted(x for d, _ in results for x in d)
    statuses = sum((s for _, s in results), Counter())
    n = len(latencies)
    return {"success": n, "elapsed_s": elapsed, "rps": n / elapsed, "p50_ms": median(latencies),
            "p95_ms": latencies[(95 * n - 1) // 100], "p99_ms": latencies[(99 * n - 1) // 100],
            "statuses": statuses}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--java", required=True)
    parser.add_argument("--rust", required=True)
    parser.add_argument("--java-cgroup", required=True)
    parser.add_argument("--rust-cgroup", required=True)
    parser.add_argument("--seconds", type=float, default=5)
    parser.add_argument("--soak-seconds", type=float, default=120)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    targets = {"java": urlsplit(args.java), "rust": urlsplit(args.rust)}
    cgroups = {"java": Cgroup(args.java_cgroup), "rust": Cgroup(args.rust_cgroup)}
    out = args.output.open("w")

    def emit(row):
        print(json.dumps(row), file=out, flush=True)

    for name, cg in cgroups.items():
        ws, anon = cg.memory()
        emit({"phase": "idle_start", "backend": name, "ws_mib": ws, "anon_mib": anon})
    b.preflight(targets)
    for name, url in targets.items():
        for workload in b.WORKLOADS:
            b.measure(url, workload, 10, 6)
        print(f"{name} warmup complete", flush=True)
    for name, cg in cgroups.items():
        ws, anon = cg.memory()
        emit({"phase": "after_warmup", "backend": name, "ws_mib": ws, "anon_mib": anon})

    for trial in (1, 2):
        for clients in b.CONCURRENCIES:
            for workload in b.WORKLOADS:
                order = tuple(targets) if trial == 1 else tuple(targets)[::-1]
                for name in order:
                    m = observed(cgroups[name], b.measure, targets[name], workload, clients, args.seconds)
                    emit({"phase": "workload", "trial": trial, "backend": name, "workload": workload,
                          "clients": clients, **m})
                    print(f"{trial} {clients:2} {workload:10} {name:4} {m['rps']:8.1f} req/s "
                          f"{m['cpu_ms_per_req']:6.2f} cpu-ms/req {m['peak_ws_mib']:6.0f} MiB", flush=True)

    for name in ("java", "rust", "rust", "java"):
        m = observed(cgroups[name], mixed, targets[name], 16, args.soak_seconds / 2)
        emit({"phase": "soak", "backend": name, "clients": 16, **m})
        print(f"soak {name:4} {m['rps']:8.1f} req/s p95 {m['p95_ms']:.1f} ms "
              f"{m['cpu_ms_per_req']:6.2f} cpu-ms/req {m['peak_ws_mib']:6.0f} MiB", flush=True)
    sleep(30)
    for name, cg in cgroups.items():
        ws, anon = cg.memory()
        emit({"phase": "idle_end", "backend": name, "ws_mib": ws, "anon_mib": anon})


if __name__ == "__main__":
    main()
