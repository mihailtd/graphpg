# Background worker (`graphpg-worker`)

`graphpg-worker` is a companion Rust binary for durable background jobs, delayed workflows, cron schedules and operational monitoring, backed by **PostgreSQL alone**. No Redis, Valkey, RabbitMQ or Node.js runtime is required.

It is built on [`apalis`](https://github.com/apalis-dev/apalis) (`apalis-postgres`, `apalis-cron` and the embedded `apalis-board` dashboard), sharing graphpg's configuration conventions, Standard Webhooks signing, OAuth 2.0 / OIDC JWT validation and Prometheus telemetry while keeping the API server strictly single-statement per request ([why](extending.md)).

- [Event triggers vs. graphpg-worker](#event-triggers-vs-graphpg-worker)
- [Quick start](#quick-start)
- [SQL façade (`graphpg_worker`)](#sql-façade-graphpg_worker)
- [Targets: HTTP webhooks and SQL functions](#targets-http-webhooks-and-sql-functions)
- [Delivery, retries and rolling deploys](#delivery-retries-and-rolling-deploys)
- [Cron schedules and backfill](#cron-schedules-and-backfill)
- [Dynamic pausing and dead-letter replay](#dynamic-pausing-and-dead-letter-replay)
- [Operations dashboard and SSO (`apalis-board`)](#operations-dashboard-and-sso-apalis-board)
- [Observability and CLI](#observability-and-cli)
- [Configuration reference](#configuration-reference)

## Event triggers vs. graphpg-worker

graphpg includes built-in [event triggers](events.md) (`events:` in `graphpg.yaml`) alongside `graphpg-worker`. They solve adjacent problems:

| | Built-in `events:` | `graphpg-worker` |
| :--- | :--- | :--- |
| Primary trigger | Row changes (`AFTER INSERT / UPDATE / DELETE`) and cron | Explicit `graphpg_worker.enqueue()` calls, bulk batches, delayed steps and cron |
| Execution model | Inline inside `graphpg` (HTTP webhook targets) | Dedicated binary / deployment (`http` and `sql` targets) |
| Named queues | Shared delivery pool | Per-queue concurrency, timeouts, retry curves and rate limits |
| Idempotency & debouncing | Unique `(trigger_name, scheduled_for)` on crons | `job_key_mode`: `dedupe`, `replace` (debounce), `preserve_run_at` (coalesce) |
| Cancel / reschedule | Direct SQL on `graphpg_events.event` | `cancel(queue, key)` and `reschedule(queue, key, run_at)` in SQL |
| Dynamic pausing | — | Pause and resume per target, per queue, or per job flag without restarts |
| Operations UI | SQL queries | Embedded `apalis-board` web UI, live SSE logs, JSON/OIDC API |

## Quick start

Run the published distroless image (`ghcr.io/mihailtd/graphpg-worker`):

```bash
docker run --rm -p 8081:8081 \
  -e DATABASE_URL=postgres://user:pass@host.docker.internal/mydb \
  -v "$PWD/graphpg-worker.yaml:/app/graphpg-worker.yaml:ro" \
  ghcr.io/mihailtd/graphpg-worker:1.6.0 --mode dev
```

Or build from source:

```bash
cargo install --path crates/graphpg-worker
DATABASE_URL=postgres://user:pass@localhost/mydb graphpg-worker --config graphpg-worker.yaml --mode dev
```

A minimal `graphpg-worker.yaml`:

```yaml
database:
  pool_size: 20

worker:
  queues:
    emails:
      concurrency: 8
      timeout: 15s
    workflows:
      concurrency: 4
  targets:
    send_welcome_email:
      kind: http
      queue: emails
      url: ${APP_INTERNAL_URL}/api/internal/jobs/welcome-email
      secret: ${WORKER_WEBHOOK_SECRET}   # whsec_...
    dispatch_reminders:
      kind: sql
      queue: workflows
      role: app_worker
      statement: "SELECT app.dispatch_due_reminders($1)"
      pass_payload: true
```

On startup (`install: auto`, the default), `graphpg-worker` runs `apalis-postgres` migrations (`apalis.jobs`, `apalis.workers`) and installs the idempotent SQL façade in the configured schema (`graphpg_worker`).

The first start needs `CREATE` on the database, for those two schemas. It needs nothing in `public`:

```sql
CREATE ROLE background_worker LOGIN PASSWORD '...';
GRANT CREATE ON DATABASE app TO background_worker;
```

The extensions the queue uses (`pgcrypto` for older migrations, `hstore`) are trusted, so the same grant covers them; when they are not installed yet, they go into the `apalis` schema.

Enqueue a job from any PostgreSQL function, trigger or migration — inside the same transaction as your write:

```sql
SELECT graphpg_worker.enqueue(
    p_queue           => 'emails',
    p_target          => 'send_welcome_email',
    p_payload         => jsonb_build_object('user_id', NEW.id),
    p_run_at          => now() + interval '5 minutes',
    p_idempotency_key => 'welcome:' || NEW.id
);
```

If the enclosing transaction rolls back, the job is never visible to any worker.

## SQL façade (`graphpg_worker`)

All queue writes and operational mutations live in PostgreSQL functions under `worker.schema` (default `graphpg_worker`):

| Function | Signature & behaviour |
| :--- | :--- |
| **`enqueue`** | `enqueue(p_queue, p_target, p_payload DEFAULT '{}', p_run_at DEFAULT now(), p_idempotency_key DEFAULT NULL, p_priority DEFAULT 0, p_max_attempts DEFAULT 10, p_job_key_mode DEFAULT 'dedupe', p_flags DEFAULT ARRAY[]::text[]) -> text` — returns the job ULID and sends `pg_notify('apalis::job::insert', ...)` for immediate pickup. |
| **`enqueue_many`** | `enqueue_many(p_jobs jsonb) -> text[]` — inserts hundreds of jobs in a single SQL statement. Each object in the JSON array supports `queue`, `target`, `payload`, `run_at`, `idempotency_key`, `priority`, `max_attempts`, `job_key_mode`, and `flags`. |
| **`cancel`** | `cancel(p_queue, p_idempotency_key) -> boolean` — marks a matching `Pending` or `Queued` job `Killed` inside the caller's transaction (for example, cancelling a scheduled appointment reminder when the appointment is cancelled). |
| **`reschedule`** | `reschedule(p_queue, p_idempotency_key, p_run_at) -> boolean` — updates `run_at` on a `Pending` job (for example, when an appointment moves) and sends `NOTIFY` if `p_run_at <= now()`. |
| **`replay`** | `replay(p_job_id) -> boolean` — resets one `Killed` or `Failed` job back to `Pending` (`attempts = 0`, `run_at = now()`) and wakes workers. |
| **`replay_queue`** | `replay_queue(p_queue, p_limit DEFAULT 100) -> integer` — atomically replays up to `p_limit` dead/failed jobs in `p_queue` using `FOR UPDATE SKIP LOCKED`. Jobs stopped by `cancel` are skipped; `replay` brings one back by ID. |
| **`pause_target` / `resume_target`** | `pause_target(p_target, p_reason DEFAULT NULL)` / `resume_target(p_target) -> boolean` |
| **`pause_queue` / `resume_queue`** | `pause_queue(p_queue, p_reason DEFAULT NULL)` / `resume_queue(p_queue) -> boolean` |
| **`pause_flag` / `resume_flag`** | `pause_flag(p_flag, p_reason DEFAULT NULL)` / `resume_flag(p_flag) -> boolean` |
| **`cleanup`** | `cleanup(p_completed_retention DEFAULT interval '7 days', p_dead_retention DEFAULT interval '30 days') -> integer` — prunes expired `Done`, `Killed` and exhausted `Failed` rows. |

### `job_key_mode` for debouncing and coalescing

When `p_idempotency_key` matches an existing row on `(job_type, idempotency_key)`:

- **`dedupe`** (default): `ON CONFLICT DO NOTHING` — keeps the existing job untouched and returns its ID.
- **`replace`**: While `Pending`, replaces `job` (target, payload and flags), `run_at`, `priority` and `max_attempts`, emitting `NOTIFY` if now due. Useful for **debouncing** (e.g. a user edits a profile five times, trigger a search re-index 30 seconds after the last edit).
- **`preserve_run_at`**: While `Pending`, updates `job`, `priority` and `max_attempts` while keeping the original `run_at`. Useful for **coalescing** events into a scheduled digest without pushing back the deadline.

If a conflicting job is already `Running` or completed, all three modes leave the existing record intact and return its ID.

### Bulk enqueue example

```sql
SELECT graphpg_worker.enqueue_many(
    jsonb_agg(
        jsonb_build_object(
            'queue', 'imports',
            'target', 'process_lab_report',
            'payload', jsonb_build_object('report_id', r.id),
            'idempotency_key', 'lab:' || r.id,
            'flags', jsonb_build_array('tenant:' || r.clinic_id)
        )
    )
)
FROM pending_reports r;
```

## Targets: HTTP webhooks and SQL functions

Each job selects a named target defined in `worker.targets.<name>`. Targets belong to a declared `queue`; mismatched `(queue, target)` pairs abort immediately as a programming error.

### `kind: http`

Sends an HTTP `POST` JSON payload with [Standard Webhooks](https://www.standardwebhooks.com/) headers (`webhook-id`, `webhook-timestamp`, `webhook-signature`):

```json
{
  "id": "01J...",
  "queue": "workflows",
  "target": "post_visit_feedback",
  "attempt": 1,
  "payload": { "encounter_id": "..." }
}
```

- When `secret` is set, `webhook-signature` is `v1,<base64(HMAC-SHA256(key, "{id}.{timestamp}.{body}"))>` where `whsec_` secrets are base64-decoded (raw UTF-8 bytes otherwise) — the same verification format used by [event triggers](events.md#verifying-requests).
- Any `2xx` status marks the job `Done`.
- `408`, `429`, `5xx`, and network/timeout errors are retried with exponential backoff.
- Other `4xx` responses abort and dead-letter immediately unless `retry_4xx: true` is set on the target.

### `kind: sql`

Executes a PostgreSQL statement inside a transaction directly from the worker pool — avoiding HTTP hops for database-native jobs:

- If `role` is configured, executes `SET LOCAL ROLE "<role>"` at the start of the transaction.
- If `statement_timeout` is configured, executes `SET LOCAL statement_timeout = '<ms>ms'`.
- If `pass_payload: true`, binds the job's JSON `payload` as `$1` (`jsonb`).
- Constraint/syntax/privilege errors (SQLSTATE classes `22`, `23`, `42`) abort immediately; transient database/lock errors trigger retry backoff.

## Delivery, retries and rolling deploys

- **Hybrid wakeup:** Each queue polls using `apalis-postgres`'s `Pubsub` (`LISTEN apalis::job::insert`) combined with a fallback `worker.poll_interval` (default `1s`), so immediate jobs wake on `NOTIFY` while delayed `run_at` jobs and completion acknowledgments never stall.
- **Retries and backoff:** Retries use `backoff * 2^(attempt - 1)` capped at `max_backoff` (default `10s` to `1h`) with optional ±20% `jitter`, persisting the delayed `run_at` in PostgreSQL before returning to `apalis`. Once `attempt >= max_attempts`, the job is dead-lettered (`Killed`).
- **Rolling-deploy safety (`unknown_target: snooze`):** During a rolling upgrade, a newly deployed app pod may enqueue a job for a target that an older worker pod does not yet know. With `worker.unknown_target: snooze` (the default), the older worker leaves the job retriable (`run_at` pushed forward by `unknown_target_snooze`, `max_attempts` incremented so retry budget is preserved) instead of dead-lettering it. Set `abort` to dead-letter unknown targets immediately.
- **Retention:** When `worker.retention.enabled` is `true` (default), a background loop periodically calls `<schema>.cleanup(...)` to delete `Done` rows older than `completed` (`7d`) and `Killed` / exhausted `Failed` rows older than `dead` (`30d`).
- **Restarts and several instances:** Each start registers its queue workers under names of its own, so a restarted worker processes jobs right away and any number of instances can share a database. Jobs that a crashed instance was running are queued again once its heartbeat is `heartbeat_interval * missed_heartbeats` old (default `1m`). The retention loop deletes registrations unused for a day.
- **Failed workers:** A queue or cron worker that fails (for example because the database went away) starts again by itself after `1s`, doubled on each further failure up to `30s`. Until it runs, `/ready` answers `503`. Jobs it was running are queued again like those of a crashed instance, so targets may see a job twice.

## Cron schedules and backfill

Schedules under `worker.schedules` run on `apalis-cron` with:

- Standard 5-field (`0 * * * *`), 6-field with seconds (`*/30 * * * * *`), and `@hourly`/`@daily`/`@weekly`/`@monthly`/`@yearly` expressions.
- IANA `timezone` support via `chrono-tz` (for example `Europe/Bucharest`, `UTC`).
- **Multi-instance deduplication:** Each cron tick enqueues with `idempotency_key = "cron:<schedule>:<rfc3339_slot>"` so running multiple worker replicas never executes the same slot twice.
- **Catch-up backfill (`catch_up: latest | none`):** `latest` (default) tracks the last executed slot in `<schema>.schedule_state` and runs the single most recent missed slot if workers were down during an outage; `none` skips missed slots.

## Dynamic pausing and dead-letter replay

Operators can pause delivery at three granularities without editing YAML or restarting workers:

1. **Per target** (`pause_target` / `POST /api/v1/graphpg/targets/{target}/pause`) — pause a single webhook or SQL handler when its downstream service is down.
2. **Per queue** (`pause_queue` / `POST /api/v1/graphpg/queues/{queue}/pause`) — drain pause an entire queue.
3. **Per job flag** (`pause_flag` / `POST /api/v1/graphpg/flags/{flag}/pause`) — pause only jobs tagged with a matching string in `p_flags` (for example `tenant:clinic_42` or `provider:smtp`), letting every other tenant's jobs keep running.

Paused jobs are snoozed by `pause_recheck_interval` (default `30s`) without consuming their `max_attempts` budget. Pauses are cached in memory for 2 seconds and invalidated immediately on HTTP API calls.

## Operations dashboard and SSO (`apalis-board`)

`graphpg-worker` embeds `apalis-board` (the queue inspection SPA, JSON endpoints under `/api/v1/*`, and live SSE log stream at `/api/v1/events`) alongside operational endpoints under `/api/v1/graphpg`:

- `POST /api/v1/graphpg/jobs/{id}/replay`
- `POST /api/v1/graphpg/queues/{queue}/replay?limit=100`
- `GET /api/v1/graphpg/targets/paused`, `POST /api/v1/graphpg/targets/{target}/pause`, `POST /api/v1/graphpg/targets/{target}/resume`
- `GET /api/v1/graphpg/queues/paused`, `POST /api/v1/graphpg/queues/{queue}/pause`, `POST /api/v1/graphpg/queues/{queue}/resume`
- `GET /api/v1/graphpg/flags/paused`, `POST /api/v1/graphpg/flags/{flag}/pause`, `POST /api/v1/graphpg/flags/{flag}/resume`

### Security and fail-closed startup

- In `--mode dev`, `board.enabled` defaults to `true`.
- In `--mode prod`, `board.enabled` defaults to `false`. Enabling `board.enabled: true` in `--mode prod` **refuses to start** unless `board.auth` configures at least one authentication mechanism (`bearer_token`, `trusted_header`, or `oidc`).
- **`board.auth.oidc`** validates asymmetric Bearer JWTs (`RS*`, `PS*`, `ES256/384`, `EdDSA`) via OIDC discovery + JWKS caching, checks `issuer` and `audience`, and optionally enforces `required_claim` (supporting scalar strings, arrays, dot-paths, and role maps such as ZITADEL's `urn:zitadel:iam:org:project:roles`), returning `401` for invalid tokens and `403` when the claim does not match.

## Observability and CLI

Health probes and metrics are served outside `board.auth` so Kubernetes and Prometheus can always reach them (and remain available even when `board.enabled: false` in production):

- `GET /health` — process liveness (`200 {"status":"ok"}`).
- `GET /ready` — `200` when PostgreSQL answers (`SELECT 1`) and every queue and cron worker is running, else `503` with the reason.
- `GET /metrics` (configurable via `telemetry.metrics.path`) — Prometheus text format:
  - `graphpg_worker_build_info{version}`
  - `graphpg_worker_jobs_total{queue, target, outcome}` (`completed` | `retry` | `dead` | `snoozed`)
  - `graphpg_worker_job_duration_seconds{queue, target}` histogram
  - `graphpg_worker_queue_depth{queue, state}` gauge from `apalis.jobs`
  - `graphpg_worker_active_workers` gauge from `apalis.workers`: workers with a heartbeat within `heartbeat_interval * missed_heartbeats`

CLI commands:

- `graphpg-worker [--config path] [--mode dev|prod]` — start the worker runtime and HTTP server.
- `graphpg-worker check` — load, expand `${VAR}` / `${VAR:-default}` placeholders, validate YAML configuration, and exit.
- `graphpg-worker sql` — print the SQL façade DDL for `worker.install: manual` migration pipelines.
- `graphpg-worker schema` — print the Draft 2020-12 JSON Schema for editor YAML validation.

## Configuration reference

Set `DATABASE_URL` in the environment (`database.url` in YAML is rejected so credentials never enter version control; see [configuration](configuration.md#secret-environment-variables)).

```yaml
database:
  pool_size: 20

worker:
  schema: graphpg_worker        # schema holding enqueue/cancel/replay/pause functions & tables
  install: auto                 # auto | manual (`graphpg-worker sql`)
  shutdown_grace: 30s
  heartbeat_interval: 15s
  missed_heartbeats: 4
  batch_size: 20
  poll_interval: 1s
  unknown_target: snooze        # snooze (rolling-deploy safe) | abort
  unknown_target_snooze: 15s
  pause_recheck_interval: 30s

  retention:
    enabled: true
    completed: 7d
    dead: 30d
    interval: 1h

  queues:
    <name>:
      concurrency: 4            # default: 4
      timeout: 30s              # per-attempt timeout (default: 30s)
      max_attempts: 10          # optional override for retry.max_attempts
      batch_size: 20            # optional override for worker.batch_size
      retry:
        max_attempts: 10
        backoff: 10s
        max_backoff: 1h
        jitter: true
      rate_limit:               # optional per-worker-instance rate limit
        max: 50
        per: 1s

  targets:
    <http_target>:
      kind: http
      queue: <queue>
      url: https://service.internal/hook
      secret: ${WEBHOOK_SECRET} # optional whsec_<base64> or raw string
      headers: { x-team: core }
      timeout: 30s              # optional override
      retry_4xx: false          # true retries non-408/429 4xx responses
    <sql_target>:
      kind: sql
      queue: <queue>
      role: worker_role         # optional SET LOCAL ROLE
      statement: "SELECT app.run_job($1)"
      statement_timeout: 15s    # optional SET LOCAL statement_timeout
      pass_payload: true        # binds payload as $1 (jsonb)

  schedules:
    <name>:
      cron: "0 * * * *"         # 5-field, 6-field (seconds), or @alias
      timezone: UTC             # IANA timezone name
      target: <target>
      payload: {}
      catch_up: latest          # latest | none

board:
  enabled: true                 # defaults to true in dev, false in prod
  listen: 127.0.0.1:8081
  auth:
    bearer_token: ${BOARD_BEARER_TOKEN}
    trusted_header:
      name: x-forwarded-groups
      allowed_values: [platform_admin]
    oidc:
      issuer: https://auth.example.com
      audience: graphpg-worker-board
      leeway_seconds: 30
      required_claim:
        path: urn:zitadel:iam:org:project:roles
        contains: platform_admin

telemetry:
  logs:
    level: info
    format: text                # text | json
  metrics:
    enabled: true
    path: /metrics
```

## Frequently asked questions

### Do I need Redis or RabbitMQ to run `graphpg-worker`?
No. `graphpg-worker` stores queues, locks, retries, dead letters, paused flags, and cron schedule state in PostgreSQL alone via `apalis-postgres`, using `FOR UPDATE SKIP LOCKED` and `LISTEN`/`NOTIFY` alongside a configurable polling interval.

### When should I use `events:` vs `graphpg-worker`?
Use `events:` for lightweight `AFTER INSERT/UPDATE/DELETE` webhooks dispatched inline by the `graphpg` server. Use `graphpg-worker` when you want process isolation from the API server, named per-queue concurrency and rate limits, SQL function targets (`kind: sql`), debouncing/coalescing (`job_key_mode`), dynamic target/queue/flag pausing, or the embedded `apalis-board` dashboard.

### Is `apalis-board` safe to expose in production?
In `--mode prod`, `board.enabled` defaults to `false`. If you enable it in production, `graphpg-worker` refuses to start unless `board.auth` configures `bearer_token`, `trusted_header`, or asymmetric `oidc` JWT validation (with optional `required_claim` role enforcement).

