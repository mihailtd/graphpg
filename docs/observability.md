# Observability

graphpg and its [background worker](worker.md) report on themselves in the open formats monitoring stacks already read:

- **Metrics** in the Prometheus text format at `/metrics`, and/or pushed over OTLP.
- **Traces** over OTLP. A request carrying a W3C `traceparent` header continues the caller's trace.
- **Logs** on standard output as text or JSON lines, and/or pushed over OTLP. Each line logged during a request, or a run of a job, carries its id and trace id.

These formats plug into Prometheus, any OpenTelemetry collector, Grafana Alloy, the Grafana LGTM stack (Loki, Grafana, Tempo, Mimir), Grafana Cloud, Datadog, Honeycomb and other OTLP backends. Everything is set under `telemetry:` in [`graphpg.yaml`](configuration.md#graphpgyaml) and read at startup.

| | graphpg | [graphpg-worker](#the-worker) |
| :--- | :--- | :--- |
| Set in | `graphpg.yaml` | `graphpg-worker.yaml` |
| Metrics | `/metrics` and OTLP | `/metrics`, and OTLP since 1.10.0 |
| Traces | one for each request, or the caller's | one for each run of a job, since 1.10.0 |
| Logs | output and OTLP | output, the UI, and OTLP since 1.10.0 |

This page describes graphpg first. The worker works the same way; what is its own is [below](#the-worker).

```yaml
telemetry:
  service_name: orders-api        # service.name (default: OTEL_SERVICE_NAME, else graphpg)
  logs:
    level: info                   # or a filter: info,graphpg=debug (RUST_LOG wins when set)
    format: json                  # text (default) or json
  metrics:
    enabled: true                 # default: on in dev mode, off in prod
    path: /metrics
    listen: 0.0.0.0:9464          # optional: a port of its own, off the API's port
  traces:
    sample_ratio: 1               # share of new traces kept (callers' sampled traces are always kept)
    record_sql: false             # record parameterized `db.query.text` on `db.operation` spans (off by default)
  otlp:
    endpoint: http://otel-collector:4318   # default: OTEL_EXPORTER_OTLP_ENDPOINT, else no export
    headers:
      Authorization: Basic ${GRAFANA_OTLP_TOKEN}
    traces: true
    metrics: true
    logs: true
    interval: 60s                 # how often metrics are pushed
```

## Metrics

Metric names follow the [OpenTelemetry semantic conventions](https://opentelemetry.io/docs/specs/semconv/). The Prometheus names are the ones an OTLP backend gives the pushed metrics (Mimir, or Prometheus' OTLP receiver): dots become underscores, seconds get `_seconds` and counters `_total`. One dashboard therefore works whether Prometheus scrapes graphpg or graphpg pushes to an OTLP backend.

| Prometheus name | OpenTelemetry name | Type | Labels |
| :--- | :--- | :--- | :--- |
| `http_server_request_duration_seconds` | `http.server.request.duration` | histogram | `http_request_method`, `http_route`, `http_response_status_code` |
| `http_server_active_requests` | `http.server.active_requests` | gauge | |
| `graphpg_graphql_operation_duration_seconds` | `graphpg.graphql.operation.duration` | histogram | `graphql_operation_type`, `graphql_operation_name`, `error_type` (the first error's `extensions.code`) |
| `db_client_operation_duration_seconds` | `db.client.operation.duration` | histogram | `db_system_name`, `graphpg_operation_type` (`query`, `mutation`), `error_type` (the SQLSTATE) |
| `db_client_connection_count` | `db.client.connection.count` | gauge | `db_client_connection_pool_name` (`primary`, `replica_1`, ...), `db_client_connection_state` (`idle`, `used`) |
| `db_client_connection_max` | `db.client.connection.max` | gauge | `db_client_connection_pool_name` |
| `db_client_connection_pending_requests` | `db.client.connection.pending_requests` | gauge | `db_client_connection_pool_name` |
| `graphpg_planning_duration_seconds` | `graphpg.planning.duration` | histogram | `graphpg_api` (`graphql`, `rest`): planning and compiling into SQL, on cache misses |
| `graphpg_cache_requests_total` | `graphpg.cache.requests` | counter | `graphpg_cache_name` (`document`, `operation`), `graphpg_cache_result` (`hit`, `miss`) |
| `graphpg_event_deliveries_total` | `graphpg.event.deliveries` | counter | `graphpg_event_trigger` (the trigger or schedule), `graphpg_event_outcome` (`delivered`, `retry`, `dead`, `unknown`); see [event triggers](events.md) |
| `graphpg_subscription_active` | `graphpg.subscription.active` | gauge | subscriptions open on the instance; see [subscriptions](subscriptions.md) |
| `graphpg_subscription_round_duration_seconds` | `graphpg.subscription.round.duration` | histogram | how long a run of every subscription takes (every `subscriptions.interval`) |
| `graphpg_subscription_results_total` | `graphpg.subscription.results` | counter | `graphpg_subscription_result` (`data`, `error`): results sent because they changed |
| `graphpg_build_info` | | gauge | `version` |
| `process_start_time_seconds` | | gauge | |

A database operation is one query statement, or the whole transaction of a mutation, retries included. Histograms use the buckets the HTTP conventions recommend, from 5 ms to 10 s.

**Labels stay bounded.**
- `http_route` is the route template (`/rest/{resource}/{key}`), never the raw path. Requests that match no route have an empty route.
- Methods outside the standard ones are `_OTHER`.
- GraphQL operation names come from clients, so only the first 200 distinct names get a label of their own; later ones are `_OTHER`. A document that fails validation has no operation name.

Some useful queries:

```promql
# Requests per second by route
sum by (http_route) (rate(http_server_request_duration_seconds_count[5m]))
# p95 latency of each GraphQL operation
histogram_quantile(0.95, sum by (le, graphql_operation_name) (rate(graphpg_graphql_operation_duration_seconds_bucket[5m])))
# Share of the pool in use
sum(db_client_connection_count{db_client_connection_state="used"}) / sum(db_client_connection_max)
```

**Scraping.**
- **Prometheus** scrapes `metrics.path`. With `metrics.listen` the endpoint moves to a listener of its own, which keeps it off a public port, and the API's port no longer serves it.
- **Kubernetes with Grafana Alloy:** annotate the pod (`k8s.grafana.com/scrape: "true"`, `k8s.grafana.com/metrics.portNumber: "9464"`).
- **Prometheus Operator:** use a `PodMonitor`.

When metrics are both scraped and pushed over OTLP, they reach the backend twice. Pick one route.

## Traces

Each request runs in a server span named after its route, `GET /rest/{resource}` or `POST /graphql`. Child spans inside it:

- **GraphQL:** `graphql.parse`, `graphql.plan`, `graphql.compile`, `graphql.execute`.
- **REST:** `rest.execute`.
- **Both:** one `postgresql` client span per database operation (`db.operation`), carrying `db.system.name = "postgresql"`, `db.operation.name` (`SELECT` or `TRANSACTION`), and optional parameterized `db.query.text` when `telemetry.traces.record_sql: true` (bounded to 4 KB, never including bound parameter values).

Spans carry the request's `request_id` (the `X-Request-Id` header). A failed request (5xx) or database operation is marked as an error. Tempo's service graph shows PostgreSQL as a node below graphpg.

`traceparent` headers ([W3C Trace Context](https://www.w3.org/TR/trace-context/)) are honored: graphpg's spans join the caller's trace and follow its sampling decision. `traces.sample_ratio` applies to traces that start at graphpg.

Statements also carry [sqlcommenter](https://google.github.io/sqlcommenter/) comments naming the GraphQL operation or REST resource (`database.sql_comments`). These show up in `pg_stat_activity`, slow-query logs and `auto_explain`. The comments do not include the trace id: a value that changes per request would defeat prepared-statement caching.

Writes pass the trace on inside the database: in the [context of an event](events.md#change-events), as the `traceparent` header of its webhook, and to jobs that a mutation adds to the [worker](#the-worker).

## Logs

`logs.format: json` writes one JSON object per line. Lines logged during a request list the request's spans, with its `request_id` and, when traces are exported, its `trace_id`. In Grafana, a Loki derived field on `"trace_id":"(\w+)"` links each line to its trace in Tempo.

With `otlp.logs`, log events are also pushed over OTLP with their trace context attached. Do this where nothing collects standard output already: in Kubernetes, Alloy or another agent usually collects pod logs, and pushing too would store each line twice.

## The worker

> Traces and OTLP export since 1.10.0. Before that, the worker had Prometheus metrics and logs only.

[`graphpg-worker`](worker.md) exports metrics, traces and logs in the same way, with the same `telemetry:` settings in `graphpg-worker.yaml`:

```yaml
telemetry:
  service_name: orders-worker     # default: OTEL_SERVICE_NAME, else graphpg-worker
  traces:
    sample_ratio: 1
    url: https://grafana.example.com/explore?…{trace_id}…     # adds "View trace" to each job in the UI
  otlp:
    endpoint: http://otel-collector:4318
```

### Traces of runs

- **Every run is one trace**, `run <target>`, with a span for each step. Later tries, and what follows a wait of days, are in the same trace.
- **It links to the request that started it**, when that was a mutation or a REST write of graphpg. It is a link and not the same trace, since a run may start or end long after the request.
- **It goes on in what the run calls.** `http` targets, and `http` and `graphql` steps, send a `traceparent` header, and graphpg's spans join the run's trace. Jobs that a run adds link back to it. `graphql` steps also send the job's ID as `X-Request-Id`.
- **Spans have no payloads or results in them**, only names, outcomes and the errors that the logs have too.
- **Log lines** of a run carry its `trace_id`, also on the *Logs* page.
- **The UI** shows *View trace* on the page of a job, and the trace of the request that started it.

An order made over the API that starts a workflow becomes two traces with a link between them:

```
POST /graphql                      trace of the request (graphpg)
└─ graphql.execute
   └─ postgresql                   the change, whose trigger adds the run
        ▲ link
run order_approval                 trace of the run (graphpg-worker)
├─ order                           a graphql step
│  └─ POST /graphql                graphpg again, in the same trace
├─ ask                             an email step
└─ confirm                         days later, after a wait
```

![A job in the worker UI, with the button View trace and a link to the trace of the request](../packages/website/src/public/worker/trace-link.webp)

![The same run in Grafana: the run, its step, and what graphpg did for it](../packages/website/src/public/worker/trace-grafana.webp)

`traces.url` is an address of your tool with `{trace_id}` in it:

| Tool | `telemetry.traces.url` |
| :--- | :--- |
| Grafana with Tempo | `https://<grafana>/explore?schemaVersion=1&panes={"t":{"datasource":"<uid of Tempo>","queries":[{"refId":"A","queryType":"traceql","query":"{trace_id}"}],"range":{"from":"now-7d","to":"now"}}}` (write it in single quotes in YAML) |
| Datadog | `https://app.datadoghq.com/apm/trace/{trace_id}` |
| Jaeger | `https://<jaeger>/trace/{trace_id}` |

### Metrics of the worker

| Prometheus name | OpenTelemetry name | Type | Labels |
| :--- | :--- | :--- | :--- |
| `graphpg_worker_jobs_total` | `graphpg_worker.jobs` | counter | `queue`, `target`, `outcome` (`completed`, `retry`, `dead`, `snoozed`) |
| `graphpg_worker_job_duration_seconds` | `graphpg_worker.job.duration` | histogram | `queue`, `target` |
| `graphpg_worker_queue_depth` | `graphpg_worker.queue.depth` | gauge | `queue`, `state` |
| `graphpg_worker_active_workers` | `graphpg_worker.active_workers` | gauge | |
| `graphpg_worker_build_info` | | gauge | `version` |

The queue depth and the active workers describe the database, and every worker reports them: take the `max` over workers, not the `sum`.

```promql
# Jobs that failed for good, by target
sum by (target) (increase(graphpg_worker_jobs_total{outcome="dead"}[1h]))
# Jobs that wait, by queue
max by (queue) (graphpg_worker_queue_depth{state="Pending"})
# p95 duration of each target
histogram_quantile(0.95, sum by (le, target) (rate(graphpg_worker_job_duration_seconds_bucket[5m])))
```

### Logs of the worker

They go to standard output as text or JSON, over OTLP, and to PostgreSQL for the [*Logs* page](worker-ui.md#logs-of-all-containers). Lines of a run have its `job_id` and `trace_id`.

## OTLP export

graphpg exports over OTLP/HTTP with protobuf encoding, to `<endpoint>/v1/traces`, `/v1/metrics` and `/v1/logs`. Every signal carries `service.name`, `service.version` and anything in `OTEL_RESOURCE_ATTRIBUTES` (`deployment.environment.name=prod,service.namespace=shop`). The standard `OTEL_EXPORTER_OTLP_*` variables also work: `OTEL_EXPORTER_OTLP_ENDPOINT` when `otlp.endpoint` is unset, and `OTEL_EXPORTER_OTLP_HEADERS` for headers. Credentials belong in the environment: write `${NAME}` in `otlp.headers`.

| Backend | `otlp.endpoint` |
| :--- | :--- |
| OpenTelemetry Collector, Grafana Alloy | `http://<collector>:4318` |
| `grafana/otel-lgtm` (all of LGTM in one container, for development) | `http://localhost:4318` |
| Grafana Cloud | The OTLP endpoint of the stack (`https://otlp-gateway-<region>.grafana.net/otlp`), with `Authorization: Basic <instance id:token, base64>` |
| Datadog | An [Agent with OTLP ingestion](https://docs.datadoghq.com/opentelemetry/setup/otlp_ingest_in_the_agent/) (`http://<agent>:4318`). graphpg is tested with the Grafana stack, not with Datadog |

The container images include OTLP export. A binary built with `--no-default-features` leaves it out (the `otel` feature) and serves Prometheus metrics only.

Try the whole stack locally:

```bash
docker run -d -p 3000:3000 -p 4318:4318 grafana/otel-lgtm
```

Then set `telemetry.otlp.endpoint: http://localhost:4318` and open Grafana at http://localhost:3000.
