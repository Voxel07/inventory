#!/usr/bin/env python3
"""Run the same keep-alive workloads against two disposable, identically seeded backends."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from hashlib import md5
from http.client import HTTPConnection, HTTPException
import json
from pathlib import Path
from statistics import median
from threading import Barrier
from time import perf_counter
from urllib.parse import urlsplit
from uuid import UUID, uuid4

HEADERS = {"X-Actor-Id": "inventory-perf", "X-Actor-Name": "Inventory benchmark",
           "X-Actor-Role": "admin", "Content-Type": "application/json"}
LOCATION = "00000000-0000-4000-8000-000000000102"
CONCURRENCIES = (1, 10, 32)
WORKLOADS = ("catalog", "search", "item", "movements", "add_stock", "hot_stock")
STOCK_WRITES = {"add_stock", "hot_stock"}


def item_id(number):
    return str(UUID(md5(f"rust-benchmark-item-{number}".encode()).hexdigest()))


def connection(url):
    return HTTPConnection(url.hostname, url.port, timeout=15)


def exchange(conn, workload, number):
    item = item_id(10000 if workload == "hot_stock" else number)
    if workload in STOCK_WRITES:
        reason = "Comparison benchmark hot item" if workload == "hot_stock" else "Comparison benchmark"
        payload = {"itemId": item, "transactionType": "added", "quantityChanged": 1,
                   "locationId": LOCATION, "reason": reason, "idempotencyKey": str(uuid4())}
        conn.request("POST", "/api/transactions", json.dumps(payload), HEADERS)
    else:
        paths = {"catalog": "/api/items?sort=name&size=100", "search": "/api/items?sort=name&search=Benchmark%20item%2000&size=100",
                 "item": f"/api/items/{item}", "movements": f"/api/transactions?itemId={item}&size=20"}
        conn.request("GET", paths[workload], headers=HEADERS)
    response = conn.getresponse()
    return response.status, response.read()


def preflight(targets):
    """Check observable work before comparing timings."""
    for workload in WORKLOADS:
        fingerprints = []
        for url in targets.values():
            conn = connection(url)
            try:
                status, raw = exchange(conn, workload, 5000)
                if status != 200:
                    raise RuntimeError(f"{url.netloc} {workload}: HTTP {status} {raw[:500]}")
                data = json.loads(raw)
                if workload in ("catalog", "search"):
                    assert len(data) == 100
                    items = [(row["sku"], row["stock"]["onHand"]) for row in data]
                    assert all(sku.startswith("BENCH-") and quantity == 10 for sku, quantity in items)
                    fingerprints.append(items)
                elif workload == "item":
                    assert data["id"] == item_id(5000) and data["stock"]["onHand"] == 10
                    fingerprints.append(data["sku"])
                elif workload == "movements":
                    assert len(data) == 10 and all(row["quantityChanged"] == 1 for row in data)
                    fingerprints.append(sorted(row["id"] for row in data))
                else:
                    assert data["quantityChanged"] == 1 and data["availabilityAfter"] == 11
                    fingerprints.append(data["transactionType"])
            finally:
                conn.close()
        if fingerprints[0] != fingerprints[1]:
            raise RuntimeError(f"Different preflight results for {workload}")


def measure(url, workload, clients, seconds):
    gate = Barrier(clients + 1)
    deadline = 0.0

    def worker(worker_id):
        durations = []
        statuses = Counter()
        response_bytes = 0
        conn = connection(url)
        sequence = worker_id
        try:
            gate.wait()
            while (started := perf_counter()) < deadline:
                # Read and write disjoint items, with each client cycling through its own set.
                offset = 5001 if workload in STOCK_WRITES else 1
                count = 4999
                number = offset + sequence % count
                sequence += clients
                try:
                    status, body = exchange(conn, workload, number)
                except (OSError, HTTPException) as error:
                    conn.close()
                    statuses[type(error).__name__] += 1
                    continue
                statuses[str(status)] += 1
                if status == 200:
                    durations.append((perf_counter() - started) * 1000)
                    response_bytes += len(body)
        finally:
            conn.close()
        return durations, statuses, response_bytes

    with ThreadPoolExecutor(max_workers=clients) as pool:
        futures = [pool.submit(worker, worker_id) for worker_id in range(clients)]
        started = perf_counter()
        deadline = started + seconds
        gate.wait()
        results = [future.result() for future in futures]
        elapsed = perf_counter() - started
    latencies = sorted(latency for durations, _, _ in results for latency in durations)
    statuses = sum((statuses for _, statuses, _ in results), Counter())
    success = len(latencies)
    if success != statuses.total() or success == 0:
        raise RuntimeError(f"{url.netloc} {workload} at {clients} clients: {statuses}")
    return {"success": success, "elapsed_s": elapsed, "rps": success / elapsed,
            "p50_ms": median(latencies), "p95_ms": latencies[(95 * success - 1) // 100],
            "p99_ms": latencies[(99 * success - 1) // 100], "statuses": statuses,
            "mean_response_bytes": sum(size for _, _, size in results) / success}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--java", required=True)
    parser.add_argument("--rust", required=True)
    parser.add_argument("--seconds", type=float, default=3)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    targets = {name: urlsplit(getattr(args, name)) for name in ("java", "rust")}
    for url in targets.values():
        if url.scheme != "http" or url.hostname not in {"127.0.0.1", "localhost", "::1"} or not url.port:
            parser.error("Use loopback HTTP URLs with explicit ports for disposable backends")
    if args.seconds <= 0 or targets["java"] == targets["rust"]:
        parser.error("Set a positive sample duration and supply two distinct URLs")

    preflight(targets)
    for name, url in targets.items():
        for workload in WORKLOADS:
            measure(url, workload, 10, 6)
        print(f"{name} warmup complete", flush=True)

    with args.output.open("w") as output:
        for trial in (1, 2):
            for clients in CONCURRENCIES:
                for workload in WORKLOADS:
                    order = tuple(targets)
                    if trial == 2:
                        order = order[::-1]
                    for name in order:
                        metrics = measure(targets[name], workload, clients, args.seconds)
                        row = {"trial": trial, "backend": name, "workload": workload, "clients": clients, **metrics}
                        print(json.dumps(row), file=output, flush=True)
                        print(f"{trial} {clients:2} {workload:10} {name:4} {metrics['rps']:7.1f} req/s", flush=True)


if __name__ == "__main__":
    main()
