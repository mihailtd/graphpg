# Jobs and schedules (`graphpg-worker`)

A job is a payload for a *target*: an HTTP address, a SQL function or a [workflow](worker-workflows.md). It waits in a *queue*, which decides how many run at once and how failures are retried. Jobs are added with SQL, in the transaction of your change, or by a schedule. The [quick start](worker.md#quick-start) has a first example.

- [SQL façade (`graphpg_worker`)](#sql-façade-graphpg_worker)
- [Targets: HTTP webhooks and SQL functions](#targets-http-webhooks-and-sql-functions)
- [Delivery, retries and rolling deploys](#delivery-retries-and-rolling-deploys)
- [Cron schedules and backfill](#cron-schedules-and-backfill)
- [Dynamic pausing and dead-letter replay](#dynamic-pausing-and-dead-letter-replay)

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

Sends an HTTP `POST` JSON payload with [Standard Webhooks](https://www.standardwebhooks.com/) headers (`webhook-id`, `webhook-timestamp`, `webhook-signature`), and since 1.10.0 a W3C `traceparent` header, so that the receiver's spans join the [trace of the run](observability.md#traces-of-runs):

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
- Redirects are followed on the same server, or from `http://` to `https://` of the same host, and only with `307` or `308`, which send the job again. Any other redirect fails the job, with the new address in the error: the headers and the data are meant for the server you named.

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
