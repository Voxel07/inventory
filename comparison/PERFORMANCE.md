# Quarkus native vs. Rust: final benchmark

Measured on 2026-11-29 with the production images of both backends. Each ran on the same two logical CPUs against a fresh database. **Rust served more requests per second in 17 of 18 workload and concurrency combinations and tied the last one (item detail at 10 clients). It needed 4.6–64× less CPU per request and about 25× less memory.** All 104,762 timed requests returned HTTP 200. [Raw results](results/2026-11-29-native-images.jsonl)

## Summary

| Metric | Quarkus native | Rust | Ratio |
| --- | ---: | ---: | ---: |
| Mixed soak at 16 clients, mean of two 60 s runs | 113.8 req/s | 135.7 req/s | 1.19× |
| Mixed soak p95 / p99 | 307 / 388 ms | 238 / 282 ms | |
| CPU per request in the mixed soak | 13.5 ms | 0.73 ms | 18× less |
| CPU used during the soak (limit 2 CPUs) | 1.54 CPUs | 0.10 CPUs | |
| CPU per request, all workloads at 10 and 32 clients | 20.9 ms | 0.88 ms | 24× less |
| Memory at idle after start | 149 MiB | 2 MiB | |
| Memory peak under load | 357 MiB | 15 MiB | 24× less |
| Memory at idle 30 s after the soak | 339 MiB | 9 MiB | 37× less |
| Image size | 286 MB | 79 MB | |
| Image build on this host | 6 min 55 s (native-image peak RSS 8.2 GB) | 3 min 50 s (cold cargo cache) | |

Memory is the container working set (cgroup `memory.current` minus inactive file cache), sampled every 200 ms. CPU is the container's cgroup `usage_usec` delta divided by the successful requests.

In the soak Quarkus used most of its two CPUs, so the API process limited its throughput. Rust stayed at 0.10 CPUs, so PostgreSQL (also limited to two logical CPUs) limited its throughput. On a production host Rust leaves nearly all of the CPU to PostgreSQL and other services. Startup was 0.29 s for Quarkus native and immediate for Rust. Startup matters little for a long-running single container.

## Workloads

Each entry is the mean of two 5-second trials. The trials alternate which backend runs first. The catalog and search rows return 100 items each with expanded locations and stock.

| Clients | Workload | Quarkus req/s | Rust req/s | Rust/Quarkus | Quarkus p95 | Rust p95 | Quarkus CPU ms/req | Rust CPU ms/req |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | Catalog page (100 items) | 17.5 | 30.7 | 1.75× | 69.4 ms | 35.8 ms | 31.48 | 0.80 |
| 1 | Catalog search | 17.1 | 32.7 | 1.91× | 74.4 ms | 32.7 ms | 31.94 | 0.79 |
| 1 | Item detail | 127.7 | 225.2 | 1.76× | 9.2 ms | 5.0 ms | 4.31 | 0.49 |
| 1 | Item movements | 194.4 | 422.1 | 2.17× | 6.2 ms | 2.8 ms | 2.72 | 0.59 |
| 1 | Add stock across items | 52.8 | 113.1 | 2.14× | 21.5 ms | 10.0 ms | 8.58 | 1.29 |
| 1 | Add stock to one item | 42.1 | 86.5 | 2.06× | 28.2 ms | 13.6 ms | 8.45 | 1.42 |
| 10 | Catalog page (100 items) | 30.0 | 36.7 | 1.22× | 485.4 ms | 302.6 ms | 49.68 | 0.78 |
| 10 | Catalog search | 31.0 | 38.9 | 1.26× | 424.0 ms | 282.9 ms | 48.46 | 0.77 |
| 10 | Item detail | 392.1 | 384.1 | 0.98× | 37.7 ms | 33.4 ms | 4.95 | 0.46 |
| 10 | Item movements | 593.0 | 1,005.7 | 1.70× | 23.2 ms | 12.9 ms | 3.19 | 0.59 |
| 10 | Add stock across items | 172.9 | 232.7 | 1.35× | 81.6 ms | 50.5 ms | 9.16 | 1.24 |
| 10 | Add stock to one item | 43.9 | 88.5 | 2.02× | 314.7 ms | 124.5 ms | 8.98 | 1.43 |
| 32 | Catalog page (100 items) | 28.8 | 36.7 | 1.28× | 1,740.7 ms | 915.4 ms | 50.36 | 0.79 |
| 32 | Catalog search | 30.3 | 38.5 | 1.27× | 1,597.8 ms | 923.1 ms | 48.77 | 0.77 |
| 32 | Item detail | 369.4 | 385.3 | 1.04× | 165.2 ms | 91.0 ms | 5.15 | 0.48 |
| 32 | Item movements | 563.0 | 1,008.0 | 1.79× | 101.3 ms | 35.5 ms | 3.30 | 0.60 |
| 32 | Add stock across items | 166.3 | 234.0 | 1.41× | 301.6 ms | 146.3 ms | 9.31 | 1.24 |
| 32 | Add stock to one item | 39.9 | 83.2 | 2.09× | 1,121.6 ms | 419.9 ms | 8.91 | 1.45 |

At item detail with 10 and 32 clients, both backends were limited by PostgreSQL, not the API. Rust still had the lower p95 latency and used about a tenth of the CPU.

The mixed soak repeats the workloads in fixed proportions: 40% item detail, 25% movements, 10% catalog, 10% search and 15% stock additions. Its order was Quarkus, Rust, Rust, Quarkus.

## Setup

- Intel Core i7-7700HQ (4 cores, 8 threads), Linux 6.12, Docker 29.7. All containers used host networking and loopback.
- **Quarkus**: `backend/Dockerfile.native`. Quarkus 3.40.1.2, Mandrel 25.0.5, `-O2`, x86-64-v3, Serial GC, run with the image defaults `-Xmx512m -Xmn256m`. Custom `bench` profile with development header authentication, `INVENTORY_PROCESS_ROLE=api`, `DB_POOL_SIZE=5` and `API_RATE_LIMIT_REQUESTS=1000000`. OpenTelemetry export was disabled.
- **Rust**: `backend/rust/Dockerfile`, a release build. `RUST_DEV_AUTH=true`, `INVENTORY_PROCESS_ROLE=api`, `DATABASE_MAX_CONNECTIONS=5`. The measured build had no rate limit. Rust now enforces one, so add `API_RATE_LIMIT_REQUESTS=1000000` when you reproduce the run.
- Both APIs were pinned to CPUs 0 and 4 (one physical core with its hyperthread), each with a 768 MiB memory limit. Only one backend was under load at a time.
- PostgreSQL 18.6 was pinned to CPUs 1 and 5 with 2 GiB of memory. It used tmpfs storage and the production compose flags, with JIT left at its default (Rust disables JIT on its own connections). Two fresh databases were each seeded with the baseline, `backend/rust/dev-seed.sql`, `tests/fixtures/rust-benchmark.sql` and `benchmark-fixture.sql`. Each held 10,002 items, 100,002 movements and 10,000 positions.
- The Python client was pinned to CPUs 2, 3, 6 and 7. It used one keep-alive connection per client and checked identical results on both backends before timing ([benchmark.py](benchmark.py) preflight). Each workload warmed for 6 s at 10 clients per backend.

## Reproduce

Seed the two databases as described in [the README](README.md#http-performance-comparison). Start both images with the settings above, then pass each container's cgroup directory:

```sh
cg() { echo /sys/fs/cgroup/system.slice/docker-$(docker inspect -f '{{.Id}}' "$1").scope; }
taskset -c 2,3,6,7 python3 comparison/benchmark_containers.py \
  --java http://127.0.0.1:18084 --rust http://127.0.0.1:18094 \
  --java-cgroup "$(cg bench-java)" --rust-cgroup "$(cg bench-rust)" \
  --seconds 5 --soak-seconds 120 --output comparison/out/native/results.jsonl
```
