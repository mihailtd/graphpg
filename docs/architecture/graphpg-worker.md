# `graphpg-worker` — Architecture & Design

**Status:** Implemented; this is the original design. For what it does today, see the [user guides](../worker.md)  
**Scope:** `graphpg` monorepo (`crates/graphpg-worker`)  
**Related:** [Event triggers](../events.md) · [Extending graphpg](../extending.md) · [Authentication](../authentication.md) · [Observability](../observability.md) · [Configuration](../configuration.md) · [Pipelines](../pipelines.md)

---

## 1. Purpose & Design Philosophy

`graphpg` is intentionally a pure API layer: it answers GraphQL and REST requests with a single planned SQL statement inside PostgreSQL transactions and Row-Level Security policies, with no embedded custom resolvers or plugin runtime ([Extending graphpg](../extending.md)).

**`graphpg-worker`** applies the PostGraphile + `graphile-worker` model to the `graphpg` workspace: a **separate binary crate in the same monorepo**, backed by **PostgreSQL alone** (no Redis, Valkey, or RabbitMQ), powered by [`apalis`](https://github.com/apalis-dev/apalis) (`MIT OR Apache-2.0`, matching `Cargo.toml`).

Keeping `graphpg` and `graphpg-worker` as sibling crates in the same Cargo workspace gives the best synergy without turning the API server into a monolith:

| Concern | `crates/graphpg` (API Server) | `crates/graphpg-worker` (Background Worker) |
| :--- | :--- | :--- |
| **Responsibility** | GraphQL, REST, OpenAPI, JWT/RLS enforcement, live subscriptions | Durable job queues, delayed `run_at` scheduling, cron, retries, DLQ, SQL & webhook execution, `apalis-board` ops UI |
| **Scaling & Isolation** | Scales on HTTP/GraphQL concurrency; low p99 latency protected from batch spikes | Scales independently on queue depth & CPU/IO-heavy downstream targets (PDFs, emails, imports, webhooks) |
| **Shared Workspace DNA** | Shared YAML conventions, OTLP/`tracing`/Prometheus telemetry, OAuth2/JWKS validation, Standard Webhooks HMAC signing, `moon` CI & multi-arch musl/distroless release pipeline | Same workspace conventions & release cadence (`ghcr.io/mihailtd/graphpg-worker` alongside `graphpg`) |

---

## 2. Relationship to Existing `graphpg_events`

`graphpg` already provides a transactional outbox and cron delivery engine in `crates/graphpg/src/events/` ([Event triggers](../events.md)):

- Capture triggers on tables into `graphpg_events.event` in the writing transaction
- `graphpg_events.schedule(name, deliver_at, payload)` for cron and one-off delayed HTTP delivery
- `FOR UPDATE SKIP LOCKED` + `NOTIFY` leases, Standard Webhooks HMAC-SHA256 signing (`webhook-id`, `webhook-timestamp`, `webhook-signature`), exponential backoff, dead letters, and `graphpg_event_deliveries_total`

**What `graphpg-worker` adds beyond inline `graphpg_events` webhook delivery:**

1. **Process separation:** `graphpg` API pods can disable inline background delivery (`events.delivery.enabled: false` or dedicated worker deployment) so heavy job bursts, slow webhooks, or cron rounds never share pools or tokio executors with user-facing GraphQL traffic.
2. **Named queues with independent policies:** Separate `email`, `pdf`, `notifications`, `imports`, and `workflows` queues with their own concurrency, rate limits, timeouts, retry curves, and priorities — preventing a slow PDF batch from starving urgent notifications.
3. **Transactional enqueue, idempotency, and cancellation/rescheduling:**
   - SQL functions and triggers can enqueue jobs atomically inside the business transaction using a stable `idempotency_key` (e.g. `appointment-reminder:<appointment_id>`).
   - Pending delayed jobs can be **cancelled or rescheduled by key** in SQL (for example, cancelling a scheduled *"24h appointment reminder"* or *"1h post-encounter feedback"* job inside the same transaction that cancels or voids the source record).
4. **First-class SQL-function targets (in addition to HTTP webhooks):**
   - Execute maintenance or domain state-transition functions directly in PostgreSQL under a configured fixed role (`SET LOCAL ROLE <role>`) and `statement_timeout`, eliminating unnecessary HTTP round trips for pure DB jobs (such as periodic slot extension or reminder dispatch).
5. **Operational Dashboard (`apalis-board`):**
   - Live inspection of queues, active/pending/failed/dead jobs, retry & replay controls, and real-time `tracing` log streaming via SSE.

### Coexistence Path with `graphpg_events`

- **Phase 1:** `graphpg-worker` owns its own `graphpg_worker` schema (wrapping `apalis-postgres` + SQL façade functions) for application queues, delayed workflow steps, SQL targets, and cron jobs. Existing `graphpg_events` continues working unchanged for row-change webhooks.
- **Phase 2 (Optional consolidation):** `graphpg-worker` can also drain `graphpg_events.event` (or `graphpg_events.schedule()` can delegate to `graphpg_worker.enqueue()`), allowing `graphpg` API instances to stay strictly request-serving while keeping backward compatibility with existing `events:` YAML configurations.

---

## 3. Apalis Architecture & PostgreSQL Driver Trade-off

### Reused `apalis` Crates (`MIT OR Apache-2.0`)

`graphpg-worker` builds on the modular `apalis-dev/apalis` crate family (avoiding fork maintenance):

| Crate | Role in `graphpg-worker` |
| :--- | :--- |
| `apalis` / `apalis-core` | Core worker runtime & `tower` middleware stack (retries, exponential backoff, timeouts, concurrency limits, rate limiting, graceful shutdown, `tracing`) |
| `apalis-postgres` | PostgreSQL-backed durable queue using `FOR UPDATE SKIP LOCKED`, `LISTEN/NOTIFY` wakeup, scheduled `run_at` execution, and lease recovery |
| `apalis-cron` | Timezone-aware recurring schedules backed by PostgreSQL so multi-replica deployments deduplicate cron ticks without leader election |
| `apalis-board-api` & `apalis-board-web` | Built-in Axum API + Leptos UI + SSE log/event stream for queue inspection and dead-letter replay |

### Driver Boundary (`tokio-postgres` vs. `sqlx`)

`crates/graphpg/Cargo.toml` uses `tokio-postgres` (`0.7`) + `deadpool-postgres` (`0.15`), whereas `apalis-postgres` and `apalis-board` are built on `sqlx`.

- **Recommended Phase 1 boundary:** Keep `sqlx` **isolated inside `crates/graphpg-worker`** (and never pull `sqlx` into `crates/graphpg`). That gives immediate compatibility with `apalis-postgres`, `apalis-cron`, and `apalis-board` while keeping `graphpg`'s API binary dependencies untouched.
- **Shared workspace crate (`crates/graphpg-common`, optional):** Extract driver-agnostic primitives — YAML config parsing (`serde_yaml`, env substitution), OTLP/`tracing`/Prometheus setup, Standard Webhooks HMAC-SHA256 signing (`hmac`, `sha2`), and OAuth2/JWT JWKS verification (`jsonwebtoken`, `reqwest`) — so both `graphpg` and `graphpg-worker` share one implementation.
- **Future option:** If eliminating `sqlx` becomes desirable later, `apalis-core` defines storage traits cleanly enough to implement a native `tokio-postgres` backend without changing the worker's SQL façade or YAML contract.

### SQL Façade (Decoupling Application Migrations from `apalis` Internals)

Application databases and triggers should **never** write directly to `apalis`'s internal tables. `graphpg-worker` installs and owns a small SQL façade in its schema (e.g. `graphpg_worker`):

```sql
-- Enqueue a one-off or delayed job inside any ACID transaction.
-- Duplicate non-terminal idempotency_key returns the existing job id (no-op or update based on conflict mode).
SELECT graphpg_worker.enqueue(
  queue           => 'workflows',
  target          => 'post_visit_feedback',
  payload         => jsonb_build_object('encounter_id', v_encounter_id, 'org_id', v_org_id),
  run_at          => now() + interval '1 hour',
  idempotency_key => 'post-visit-feedback:' || v_encounter_id::text
);

-- Cancel pending/scheduled jobs before execution (e.g. appointment cancelled, encounter voided)
SELECT graphpg_worker.cancel(
  idempotency_key => 'post-visit-feedback:' || v_encounter_id::text
);

-- Reschedule an existing pending job (e.g. appointment time changed)
SELECT graphpg_worker.reschedule(
  idempotency_key => 'appointment-reminder:' || v_appointment_id::text,
  run_at          => v_new_start - interval '24 hours'
);
```

This keeps `apalis` schema upgrades internal to `graphpg-worker`, while giving SQL migrations, triggers, and RPCs a stable, transactional API with `GRANT EXECUTE` control per PostgreSQL role.

---

## 4. Configuration & Target Types (Illustrative)

`graphpg-worker` follows the same YAML + environment-substitution conventions as [`graphpg.yaml`](../configuration.md) (`graphpg-worker.yaml`, validated by an exported JSON schema):

```yaml
database:
  pool_size: 20                 # connection string comes from DATABASE_URL env var only

worker:
  schema: graphpg_worker
  install: auto                 # auto | manual (`graphpg-worker sql` prints DDL for migrations)
  shutdown_grace: 30s
  retention:
    completed: 7d
    dead: 30d

  queues:
    email:
      concurrency: 8
      timeout: 15s
      rate_limit: { max: 50, per: 1s }
      retry: { max_attempts: 8, backoff: 10s, max_backoff: 1h }
    pdf:
      concurrency: 2            # CPU/memory-heavy rendering bounded independently
      timeout: 60s
      retry: { max_attempts: 4, backoff: 30s, max_backoff: 15m }
    notifications:
      concurrency: 16
      timeout: 10s
      retry: { max_attempts: 6, backoff: 5s, max_backoff: 30m }
    imports:
      concurrency: 4
      timeout: 120s
      retry: { max_attempts: 3, backoff: 30s, max_backoff: 10m }
    workflows:
      concurrency: 8
      timeout: 30s
      retry: { max_attempts: 10, backoff: 10s, max_backoff: 1h }

  # Named execution targets referenced by `enqueue(target => ...)` or `schedules:`
  targets:
    # 1) Signed HTTP webhook target (Standard Webhooks + W3C traceparent)
    post_visit_feedback:
      kind: http
      queue: workflows
      url: ${APP_INTERNAL_URL}/api/internal/jobs/workflow-step
      secret: ${WORKER_WEBHOOK_SECRET}      # whsec_... (HMAC-SHA256)
      headers:
        x-graphpg-target: post_visit_feedback

    render_invoice_pdf:
      kind: http
      queue: pdf
      url: ${APP_INTERNAL_URL}/api/internal/jobs/render-pdf
      secret: ${WORKER_WEBHOOK_SECRET}

    # 2) Direct SQL function target (runs under an explicit fixed PostgreSQL role)
    dispatch_programme_reminders:
      kind: sql
      queue: workflows
      role: programme_scheduler             # executed with SET LOCAL ROLE programme_scheduler
      statement: "SELECT portal.dispatch_programme_reminders()"
      statement_timeout: 15s

    extend_schedule_slots:
      kind: sql
      queue: workflows
      role: programme_scheduler
      statement: "SELECT portal.extend_schedule_slots()"
      statement_timeout: 120s

  schedules:
    programme_reminders:
      cron: "*/30 * * * * *"    # or 5-field UTC / timezone-aware cron via apalis-cron
      timezone: UTC
      target: dispatch_programme_reminders
    slot_extension:
      cron: "0 * * * *"
      timezone: UTC
      target: extend_schedule_slots
```

### Target Execution Semantics

- **HTTP targets:** Deliver JSON `{ id, queue, target, attempt, scheduledAt, idempotencyKey, payload }` signed identically to [Standard Webhooks](../events.md#verifying-requests) (`webhook-id`, `webhook-timestamp`, `webhook-signature`), propagating W3C `traceparent` headers. Any `2xx` acknowledges; `4xx` (except `408`/`429`) can optionally be treated as non-retryable terminal failure; `5xx`/timeouts retry with jittered exponential backoff until dead-lettered.
- **SQL targets:** Run inside a dedicated transaction with `SET LOCAL ROLE <role>` and `SET LOCAL statement_timeout = ...`. If a parameterized payload is needed, the statement takes `(payload jsonb)`.

---

## 5. `apalis-board` Web Dashboard & SSO / Auth Model

> **Since 1.7:** the page is graphpg's own (`packages/worker-ui`, embedded through `crates/graphpg-ui`), with its API in `crates/graphpg-worker/src/api.rs`; only the JSON API and log stream of `apalis-board` remain. One image runs as `all`, `board` or `worker` ([roles](../worker.md#several-containers-role)). The auth model below is unchanged.

`apalis-board` (`apalis-board-api` + `apalis-board-web`) provides an embedded Celery Flower–style web console for inspecting queues, searching jobs, replaying dead letters, and streaming live worker logs.

### Network & Deployment Posture

- **Off by default in production (`--mode prod`)** unless `board.enabled: true` is configured.
- Runs on a **dedicated listener** (e.g. `board.listen: 127.0.0.1:8081` or cluster-internal service port), completely separate from any public API port, and **only** accessible to **Platform / Ops Admins** (never exposed as a tenant/clinic-facing screen, since `apalis-board` views cross-tenant operational queues without PostgreSQL RLS).

### SSO Integration (ZITADEL / OIDC)

`graphpg-worker` supports two complementary protection modes for `apalis-board` (with ZITADEL / Cloudflare Access / ingress provisioning owned by deployment infrastructure, e.g. `innovi.pro`):

1. **Ingress / Reverse-Proxy SSO (Recommended Phase 1):**
   - An OIDC-aware proxy (`oauth2-proxy`, Envoy, or Cloudflare Access) sits in front of `board.listen`, runs the full OIDC Authorization Code + PKCE browser login flow against **ZITADEL**, requires the platform ops role/group, and forwards traffic only to authenticated operators.
   - `apalis-board-web` needs no login UI or cookie/session management of its own.
2. **Native Bearer JWT / JWKS Guard on `apalis-board-api` (Optional Phase 2):**
   - Reuses GraphPG's existing OIDC discovery + JWKS verifier ([Authentication](../authentication.md)) as Axum middleware in front of `apalis-board-api` routes, checking `iss`, `aud`, and a required platform-admin claim (e.g. `board.auth.required_claim`).
   - Useful when internal admin portals embed or proxy `apalis-board-api` using short-lived ZITADEL service/user access tokens.

### PHI / GDPR Data-Minimization Rule

Because `apalis-board` displays queued payloads and failure messages to ops engineers, **job payloads must carry opaque identifiers and metadata only** (e.g. `{"encounter_id": "...", "org_id": "...", "action": "send_feedback"}`), never patient names, national IDs, diagnoses, lab values, or raw clinical documents. Receivers fetch authorized clinical data on demand inside the application's audited, RLS-enforced boundary.

---

## 6. Observability, Resilience & Delivery Pipeline

### Metrics, Traces & Logs ([Observability](../observability.md))

`graphpg-worker` reuses the exact `telemetry:` configuration and OpenTelemetry / Prometheus conventions of `graphpg`:

- **Prometheus `/metrics` & OTLP push:**
  - `graphpg_worker_jobs_total{queue, target, outcome}` (`completed`, `retry`, `dead`, `cancelled`)
  - `graphpg_worker_job_duration_seconds{queue, target}`
  - `graphpg_worker_queue_depth{queue, state}` (`pending`, `running`, `scheduled`, `dead`)
  - `graphpg_worker_active_workers{queue}`
- **Distributed Tracing:** Every run is a trace of its own (`run <target>`) with a span for each step, linked to the `traceparent` captured at enqueue time; HTTP targets forward the new `traceparent` downstream.
- **Structured JSON logs:** Carry `trace_id`, `job_id`, `queue`, and `target`, and stream live to `apalis-board` via SSE when enabled.

### Resilience Guarantees

- **Horizontal scaling:** Multiple `graphpg-worker` replicas claim jobs concurrently via `FOR UPDATE SKIP LOCKED`, waking immediately on `LISTEN/NOTIFY` with a bounded fallback poll.
- **Lease & crash recovery:** In-flight jobs hold a lease; if a pod is `SIGKILL`ed mid-job, expired leases are reclaimed automatically on `apalis-postgres` recovery.
- **Graceful shutdown:** On `SIGTERM`, stops claiming new jobs and drains in-flight handlers up to `worker.shutdown_grace` before closing the DB pool.
- **Dead-letter replay & target pause/resume:** Failed jobs exceeding `retry.max_attempts` move to `'Killed'` state (`AbortError`), replayable individually (`POST /api/v1/graphpg/jobs/{id}/replay`, `<schema>.replay`) or per queue (`POST /api/v1/graphpg/queues/{queue}/replay`, `<schema>.replay_queue`). Misbehaving or rate-limited targets can be paused/resumed dynamically (`POST /api/v1/graphpg/targets/{target}/pause|resume`), snoozing queued jobs without exhausting retries.
- **SQL Façade v1.0:** `<schema>.enqueue(..., p_job_key_mode)` supports `dedupe`, `replace` (debouncing), and `preserve_run_at` (coalescing); `<schema>.enqueue_many(jsonb)` inserts batches in one statement; cron schedules support `catch_up: latest | none`; and automatic retention cleanup purges expired completed/dead jobs via `<schema>.cleanup`.
- **Board Auth:** Protects `apalis-board` and `/api/v1/graphpg/*` with optional `bearer_token`, reverse-proxy `trusted_header` (e.g. `oauth2-proxy` + ZITADEL), or native OIDC discovery + JWKS JWT verification (`board.auth.oidc` with `required_claim`).

### Workspace Build & CI Integration ([Pipelines](../pipelines.md))

- `crates/graphpg-worker` lives under `members = ["crates/*"]` in `Cargo.toml` with its own `moon.yml` (`typecheck`, `lint`, `format`, `test`).
- [`docker/worker.Dockerfile`](../../docker/worker.Dockerfile) builds the static musl `graphpg-worker` binary onto `distroless/static-debian12:nonroot`.

---

## 7. Comparison with `graphile-worker` & Hasura

| Feature | `graphpg` + `graphpg-worker` | PostGraphile v5 + `graphile-worker` (v0.18) | Hasura v2 | Hasura v3 (DDN) |
| :--- | :--- | :--- | :--- | :--- |
| **Runtime & footprint** | Rust, separate static binary alongside `graphpg` | Node.js (separate process or library) | Embedded in Haskell API server | None built in (external BullMQ / Temporal / cloud cron) |
| **Persistent store** | PostgreSQL only (no Redis / RabbitMQ) | PostgreSQL only | PostgreSQL (`hdb_catalog`) | External broker / scheduler |
| **Process isolation from API** | Yes (independent scaling & pools) | Yes | No (shares API server) | Yes (external service) |
| **Transactional SQL enqueue** | Yes (`enqueue`, `enqueue_many`, `cancel`, `reschedule`) | Yes (`add_job`, `add_jobs`) | Indirect (via table triggers) | No |
| **Job key modes (debounce / coalesce)** | `dedupe`, `replace`, `preserve_run_at` | `replace`, `preserve_run_at`, `unsafe_dedupe` | No | N/A |
| **Cron & delayed jobs** | IANA timezones + `catch_up: latest \| none` + `run_at` | Crontab with backfill + `run_at` | UTC cron + one-off events | **Removed** |
| **Execution targets** | Standard Webhooks HTTP **or** direct SQL (`SET LOCAL ROLE`) | Node.js/TS handler functions | HTTP webhooks only | External |
| **Dynamic pause / snooze** | Target pause/resume + rolling-deploy unknown-target snooze | `forbiddenFlags` (library mode) | Trigger enable/disable | External |
| **Built-in Web Ops UI** | Yes (`apalis-board` + live SSE logs + OIDC/JWKS guard) | No (third-party / custom UI) | Hasura Console | N/A |

---

## 8. Non-Goals & Phased Rollout

### Non-Goals

- **No embedded user-authored JS/WASM/Python scripts inside `graphpg-worker`.** Domain logic lives in SQL functions, downstream HTTP services, or Rust functions compiled into a worker of your own, preserving GraphPG's determinism and auditability ([Extending graphpg](../extending.md)).
- **No tenant-facing multi-tenant RBAC inside `apalis-board`.** Tenant-facing workflow runs (e.g. a clinic viewing its own patient follow-ups) belong in the application UI backed by GraphPG's PostgreSQL RLS.

### Status & Next Steps

1. **Implemented (`crates/graphpg-worker`):** `apalis-postgres` + `apalis-cron` with fallback polling, exponential backoff + jitter, `job_key_mode` (`dedupe` / `replace` / `preserve_run_at`), `enqueue_many`, `cancel`/`reschedule`/`replay`, target pause/resume, rolling-deploy snooze, cron `catch_up`, automatic retention, `apalis-board` + native OIDC/JWKS auth, Prometheus `/metrics`, JSON Schema CLI (`schema`), and `docker/worker.Dockerfile`.
2. **Implemented in 1.10.0:** OTLP export of traces, metrics and logs, with `traceparent` propagation.
3. **Next:** optional `graphpg_events` drain mode + shared `crates/graphpg-common` crate.
