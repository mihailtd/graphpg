// Search titles and descriptions of the pages sync.mjs copies, keyed by their source in the
// repository. The markdown keeps the plain heading GitHub shows ("Comparison"); the site's <title>
// and meta description use these, written for what people search for. config.mts appends
// " | graphpg" to each title, so keep a title under about 50 characters and a description under
// 160. A page missing here falls back to its first heading and first paragraph.
export const seo = {
  "README.md": {
    title: "Introduction: GraphQL and REST server for PostgreSQL",
    description:
      "graphpg is a GraphQL and REST server for PostgreSQL: point it at a database and it serves both APIs, with the GraphQL SDL and OpenAPI 3.1 your types come from.",
  },
  "CHANGELOG.md": {
    title: "Changelog and release notes",
    description:
      "What changed in each graphpg release: new GraphQL and REST features, PostgreSQL version support, fixes and upgrade notes.",
  },
  "docs/ai-agents.md": {
    title: "PostgreSQL MCP server & AI agents: hybrid search, RLS",
    description:
      "Built-in Streamable HTTP /mcp server for PostgreSQL, vector/BM25/hybrid search, persisted query allow-lists, Row-Level Security and OpenTelemetry guardrails.",
    faq: [
      {
        q: "Can AI agents run arbitrary SQL or access unauthorized tables through /mcp?",
        a: "No. /mcp never accepts raw SQL — execute_query validates GraphQL queries against the RBAC-pruned schema, enforces query depth, cost, and page-size limits, and executes under the caller's OAuth 2.0 role and PostgreSQL Row-Level Security policies.",
      },
      {
        q: "How does /mcp stay up to date when the database schema changes?",
        a: "search_schema uses an in-memory BM25 index over the live GraphQL schema, and PostgreSQL functions annotated with @mcp in SQL comments become typed MCP tools automatically. Both rebuild on startup and schema reloads with no manual manifest or embedding pipeline required.",
      },
      {
        q: "Why use Row-Level Security instead of passing user IDs from the LLM?",
        a: "With OAuth 2.0 Bearer tokens and PostgreSQL RLS, tenant and user identity comes from the verified cryptographic token and session settings rather than LLM tool arguments, preventing cross-tenant leaks from prompt injection.",
      },
    ],
  },
  "docs/authentication.md": {
    title: "Authentication and Row-Level Security (JWT, OAuth)",
    description:
      "graphpg validates OAuth 2.0 / JWT access tokens and passes their claims to PostgreSQL, where Row-Level Security policies decide which rows each request sees.",
  },
  "docs/comparison.md": {
    title: "graphpg vs PostGraphile v5 (Grafast v1.2), Hasura & PostgREST",
    description:
      "Compare graphpg against PostGraphile v5 (Grafast v1.2), Hasura (v2/v3 DDN), PostgREST and graphile-worker across GraphQL, REST, MCP, background jobs and SQL.",
    faq: [
      {
        q: "How does graphpg compare to PostGraphile v5 and Grafast v1.2?",
        a: "Both read PostgreSQL catalogs to serve GraphQL with RLS. PostGraphile v5 runs on Node.js with JS/TS plugins and custom Grafast step plans; graphpg is a static Rust binary serving GraphQL, typed OpenAPI 3.1 REST, built-in /mcp tools, hybrid search, PG 19 auto-adaptation and graphpg-worker.",
      },
      {
        q: "Does graphpg replace Hasura or Hasura DDN v3?",
        a: "For PostgreSQL-first teams wanting code-first SQL migrations, generated SDL + OpenAPI contracts, native /mcp tools and RLS without metadata files, graphpg replaces Hasura cleanly. Hasura DDN fits better for click-to-configure web consoles, multi-source connectors or PromptQL.",
      },
      {
        q: "Should I choose graphpg or PostgREST for a PostgreSQL REST API?",
        a: "Choose PostgREST for custom media types or token-selected database roles. Choose graphpg when you want GraphQL and REST together, nested writes in one transaction, keyset pagination, OpenAPI 3.1 CI pinning, hybrid search and built-in /mcp.",
      },
      {
        q: "Does graphpg work with PostgreSQL 18 and PostgreSQL 19?",
        a: "Yes. One compiled graphpg binary detects server_version_num at startup and turns PostgreSQL 19 features on automatically while staying compatible with PostgreSQL 18.",
      },
    ],
  },
  "docs/configuration.md": {
    title: "Configuration: graphpg.yaml reference",
    description:
      "Configure graphpg with one optional graphpg.yaml: database, schemas, dev and prod modes, schema watching, comment hints, limits and every setting explained.",
  },
  "docs/events.md": {
    title: "PostgreSQL webhooks and scheduled events",
    description:
      "Call HTTP endpoints when PostgreSQL rows change or on a cron schedule: a transactional outbox with signed webhooks, retries and delivery tracking.",
  },
  "docs/extending.md": {
    title: "Extending graphpg without custom resolvers",
    description:
      "Why graphpg has no custom resolvers or plugins, and where each kind of behavior goes instead: SQL functions, views, event triggers and federation.",
  },
  "docs/extensions.md": {
    title: "PostgreSQL extensions in GraphQL and REST",
    description:
      "pgvector, PostGIS, TimescaleDB, pg_jsonschema, pgmq, PGroonga and more: how graphpg turns PostgreSQL extension types and indexes into API fields.",
  },
  "docs/federation-and-rbac.md": {
    title: "Apollo Federation and GraphQL schema pruning",
    description:
      "Serve PostgreSQL as an Apollo Federation subgraph, and prune the GraphQL schema per role from PostgreSQL GRANTs so each client sees only what it may use.",
  },
  "docs/foreign-data.md": {
    title: "Foreign data wrappers: other databases and files",
    description:
      "Query other PostgreSQL servers, MySQL, CSV, Parquet and object storage through GraphQL and REST with PostgreSQL foreign data wrappers (postgres_fdw, SQL/MED).",
  },
  "docs/graphql-api.md": {
    title: "GraphQL API for PostgreSQL: queries and mutations",
    description:
      "The GraphQL API generated from PostgreSQL: filtering, keyset pagination, Relay, nested mutations, upserts, search, aggregates and persisted queries.",
  },
  "docs/graphql-openapi-parity.md": {
    title: "GraphQL and OpenAPI parity",
    description:
      "What the generated GraphQL schema and OpenAPI 3.1 document each describe about a PostgreSQL database, where they differ, and what is left to close.",
  },
  "docs/nullability.md": {
    title: "Nullability: non-null GraphQL and OpenAPI types",
    description:
      "How graphpg decides whether a field is nullable from PostgreSQL NOT NULL, keys and checks, and the @notNull hint for views, composite types and functions.",
  },
  "docs/observability.md": {
    title: "Observability: Prometheus, OpenTelemetry, logs",
    description:
      "graphpg and its worker export Prometheus metrics, OpenTelemetry (OTLP) traces and logs with request and trace ids, for Grafana, Datadog, Honeycomb and other backends.",
  },
  "docs/performance.md": {
    title: "Performance: one SQL statement per request",
    description:
      "How graphpg avoids N+1 with lateral joins and JSON aggregation, plus PostgreSQL tuning, connection pooling, caching and operations advice.",
  },
  "docs/pipelines.md": {
    title: "CI and release pipelines",
    description:
      "How graphpg is checked, built and released: the GitHub Actions workflows for CI, container publishing, the website and Dependabot.",
  },
  "docs/postgresql-19.md": {
    title: "PostgreSQL 19 new features, and what graphpg uses",
    description:
      "PostgreSQL 19 new features in practice: ON CONFLICT DO SELECT, WAIT FOR LSN, COPY FORMAT json, IGNORE NULLS, JSONPath methods, lz4 TOAST, with PG 18 fallbacks.",
  },
  "docs/rest-api.md": {
    title: "REST API for PostgreSQL with OpenAPI 3.1",
    description:
      "A REST API generated from PostgreSQL and described by OpenAPI 3.1: filtering, embedding, pagination, functions, bulk writes, typed errors and limits.",
  },
  "docs/schema-mapping.md": {
    title: "Schema mapping: PostgreSQL to GraphQL types",
    description:
      "How PostgreSQL tables, views, keys, composite and range types, enums, functions and constraints become GraphQL types and OpenAPI schemas.",
  },
  "docs/subscriptions.md": {
    title: "GraphQL subscriptions and live queries",
    description:
      "Live GraphQL queries on PostgreSQL: results pushed again whenever they change, over WebSocket or SSE, filtered by Row-Level Security and scaled across replicas.",
  },
  "docs/type-safety.md": {
    title: "End-to-end type safety: PostgreSQL to TypeScript",
    description:
      "Generate TypeScript from your PostgreSQL schema through GraphQL SDL and OpenAPI 3.1, so renaming a column breaks the build everywhere it is used.",
  },
  "docs/versioning.md": {
    title: "Release versioning and deprecation policy",
    description:
      "How graphpg releases are versioned (semver), what a version covers, how API changes are deprecated, and which PostgreSQL versions are supported.",
  },
  "docs/metrics.md": {
    title: "Shared metrics: a semantic layer in PostgreSQL",
    description:
      "Define a business metric once, in SQL next to its table, and serve the same number over GraphQL, REST and MCP, with Row-Level Security.",
  },
  "docs/views.md": {
    title: "PostgreSQL views in GraphQL and REST",
    description:
      "Expose PostgreSQL views and materialized views as GraphQL types and REST resources: keys, relations, writes through views, and security.",
  },
  "docs/worker.md": {
    title: "Background worker: durable PostgreSQL job queues",
    description:
      "graphpg-worker runs background jobs, schedules and workflows from PostgreSQL alone, with a web UI, sign-in and a visual workflow editor.",
    faq: [
      {
        q: "Do I need Redis or RabbitMQ to run graphpg-worker?",
        a: "No. graphpg-worker stores queues, locks, retries, dead letters, paused flags and cron state in PostgreSQL alone via apalis-postgres.",
      },
      {
        q: "When should I use events: triggers vs graphpg-worker?",
        a: "Use events: for lightweight row-change webhooks dispatched inline by graphpg. Use graphpg-worker for process isolation, per-queue concurrency and rate limits, SQL function targets, workflows of several steps, debouncing, pausing and the worker UI.",
      },
      {
        q: "Is the worker UI safe to expose in production?",
        a: "In --mode prod the UI is off by default, and the worker refuses to start with it on until a login is configured: a username and password, single sign-on with OAuth / OpenID Connect, or a token or proxy header. Serve it over HTTPS.",
      },
    ],
  },
  "docs/worker-jobs.md": {
    title: "Jobs and schedules in PostgreSQL",
    description:
      "Add background jobs from SQL in your own transaction: HTTP and SQL targets, retries, debouncing, bulk enqueue, cron schedules, pausing and replay.",
  },
  "docs/worker-workflows.md": {
    title: "Workflows on PostgreSQL with a visual editor",
    description:
      "Build workflows in the browser or as YAML: GraphQL, HTTP, SQL, email and S3 steps, branches, delays and approvals, with every run and its results stored.",
  },
  "docs/audit.md": {
    title: "PostgreSQL audit log: who changed what",
    description:
      "Keep who changed which row, in which request, in a separate PostgreSQL database, and move old changes to Parquet files in S3. With an example to run.",
  },
  "docs/worker-user-storage.md": {
    title: "S3 access with the user's own token",
    description:
      "Exchange OAuth tokens for temporary S3 keys limited to one file: a bucket for each customer with ZITADEL, SeaweedFS and PostgreSQL Row-Level Security.",
  },
  "docs/worker-ui.md": {
    title: "Worker UI: jobs, workflows, logs and single sign-on",
    description:
      "The web UI of graphpg-worker: turn it on, sign in with a password or OpenID Connect, replay failed jobs, pause queues, and read the logs of all containers.",
  },
  "docs/worker-deployment.md": {
    title: "Run graphpg-worker in production",
    description:
      "Split the UI and the workers into containers, add health checks, metrics and OpenTelemetry, install with a restricted database role, and upgrade.",
  },
  "docs/worker-configuration.md": {
    title: "graphpg-worker.yaml configuration reference",
    description:
      "Every setting of graphpg-worker.yaml: queues, retries, targets, workflows, connections, schedules, the UI and its sign-in, logs and metrics.",
  },
};
