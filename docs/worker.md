# Background worker (`graphpg-worker`)

`graphpg-worker` is a companion Rust binary for durable background jobs, delayed workflows, cron schedules and operational monitoring, backed by **PostgreSQL alone**. No Redis, Valkey, RabbitMQ or Node.js runtime is required.

It is built on [`apalis`](https://github.com/apalis-dev/apalis) (`apalis-postgres`, `apalis-cron`) and has a web UI of its own, sharing graphpg's configuration conventions, Standard Webhooks signing, OAuth 2.0 / OIDC JWT validation and Prometheus telemetry while keeping the API server strictly single-statement per request ([why](extending.md)).

- [Event triggers vs. graphpg-worker](#event-triggers-vs-graphpg-worker)
- [Quick start](#quick-start)
- [SQL façade (`graphpg_worker`)](#sql-façade-graphpg_worker)
- [Targets: HTTP webhooks and SQL functions](#targets-http-webhooks-and-sql-functions)
- [Delivery, retries and rolling deploys](#delivery-retries-and-rolling-deploys)
- [Cron schedules and backfill](#cron-schedules-and-backfill)
- [Dynamic pausing and dead-letter replay](#dynamic-pausing-and-dead-letter-replay)
- [Workflows](#workflows)
- [Several containers: `role`](#several-containers-role)
- [Worker UI and SSO](#worker-ui-and-sso)
- [Observability and CLI](#observability-and-cli)
- [Configuration reference](#configuration-reference)

## Event triggers vs. graphpg-worker

graphpg includes built-in [event triggers](events.md) (`events:` in `graphpg.yaml`) alongside `graphpg-worker`. They solve adjacent problems:

| | Built-in `events:` | `graphpg-worker` |
| :--- | :--- | :--- |
| Primary trigger | Row changes (`AFTER INSERT / UPDATE / DELETE`) and cron | Explicit `graphpg_worker.enqueue()` calls, bulk batches, delayed steps and cron |
| Execution model | Inline inside `graphpg` (HTTP webhook targets) | Dedicated binary / deployment (`http` and `sql` targets, and [workflows](#workflows) of several steps) |
| Named queues | Shared delivery pool | Per-queue concurrency, timeouts, retry curves and rate limits |
| Idempotency & debouncing | Unique `(trigger_name, scheduled_for)` on crons | `job_key_mode`: `dedupe`, `replace` (debounce), `preserve_run_at` (coalesce) |
| Cancel / reschedule | Direct SQL on `graphpg_events.event` | `cancel(queue, key)` and `reschedule(queue, key, run_at)` in SQL |
| Dynamic pausing | — | Pause and resume per target, per queue, or per job flag without restarts |
| Operations UI | SQL queries | Embedded web UI (queues, jobs, schedules, workflows, replay, pause, logs of all containers), JSON/OIDC API |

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

## Workflows

A workflow is a target made of steps, each of which gets the results of those before it: read a message, look something up, reshape the data, save it. A run is a job, so everything on this page works for it as well: queues, retries, pauses, schedules, idempotency keys and the UI.

```yaml
worker:
  queues:
    imports: { concurrency: 4, timeout: 60s }

  graphql:                      # the GraphQL APIs that steps call
    graphpg:
      url: http://graphpg:4000/graphql
      headers: { authorization: "Bearer ${GRAPHPG_TOKEN}" }

  targets:
    import_purchase:
      kind: workflow
      queue: imports
      description: Saves a purchase message with its customer and products
      steps:
        - name: message
          kind: parse
          from: .payload.text
          format: { type: delimited, separators: ["|"], key_by_first: true }

        - name: purchase
          kind: map
          expression: |
            .steps.message as $m | {
              reference: $m.ORD[0][1],
              customer: {
                create: { code: $m.CUS[0][1], name: $m.CUS[0][2] },
                onConflict: { key: "CODE" }
              },
              purchaseLine: {
                create: [$m.LIN[] | {
                  position: (.[1] | tonumber),
                  quantity: (.[3] | tonumber),
                  product: { create: { sku: .[2] }, onConflict: { key: "SKU" } }
                }],
                onConflict: { key: "PRIMARY_KEY" },
                deleteOthers: true
              }
            }

        - name: save
          kind: graphql
          query: |
            mutation ($input: CreatePurchaseInput!) {
              createPurchase(input: $input, onConflict: { key: REFERENCE }) { purchase { id } }
            }
          variables: "{ input: .steps.purchase }"
```

It turns this message into one [nested upsert](graphql-api.md#nested-upserts), which can be sent any number of times:

```text
ORD|P-1001
CUS|C-7|Ann Example
LIN|1|SKU-1|5
LIN|2|SKU-2|120
```

Start a run like any job, in the same transaction as your own changes if you like, or over HTTP. The answer comes once the message is stored in PostgreSQL, so a sender may then forget it:

```sql
SELECT graphpg_worker.enqueue('imports', 'import_purchase', jsonb_build_object('text', $1));
```

```bash
curl https://jobs.example.com/api/v1/graphpg/workflows/import_purchase/run \
  -H "authorization: Bearer $BOARD_BEARER_TOKEN" -H 'content-type: application/json' \
  -d '{"payload": {"text": "ORD|P-1001"}, "key": "message-1"}'
```

Runs with the same `key` are one run.

### In the UI or as code

A workflow lives in one of two places, and can do the same in both:

| | Configuration file | Database |
| :--- | :--- | :--- |
| Made | under `worker.targets`, in your repository | in the UI, or sent as YAML by a script |
| Changed by | a new version of the file and a restart | saving: new runs use it at once, on every worker |
| In the UI | shown, not changed; *Duplicate* makes a copy to edit | *Edit*, with every version kept, to look at or restore |

Names are unique: the UI does not save a workflow with the name of a target in the file.

The editor is on the *Workflows* page. Steps are boxes that you connect; the selected one has a form. For `graphql` steps it knows the schema of the API: it completes and checks fields as you type, writes a query or mutation to start from, and makes inputs of its variables. It completes names in jq expressions and templates, and shows mistakes before you save. If somebody else saved in the meantime, it asks before it replaces their version.

**Everyone who can use the board can edit workflows**, and so call the configured APIs and run SQL as the worker's database user. Turn that off with `board.edit_workflows: false`. Secrets stay in the configuration: a workflow only names the connection that has them.

To keep workflows as code without a restart, download one as YAML in the UI, and send it back from a script:

```bash
curl -X PUT https://jobs.example.com/api/v1/graphpg/workflows/welcome \
  -H "authorization: Bearer $BOARD_BEARER_TOKEN" -H 'content-type: application/yaml' \
  --data-binary @welcome.yaml
```

The file has what is below the name of a workflow in `worker.targets`, without `kind`. A definition has at most 512 KB, with YAML aliases expanded. A run stays with the version it started with; replaying it takes the newest.

### Inputs and schedule

```yaml
      inputs:                   # what the payload has; the UI makes a form of it
        - { name: email, required: true, description: Of the new customer }
        - { name: days, type: number, default: 14 }     # string (default), number, boolean, json
      schedule:                 # optional: also runs by itself
        cron: "0 6 * * *"
        timezone: Europe/Vienna
        payload: { email: team@example.com }
```

Steps get them as `.payload.email`, to pass on as GraphQL variables for example. A run with a missing or wrong input is refused over HTTP, and fails at once when it was added with SQL.

### Order, branches and waiting

Without `needs`, a step starts after the one above it. With `needs`, a workflow is a graph:

```yaml
      steps:
        - { name: order, kind: graphql, query: "…", variables: "{ id: .payload.id }" }
        - { name: large, kind: if, condition: ".steps.order.orderById.total > 1000" }
        - { name: approval, kind: wait, needs: [large.yes], signal: '"approved:\(.payload.id)"', timeout: 3d }
        - { name: ship, kind: http, needs: [large.no, approval.received], url: https://shop.example.com/ship }
        - { name: cancel, kind: http, needs: [approval.timeout], url: https://shop.example.com/cancel }
```

- `needs: []` starts at once, `needs: [a, b]` after both. Steps that do not need each other run side by side, up to 8.
- `if` has the exits `yes` and `no`, `wait` has `received` and `timeout`. A step runs when at least one of its `needs` leads to it, and gets `null` for the results of steps that did not run.
- A step sees the results of the steps before it, not of those beside it.
- `delay` and `wait` take no worker: the run goes back to the queue and continues later, also after a restart. That does not count as an attempt, and the `timeout` of the queue starts again.
- There are no loops. For each item of a list, `enqueue` a run of another workflow.

A `wait` step ends when somebody sends its signal: in SQL, in the transaction of your change, over HTTP, or with the button in the UI.

```sql
SELECT graphpg_worker.signal('approved:42', '{"by": "ann"}');
```

```bash
curl https://jobs.example.com/api/v1/graphpg/signals/approved:42 \
  -H "authorization: Bearer $BOARD_BEARER_TOKEN" -H 'content-type: application/json' \
  -d '{"payload": {"by": "ann"}}'
```

A signal may come up to 7 days before the run waits for it. It reaches every run that waits for that name, so put an id in it.

### Steps

| `kind` | Does | Fields | Result |
| :--- | :--- | :--- | :--- |
| `parse` | reads a text | `from`, `format` | the text as JSON |
| `map` | reshapes data | `expression` | the value of the expression |
| `graphql` | runs a query or mutation of graphpg or another GraphQL API | `query`, `variables`, `endpoint` (when `worker.graphql` has several) | `data` of the answer |
| `http` | calls an HTTP API | `method` (`POST`), `url`, or `link` for an address that another step got; `connection` (in `worker.http`), `params`, `headers`, `body`, `response` (`auto`, `text`, `base64`), `timeout` (`30s`) | `{ status, body }` |
| `s3` | works on a bucket of S3 or a compatible storage | `operation` (`get`, `put`, `delete`, `list`, `presign`), `key`, `connection`, `as` (`auto`, `text`, `base64`), `content` and `content_type` for `put`, `expires` (`15m`) for `presign` | `get`: `{ key, size, content_type, content }`; `list`: `{ objects, truncated }`, up to 10,000; `presign`: `{ key, url, expires_at }` |
| `email` | sends an email over SMTP | `to`, `subject`, `text`, `html`, `cc`, `reply_to`, `attachments` (a list of `{ name, content, type, base64 }`), `connection` | `{ message_id, recipients }` |
| `sql` | runs a statement on the worker's database | `statement`, `params` (bound as `$1`, jsonb), `role`, `statement_timeout`, `rows` | `{ affected }`, or the list of rows with `rows: true` |
| `enqueue` | adds a job for each item of a list | `target`, `payloads` | `{ jobs }` |
| `if` | chooses a [branch](#order-branches-and-waiting) | `condition` | `true` or `false` |
| `delay` | continues later | `for` (`2h`), or `until`: a time | – |
| `wait` | waits for a [signal](#order-branches-and-waiting) | `signal`: its name, `timeout` (`7d`, at most 366 days) | `{ outcome, payload }`: `received` or `timeout`, and what came with the signal |

`from`, `expression`, `variables`, `params`, `body`, `payloads`, `condition`, `link`, `key`, `content`, `to`, `cc`, `reply_to`, `attachments`, `until`, `signal` and `when` are [jq](https://jqlang.org/manual/) expressions, run inside the worker by [jaq](https://github.com/01mf02/jaq). Their input is:

```json
{ "payload": {}, "steps": { "message": {}, "purchase": {} }, "job": { "id": "…", "workflow": "import_purchase", "attempt": 1 } }
```

- An expression has exactly one result. Put several in a list: `[.payload.items[] | .id]`.
- `when: .payload.items | length > 0` skips a step unless the expression is neither `false` nor `null`. The result of a skipped step is `null`.
- `params` of `http` fills `{name}` in the path of the `url`, and what is left goes to the query string. Values are encoded.
- For many records in one file, let one workflow parse it and `enqueue` a job for each group of records. Some hundred records in one mutation are much faster than one each.
- The expressions cannot read environment variables, and `graphpg-worker check` finds syntax errors in them.

`subject`, `text` and `html` of an email are templates with the same input, in the syntax of [Jinja](https://docs.rs/minijinja/latest/minijinja/syntax/index.html). Values in `html` are escaped:

```yaml
        - name: send
          kind: email
          to: .payload.email
          subject: "Your order {{ steps.order.orderById.number }}"
          html: |
            <p>Hello {{ payload.name }},</p>
            <ul>{% for line in steps.order.orderById.lines %}<li>{{ line.name }}</li>{% endfor %}</ul>
```

### Connections

What steps connect to, with the secrets, is in the configuration. A step names one, or none when there is only one of its kind:

```yaml
worker:
  graphql:
    graphpg: { url: http://graphpg:4000/graphql, headers: { authorization: "Bearer ${GRAPHPG_TOKEN}" } }
  http:                         # `url` of a step is below this one
    models: { url: http://ollama:11434/api }
  smtp:
    mail: { url: "${SMTP_URL}", from: "Shop <orders@example.com>" }
  s3:
    files:
      endpoint: https://s3.eu-central-1.amazonaws.com
      region: eu-central-1
      bucket: documents
      access_key_id: ${S3_KEY}
      secret_access_key: ${S3_SECRET}
```

- `SMTP_URL` is `smtps://user:password@host:465`, or `smtp://user:password@host:587?tls=required` for STARTTLS.
- `graphql.<name>.schema` is a file with the schema (SDL), for the editor when the API does not allow introspection.

### Example: embed new documents

Every ten minutes, one workflow looks for documents without an embedding and starts a run of the other for each. That one reads the file from S3, has a model in [Ollama](https://ollama.com) make the vector, and saves it through graphpg:

```yaml
worker:
  queues:
    default: {}
    embeddings: { concurrency: 2, timeout: 5m }
  targets:
    new_documents:
      kind: workflow
      queue: default
      schedule: { cron: "*/10 * * * *" }
      steps:
        - name: documents
          kind: graphql
          query: |
            { documentConnection(first: 100, filter: { documentEmbedding: { none: {} } }) { nodes { databaseId } } }
        - name: embed
          kind: enqueue
          target: embed_document
          payloads: "[.steps.documents.documentConnection.nodes[] | { id: .databaseId }]"

    embed_document:
      kind: workflow
      queue: embeddings
      inputs: [{ name: id, type: number, required: true }]
      steps:
        - name: document
          kind: graphql
          query: "query ($id: Int!) { documentById(id: $id) { fileKey } }"
          variables: "{ id: .payload.id }"
        - { name: file, kind: s3, operation: get, key: .steps.document.documentById.fileKey, as: text }
        - name: embedding
          kind: http
          connection: models
          url: embed
          body: '{ model: "embeddinggemma", input: .steps.file.content }'
        - name: save
          kind: graphql
          query: |
            mutation ($input: CreateDocumentEmbeddingInput!) {
              createDocumentEmbedding(input: $input, onConflict: { key: PRIMARY_KEY, action: UPDATE }) {
                documentEmbedding { documentId }
              }
            }
          variables: "{ input: { documentId: .payload.id, embedding: .steps.embedding.body.embeddings[0] } }"
```

If an API of yours hands out the links to files, get one with a `graphql` or `http` step, and the file with `{ kind: http, method: GET, link: .steps.link.body.url, response: text }`.

### Formats

| `format.type` | Reads | Options |
| :--- | :--- | :--- |
| `json` | JSON | |
| `csv` | CSV; every row is an object, or a list with `header: false` | `delimiter` (`,`), `header` (`true`) |
| `delimited` | rows split at separators, one inside the other, such as `["\|", "^"]`: lists of lists, with the row's name at index 0 | `separators`, `row_separator` (any line ending), `key_by_first`: an object of the rows by their first field |
| `fixed_width` | lines with columns at fixed positions | `columns: [{ name, start, length }]`, `start` from 1 |
| `xml` | XML: an element is an object with its children, `@attribute` and `#text`, or just its text; repeated elements are a list | `lists`: elements that are a list even when there is one |

All values but those of `json` are texts: use `tonumber` in a `map` step.

### Failures and repeats

- A failed run follows the `retry` of its queue. Errors that would only happen again fail at once: a wrong expression or format, a refused request (`4xx`), invalid input for graphpg, a violated constraint. The database or an API being unavailable, `5xx`, `408` and `429` are tried again.
- **A run continues where it failed.** Requests and statements that succeeded are not repeated. When you replay it, `parse` and `map` steps run again, with the newest version of the workflow. So you can correct an expression and replay the failed runs.
- **A step can still happen twice**, when the worker stops between the request and storing its result. Make requests repeatable: `onConflict` in mutations, and the `idempotency-key` header (the same for every attempt) that `http` steps send. `sql` steps store their result in the transaction of the statement, and `enqueue` never adds a job twice. An email that is sent twice has the same `Message-ID`.
- The `timeout` of the queue is for all steps together.
- A result, and an answer over HTTP, can have up to 10 MB.

### What is stored

The payload and the result of every step are in PostgreSQL, and everyone who may use the board can read them. They are deleted with the job ([retention](#configuration-reference)); with `keep_outputs: false`, the results are deleted as soon as the run succeeds. Files read with `s3` (`get`), links made with `presign`, and `base64` answers of `GET` requests are not stored: a run that continues reads them again when it needs them. Errors in jobs and logs name the step and what went wrong. Their details, which can quote your data, are only stored with the step.

Every run of a workflow uses the `headers` of its GraphQL endpoint, so graphpg sees one user for all of them. Give it a role with just the permissions the workflows need.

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

(Both need `DATABASE_URL` and `graphpg-worker.yaml`, as in the [quick start](#quick-start), and `board.listen: 0.0.0.0:8081` to be reachable from outside the container.)

What to know when you add workers:

- **Every job goes to one worker**, and [each schedule slot adds one job](#cron-schedules-and-backfill). A job whose worker crashes runs again, so targets should tolerate repeats.
- **`concurrency` and `rate_limit` are per process.** Three workers with `max: 10, per: 1s` make up to 30 calls a second.
- **Each process opens up to `database.pool_size` connections** (default 20). Lower it, or raise `max_connections` in PostgreSQL, before you run many.
- **A pause reaches every worker within 2 seconds.** Jobs already running finish.
- **A worker for some queues only** has a configuration file with just those queues and their targets.

## Worker UI and SSO

The UI is at `/` of `board.listen`: queues, jobs with their payload and error, schedules with their last and next run, targets, and workers. It replays failed jobs, and pauses and resumes queues and targets. *Logs* shows those of [all containers](#logs-of-all-containers), and *Workflows* the [workflows](#workflows) with their runs and the result of every step, and the [editor](#in-the-ui-or-as-code).

The schedules of the configuration file cannot be edited in the UI; those of workflows made there can. All URLs of the page are relative, so a proxy can serve it below a path such as `/jobs/`.

The UI uses these endpoints below `/api/v1/graphpg`, which scripts can use too:

- `GET /api/v1/graphpg/overview` — queues with their job counts, workers and pauses; targets; paused flags
- `GET /api/v1/graphpg/jobs?queue=&status=&before=&limit=50` — newest first; `next` in the answer is the `before` of the next page
- `GET /api/v1/graphpg/jobs/{id}`, `GET /api/v1/graphpg/schedules`, `GET /api/v1/graphpg/workers`
- `GET`, `PUT` and `DELETE /api/v1/graphpg/workflows/{workflow}` ([as code](#in-the-ui-or-as-code)), `GET /api/v1/graphpg/workflows/{workflow}/yaml?version=`
- `POST /api/v1/graphpg/signals/{name}` with `{ "payload": … }`, `POST /api/v1/graphpg/jobs/{id}/cancel`
- `GET /api/v1/graphpg/workflows`, `GET /api/v1/graphpg/workflows/{workflow}/runs?before=`, `POST /api/v1/graphpg/workflows/{workflow}/run` with `{ "payload": …, "key": … }`
- `GET /api/v1/graphpg/logs?level=&job=&search=&before=&limit=200` — `level=warn` includes errors
- `POST /api/v1/graphpg/jobs/{id}/replay`
- `POST /api/v1/graphpg/queues/{queue}/replay?limit=100`
- `GET /api/v1/graphpg/targets/paused`, `POST /api/v1/graphpg/targets/{target}/pause`, `POST /api/v1/graphpg/targets/{target}/resume`
- `GET /api/v1/graphpg/queues/paused`, `POST /api/v1/graphpg/queues/{queue}/pause`, `POST /api/v1/graphpg/queues/{queue}/resume`
- `GET /api/v1/graphpg/flags/paused`, `POST /api/v1/graphpg/flags/{flag}/pause`, `POST /api/v1/graphpg/flags/{flag}/resume`

The JSON API of [`apalis-board`](https://github.com/apalis-dev/apalis-board) is served under `/api/v1/*` as well, with the live log stream at `/api/v1/events`.

### Security and fail-closed startup

- In `--mode dev`, `board.enabled` defaults to `true`.
- In `--mode prod`, `board.enabled` defaults to `false`. Enabling it, or the role `board`, **refuses to start** without a login: at least one of `password`, `oauth`, `bearer_token`, `trusted_header` or `oidc` below `board.auth`.
- With `password` or `oauth`, the page itself is public and shows the sign-in form; it holds no data. All of `/api/` needs a session. With the other methods, the page is protected as well.

#### Username and password

Two environment variables are enough:

```bash
BOARD_USERNAME=ops
BOARD_PASSWORD=<a long random password>
```

People sign in on the page; scripts can use HTTP Basic authentication (`curl -u ops:... https://jobs.example.com/api/v1/graphpg/overview`). After a wrong password, further attempts are slowed down to about four a second for everyone together. Serve the board over HTTPS, as the password is sent to it.

#### Single sign-on with OAuth / OpenID Connect

The board signs people in itself, without a proxy such as `oauth2-proxy` (authorization code flow with PKCE). It works with any OpenID Connect provider that has a discovery document and signs ID tokens with an asymmetric key: ZITADEL (tested), Keycloak, Auth0, Entra ID and others.

```bash
BOARD_PUBLIC_URL=https://jobs.example.com        # where people open the board
BOARD_OAUTH_ISSUER=https://auth.example.com
BOARD_OAUTH_CLIENT_ID=...
BOARD_OAUTH_CLIENT_SECRET=...                    # leave out for a public client (PKCE only)
```

At the provider, register a web application with the redirect URI `<BOARD_PUBLIC_URL>/auth/callback`. In ZITADEL: *Project → New application → Web*, method *PKCE* (no secret) or *Code*.

> **Everyone who can sign in to that client can use the board**, including its buttons: there are no roles yet. Limit who that is at the provider, in ZITADEL with *Check authorization on authentication* in the project's settings. Do not use a provider where anyone can make an account, such as Google, without such a limit.

#### Sessions

- A session is a signed cookie that lasts `board.auth.session_ttl` (12 hours). Signing out removes it from the browser, but does not sign out at the provider. Someone removed at the provider keeps access until their session ends.
- Without `BOARD_SESSION_SECRET`, a restart signs everyone out. Set it (`openssl rand -hex 32`) to keep sessions, and to the same value when several `board` containers run behind one address.
- To end all sessions at once, change the secret or the password.
- Scripts that use a session cookie must send the header `x-graphpg-board: 1` with requests that change something.

The same settings exist in the [configuration file](#configuration-reference) (`board.public_url`, `board.auth.password`, `board.auth.oauth`); the variables win. Prefer the variables for secrets: `${VAR}` in the file breaks when a value has characters that mean something in YAML.

#### Other methods

- **`board.auth.bearer_token`** and **`board.auth.trusted_header`** are for scripts, and for a proxy that signs people in. With `trusted_header`, only that proxy may reach `board.listen`: anyone else could send the header.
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

### Logs of all containers

Every process writes its logs to its output, as before, and also to the table `graphpg_worker.logs`, which the *Logs* page shows. This is for a quick look at the last days. For more, send the containers' output to a log system ([observability](observability.md)).

```yaml
telemetry:
  logs:
    level: info
    store:
      enabled: true             # default
      retention: 7d             # 1h to 30d
      max_size_mb: 500          # over this size, the oldest hours go first
```

PostgreSQL has no indexes that expire rows. The table has one partition for each hour instead, and once a minute a worker drops those that are too old or too much. That takes no `DELETE`, no `VACUUM` and no extension.

- Logs are written in batches, once a second. If PostgreSQL is slow or away, up to 10,000 entries wait in memory and further ones are only in the output. Jobs never wait for logs.
- They hold job ids, targets, times and errors, not payloads. An error of a `sql` or `http` target can quote a value.
- Use the same `store` settings in all containers: each of them applies its own.

CLI commands:

- `graphpg-worker [--config path] [--mode dev|prod] [--role all|board|worker]` — start the worker runtime and HTTP server.
- `graphpg-worker check` — load, expand `${VAR}` / `${VAR:-default}` placeholders, validate YAML configuration, and exit. Pass `--mode` and `--role` to check them too.
- `graphpg-worker sql` — print the SQL façade DDL for `worker.install: manual` migration pipelines.
- `graphpg-worker schema` — print the Draft 2020-12 JSON Schema for editor YAML validation.

## Configuration reference

Set `DATABASE_URL` in the environment (`database.url` in YAML is rejected so credentials never enter version control; see [configuration](configuration.md#secret-environment-variables)).

```yaml
database:
  pool_size: 20

worker:
  role: all                     # all | board (UI and API only) | worker (jobs and schedules only)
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
    <workflow>:                 # see Workflows
      kind: workflow
      queue: <queue>
      description: What it does
      keep_outputs: true        # false deletes the results of the steps once a run succeeds
      inputs:                   # optional: checks the payload, and is the form in the UI
        - { name: id, type: number, required: true }   # string | number | boolean | json; default, description
      schedule: { cron: "0 6 * * *", timezone: UTC, payload: {}, catch_up: latest }   # optional
      steps:
        - name: <step>          # letters, digits and _
          kind: map             # parse | map | graphql | http | s3 | email | sql | enqueue | if | delay | wait
          needs: [<step>]       # optional: the step above when missing
          when: .payload.ready  # optional
          expression: .payload

  graphql:                      # for graphql steps
    <endpoint>:
      url: http://graphpg:4000/graphql
      headers: { authorization: "Bearer ${GRAPHPG_TOKEN}" }
      timeout: 30s
      schema: schema.graphql    # optional SDL file for the editor, instead of introspection

  http:                         # for http steps
    <connection>: { url: http://ollama:11434/api, headers: {} }
  smtp:                         # for email steps
    <connection>: { url: "${SMTP_URL}", from: "Shop <orders@example.com>" }
  s3:                           # for s3 steps
    <connection>:
      endpoint: https://s3.example.com
      region: us-east-1
      bucket: documents
      access_key_id: ${S3_KEY}
      secret_access_key: ${S3_SECRET}
      path_style: true          # false for bucket.endpoint/key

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
  public_url: https://jobs.example.com   # needed for oauth; BOARD_PUBLIC_URL
  edit_workflows: true          # false: workflows only change in this file
  auth:                         # any of these; several can be combined
    password:                   # BOARD_USERNAME, BOARD_PASSWORD
      username: ops
      password: ${BOARD_LOGIN_PASSWORD}
    oauth:                      # BOARD_OAUTH_ISSUER, BOARD_OAUTH_CLIENT_ID, BOARD_OAUTH_CLIENT_SECRET
      issuer: https://auth.example.com
      client_id: "123456"
      client_secret: ${OAUTH_SECRET}     # not for public clients
      scopes: [openid, profile, email]
    session_secret: ${SESSION_SECRET}    # at least 32 characters; BOARD_SESSION_SECRET
    session_ttl: 12h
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
    store:                      # copy in PostgreSQL, for the Logs page
      enabled: true
      retention: 7d
      max_size_mb: 500
  metrics:
    enabled: true
    path: /metrics
```

## Frequently asked questions

### Do I need Redis or RabbitMQ to run `graphpg-worker`?
No. `graphpg-worker` stores queues, locks, retries, dead letters, paused flags, and cron schedule state in PostgreSQL alone via `apalis-postgres`, using `FOR UPDATE SKIP LOCKED` and `LISTEN`/`NOTIFY` alongside a configurable polling interval.

### How does `worker.install: manual` work with a restricted role?
Run the output of `graphpg-worker sql` as the owner, again after every upgrade. The worker's role needs `USAGE` on the schemas `apalis` and `graphpg_worker`, and there `SELECT, INSERT, UPDATE, DELETE` on all tables, `USAGE` on all sequences and `EXECUTE` on all functions. It needs no right to create tables: `maintain_logs`, which adds and drops the partitions of the logs, runs as its owner.

### When should I use `events:` vs `graphpg-worker`?
Use `events:` for lightweight `AFTER INSERT/UPDATE/DELETE` webhooks dispatched inline by the `graphpg` server. Use `graphpg-worker` when you want process isolation from the API server, named per-queue concurrency and rate limits, SQL function targets (`kind: sql`), debouncing/coalescing (`job_key_mode`), dynamic target/queue/flag pausing, or the worker UI.

### Is the worker UI safe to expose in production?
In `--mode prod`, `board.enabled` defaults to `false`. If you enable it in production, `graphpg-worker` refuses to start without a login: a username and password, single sign-on with an OAuth / OpenID Connect provider, or a token or proxy header ([details](#security-and-fail-closed-startup)). Serve it over HTTPS.

