# AI agents

graphpg is useful to AI agents in two ways:

- **Agents that use your data** call typed operations on it: searches (vector, BM25, hybrid), lookups, lists and writes, as MCP tools or over HTTP, limited to what their token may see.
- **Agents that build applications** code against a contract graphpg generates from the database: the GraphQL SDL and the OpenAPI document, typed errors, and checks that fail when the two drift apart.

Both rely on the same things the rest of graphpg does: the database decides what exists and who may see it, and every request is bounded before it runs.

## Agents that use your data

### Retrieval: vector, BM25 and hybrid search

Search fields come from the indexes you create. A table with a vector index and a lexical one (BM25, or trigram) gets semantic, lexical and hybrid search, over GraphQL and REST, with no code:

```sql
CREATE TABLE documents (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id uuid NOT NULL,
    title text NOT NULL,
    body text NOT NULL,
    embedding vector(1536) NOT NULL
);
CREATE INDEX ON documents USING hnsw (embedding vector_cosine_ops);   -- semantic
CREATE INDEX ON documents USING gist (title gist_trgm_ops);           -- lexical (or a ParadeDB index)
```

```graphql
query Retrieve($embedding: [Float!]!, $tenant: UUID!) {
  documentsHybridSearch(query: "refund policy", vector: $embedding, first: 5,
                        filter: { tenantId: { equalTo: $tenant } }) {
    hits { score node { id title body } }
  }
}
```

```bash
curl -X POST localhost:4000/rest/documents/search/hybrid -H 'content-type: application/json' \
     -d '{"query": "refund policy", "vector": [0.012, -0.034, ...], "first": 5}'
```

![Hybrid search: a lexical and a vector ranking, fused by reciprocal rank in one statement](../packages/website/src/public/diagrams/search-vectors.webp)

- **Hybrid search** takes each ranking's best candidates and fuses them by reciprocal rank (`lexicalWeight`, `vectorWeight`, `rrfK`), in one SQL statement. The `filter` and `condition` scope the candidates before they are ranked, and Row-Level Security applies as for any read.
- **graphpg does not compute embeddings.** The caller embeds the query with the model that embedded the rows and passes the `vector`. An agent cannot produce a vector itself, so for an agent's tool either embed in your tool code, or expose a function: a `STABLE` SQL function that embeds in the database (an extension such as pgai) and searches becomes a query field like any other.
- Indexes of pgvector (`hnsw`, `ivfflat`), pgvectorscale (`diskann`), VectorChord, ParadeDB BM25, `pg_trgm`, PGroonga and full-text search all give search fields. See [search fields](graphql-api.md#search-fields), [REST search methods](rest-api.md#search-methods) and [extensions](extensions.md).

### Built-in MCP server (`/mcp`)

graphpg speaks the **Model Context Protocol (Streamable HTTP JSON-RPC 2.0)** out of the box when `mcp.enabled: true`. Instead of running a sidecar process or maintaining manual tool manifests, `/mcp` auto-discovers your live PostgreSQL API automatically at startup and on every schema reload:

- **In-memory BM25 schema search (`search_schema`):** indexes all RBAC-pruned root `Query` fields (plus `Mutation` fields when `mcp.mutations: true`), their arguments, referenced types, input filters, enums, and SQL comments into an in-memory Okapi BM25 index (no external embedding model or extra database tables needed). A match shows the field, then every column a query can select, the filter and the sort orders, up to `mcp.max_sdl_chars` (4500). Edges, aggregates and the simpler `condition` input are named only; a search that names them (`visits aggregates`) shows them.
- **Validated GraphQL execution (`execute_query`):** runs queries through the exact same OAuth 2.0 JWT, PostgreSQL Row-Level Security (`SET LOCAL ROLE` + `request.jwt.claims`), `database.pre_request` hook, and `limits.depth` / `limits.cost` / `limits.max_page_size` pipeline as `/graphql`. Read-only by default (`mcp.mutations: false` rejects mutations and subscriptions).
- **Auto-discovered `@mcp` SQL function tools:** add `@mcp` (or `@mcp <description>`) to any `COMMENT ON FUNCTION ...` in SQL migrations to expose that PostgreSQL function directly as a typed 1-hop MCP tool with JSON Schema inputs (`@notNull`, enums, composite inputs) — `STABLE` functions are read-only, while `VOLATILE` functions require `mcp.mutations: true`.
- **Built-in GraphPG dialect instructions & prompt:** `initialize` returns a concise `instructions` string (also available via `prompts/list` / `prompts/get` as `graphpg_usage`) teaching any MCP client `search_schema` -> `execute_query`, `nodes`/`filter` (`equalTo`, `ilike`, ...)/`orderBy` conventions, and OAuth/RLS semantics automatically — with optional `mcp.instructions` in `graphpg.yaml` to append domain-specific notes.
- **RBAC + RLS aligned:** `/mcp` indexes and serves only what the configured role may access, enforces per-user RLS on every tool call, and supports `DELETE /mcp` session teardown (`204`).

**1. Enable `/mcp` in `graphpg.yaml`:**

```yaml
mcp:
  enabled: true
  path: /mcp
  server_name: blog-api
  mutations: false          # keep read-only for assistant sessions
  # instructions: "Prefer postsFuzzySearch for title lookups."
```

**2. Optionally annotate high-value SQL functions for 1-hop tools:**

```sql
CREATE FUNCTION app_public.greet_member(member_id uuid)
RETURNS text LANGUAGE sql STABLE AS $$ ... $$;

COMMENT ON FUNCTION app_public.greet_member(uuid)
IS '@mcp Look up a personalized greeting for a member';
```

**3. Connect any Streamable HTTP MCP client** (Vercel AI SDK, Claude Desktop via remote HTTP connector, Cursor, or internal agent services) directly to `http://localhost:4000/mcp` with `Authorization: Bearer <token>`.

### MCP tools through Apollo MCP Server (federated gateways)

If you sit an **Apollo Router** or federated multi-subgraph gateway in front of graphpg, [Apollo MCP Server](https://www.apollographql.com/docs/apollo-mcp-server) (MIT) turns GraphQL operations against any endpoint into MCP tools: point it at graphpg's `/graphql`, give it the operations the agent may run, and each one becomes a typed tool, its inputs taken from the operation's variables.

**1. The operations.** One file per tool. The operation name is the tool's name; its variables are the tool's inputs. With the [blog example](https://github.com/mihailtd/graphpg/tree/main/examples/blog):

```graphql
# operations/SearchPosts.graphql
query SearchPosts($query: String!) {
  postsFuzzySearch(query: $query, first: 5) {
    hits { score node { id title excerpt(length: 200) } }
  }
}
```

```graphql
# operations/AddComment.graphql
mutation AddComment($postId: UUID!, $authorId: UUID!, $body: String!) {
  createComment(input: { postId: $postId, authorId: $authorId, body: $body }) {
    comment { id }
  }
}
```

**2. The schema.** The MCP server reads it from a file to type the tools. Export it from graphpg:

```bash
graphpg export-graphql --out schema.graphql
```

**3. The MCP server's configuration**, here for a local client (Claude Desktop, an IDE) over `stdio`:

```yaml
# mcp.yaml
endpoint: http://localhost:4000/graphql
transport:
  type: stdio
headers:
  Authorization: "Bearer ${env.GRAPHPG_AGENT_TOKEN}"   # the agent's own token: its role, its rows
schema:
  source: local
  path: ./schema.graphql
operations:
  source: local
  paths:
    - ./operations/SearchPosts.graphql
    - ./operations/AddComment.graphql
overrides:
  mutation_mode: explicit   # the mutations listed above, and no others
```

```json
{
  "mcpServers": {
    "graphpg": { "command": "apollo-mcp-server", "args": ["/path/to/mcp.yaml"],
                 "env": { "GRAPHPG_AGENT_TOKEN": "..." } }
  }
}
```

For a shared server, use `transport.type: streamable_http` with `transport.auth` (an OAuth resource server), and forward each user's token with `forward_headers: [authorization]`, so every call runs as the person the agent acts for. Keep `introspection.execute` off unless the agent may write its own operations; `mutation_mode` decides whether those may write. Option names follow Apollo MCP Server 2.0; see its [configuration reference](https://www.apollographql.com/docs/apollo-mcp-server/config-file).

### Worked example: an assistant inside an application

[Innovi Care](https://innovi.care), a clinical application on graphpg, has one assistant for its doctors and its patients. It searches the schema and runs read-only GraphQL queries with the signed-in person's token, and it fills in the page the person is looking at through WebMCP. Three articles describe it:

- [How to build a text-to-GraphQL agent with schema search](https://mihai.ltd/blog/text-to-graphql-schema-search-rag): finding the right fields in a schema that is too large for a prompt
- [One AI assistant for two portals with permissions in the database](https://innovi.pro/blog/one-ai-assistant-two-portals-database-permissions): the architecture, and what row-level security does and does not cover
- [How to build generic WebMCP page tools for AI agents in React](https://mihai.ltd/blog/webmcp-generic-page-tools-react-agent): the browser side, with confirmations the model cannot fake

### Guardrails

An agent is a client you trust less than your own code. What graphpg already does for any client is what bounds it:

- **Its own role and its own rows.** Give the agent a token whose role holds only the grants it needs ([authentication](authentication.md)). Row-Level Security policies decide which rows it sees and writes, per request, in the database. With `rbac.enabled`, an instance connecting as that role [serves only what it may do](federation-and-rbac.md): tools for anything else cannot even be written against its schema.
- **Bounded requests.** [Safety limits](configuration.md#safety-limits) (page size, depth, cost, `statement_timeout`) are checked on the plan before any SQL runs, so an agent cannot ask for the whole database. [Rate limits](configuration.md#rate-limits) count per token (`sub`).
- **Only listed operations.** With [persisted queries](graphql-api.md#persisted-queries) and `allow_list: true`, graphpg refuses any operation that is not in its manifest (`OPERATION_NOT_ALLOWED`), whatever the client sends, operations sent as text included when their SHA-256 is listed. Build the manifest from the same operation files the MCP server reads. This depends on the MCP server sending each operation's text unchanged; check it against your version before relying on it. graphpg's own `/mcp` follows the allow-list too: `execute_query` then runs only listed operations, while tools made of `@mcp` functions keep working. To let agents write their own queries while your apps are held to the list, set `mcp.any_query: true`. Row-Level Security and the limits apply either way.
- **Errors without internals.** In production, database errors are masked (`errors.detail: masked`); typed codes (`EMAIL_TAKEN`, `PERMISSION_DENIED`, `PAGE_SIZE_EXCEEDED`) still reach the agent, which can act on them.
- **Reads off the primary.** Point an agent's instance at [read replicas](performance.md) when it only reads.

### Over REST and OpenAPI

Frameworks that build tools from an OpenAPI document can use `/openapi.json` directly: every operation has typed parameters and bodies, `CHECK` constraints appear as JSON Schema keywords, and errors are RFC 9457 problem documents with the same typed codes. Pin the document (`graphpg schema export`) so the tools change only when you deploy a change. `GET /rest/search?query=…` searches every searchable table at once. See the [REST API](rest-api.md).

### Reacting to changes

[Event triggers](events.md) post a signed webhook when rows change or on a schedule, captured in the change's own transaction: a new support ticket can start an agent run without polling. [Subscriptions](subscriptions.md) push a query's new result to a client when it changes.

## Agents that build applications

An agent writing an application needs to know what the API accepts and returns, and to find out quickly when it got something wrong. graphpg generates both from the database:

- **One contract, in files.** `graphpg schema export` writes the GraphQL SDL and the OpenAPI document; commit them. An agent reads the real types, nullability, enums, inputs and error codes instead of guessing, and code generators (GraphQL Code Generator, OpenAPI generators) turn them into typed clients.
- **Drift fails fast.** When the agent writes a migration, dev mode reloads the API and rewrites those files (`watch.export`); the typed client then fails to compile where the change broke it. In CI, `graphpg schema export --check` fails when the committed files are out of date, and production refuses to start on drift ([pinned schemas](configuration.md#pinned-schemas)).
- **Typed errors.** Constraint violations come back as codes derived from the constraint (`EMAIL_TAKEN`, `AUTHOR_NOT_FOUND`), listed per type in the schema, so generated code can handle each one. `@constraint` and the OpenAPI document state the checks a value must pass before it is sent.
- **Authorization enforced at the data layer.** When agents write application code, they routinely omit tenant filters or scoping parameters in newly created queries. PostgreSQL Row-Level Security enforces authorization directly in the database engine, ensuring that no unfiltered query generated by an AI agent can leak records across tenants or users. Auditing takes place on declarative SQL policies rather than scattered controllers. See [Why Row-Level Security Is the Only Reliable Auth for AI-Built Apps](https://mihai.ltd/blog/row-level-security-ai-coding-agents).
- **Less code to write.** There are no resolvers: the agent's work is SQL (tables, constraints, policies, functions) and client code, both of which it can test. Behaviour goes in the database, where every API sees it ([extending graphpg](extending.md)).
- **Feedback while it works.** In dev mode, `debug.sql` and `debug.explain` return the SQL a request ran and its plan; `/debug/statements` and `graphpg advise --statements` name the indexes the slowest operations lack ([performance](performance.md)). `graphpg export-config-schema` gives `graphpg.yaml` a JSON Schema of your real tables and columns, so a configuration mistake is caught by the editor.

## Frequently asked questions

### Can AI agents run arbitrary SQL or access unauthorized tables through `/mcp`?
No. `/mcp` never accepts raw SQL — `execute_query` validates GraphQL queries against the RBAC-pruned schema, enforces `limits.depth`, `limits.cost`, `limits.max_page_size`, and `statement_timeout`, and runs inside PostgreSQL transactions under the caller's OAuth 2.0 role and Row-Level Security policies.

### How does `/mcp` stay up to date when the database schema changes?
`search_schema` uses an in-memory BM25 index over the live GraphQL schema, and PostgreSQL functions annotated with `COMMENT ON FUNCTION ... IS '@mcp ...'` become typed MCP tools automatically. Both rebuild whenever `graphpg` restarts or reloads on DDL changes — no manifest file or external embedding pipeline required.

### Why use Row-Level Security instead of passing user IDs from the LLM?
An LLM or prompt-injected tool call can pass any argument value. With OAuth 2.0 Bearer tokens + PostgreSQL RLS (and `database.pre_request`), tenant and user identity comes from the verified cryptographic token and PostgreSQL session settings — never from tool parameters.
