# Throughput of graphpg-worker

[`bench.rs`](../../crates/graphpg-worker/examples/bench.rs) adds jobs that do nothing, runs them all, and then adds single jobs to see how soon each starts. The idea is from [River's benchmark](https://riverqueue.com/docs/benchmarks). It measures the queue, not your jobs: a job that makes a request of 50 ms is limited by `concurrency`, not by this.

```bash
docker run --rm -d --name bench-pg --cpus 4 --shm-size 1g -p 5498:5432 -e POSTGRES_PASSWORD=postgres postgres:18
DATABASE_URL=postgres://postgres:postgres@localhost:5498/postgres RUST_LOG=warn CONCURRENCY=500 \
  cargo run --release -p graphpg-worker --example bench
```

It uses a queue of its own and deletes only the jobs of that, but it installs the tables of the worker, so use a database for tests. Settings: `JOBS` (50000), `CONCURRENCY` (500), `CONNECTIONS` (50), `LIMIT_SECONDS` (60).

## Results

December 2026, 30,000 jobs, the median of three runs in turn. PostgreSQL 18 in a container with 4 CPUs and its default settings, the client on 8 CPU threads of the same computer, 50 connections. River is its own benchmark for Rust (`riverqueue bench -n 30000`, 0.6.0 at `b1569b8`).

| Slots | graphpg-worker | River |
| ---: | ---: | ---: |
| 50 | 8,542 jobs/s | 9,818 jobs/s |
| 500 | 24,605 jobs/s | 48,496 jobs/s |
| 2,000 | 31,201 jobs/s | 45,994 jobs/s |

A single job started 3 to 5 ms after its insert began (median of a run). The runs varied a lot, River's with 2,000 slots from 25,000 to 60,000, so read small differences as none.

## What made a difference

- **Storing results in the background**, many at once, while the worker takes the next jobs. River does this too. Before, the worker did one after the other, each waited for the disk, and it did about half as many jobs.
- **Not the indexes.** `apalis.jobs` has two of its indexes twice. Removing them made no difference we could measure.
