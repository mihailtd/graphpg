# Running the worker in production (`graphpg-worker`)

- [Several containers: `role`](#several-containers-role)
- [Health checks and metrics](#health-checks-and-metrics)
- [Installing with a restricted role](#installing-with-a-restricted-role)
- [Upgrading](#upgrading)
- [Command line](#command-line)

## Several containers: `role`

One image does everything, or splits the work. `worker.role` in the configuration, or `--role` on the command line (which wins), says what a process does:

| Role | UI and API | Jobs and schedules | Use it for |
| :--- | :--- | :--- | :--- |
| `all` (default) | when `board.enabled` | yes | one container that does everything |
| `board` | yes | no | the container people open in a browser |
| `worker` | no | yes | more capacity: run as many as you need |

The processes only share PostgreSQL. They never call each other: without the board, jobs and schedules keep running. Give every container the same configuration file:

```yaml
# compose.yaml
services:
  board:
    image: ghcr.io/mihailtd/graphpg-worker:latest
    command: ["--mode", "prod", "--role", "board"]
    ports: ["8081:8081"]
  worker:
    image: ghcr.io/mihailtd/graphpg-worker:latest
    command: ["--mode", "prod", "--role", "worker"]
    deploy: { replicas: 3 }
```

(Both need `DATABASE_URL` and `graphpg-worker.yaml`, as in the [quick start](worker.md#quick-start), and `board.listen: 0.0.0.0:8081` to be reachable from outside the container.)

What to know when you add workers:

- **Every job goes to one worker**, and [each schedule slot adds one job](worker-jobs.md#cron-schedules-and-backfill). A job whose worker crashes runs again, so targets should tolerate repeats.
- **`concurrency` and `rate_limit` are per process.** Three workers with `max: 10, per: 1s` make up to 30 calls a second.
- **Each process opens up to `database.pool_size` connections** (default 20). Lower it, or raise `max_connections` in PostgreSQL, before you run many.
- **Connect the worker to PostgreSQL directly**, or through a pooler in session mode. The worker has a pool of its own, and uses `LISTEN` and session locks, which poolers such as PgBouncer do not support in transaction mode.
- **A pause reaches every worker within 2 seconds.** Jobs already running finish.
- **A worker for some queues only** has a configuration file with just those queues and their targets.

## Health checks and metrics

Health probes and metrics are served outside `board.auth` so Kubernetes and Prometheus can always reach them (and remain available even when `board.enabled: false` in production):

- `GET /health` — process liveness (`200 {"status":"ok"}`).
- `GET /ready` — `200` when PostgreSQL answers (`SELECT 1`) and every queue and cron worker is running, else `503` with the reason.
- `GET /metrics` (configurable via `telemetry.metrics.path`) — Prometheus text format:
  - `graphpg_worker_build_info{version}`
  - `graphpg_worker_jobs_total{queue, target, outcome}` (`completed` | `retry` | `dead` | `snoozed`)
  - `graphpg_worker_job_duration_seconds{queue, target}` histogram
  - `graphpg_worker_queue_depth{queue, state}` gauge from `apalis.jobs`; `Waiting` are workflows that wait at a step (before 1.8.0 they counted as `Failed`)
  - `graphpg_worker_active_workers` gauge from `apalis.workers`: workers with a heartbeat within `heartbeat_interval * missed_heartbeats`

The same metrics, traces of every run and logs can be pushed to an OpenTelemetry collector, Grafana, Datadog and others: see [Observability](observability.md#the-worker).

The *Logs* page of the UI shows the logs of all containers, kept in PostgreSQL for 7 days ([configuration](worker-ui.md#logs-of-all-containers)).

## Installing with a restricted role

By default the worker creates and upgrades its schemas itself (`worker.install: auto`). With `manual`, it creates nothing:

Run the output of `graphpg-worker sql` as the owner of `apalis.jobs`, again after every upgrade. The worker's role needs `USAGE` on the schemas `apalis` and `graphpg_worker`, and there `SELECT, INSERT, UPDATE, DELETE` on all tables, `USAGE` on all sequences and `EXECUTE` on all functions. It needs no right to create tables: `maintain_logs`, which adds and drops the partitions of the logs, runs as its owner.

## Upgrading

1. With `worker.install: manual`, run the output of the new version's `graphpg-worker sql` first.
2. Replace the containers. A worker that stops gets `worker.shutdown_grace` to finish its jobs; what it does not finish runs again. From 1.6.2 on, several can share the database, so you can replace them one by one.
3. `graphpg-worker check` tells you before that whether the new version accepts your configuration.

From 1.10.0 on, triggers of `on_change` also say [who made a change](audit.md#who-made-a-change). The first new worker makes them again, which takes a short lock on each table.

From 1.11.0 on, finished jobs lose the claims of their user, with a trigger on `apalis.jobs`. With `install: manual`, run the output of `graphpg-worker sql` before you start the new version, which does not start without it. Requests also stop following [redirects to another server](worker-workflows.md#connections): if a job fails with such an error, put the new address in the configuration.

The [changelog](../CHANGELOG.md) names changes in behaviour.

## Command line

- `graphpg-worker [--config path] [--mode dev|prod] [--role all|board|worker]` — start the worker runtime and HTTP server.
- `graphpg-worker check` — load, expand `${VAR}` / `${VAR:-default}` placeholders, validate YAML configuration, and exit. Pass `--mode` and `--role` to check them too.
- `graphpg-worker sql` — print the SQL façade DDL for `worker.install: manual` migration pipelines.
- `graphpg-worker schema` — print the Draft 2020-12 JSON Schema for editor YAML validation.
