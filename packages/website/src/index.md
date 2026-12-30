---
layout: home
title: graphpg
titleTemplate: Type-safe GraphQL and REST from PostgreSQL
description: graphpg turns a PostgreSQL schema into type-safe GraphQL and REST APIs, with the SDL and OpenAPI 3.1 files your TypeScript types come from. Built for developers and their coding agents.

hero:
  name: graphpg
  text: Type-safe GraphQL and REST, generated from PostgreSQL
  tagline: Write the schema in SQL. One Rust binary serves both APIs and keeps the GraphQL SDL and OpenAPI 3.1 files current as migrations land. Rename a column and the type checker lists every place that broke, for you or your coding agent.
  image:
    src: /logo.svg
    alt: graphpg
  actions:
    - theme: brand
      text: Run the quick start
      link: /docs/#quick-start
    - theme: alt
      text: End-to-end type safety
      link: /docs/type-safety
    - theme: alt
      text: GitHub
      link: https://github.com/mihailtd/graphpg

features:
  - title: Types from the database to the UI
    details: The GraphQL SDL and the OpenAPI 3.1 document are generated from the schema, rewritten on every migration and pinned in CI. Generated TypeScript catches a renamed column before anything runs.
    link: /docs/type-safety
    linkText: End-to-end types
  - title: Retrieval from your indexes
    details: A vector index and a lexical one give semantic, BM25 and hybrid search fields, fused by reciprocal rank in one SQL statement, scoped by filters and Row-Level Security.
    link: /docs/ai-agents#retrieval-vector-bm25-and-hybrid-search
    linkText: Search for RAG
  - title: Auto-discoverable MCP server
    details: Built-in /mcp exposes in-memory BM25 schema search, read-only GraphQL execution, and @mcp-annotated SQL functions directly under PostgreSQL Row-Level Security.
    link: /docs/ai-agents#built-in-mcp-server-mcp
    linkText: Set up /mcp
  - title: Guardrails in the database
    details: Each agent gets a role, its rows and nothing else. Page size, depth, cost and timeouts are checked before any SQL runs; an allow-list can limit it to known operations.
    link: /docs/ai-agents#guardrails
    linkText: Guardrails
  - title: One statement per request
    details: Nested selections compile to lateral joins and JSON aggregation, so a deep query is one round trip and never N+1. Connections page by keyset, an index seek on every page.
    link: /docs/graphql-api
    linkText: GraphQL API
  - title: Agents that react to change
    details: Signed webhooks on row changes and schedules, captured in the change's own transaction, start agent work without polling. Live queries push new results.
    link: /docs/events
    linkText: Event triggers
---

<div class="home-sections">

<section class="home-section">

<p class="eyebrow">End-to-end types</p>

## Change the database, and the type checker finds every place that broke

How often have you asked an agent to "change this everywhere" and found, a day later, the one place it missed? In a large codebase, search finds most uses of a column, not all of them. When the types come from the database, the missed places stop compiling, and the agent reads the errors and fixes them in the same session.

<TypeFlow />

</section>

<section class="home-section">

<p class="eyebrow">Nullability</p>

## Non-null where your data is, even where PostgreSQL cannot say so

A column's `NOT NULL` becomes `String!` and a `string` in TypeScript. A composite type's attributes, a view's columns and a function's result have no `NOT NULL` in PostgreSQL, so one `@notNull` line in their comment declares it, versioned with the migration. Clients stop checking for `null` values that never come, and the input fields become required: a request that leaves one out is refused before it reaches the database.

::: code-group

```sql [schema.sql]
CREATE TYPE invoice_line AS (title text, quantity numeric);
COMMENT ON COLUMN invoice_line.title IS '@notNull';

CREATE TYPE invoice_total AS (id uuid, total numeric, lines invoice_line[]);
COMMENT ON COLUMN invoice_total.lines IS '@notNull';

CREATE FUNCTION save_invoice(line invoice_line) RETURNS invoice_total
    LANGUAGE sql VOLATILE AS $$ ... $$;
COMMENT ON FUNCTION save_invoice(invoice_line) IS '@notNull';
```

```graphql [GraphQL SDL]
type InvoiceLine { title: String!, quantity: Decimal }
input InvoiceLineInput { title: String!, quantity: Decimal }
type InvoiceTotal { id: UUID, total: Decimal, lines: [InvoiceLine!]! }

type Mutation {
  saveInvoice(line: InvoiceLineInput!): InvoiceTotal!
}
```

```ts [TypeScript]
const { saveInvoice } = await client.request(SaveInvoice, { line: { title: "Pen" } });
saveInvoice.lines.map((l) => l.title.toUpperCase()); // no `?.`: lines and title are never null
```

:::

<p>Read how every value is typed in <a href="./docs/nullability">Nullability →</a></p>

</section>

<section class="home-section">

<p class="eyebrow">PostgreSQL 19</p>

## Built for PostgreSQL 19, automatic on 18

Point the same `graphpg` binary at PostgreSQL 19 and it uses what PostgreSQL 19 adds, with no flag and no separate build: graphpg reads the server's version and turns each PostgreSQL 19 feature on only where the server has it. `connectOrCreate` becomes one `INSERT ... ON CONFLICT DO SELECT`, exports stream from `COPY ... FORMAT json`, standbys wait for your writes with `WAIT FOR LSN`, and JSONPath filters gain string methods. On PostgreSQL 18 everything keeps working, and `connectOrCreate` is race-free there too.

::: code-group

```graphql [ON CONFLICT DO SELECT]
mutation {
  createNote(input: {
    authorId: 1
    body: "Ready for PG 19"
    tag: { connectOrCreate: { where: { slug: "postgres" }, create: { slug: "postgres", name: "Postgres" } } }
  }) {
    note { databaseId tag { slug } }
  }
}
```

```yaml [WAIT FOR LSN]
# graphpg.yaml — bounded standby wait for X-Min-WAL-Position read-your-writes
database:
  replica_wait_timeout: 50ms
```

```graphql [IGNORE NULLS windows]
{
  readingsConnection(orderBy: [SEQ_ASC, PRIMARY_KEY_ASC]) {
    edges {
      node { grp seq }
      lastValue(partitionBy: [GRP], ignoreNulls: true) { val label }
      lag(partitionBy: [GRP], offset: 1, ignoreNulls: true) { val }
    }
  }
}
```

```bash [COPY FORMAT json]
curl -X POST localhost:4000/export \
  -H 'content-type: application/json' \
  -d '{"query": "{ postsConnection(orderBy: [PRIMARY_KEY_ASC]) { nodes { databaseId title } } }", "format": "json"}'
```

:::

<p>Read the <a href="./docs/postgresql-19">PostgreSQL 19 guide →</a> or check extension readiness in the <a href="./docs/versioning#extension-compatibility">extension compatibility matrix →</a></p>

</section>

<section class="home-section">

<p class="eyebrow">Schema in SQL</p>

## SQL is the schema language agents already write well

<div class="capabilities why-sql">
  <div class="capability">
    <h3>Declarative and compact</h3>
    <p>A table states its columns, keys, relations and rules in a few lines. Constraints, policies and grants say what is allowed, not how to check it, and PostgreSQL enforces them on every write, from any client.</p>
  </div>
  <div class="capability">
    <h3>Familiar to models</h3>
    <p>SQL has decades of public examples and documentation, and models write it fluently. The API that follows from it needs no resolver code, so most of an agent's backend work is one migration.</p>
  </div>
  <div class="capability">
    <h3>Auditable</h3>
    <p>Every change is a migration a person can review: a SQL file, or a Drizzle schema diff that generates one. The database rejects what breaks its own rules, such as dropping a column a function still reads.</p>
  </div>
  <div class="capability">
    <h3>One contract, two APIs</h3>
    <p>The same schema becomes the GraphQL SDL and the OpenAPI 3.1 document, so typed GraphQL clients and typed REST clients both follow it. Neither is maintained by hand.</p>
  </div>
  <div class="capability">
    <h3>Typed errors</h3>
    <p>A violated constraint comes back as a code derived from it, such as <code>EMAIL_TAKEN</code> or <code>AUTHOR_NOT_FOUND</code>, listed per type in both documents, so generated code can handle each one.</p>
  </div>
  <div class="capability">
    <h3>Drift fails CI</h3>
    <p><code>graphpg schema export --check</code> fails when the committed files are out of date, and production refuses to start on a schema it was not built for.</p>
  </div>
</div>

</section>

<section class="home-section">

<p class="eyebrow">Built for AI</p>

## Two ways AI uses graphpg

<div class="usecases">
  <div class="usecase">
    <h3>Agents that use your data</h3>
    <p>Assistants and autonomous agents read and write your data through tools: search for retrieval, lookups and lists for context, mutations for actions.</p>
    <ul>
      <li>Vector, BM25 and hybrid search from the indexes you already have</li>
      <li>MCP tools through Apollo's MCP Server, or OpenAPI tools over <code>/rest</code></li>
      <li>The agent's own role, Row-Level Security, limits and an operation allow-list</li>
      <li>Webhooks on row changes to start agent runs</li>
    </ul>
    <a href="./docs/ai-agents#agents-that-use-your-data">Agents that use your data →</a>
  </div>
  <div class="usecase">
    <h3>Agents that build applications</h3>
    <p>Coding agents write the schema in SQL and the app against generated, typed APIs, with checks that catch their mistakes early.</p>
    <ul>
      <li>GraphQL SDL and OpenAPI 3.1 in files, for typed client generation</li>
      <li>Drift between database and contract fails CI and production startup</li>
      <li>Typed error codes from constraints, <code>@constraint</code> on fields</li>
      <li>No resolvers: behaviour lives in SQL, where it can be tested</li>
    </ul>
    <a href="./docs/ai-agents#agents-that-build-applications">Agents that build applications →</a>
  </div>
</div>

</section>

<section class="home-section">

<p class="eyebrow">Retrieval</p>

## Hybrid search is one field

Create a vector index and a lexical one; graphpg adds semantic, lexical and hybrid search to both APIs. Hybrid search fuses the two rankings by reciprocal rank inside one SQL statement, after your filters and policies have scoped the candidates.

::: code-group

```sql [schema.sql]
CREATE TABLE documents (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id uuid NOT NULL,
    title text NOT NULL,
    body text NOT NULL,
    embedding vector(1536) NOT NULL
);
CREATE INDEX ON documents USING hnsw (embedding vector_cosine_ops);  -- semantic
CREATE INDEX ON documents USING gist (title gist_trgm_ops);          -- lexical, or ParadeDB bm25
```

```graphql [GraphQL]
query Retrieve($embedding: [Float!]!, $tenant: UUID!) {
  documentsHybridSearch(query: "refund policy", vector: $embedding, first: 5,
                        filter: { tenantId: { equalTo: $tenant } }) {
    hits { score node { id title body } }
  }
}
```

```bash [REST]
curl -X POST localhost:4000/rest/documents/search/hybrid \
     -H 'content-type: application/json' \
     -d '{"query": "refund policy", "vector": [0.012, -0.034, ...], "first": 5}'
```

:::

![A search with a text and a vector. One SQL statement ranks by words and by meaning, and joins both into one ranking](/diagrams/search-vectors.svg)

</section>

<section class="home-section">

<p class="eyebrow">Built-in MCP</p>

## Native `/mcp` with zero-config auto-discovery — no sidecar needed

Enable `mcp.enabled: true` and graphpg automatically serves an in-memory BM25 `search_schema` index, validated `execute_query` execution (read-only by default), and any PostgreSQL function annotated with `COMMENT ON FUNCTION ... IS '@mcp ...'` at `/mcp`. Every call runs under the caller's OAuth 2.0 token, Row-Level Security policies, `database.pre_request` hook, and query cost limits.

::: code-group

```yaml [graphpg.yaml]
mcp:
  enabled: true
  path: /mcp
  server_name: blog-api
  mutations: false
```

```sql [Optional 1-hop @mcp function]
CREATE FUNCTION app_public.greet_member(member_id uuid)
RETURNS text LANGUAGE sql STABLE AS $$ SELECT 'Hello' $$;

COMMENT ON FUNCTION app_public.greet_member(uuid)
IS '@mcp Look up a greeting for a member';
```

```bash [Call search_schema]
curl -X POST http://localhost:4000/mcp \
  -H "Authorization: Bearer $GRAPHPG_AGENT_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search_schema","arguments":{"query":"posts fuzzy search"}}}'
```

:::

<p>Read the <a href="./docs/ai-agents#built-in-mcp-server-mcp">Built-in MCP guide →</a> (or <a href="./docs/ai-agents#mcp-tools-through-apollo-mcp-server-federated-gateways">Apollo MCP Server</a> for federated routers)</p>

</section>

<section class="home-section">

<p class="eyebrow">One schema, two APIs</p>

## Write SQL. Get GraphQL and REST.

Schema design stays in PostgreSQL. This is a slice of the [blog example](https://github.com/mihailtd/graphpg/tree/main/examples/blog); everything below is served from it with no further setup.

::: code-group

```sql [schema.sql]
CREATE TYPE post_status AS ENUM ('draft', 'published', 'archived');

CREATE TABLE posts (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    author_id uuid NOT NULL REFERENCES authors (id),
    title text NOT NULL,
    body text NOT NULL,
    status post_status NOT NULL DEFAULT 'draft',
    word_count int GENERATED ALWAYS AS (cardinality(string_to_array(body, ' '))) STORED,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX posts_title_trgm_idx ON posts USING gist (title gist_trgm_ops);

-- a function of a row becomes a computed field: Post.excerpt
CREATE FUNCTION posts_excerpt(p posts, length int DEFAULT 80) RETURNS text
    LANGUAGE sql STABLE AS $$ SELECT left(p.body, length) $$;
```

```graphql [GraphQL query]
{
  postsConnection(
    first: 10
    filter: { status: { equalTo: PUBLISHED } }
    orderBy: [CREATED_AT_DESC]
  ) {
    nodes {
      title
      wordCount             # generated column, read-only
      excerpt(length: 30)   # posts_excerpt(p posts, length int)
      author { displayName }
      tags { name }         # many-to-many through post_tags
    }
    pageInfo { hasNextPage endCursor }
  }
  postsFuzzySearch(query: "nanosec") { hits { score node { title } } }
}
```

```graphql [GraphQL mutation]
mutation {
  createPost(input: {
    authorId: "0192f1a0-0000-7000-8000-000000000001"
    title: "Hello"
    body: "First words."
    tags: { connect: [{ name: "computing" }] }   # nested write, one transaction
  }) {
    post { id title wordCount tags { name } }
  }
}
# an unknown authorId fails with AUTHOR_NOT_FOUND on input.authorId,
# and the whole operation rolls back
```

```bash [REST]
# filter, order, keyset pagination (Link: rel="next") and embedding
curl -g 'localhost:4000/rest/posts?filter[status][eq]=PUBLISHED&order=-createdAt&first=5&include=tags'

# a nested write: the author and a post in one transaction
curl -X POST localhost:4000/rest/authors -H 'content-type: application/json' \
     -d '{"username": "ada2", "displayName": "Ada", "posts": {"create": [{"title": "Hello", "body": "Hi"}]}}'

# grouped aggregates, fuzzy search, and a function
curl -g 'localhost:4000/rest/posts/aggregate?group=status&max=createdAt'
curl -X POST localhost:4000/rest/posts/search/fuzzy -d '{"query": "nanosec"}' -H 'content-type: application/json'
curl 'localhost:4000/rest/rpc/popular_tags'
```

:::

</section>

<section class="home-section">

<p class="eyebrow">What it generates</p>

## Everything you would otherwise write by hand

<div class="capabilities">
  <div class="capability">
    <h3>Types, relations and lookups</h3>
    <p>From tables, views, foreign keys (composite too), unique keys and many-to-many junctions. Relay connections, <code>node(id:)</code> and global IDs.</p>
  </div>
  <div class="capability">
    <h3>Filtering, ordering, aggregates</h3>
    <p>Filters across relations (<code>some</code> / <code>every</code> / <code>none</code>), grouped aggregates, ordering by related columns and NULL placement.</p>
  </div>
  <div class="capability">
    <h3>Mutations</h3>
    <p>Create, update, delete, upsert, bulk, and nested writes across relations in one transaction, with typed constraint errors.</p>
  </div>
  <div class="capability">
    <h3>Functions as fields</h3>
    <p><code>STABLE</code> functions become queries, <code>VOLATILE</code> ones mutations, and functions of a row become computed fields.</p>
  </div>
  <div class="capability">
    <h3>The whole type system</h3>
    <p>Enums, composites, domains, arrays, ranges and multiranges, <code>ltree</code>, <code>jsonb</code>, pgvector and PostGIS.</p>
  </div>
  <div class="capability">
    <h3>Search from your indexes</h3>
    <p>Trigram, full-text, pgvector, BM25 and hybrid search fields, plus PGroonga, pgvectorscale and VectorChord.</p>
  </div>
  <div class="capability">
    <h3>Modern PostgreSQL</h3>
    <p>PostgreSQL 19 (<code>ON CONFLICT DO SELECT</code>, <code>WAIT FOR LSN</code>, <code>IGNORE NULLS</code> windows) alongside temporal keys, <code>RETURNING OLD</code>, <code>JSON_TABLE</code> and <code>MERGE</code>.</p>
  </div>
  <div class="capability">
    <h3>Federation and streaming</h3>
    <p>Apollo Federation v2 subgraphs, <code>@defer</code> / <code>@stream</code>, PG 19 <code>COPY FORMAT json</code> / NDJSON / CSV export, <code>COPY</code> import, read replicas.</p>
  </div>
  <div class="capability">
    <h3>Other databases and files</h3>
    <p>Foreign tables through <code>postgres_fdw</code>, <code>file_fdw</code> and Parquet join local tables in the same statement.</p>
  </div>
  <div class="capability">
    <h3>Observability</h3>
    <p>Prometheus metrics, OpenTelemetry traces, metrics and logs over OTLP, and JSON logs, ready for Grafana LGTM. A trace leads from a request to the workflows it started.</p>
  </div>
  <div class="capability">
    <h3>Pinned schemas</h3>
    <p><code>graphpg schema export --check</code> fails CI when the SDL or OpenAPI document drifts; production refuses to start on drift.</p>
  </div>
  <div class="capability">
    <h3>Index advice</h3>
    <p><code>graphpg advise --statements</code> surfaces <code>pg_stat_statements</code> generic vs custom plan counts (PG 19+), <code>EXPLAIN IO</code>, and missing indexes checked with hypopg.</p>
  </div>
  <div class="capability">
    <h3>Background worker</h3>
    <p>Durable jobs, schedules and workflows from PostgreSQL alone, with a web UI: a visual editor, approvals, replay, single sign-on and the logs of all containers.</p>
  </div>
</div>

</section>

<section class="home-section">

<p class="eyebrow">Background jobs</p>

## Jobs and workflows from PostgreSQL alone

Run `graphpg-worker` next to graphpg for background jobs, schedules and workflows, without Redis or RabbitMQ. Add a job in SQL, in the transaction of your change. Build workflows in the browser or as YAML: call graphpg and other APIs, branch, wait for an approval, send emails, store files. The UI shows every run with the result of each step, and people sign in with a password or your single sign-on.

<figure class="home-figure home-figure-wide">
  <a href="./docs/worker-workflows"><img src="/worker/editor.webp" alt="The workflow editor of graphpg-worker: an order is loaded, large ones wait for an approval by email, then it is confirmed or cancelled; a panel shows the GraphQL mutation of the selected step" loading="lazy" width="2040" height="1230"></a>
  <figcaption>The workflow of the <a href="./docs/worker-workflows#try-it-orders-that-need-an-approval">orders example</a>, which starts with one <code>docker compose up</code>.</figcaption>
</figure>

::: code-group

```sql [Enqueue in SQL]
SELECT graphpg_worker.enqueue(
  p_queue           => 'workflows',
  p_target          => 'post_visit_feedback',
  p_payload         => jsonb_build_object('encounter_id', NEW.id),
  p_run_at          => now() + interval '1 hour',
  p_idempotency_key => 'feedback:' || NEW.id,
  p_job_key_mode    => 'replace',
  p_flags           => ARRAY['tenant:' || NEW.tenant_id]
);
```

```yaml [graphpg-worker.yaml]
worker:
  unknown_target: snooze
  queues:
    workflows: { concurrency: 8, timeout: 30s }
  targets:
    post_visit_feedback:
      kind: http
      queue: workflows
      url: ${APP_INTERNAL_URL}/api/internal/jobs/feedback
      secret: ${WORKER_WEBHOOK_SECRET}

board:
  enabled: true
  public_url: https://jobs.example.com
  auth:
    oauth:                      # single sign-on; or a username and password
      issuer: https://auth.example.com
      client_id: "123456"
```

```bash [Docker]
docker run --rm -p 8081:8081 \
  -e DATABASE_URL=postgres://user:pass@host.docker.internal/mydb \
  -v "$PWD/graphpg-worker.yaml:/app/graphpg-worker.yaml:ro" \
  ghcr.io/mihailtd/graphpg-worker:1.10.0 --mode dev
```

:::

### A patient cancels, the practice gets an email

Row-Level Security decides what a person may change, and a change can start a workflow. So a patient who may only delete their own appointments can only cancel those, and each time the practice is told. That takes a policy in SQL and a workflow made in the browser, and no code of your own. [See the example →](./docs/worker-workflows#example-a-patient-cancels-an-appointment)

### What it does better than other queues on PostgreSQL

<div class="capability-grid">
  <div class="capability">
    <h3>Workflows without code</h3>
    <p>Made in the browser: GraphQL, HTTP, email, S3 and SQL steps, branches and approvals. A run that fails continues at the step that failed.</p>
  </div>
  <div class="capability">
    <h3>Starts from your data</h3>
    <p>A changed row starts a workflow in the same transaction, and it can run with the rights of the person who changed it.</p>
  </div>
  <div class="capability">
    <h3>No client library</h3>
    <p>Whatever can run SQL can add, cancel, pause and replay jobs. Jobs are HTTP calls, SQL statements, workflows or Rust functions.</p>
  </div>
  <div class="capability">
    <h3><a href="./docs/worker-user-storage">No storage keys</a></h3>
    <p>The worker exchanges tokens with your identity provider, for S3 keys that act as the user and open one file.</p>
  </div>
  <div class="capability">
    <h3>Everything is free</h3>
    <p>Workflows, encrypted payloads, single sign-on and schedules that survive a restart, under MIT or Apache-2.0.</p>
  </div>
</div>

| | graphpg-worker | River | River Pro | graphile-worker |
| :--- | :---: | :---: | :---: | :---: |
| Workflows | Editor or YAML | ❌ | In code | ❌ |
| Starts when a row changes, without code | ✅ | ❌ | ❌ | ❌ |
| Runs with the rights of a user | ✅ | ❌ | ❌ | ❌ |
| Encrypted payloads | ✅ | ❌ | ✅ | ❌ |
| Limits over all workers, jobs in order | ❌ | ❌ | ✅ | In order |
| Cancels running jobs | ❌ | ✅ | ✅ | ❌ |
| Functions as jobs | Rust | Go, Java, JS, Ruby, Rust | the same | JavaScript |
| License | MIT or Apache-2.0 | MPL-2.0 | Commercial | MIT |

River is also faster with very short jobs. [The full comparison](./docs/comparison#compared-with-river) says where each fits better, with sources and measurements.

<p>Read the <a href="./docs/worker">worker guides →</a>, try a <a href="./docs/worker-workflows">workflow →</a>, or see the <a href="./docs/comparison#background-workers-graphpg-worker-river-graphile-worker-and-hasura">comparison →</a></p>

</section>

<section class="home-section">

<p class="eyebrow">Performance</p>

## Fast where it counts

Each request is one statement, so most of the time is PostgreSQL's own work, and graphpg keeps the rest small. Against PostgREST on the same database, the reads below ran at 1.4 to 3 times the throughput. Where PostgreSQL dominates it was about even: deep `offset` pagination, and bulk updates by filter (2% behind). Single-row writes ran at 1.1 to 1.4 times.

<figure class="home-figure home-figure-wide">
  <img src="/charts/benchmark-throughput.webp" alt="Requests per second, graphpg against PostgREST 16.4 on PostgreSQL 18.6: single row by key 74,031 against 24,606; keyset pagination 35,040 against 22,077; list of 20 rows 33,426 against 21,282; filtered list 32,501 against 19,894; 20 posts with author and comments 17,227 against 11,995" loading="lazy" width="1600" height="885">
  <figcaption>graphpg 1.0.1 and PostgREST 16.4, one run of <code>benchmarks/rest</code> on one machine (2026-10-07). Reads only; every scenario, writes included, is in the <a href="./docs/comparison#throughput-against-postgrest">comparison</a>.</figcaption>
</figure>

</section>

<section class="home-section">

<p class="eyebrow">Compared</p>

## Where it sits

graphpg covers the ground of PostGraphile and Hasura on the GraphQL side and PostgREST on the REST side, from one binary. The [comparison](/docs/comparison) lists what each tool does, including where the others are broader.

| | graphpg | PostGraphile v5 | Hasura | PostgREST |
| :--- | :--- | :--- | :--- | :--- |
| Runtime | Rust, single binary | Node.js | Haskell (v2), Rust (v3) | Haskell, single binary |
| GraphQL | Yes | Yes | Yes | No |
| REST | Yes, described by OpenAPI 3.1 | No | From saved queries | Yes, described by OpenAPI 2.0 |
| Schema from | Catalogs, optional YAML | Catalogs, smart comments, plugins | Metadata | Catalogs |
| Authorization | RLS with token claims; schema pruned by `GRANT` | RLS through `pgSettings` | Role permissions in metadata | RLS with JWT claims |

</section>

<section class="home-section">

<p class="eyebrow">In production</p>

## Innovi Care runs on the whole stack

[Innovi Care](https://innovi.care) is a platform for medical practices and their patients, in eight languages: scheduling, client dossiers, intake forms, and a portal where patients see their own history. It is a complex application, with sensitive data and many kinds of users, and it is built on graphpg throughout:

<div class="capabilities">
  <div class="capability">
    <h3>One API from the schema</h3>
    <p>Practices and patients work on the same database, through the API that graphpg generates from it.</p>
  </div>
  <div class="capability">
    <h3>Permissions in the database</h3>
    <p>Row-Level Security decides who sees and changes which record, whether they use a screen or ask the assistant.</p>
  </div>
  <div class="capability">
    <h3>An assistant with your rights</h3>
    <p>It searches the schema and queries with the token of the person who asks. <a href="./docs/ai-agents#worked-example-an-assistant-inside-an-application">How it works →</a></p>
  </div>
  <div class="capability">
    <h3>Live and in the background</h3>
    <p>Subscriptions keep screens up to date, and <code>graphpg-worker</code> runs the jobs and schedules.</p>
  </div>
</div>

<p><a href="https://innovi.care">Visit Innovi Care →</a></p>

</section>

<section class="home-section">

<p class="eyebrow">From the blog</p>

## Why it works this way

<WritingCards />

</section>

<section class="home-section">

<p class="eyebrow">Latest release</p>

## What's new

<ReleaseHighlights />

</section>

<section class="home-section home-cta">

## Try it in a minute

```bash
docker run --rm -p 4000:4000 \
  -e DATABASE_URL=postgres://user:pass@host.docker.internal/mydb \
  ghcr.io/mihailtd/graphpg:latest --mode dev
```

Then open `localhost:4000/graphiql` for GraphQL or `localhost:4000/scalar` for the REST reference. The image is a static binary on `distroless/static`, about 27 MB, non-root and signed with Sigstore.

<div class="cta-actions">
  <a class="cta-button brand" href="./docs/">Read the docs</a>
  <a class="cta-button alt" href="./docs/configuration">Configuration</a>
</div>

</section>

</div>
