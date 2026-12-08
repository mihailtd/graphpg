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
    title: "PostgreSQL for AI agents: MCP, hybrid search, RLS",
    description:
      "Give AI agents typed access to PostgreSQL: vector, BM25 and hybrid search, MCP tools through Apollo MCP Server, Row-Level Security and query cost limits.",
  },
  "docs/authentication.md": {
    title: "Authentication and Row-Level Security (JWT, OAuth)",
    description:
      "graphpg validates OAuth 2.0 / JWT access tokens and passes their claims to PostgreSQL, where Row-Level Security policies decide which rows each request sees.",
  },
  "docs/comparison.md": {
    title: "graphpg vs PostGraphile, Hasura and PostgREST",
    description:
      "GraphQL vs PostgreSQL explained, and graphpg compared with PostGraphile, Hasura and PostgREST: features, authorization, runtime and throughput benchmarks.",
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
      "graphpg exposes Prometheus metrics, OpenTelemetry (OTLP) traces and JSON logs with request and trace ids, for Grafana, Datadog, Honeycomb and other backends.",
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
  "docs/views.md": {
    title: "PostgreSQL views in GraphQL and REST",
    description:
      "Expose PostgreSQL views and materialized views as GraphQL types and REST resources: keys, relations, writes through views, and security.",
  },
};
