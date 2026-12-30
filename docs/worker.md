# Background worker (`graphpg-worker`)

`graphpg-worker` is a companion Rust binary for durable background jobs, delayed workflows, cron schedules and operational monitoring, backed by **PostgreSQL alone**. No Redis, Valkey, RabbitMQ or Node.js runtime is required.

It is built on [`apalis`](https://github.com/apalis-dev/apalis) (`apalis-postgres`, `apalis-cron`) and has a web UI of its own, sharing graphpg's configuration conventions, Standard Webhooks signing, OAuth 2.0 / OIDC JWT validation and Prometheus and OpenTelemetry telemetry while keeping the API server strictly single-statement per request ([why](extending.md)).

[![The overview of the worker UI: counts of jobs, and the queues with their buttons](../packages/website/src/public/worker/overview.webp)](worker-ui.md)

| Guide | What it covers |
| :--- | :--- |
| [Jobs and schedules](worker-jobs.md) | Add jobs from SQL, HTTP, SQL and Rust targets, encrypted payloads, retries, cron, pausing and replay |
| [Workflows](worker-workflows.md) | Jobs of several steps, made in a visual editor or as YAML: GraphQL, HTTP, email, S3, branches, approvals. Starts with an example to try |
| [Files with the rights of the user](worker-user-storage.md) | A bucket for each customer without storage keys: the worker exchanges tokens with your identity provider. Setup, providers, and an example to run |
| [Audit](audit.md) | Who changed what, in a database of its own, with old changes in Parquet files. An example to run |
| [Worker UI](worker-ui.md) | The pages, signing in with a password or single sign-on, logs of all containers, the API |
| [Running in production](worker-deployment.md) | Several containers, health checks, metrics, restricted database roles, upgrades, command line |
| [Configuration reference](worker-configuration.md) | Every setting of `graphpg-worker.yaml` |

## Quick start

Run the published distroless image (`ghcr.io/mihailtd/graphpg-worker`):

```bash
docker run --rm -p 8081:8081 \
  -e DATABASE_URL=postgres://user:pass@host.docker.internal/mydb \
  -v "$PWD/graphpg-worker.yaml:/app/graphpg-worker.yaml:ro" \
  ghcr.io/mihailtd/graphpg-worker:1.12.0 --mode dev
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

## Event triggers vs. graphpg-worker

graphpg includes built-in [event triggers](events.md) (`events:` in `graphpg.yaml`) alongside `graphpg-worker`. They solve adjacent problems, and work together: a change of a row can start a workflow, set [in the workflow](worker-workflows.md#start-when-rows-change) or [in `graphpg.yaml`](events.md#start-a-workflow).

**Row-Level Security decides who can start what.** A patient who can only delete their own appointments can only start the workflow for their own: the practice gets its email, and nobody wrote a permission check, an endpoint or a queue. See [the example](worker-workflows.md#example-a-patient-cancels-an-appointment), and [what the workflow gets to see](worker-workflows.md#row-level-security).

| | Built-in `events:` | `graphpg-worker` |
| :--- | :--- | :--- |
| Primary trigger | Row changes (`AFTER INSERT / UPDATE / DELETE`) and cron | `graphpg_worker.enqueue()` calls, row changes (workflows), bulk batches, delayed steps and cron |
| Execution model | Inline inside `graphpg` (HTTP webhook targets) | Dedicated binary / deployment (`http` and `sql` targets, and [workflows](worker-workflows.md) of several steps) |
| Named queues | Shared delivery pool | Per-queue concurrency, timeouts, retry curves and rate limits |
| Idempotency & debouncing | Unique `(trigger_name, scheduled_for)` on crons | `job_key_mode`: `dedupe`, `replace` (debounce), `preserve_run_at` (coalesce) |
| Cancel / reschedule | Direct SQL on `graphpg_events.event` | `cancel(queue, key)` and `reschedule(queue, key, run_at)` in SQL |
| Dynamic pausing | — | Pause and resume per target, per queue, or per job flag without restarts |
| Operations UI | SQL queries | [Web UI](worker-ui.md) (queues, jobs, schedules, workflows, replay, pause, logs of all containers) and its JSON API |

## Frequently asked questions

### Do I need Redis or RabbitMQ to run `graphpg-worker`?
No. `graphpg-worker` stores queues, locks, retries, dead letters, paused flags, and cron schedule state in PostgreSQL alone via `apalis-postgres`, using `FOR UPDATE SKIP LOCKED` and `LISTEN`/`NOTIFY` alongside a configurable polling interval.

### When should I use `events:` vs `graphpg-worker`?
Use `events:` for lightweight `AFTER INSERT/UPDATE/DELETE` webhooks dispatched inline by the `graphpg` server. Use `graphpg-worker` when you want process isolation from the API server, named per-queue concurrency and rate limits, SQL function targets (`kind: sql`), debouncing/coalescing (`job_key_mode`), dynamic target/queue/flag pausing, or the worker UI.

### Is the worker UI safe to expose in production?
In `--mode prod`, `board.enabled` defaults to `false`. If you enable it in production, `graphpg-worker` refuses to start without a login: a username and password, single sign-on with an OAuth / OpenID Connect provider, or a token or proxy header ([details](worker-ui.md#security-and-fail-closed-startup)). Serve it over HTTPS.
