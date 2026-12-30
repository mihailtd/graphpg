# Configuration of the worker (`graphpg-worker.yaml`)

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
    <rust_target>:              # a function of your own worker program: see Jobs written in Rust
      kind: rust
      queue: <queue>
    <workflow>:                 # see Workflows
      kind: workflow
      queue: <queue>
      description: What it does
      keep_outputs: true        # false deletes the results of the steps once a run succeeds
      inputs:                   # optional: checks the payload, and is the form in the UI
        - { name: id, type: number, required: true }   # string | number | boolean | json; default, description
      schedule: { cron: "0 6 * * *", timezone: UTC, payload: {}, catch_up: latest }   # optional
      on_change: { table: orders, operations: [insert, update], columns: [status] }     # optional: runs when rows change
      steps:
        - name: <step>          # letters, digits and _
          kind: map             # parse | map | graphql | http | s3 | email | sql | rust | enqueue | if | delay | wait
          needs: [<step>]       # optional: the step above when missing
          when: .payload.ready  # optional
          expression: .payload

  encryption:                   # optional: see Encrypted payloads
    keys: ["${WORKER_KEY}"]     # 32 bytes in base64 each; the first encrypts, all decrypt
    seal: true                  # false only decrypts, to turn encryption off

  changes:                      # what on_change says about the origin of a change: see audit.md
    context: { user: user, role: role, login: login, requestId: request_id, traceId: trace_id, transactionId: transaction_id }

  users:                        # for steps with run_as: user: see worker-workflows.md
    max_age: 7d                 # how long after the request of a user its runs have their rights

  graphql:                      # for graphql steps
    <endpoint>:
      url: http://graphpg:4000/graphql
      headers: { authorization: "Bearer ${GRAPHPG_TOKEN}" }
      # oauth: { token_url: …, client_id: …, client_secret: …, scope: openid }   # instead of that header
      timeout: 30s
      schema: schema.graphql    # optional SDL file for the editor, instead of introspection

  http:                         # for http steps
    <connection>: { url: http://ollama:11434/api, headers: {} }   # access: who may use it, also for smtp and s3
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
      # user_bucket: "SELECT …"   # the bucket of the user, for steps with run_as: user
      # sign_in:                  # instead of keys, see worker-user-storage.md
      #   url: https://s3.example.com
      #   role_arn: arn:aws:iam::000000000000:role/files
      #   oauth: { token_url: …, client_id: …, client_secret: …, scope: openid }
      #   as_user: { client_id: …, client_secret: …, scope: openid }   # a token of the user, for run_as: user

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
  service_name: graphpg-worker  # default: OTEL_SERVICE_NAME, else graphpg-worker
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
  traces:                       # one for each run: see observability.md
    sample_ratio: 1
    url: https://…{trace_id}…   # optional: "View trace" in the UI
  otlp:                         # push traces, metrics and logs over OTLP/HTTP
    endpoint: http://localhost:4318      # default: OTEL_EXPORTER_OTLP_ENDPOINT, else no export
    headers: { Authorization: "Basic ${OTLP_TOKEN}" }
    traces: true
    metrics: true
    logs: true
    interval: 60s
```

For completion in your editor, `graphpg-worker schema` prints a JSON Schema of this file, and `graphpg-worker check` finds mistakes in it.
