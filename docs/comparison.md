# Comparison: graphpg, PostGraphile, Hasura and PostgREST

graphpg serves a **GraphQL** API and a **REST** API (with an OpenAPI 3.1 description) from the same PostgreSQL schema. This page compares each side with the tools you would otherwise choose: [PostGraphile](#compared-with-other-graphql-tools) and Hasura for GraphQL, [PostgREST](#compared-with-postgrest) for REST. It lists what each one does so you can choose; it is not a ranking. The other tools are mature and, in several areas, broader than graphpg.

> The columns for other tools reflect their documented behaviour at the time of writing (December 2026; PostGraphile v5 / Grafast v1.2, Hasura v2.51 / v3 DDN + PromptQL, PostgREST from [docs.postgrest.org](https://docs.postgrest.org/en/stable/), see [sources](#sources)) and may be out of date. Check their documentation for the version you would use. Where graphpg has no equivalent, the table says so.

## Quick decision matrix: GraphQL, REST, Background Jobs & MCP on PostgreSQL

| If your primary need is… | Choose | Why |
| :--- | :--- | :--- |
| **Both GraphQL and typed OpenAPI 3.1 REST from PostgreSQL** | **`graphpg`** | One single-statement Rust binary serves GraphQL, `/rest`, and pinned TypeScript contracts from SQL migrations. |
| **Zero-sidecar auto-discoverable MCP server** | **`graphpg`** (`mcp.enabled: true`) | Exposes built-in BM25 `search_schema`, read-only `execute_query`, and `@mcp` SQL function tools at `/mcp` under PostgreSQL Row-Level Security. |
| **In-process JavaScript/TypeScript GraphQL plugins or custom step plans** | **PostGraphile v5 (Grafast v1.2)** | Extensible Node.js/TypeScript plugin and plan ecosystem, plus in-process `graphile-worker` JS tasks. |
| **Multi-database data federation + web admin Console / natural-language PromptQL** | **Hasura (v2 / v3 DDN)** | Mature web Console, non-PostgreSQL data connectors, and PromptQL agent platform. |
| **The broadest HTTP-only REST surface over PostgreSQL** | **PostgREST** | Battle-tested REST proxy since 2014 with custom media-type handlers and per-request role switching. |
| **PostgreSQL-backed background jobs without Redis** | **`graphpg-worker`** (or `graphile-worker` in Node.js) | Single static Rust binary on `apalis-postgres` with HTTP + SQL targets, debouncing keys, dynamic pause, and `apalis-board` SSO. |

## GraphQL vs PostgreSQL

GraphQL and PostgreSQL are not alternatives: they sit at different layers, and are often used together. **PostgreSQL** is a relational database. It stores the data and enforces keys, constraints and Row-Level Security, and you query it in SQL. **GraphQL** is a query language for APIs. Clients ask a server for exactly the fields they need over HTTP, and the server decides where the data comes from. REST and gRPC are other ways to build that API layer.

| | PostgreSQL | GraphQL | REST (OpenAPI) |
| :--- | :--- | :--- | :--- |
| What it is | A relational database | A query language and runtime for APIs | An API style over HTTP resources |
| Who talks to it | Servers, over the PostgreSQL protocol | Browsers, apps and agents, over HTTP | Browsers, apps and agents, over HTTP |
| Language | SQL | GraphQL operations, typed by an SDL schema | HTTP methods and URLs, typed by an OpenAPI document |
| Stores data | Yes | No: resolves fields from a source | No |

A GraphQL server in front of PostgreSQL needs a schema and resolvers that translate each request into SQL. Tools like graphpg, PostGraphile and Hasura generate both from the database, so tables, keys and functions become GraphQL types and fields without hand-written resolvers. graphpg also serves a REST API from the same schema. The rest of this page compares those tools.

## Compared with other GraphQL tools

### At a glance

| | graphpg | PostGraphile v5 (Grafast v1.2) | Hasura (v2.51 / v3 DDN) |
| :--- | :--- | :--- | :--- |
| Runtime | Rust, single binary | Node.js library and CLI | Haskell (v2); Rust (v3) |
| Data sources | One PostgreSQL database, and what it reaches through foreign data wrappers (other databases, files) | PostgreSQL, plus other sources through plugins | Many databases and remote schemas |
| Schema comes from | Database catalogs; optional YAML for API-level changes | Database catalogs; smart comments and plugins | Tracked tables and relationships in metadata |
| Extension model | Configuration only; behavior in SQL, event triggers and federation ([why](extending.md)) | Plugin and inflection system | Metadata, actions, remote schemas |

### Features

| Feature | graphpg | PostGraphile v5 (Grafast v1.2) | Hasura (v2.51 / v3 DDN) |
| :--- | :--- | :--- | :--- |
| Queries compile to one SQL statement | Yes (lateral joins, JSON aggregation) | Plan-based; batches steps | Yes |
| Relay connections, keyset pagination, `node(id:)` | Yes | Yes | Relay support varies by version |
| Filtering, ordering, aggregates | Built in, including relation filters (`some` / `every` / `none`) | Built in or through plugins | Built in |
| Mutations: CRUD, upsert | Yes | Yes | Yes |
| Nested writes (create / connect / update / sync) | Yes | Plugin | Yes (nested inserts) |
| Functions as fields (queries and mutations) | Yes, by volatility | Yes | Yes |
| Views, materialized views, declared keys | Yes (keys detected, or declared in a comment or YAML; relations in YAML) | Yes (smart comments) | Yes |
| Composite types, enums, ranges, domains | Yes | Mostly | Partial |
| Non-null declared where PostgreSQL cannot (composite attributes, view columns, function results) | Yes (`@notNull` comment hint) | Yes (`@notNull` smart tag) | v3 DDN: field types declared in metadata |
| Row-Level Security | JWT claims set as session settings; policies in PostgreSQL | Through `pgSettings`; policies in PostgreSQL | Role permissions in metadata |
| Schema pruned by database privileges | Yes (`GRANT`s) | Yes | Per role from metadata |
| Authentication | OAuth 2.0 resource server (JWKS, discovery) | Bring your own (middleware) | JWT or webhook |
| Apollo Federation subgraph | Yes (v2) | Plugin | Yes (v3) |
| `@defer` / `@stream` | Yes | Yes | No |
| Subscriptions | Live queries, opt-in: any query field, re-run every interval and sent when it changes, under RLS; WebSocket, SSE, multipart ([guide](subscriptions.md)) | Live queries and subscriptions through plugins | Yes (live queries and streaming) |
| PostgreSQL 17 / 18 / 19 features (`ON CONFLICT DO SELECT`, `WAIT FOR LSN`, `COPY FORMAT json`, `IGNORE NULLS` windows, `EXPLAIN IO`, temporal keys, `RETURNING OLD`, `JSON_TABLE`, `MERGE`) | Yes ([guide](postgresql-19.md), auto-adapts via `server_version_num`) | Manual (custom SQL) | Manual |
| Hierarchies (recursive, `ltree`) | Yes | Custom SQL or plugin | Custom SQL |
| Search (trigram, pgvector, full-text, PostGIS, BM25) | Root fields from the indexes present | Plugins | Partial |
| Bulk export (NDJSON / CSV) and `COPY` import | Yes | No | No |
| Read replicas | Yes (WAL-position aware) | Configure sources | Yes |
| Depth, cost and page-size limits | Yes (`limits:`, enforced on the plan) | Plugins / custom | Yes (depth, node limit) |
| Rate limits | Yes (per token subject or IP, `RateLimit-*` headers; per instance) | No (use a gateway) | Yes (Cloud / Enterprise) |
| Partial results (one root field failing alone) | Yes (root fields run apart only after a failure; `onError`) | Yes (per field) | No (one statement fails the request) |
| Persisted queries and allow-lists | Yes (APQ, Apollo and Code Generator manifests, allow-list) | Yes (`@grafserv/persisted`) | Yes (allow-lists) |
| Multi-database joins | Through PostgreSQL foreign data wrappers, in one statement ([guide](foreign-data.md)) | Yes, across sources | Yes |
| Event triggers / webhooks | Yes: captured in the change's transaction, Standard Webhooks signatures, retries and dead letter, cron schedules ([events](events.md)) | No (use a job queue) | Yes |
| Background job worker | Companion binary `graphpg-worker` (`apalis-postgres`), SQL `enqueue` / `enqueue_many`, HTTP & SQL targets, web UI with SSO ([worker](worker.md), [compared below](#background-workers-graphpg-worker-graphile-worker-and-hasura)) | Companion `graphile-worker` (in-process JS/TS handlers; [compared below](#background-workers-graphpg-worker-graphile-worker-and-hasura)) | Scheduled & one-off HTTP events (`v2` Console; remote actions in `v3` DDN) |
| REST endpoints | Yes ([see below](#compared-with-postgrest)) | No | Yes (REST endpoints from saved queries) |
| Admin console / schema editor | GraphiQL and Scalar only | Ruru IDE | Full web console |
| Live schema reload on DDL changes | Yes (`--mode dev`) | Watch mode | Console and metadata API |
| Telemetry | OTel spans over OTLP (`db.system.name`, `db.operation.name`, optional `db.query.text`), sqlcommenter ([observability](observability.md)) | Plugins | Built in (`db.query.text` in v3) |
| Built-in MCP server for AI agents | Yes: native Streamable HTTP `/mcp` with in-memory BM25 `search_schema`, `execute_query`, `@mcp` SQL functions, OAuth + RLS ([AI agents](ai-agents.md#built-in-mcp-server-mcp)) | Community / custom wrapper | PromptQL MCP server (`promptql-mcp`) |
| Startup plan pre-warming | Yes: validates, limits-checks, and pre-warms `RequestCache` from persisted manifest at startup & reload | `prepare()` API (Grafast v1.2) | Metadata compiled at build time (`v3`) |
| Transactional per-request SQL hook | `database.pre_request` (runs inside request tx after `SET LOCAL ROLE` & JWT claims; [config](configuration.md#database-level-pre_request-hook)) | Experimental `wrap` on CRUD steps (`@dataplan/pg` 1.2) / `pgSettings` | Session webhook (`v2` / `v3`) |
| Join-collapse protection | Caps `LEFT JOIN` + `LATERAL` at `MAX_SCOPE_JOINS = 7`, spilling extra relations to scalar subqueries ([performance](performance.md)) | Caps auto `LEFT JOIN`s at 7 (Grafast v1.2) | Relies on PostgreSQL join tree |

### When something else fits better

- You need a **graphical point-and-click admin console** to modify schemas or click-to-track relationships: Hasura Console or Supabase Studio. graphpg is strictly code-first and declarative: schema evolution happens via database migrations, and behavior is configured in version-controlled `graphpg.yaml` (with embedded GraphiQL and Scalar reference UIs for interactive exploration).
- You want to **rewrite schema generation using in-process custom plugins** (running arbitrary JavaScript or Python inside the engine's query resolver pipeline): PostGraphile. graphpg purposefully enforces strict single-statement safety and transaction boundaries by keeping logic in PostgreSQL functions, constraints, RLS policies, or composing at the gateway with Apollo Federation.
- You need **cursor-based streaming subscriptions** for firehose event logs rather than live queries: Hasura streaming. graphpg focuses on live query subscriptions (debounced re-evaluation delivering the latest result over WebSocket, SSE, or multipart) and transaction outbox event triggers (guaranteed delivery of row-change webhooks).

## Compared with PostgREST

[PostgREST](https://postgrest.org) is the established way to serve a PostgreSQL schema as a REST API: a single Haskell binary, in production since 2014, whose design principle is that "the structural constraints and permissions in the database determine the API endpoints and operations". graphpg shares that principle and the same architecture (one statement and one transaction per request, authorization in PostgreSQL), but it is a **GraphQL server first** whose REST API is planned onto the same engine, so the two APIs share filters, pagination, nested writes, limits and error codes. PostgREST has no GraphQL API (the separate `pg_graphql` extension is another project), and it has had a decade to grow the HTTP surface graphpg's REST API does not yet have.

### At a glance

| | graphpg REST | PostgREST |
| :--- | :--- | :--- |
| Runtime | Rust, single binary (and a GraphQL API on the same engine) | Haskell, single binary; REST only |
| Maturity | 1.0, young; behaviour covered by an integration suite against PostgreSQL 18 | Mature, widely deployed, large ecosystem and client libraries |
| API shape | Resources `/rest/<table>`, `/rest/rpc/<function>`; typed query parameters | Resources `/<table>`, `/rpc/<function>`; operator grammar in the values (`?age=gt.18`) |
| Description | OpenAPI **3.1**, typed parameters and nested-write bodies, one per container, pinnable | OpenAPI 2.0 (Swagger), depends on the requesting role; 3.x rewrite not shipped at the time of writing |
| Authorization | OAuth 2.0 resource server; claims reach RLS policies; the role a request runs as is fixed by configuration | JWT; the `role` claim selects the PostgreSQL role (`SET ROLE`); claims reach policies; pre-request function |
| Pagination | Keyset cursors (`first` / `after`), offset, `Link` headers | `limit` / `offset`, `Range` headers, `Content-Range`; no keyset |
| Configuration | `graphpg.yaml` with `dev:` / `prod:` blocks; secrets in the environment | File, environment (`PGRST_*`) or in-database settings |
| Typical fit | You want GraphQL and REST from one service, nested writes, typed limits and a typed spec | You want the most complete, battle-tested REST surface and its HTTP features |

### Reading

| Feature | graphpg REST | PostgREST |
| :--- | :--- | :--- |
| Filter operators | `eq`, `neq`, `gt`, `gte`, `lt`, `lte`, `in`, `nin`, `like`, `ilike`, `startsWith`, `endsWith`, `regex`, `iregex`, `isNull`, `isDistinctFrom`, `…Any` / `…All` of a list, array (`contains`, `containedBy`, `overlaps`), range (`contains`, `strictlyLeftOf`, `strictlyRightOf`, `adjacentTo`, `overlaps`, `containedBy`), JSON key and path operators, and the rest of the GraphQL filter inputs (`ltree`, PostGIS) through a JSON filter | `eq`, `gt`, `gte`, `lt`, `lte`, `neq`, `like`, `ilike`, `match`, `imatch`, `in`, `is`, `isdistinct`, `cs`, `cd`, `ov`, `sl`, `sr`, `nxr`, `nxl`, `adj`, `fts`, `plfts`, `phfts`, `wfts`; `any` / `all` modifiers |
| POSIX regular expressions | Yes (`regex`, `iregex`; `match` and `imatch` too) | Yes (`match`, `imatch`) |
| `and` / `or` / `not` | In the query string (`filter[or][0][a][eq]=1&filter[or][1][b][gt]=2`, `filter[not]…`, nested), and in the JSON filter (`?filter={…}`, `POST …/search`) | In the query string (`or=(a.eq.1,b.gt.2)`, `not.`) |
| Filtering through relations | `filter[author][name][eq]=…`, `some` / `every` / `none` / `count` on to-many | Embedded filters with `!inner`; `is.null` anti-joins |
| Complex filters in a body | `POST /rest/<table>/search` with the same JSON filter GraphQL takes | No (the query string only; or an RPC function) |
| Ordering | `order=name,-created_at`; also by related columns | `order=name.desc.nullslast`; also by embedded to-one columns |
| `NULLS FIRST` / `LAST` | Yes: `order=-rank:nullslast` (GraphQL `RANK_DESC_NULLS_LAST`), keyset pagination included | Yes |
| Column selection | `fields=a,b` | `select=a,b`, with renaming and casts (`total:amount::text`) |
| Embedding relations | `include=posts,posts.author` (to-one, to-many, many-to-many); all columns of the embedded rows | `select=*,posts(*)`, nested, with column lists, hints (`!fk`), `!inner` joins |
| Filter, order and limit *inside* an embedding | Yes, to-many relations (`filter[posts][status][eq]=x`, `order[posts]=-createdAt`, `first[posts]=5`, `offset[posts]=10`); sparse fieldsets per relation (`fields[posts]=id,title`); `inner=posts` / `anti=posts` for inner joins and anti-joins | Yes (`posts.order=…`, `posts.limit=…`, `posts.status=eq.x`, `!inner`) |
| Spread (`...author(name)`) | No | Yes |
| Computed relationships | Functions mounted on tables that need no argument: rows through `include`, values through `fields`; with the embedding controls | Yes (set-returning functions) |
| Pagination | `first` / `after` / `last` / `before` (keyset, stable under writes), `offset`, `Range: items=A-B` (`206`, `Content-Range`, `416`); `Link` headers | `limit` / `offset`, `Range` header; keyset not supported |
| Total count | `Prefer: count=exact`, `planned`, `estimated` (`X-Total-Count`, `X-Total-Count-Estimate`, and total in `Content-Range`) | `Prefer: count=exact`, `planned`, `estimated` (`Content-Range`) |
| Server-side maximum | `limits.page_size.max` (rejects), default page size | `db-max-rows` (silently truncates) |
| Aggregates | `min`, `max`, `sum`, `avg`, `distinctCount`, `stddev*`, `variance*`, `median`, `percentile`; `group` by columns, truncated dates and bins; `having`; time zones; gap filling | `avg`, `count`, `max`, `min`, `sum`; grouping by the other selected columns; **disabled by default**; no `HAVING`; no ordering by an aggregate |
| JSON column access | The whole value; JSON-key filters; a `path` argument in GraphQL | `->` / `->>` in `select`, filters and `order` |
| Full-text search | `POST …/search/full-text` (ranked, `tsvector`) and the filter inputs | `fts` / `plfts` / `phfts` / `wfts` operators |
| Other search | Fuzzy (`pg_trgm`), semantic (`pgvector`), BM25, hybrid, nearest (PostGIS), and `GET /rest/search` across tables; scored, best first | No (build with functions) |
| Views and materialized views | Yes (writable where PostgreSQL can update them; keys detected or declared) | Yes |
| Spatial data | `GeoJSON` values, filters, nearest search | Through PostGIS and GeoJSON media-type handlers |

### Writing

| Feature | graphpg REST | PostgREST |
| :--- | :--- | :--- |
| Create one row | `POST` JSON | `POST` JSON |
| Bulk create | `POST` JSON array or **CSV**, one statement, bounded by `limits.bulk_rows`; `missing=default\|null` | `POST` JSON array or **CSV**; `?columns=` to pick keys; form-encoded bodies |
| **Nested writes** (create / connect / update / sync children in one request) | **Yes**: the GraphQL input shape, validated to any depth, atomic | **No** (multi-table writes need an RPC function) |
| Update | `PATCH /rest/<table>/<key>`, or `PATCH /rest/<table>?<filters>` (many rows); JSON, `merge-patch+json` or, for a row, `json-patch+json` | `PATCH /<table>?<filters>` (any filter; many rows) |
| Delete | `DELETE /rest/<table>/<key>` or `DELETE /rest/<table>?<filters>` | `DELETE /<table>?<filters>` (any filter; many rows) |
| Update or delete many rows by filter | Yes, with the list's `filter`; refused without one (`unfiltered=true` to mean it); at most `limits.bulk_rows` rows, else rolled back (`413`); `X-Affected-Count` | Yes; `Prefer: max-affected=N` guards the count |
| Upsert | `PUT /rest/<table>/<key>` (primary key); `PUT /rest/<table>` with an array, `conflict=<unique columns>`, `resolution=merge\|ignore`, `update=<columns>` (query parameters, no vendor header) | `POST` with `resolution=merge-duplicates` / `ignore-duplicates` and `on_conflict=<unique columns>`; `PUT` by primary key |
| Missing columns | `missing=default\|null` (query parameter, bulk writes) | `Prefer: missing=default` chooses the default over null |
| Response shape | `Prefer: return=minimal` (204) or the row (default); `Location` and `ETag` | `return=minimal` (default), `headers-only`, `representation`; `Preference-Applied` |
| Row as it was before the write | `Prefer: previous` (`RETURNING OLD`, PostgreSQL 18) | No |
| Optimistic concurrency | Row version as `ETag` / `If-Match` (412 `STALE_VERSION`); conditional `GET` / `HEAD` with `If-None-Match` (304 `Not Modified`) | No row versions |
| Transactions | One per request; automatic retry on serialization failures and deadlocks | One per request; `Prefer: tx=rollback` (with `db-tx-end`) for dry runs |
| Unknown input members | **400**: validated against the GraphQL input types, at any depth | Unknown columns are an error from PostgreSQL |

### Throughput against PostgREST

[`benchmarks/rest`](../benchmarks/rest) runs the same requests against both on one PostgreSQL (18.6), with the same schema, data (100 000 posts, 300 000 comments) and a pool of 10 connections each: graphpg 1.0.1 and PostgREST 16.4, 20 virtual users, 10 s per scenario, one run on one machine (AMD Ryzen 9 9900X) that also runs the databases and the load generator.

| Scenario | graphpg req/s | PostgREST req/s | graphpg p50 / p95 ms | PostgREST p50 / p95 ms |
| :--- | ---: | ---: | ---: | ---: |
| List of 20 rows, 3 columns, ordered by key | 33426 | 21282 | 0.49 / 0.80 | 0.71 / 1.86 |
| List filtered on an enum, newest first (indexed) | 32501 | 19894 | 0.52 / 0.80 | 0.74 / 2.21 |
| One row by primary key | 74031 | 24606 | 0.22 / 0.35 | 0.60 / 2.05 |
| 20 posts with author and comments embedded | 17227 | 11995 | 0.97 / 1.67 | 1.22 / 3.51 |
| Pagination: `offset` deep into 100 000 rows | 3100 | 2884 | 6.34 / 9.09 | 6.36 / 12.65 |
| Pagination: rows after a key, deep into 100 000 rows | 35040 | 22077 | 0.48 / 0.74 | 0.70 / 1.82 |
| Insert one row | 5328 | 4948 | 3.49 / 4.30 | 3.70 / 5.85 |
| Update one row by key | 5400 | 3970 | 3.49 / 4.25 | 3.93 / 11.14 |
| Update 10 rows by filter | 4191 | 4292 | 4.11 / 7.59 | 4.10 / 7.80 |

What it shows: both are limited by PostgreSQL where a query is expensive (`offset` deep into a table takes about 6 ms in both, and is the slowest read: keyset pagination is what makes it fast in both), and the difference is in the cost around the query, where graphpg's lower latency and higher throughput on reads come from. What it does not: it is a small indexed schema on loopback, with the load generator on the same machine, and the two connect as the same database user (PostgREST then switches role per request, which is how it enforces roles). Treat the ratios as indicative, rerun it on your hardware and on your own queries ([how](../benchmarks/rest/README.md)), and read the [feature comparison](#compared-with-postgrest) as the more important part of the choice.

### Functions

| Feature | graphpg REST | PostgREST |
| :--- | :--- | :--- |
| Endpoint | `/rest/rpc/<function>` | `/rpc/<function>` |
| `GET` vs `POST` | `GET` and `POST` for `STABLE` / `IMMUTABLE`; `POST` only for `VOLATILE` (405 otherwise) | Same rule |
| Arguments | Query parameters (`GET`) or `{"args": {…}}` (`POST`), camelCase names, typed and validated | Query parameters or a JSON object; PostgreSQL parameter names |
| Set-returning functions | A list with the table's own filters, ordering, pagination and embedding | The same |
| Single JSON body parameter (`json` / `jsonb`) | Yes (raw JSON body or `{"args": {…}}`) | Yes |
| Variadic functions | Not exposed | Yes |
| Overloads | The first one created is exposed | By argument names |
| Procedures | Not exposed | Not supported |
| Functions of a row (computed columns) | GraphQL fields only | Selectable like columns |

### Content, HTTP and routing

| Feature | graphpg REST | PostgREST |
| :--- | :--- | :--- |
| Media types | JSON (and `application/problem+json` errors); CSV lists and CSV bulk creates; `multipart/form-data` writes; the bytes of a `bytea` column as their own media type; CSV and NDJSON streaming through the GraphQL `/export` endpoint | JSON, CSV, GeoJSON, plain text, XML, binary; custom handlers (domains, aggregates); `application/vnd.pgrst.object` for one row |
| `HEAD` and `OPTIONS` | `HEAD` answers like `GET` without a body; `OPTIONS` lists the methods (`Allow`, `Accept-Post`, `Accept-Patch`) and CORS preflights are answered by the CORS layer; both are in the OpenAPI document | Yes |
| Several schemas in one deployment | All `database.schemas` merged into one API; REST adds a path per schema (`/rest/{schema}/{resource}`, `/rest/{schema}/rpc/{function}`) next to the default schema's shortcut, with no headers | One schema per request, chosen by `Accept-Profile` / `Content-Profile` |
| CORS | Configurable (`server.cors`): any origin in dev, none in prod unless listed | Configurable allowed origins |
| Request ID / `Server-Timing` / `EXPLAIN` by header | `X-Request-Id` echo/generation, dev `Server-Timing`, tracing spans, GraphQL `debug.explain` in dev | `X-Request-Id` echo, `Server-Timing`, `Accept: application/vnd.pgrst.plan` |

### Authentication and authorization

| Feature | graphpg | PostgREST |
| :--- | :--- | :--- |
| Token | OAuth 2.0 access token (RFC 9068), `Authorization: Bearer` | JWT, `Authorization: Bearer` |
| Key material | Issuer's JWKS found by OpenID Connect discovery or RFC 8414, cached and refreshed on key rotation | A static secret or a literal JWK / JWKS in the configuration |
| Algorithms | RS\*, PS\*, ES256/384, EdDSA (configurable) | HS256 and RSA family |
| Which PostgreSQL role a request runs as | Fixed by configuration (`authenticated` / `anonymous`); **tokens never choose it** | The token's `role` claim (`SET ROLE`); anonymous role without a token |
| Claims in policies | Mapped to session settings you name | `request.jwt.claims` (and headers, cookies) settings |
| Custom per-request check | Row-Level Security policies | `db-pre-request` function, and policies |
| Token validation cache | Verified keys cached | Validation results cached (SIEVE) |
| Row-Level Security | Yes | Yes |
| Schema / spec pruned by privileges | Yes, with `rbac.enabled` (the connecting role's `GRANT`s; one per container) | Yes (per request role) |

### API description

| Feature | graphpg | PostgREST |
| :--- | :--- | :--- |
| Format | OpenAPI **3.1** with JSON Schema 2020-12, JSON or YAML | OpenAPI 2.0 (Swagger) |
| Typed query parameters | Yes: `filter` (`deepObject`), `order`, `fields`, `include` and `group` are enumerated from the schema | Operators are part of the value, so the grammar is not described as typed parameters |
| Write bodies, nested writes | Described from the GraphQL input types (`Input.<Type>`) | Row schemas only |
| Role-specific | One document per container (run another container for another role) | One per request role (`openapi-mode`) |
| Pinning and CI | `graphpg schema export --check`; startup refuses drift in prod; snapshot-tested | No |
| Interactive reference | Scalar, bundled in the binary (offline) | Bring your own (Swagger UI) |
| Customization | SQL comments and `graphpg.yaml` descriptions | SQL comments; a function can replace the whole document (`db-root-spec`) |

### Errors and limits

| Feature | graphpg | PostgREST |
| :--- | :--- | :--- |
| Error format | RFC 9457 `application/problem+json` with a stable `code` | JSON `code`, `message`, `details`, `hint` |
| PostgreSQL's own messages | Masked in prod behind a request ID that is logged; typed constraint codes (`EMAIL_TAKEN`, `AUTHOR_NOT_FOUND`) instead | Forwarded as they are |
| Custom HTTP status from SQL | `RAISE … SQLSTATE 'PT402'` (the same convention), and `errors.map` from SQLSTATEs or constraint names | `RAISE … SQLSTATE 'PT402'` |
| Page size | Default and maximum (`limits.page_size`) | `db-max-rows` |
| Depth and cost | `limits.depth`, `limits.cost`, enforced on the plan before SQL is compiled | Not built in (the docs suggest `pg_plan_filter`) |
| Bulk, body size, groups | `limits.bulk_rows`, `limits.request_body_bytes`, `limits.groups` | Not built in |
| `statement_timeout` | `limits.statement_timeout` (default 30s) on every connection | Set it on the role or database |
| Aggregates | On, bounded by the limits above | Off unless `db-aggregates-enabled` |

### Operations

| Feature | graphpg | PostgREST |
| :--- | :--- | :--- |
| Schema reload | `NOTIFY graphpg_reload` or `SIGHUP`, no restart, refused when it breaks pinned schemas; dev also reloads on DDL (event trigger) | `NOTIFY pgrst, 'reload schema'` or a signal, no restart |
| Configuration reload | Restart | `NOTIFY pgrst, 'reload config'`, in-database settings, per-role settings |
| Health and metrics | `/health`, `/live`, `/ready`, Prometheus `/metrics` (optionally on a port of its own) and OTLP metrics, named after the OpenTelemetry conventions | `/live`, `/ready` and Prometheus `/metrics` on an admin port |
| Tracing and logs | OpenTelemetry traces with W3C `traceparent` propagation, OTLP logs, JSON logs with trace ids, sqlcommenter tags | Logs, `log-query`, `Server-Timing`, trace-header echo |
| Read replicas | Built in (WAL-position aware routing) | Not built in (use a load balancer or pooler) |
| Rate limits | Built in (`limits.rate_limit`, per token subject or IP, `RateLimit-*` headers) | Not built in (use a gateway such as Nginx) |
| Connection pooling | Built-in pool; replicas separately | Built-in pool (`db-pool`, acquisition timeout, lifetime) |
| Graceful shutdown | Yes (`SIGTERM`) | Yes |
| Packaging | Static binary, signed distroless image (about 27 MB) | Static binaries and Docker image |

### Moving from PostgREST

The grammar differs but maps one to one for the common cases:

| PostgREST | graphpg REST |
| :--- | :--- |
| `GET /people?age=gte.18&name=ilike.*ann*` | `GET /rest/people?filter[age][gte]=18&filter[name][ilike]=%25ann%25` |
| `GET /people?select=id,name` | `GET /rest/people?fields=id,name` |
| `GET /people?order=age.desc,name` | `GET /rest/people?order=-age,name` |
| `GET /people?select=*,posts(*)` | `GET /rest/people?include=posts` |
| `GET /people?or=(age.lt.18,age.gt.65)` | `POST /rest/people/search` with `{"filter": {"or": [{"age": {"lt": 18}}, {"age": {"gt": 65}}]}}` |
| `GET /people?limit=20&offset=40` | `GET /rest/people?first=20&offset=40`, or follow the `Link: rel="next"` header (keyset) |
| `Range: 0-19` / `Content-Range` | `Range: items=0-19` → `206` with `Content-Range: items 0-19/*` (the total with `Prefer: count=exact`) |
| `Prefer: count=exact` | `Prefer: count=exact` → `X-Total-Count` |
| `POST /people` + `Prefer: return=representation` | `POST /rest/people` (the representation is the default; `return=minimal` for none) |
| `POST` + `resolution=merge-duplicates` | `PUT /rest/people/<key>` |
| `PATCH /people?id=eq.1` | `PATCH /rest/people/1` |
| `DELETE /people?id=eq.1` | `DELETE /rest/people/1` |
| `GET /rpc/fn?a=1` | `GET /rest/rpc/fn?a=1` (names in camelCase) |
| `POST /rpc/fn` with `{"a": 1}` | `POST /rest/rpc/fn` with `{"args": {"a": 1}}` |
| `Accept-Profile: other` | Not supported: schemas are merged into one API |
| `GET /` (OpenAPI 2.0) | `GET /openapi.json` (OpenAPI 3.1; `openapi.spec`) |

Rows differ in three ways worth knowing: field names are **camelCase** (`createdAt`), enums are the GraphQL values (`PAID`), and 64-bit integers and `numeric` are **strings** (so no precision is lost). The [REST API guide](rest-api.md) has the details.

### When PostgREST fits better

- You need **GeoJSON, XML, plain-text or custom media types** (domains, aggregates) from the REST API itself.
- You rely on **spread** embeds (`...author(name)`), or JSON arrow operators in the URL (`->`, `->>`; graphpg has `path[column]`).
- You want the token to **choose the PostgreSQL role**, or `Accept-Profile` to switch **schemas per request**.
- You need **configuration reload without a restart** (graphpg reloads the schema, not its configuration).
- You value a **decade of production use**, a large ecosystem and client libraries (`postgrest-js`, ...).

### When graphpg fits better

- You want **GraphQL and REST from one service**, with the same filters, pagination, errors and limits in both.
- You write **related rows together**: nested writes and upserts, `connectOrCreate`, `MERGE`-based child syncing, optimistic `If-Match`, the row as it was (`Prefer: previous`).
- You paginate with **stable keyset cursors**, or need richer **aggregates** (`HAVING`, percentiles, time-bucketed groups).
- You want a **typed OpenAPI 3.1 document** that is pinned in CI and describes parameters and nested bodies, and an offline reference UI.
- You want **safety limits** (depth, cost, bulk, timeouts) and **masked errors** built in.
- You want **search** over trigram, vector, BM25 and full-text indexes without writing functions.
- You run it as an **OAuth 2.0 resource server** with JWKS discovery, and want tokens to never pick a database role.

### Known gaps

What graphpg's REST API does not do today, from the tables above, in the order we would expect people to hit them: spread embeds, GeoJSON, XML and custom media types, and `Accept-Profile`-style schema selection (graphpg serves each schema at `/rest/{schema}/…` instead).

## Background workers: graphpg-worker, River, graphile-worker and Hasura

PostgreSQL-backed background workers let applications enqueue durable jobs inside the same transaction as the domain write instead of publishing across a separate Redis or RabbitMQ cluster. This compares [`graphpg-worker`](worker.md) with [Graphile Worker](https://worker.graphile.org/) (`v0.18`, plus commercial Worker Pro) and Hasura's scheduled / one-off event engine (`v2` / `v3` DDN).

| Capability | `graphpg-worker` (`apalis`) | `graphile-worker` (`v0.18`) | Hasura (`v2` / `v3` DDN) |
| :--- | :--- | :--- | :--- |
| **Runtime** | Single Rust static binary (~45 MB), independent of the API process | Node.js / TypeScript worker process (or embedded library) | Haskell (`v2` engine); `v3` DDN relies on connectors / external webhooks |
| **Backing store** | PostgreSQL (`apalis-postgres` + `graphpg_worker` SQL façade) | PostgreSQL (`graphile_worker` schema) | PostgreSQL metadata tables (`hdb_catalog` in `v2`) |
| **Handler / target model** | **Configured HTTP webhooks** (Standard Webhooks HMAC-SHA256) **and direct SQL functions** (`SET LOCAL ROLE`), and [workflows](worker-workflows.md) with a visual editor: GraphQL, HTTP, S3, email and SQL steps, branches and waits | **In-process JS/TS task functions** registered on the worker (full Node/npm ecosystem) | HTTP webhooks only (static URL + configured headers) |
| **Key deduplication & debouncing (`job_key_mode`)** | **`dedupe`**, **`replace`** (debounce), **`preserve_run_at`** (coalesce) in `graphpg_worker.enqueue()` | **`replace`** (default), **`preserve_run_at`**, **`unsafe_dedupe`** in `graphile_worker.add_job()` | No key-based replace / debounce mode on scheduled events |
| **Bulk enqueue** | **`graphpg_worker.enqueue_many(jsonb)`** (single SQL statement) | **`graphile_worker.add_jobs(...)`** (single SQL statement) | Per-event API call or metadata trigger |
| **Dynamic pause without restarts** | **Per target, per queue, and per job flag** (`pause_target` / `pause_queue` / `pause_flag` + HTTP API) | **`forbiddenFlags`** (`add_job` flags filtered dynamically) | Global cron pause / console toggle (`v2`); no per-tenant job flags |
| **Cancel / reschedule by key** | **`cancel(queue, key)`** and **`reschedule(queue, key, run_at)`** in SQL | `remove_job(job_key)` and `add_job` with `replace` | Delete/cancel one-off event via Metadata API |
| **Rolling-deploy safety** | **Default snooze on unknown targets** (`unknown_target: snooze`) preserves retry budget | Drains / ignores unknown tasks when Worker Pro drain options are configured (otherwise fails attempts) | Unknown downstream route returns HTTP error and counts against retries |
| **Cron & backfill** | `apalis-cron` with IANA timezones + `catch_up: latest \| none` (`schedule_state`) | Crontab with `backfillPeriod` + local timezone | UTC cron triggers (`v2`); no missed-slot backfill policy |
| **Dead-letter replay** | **`replay(id)`** and **`replay_queue(queue, limit)`** in SQL + HTTP API | `reschedule_jobs` / `permanently_fail_jobs` helpers in SQL/JS | Manual inspect / retry in Hasura v2 Console |
| **Dashboard & SSO** | **Built-in** web UI, logs of all containers, bearer token / trusted header / **native OIDC JWT** (`MIT OR Apache-2.0`) | Commercial add-on (**Graphile Worker Pro**); OSS includes CLI/SQL tables only | Hasura v2 Web Console |
| **Metrics** | Prometheus `/metrics` (`graphpg_worker_jobs_total`, durations, queue depth, active workers), and OpenTelemetry metrics, logs and a trace for each run | Bring your own via Worker events / Prometheus plugin | Hasura Cloud / Enterprise metrics |
| **License** | `MIT OR Apache-2.0` | MIT (core); commercial license for Worker Pro features | Apache-2.0 (`v2` CE); source-available (`v3` / EE) |

### Compared with River

[River](https://riverqueue.com) is a job queue on PostgreSQL with clients for Go, Java, JavaScript, Ruby and Rust. [River Pro](https://riverqueue.com/pro) adds features for a subscription. The River column is from its documentation (December 2026), not from our own tests, except for the throughput.

| | `graphpg-worker` | River (open source) | River Pro |
| :--- | :--- | :--- | :--- |
| **Jobs are** | HTTP calls, SQL statements, workflows without code, or Rust functions | Functions in Go, Java, JavaScript, Ruby or Rust | the same |
| **Add a job in your transaction** | ✅ From any language: it is a SQL function | ✅ With a River client | ✅ With a River client |
| **Start a job when a row changes** | ✅ Without code, in the same transaction | ❌ Your own trigger or code | ❌ Your own trigger or code |
| **Workflows** | ✅ In a visual editor or YAML: GraphQL, HTTP, S3, email, SQL, Rust functions, branches, approvals. One job, which continues at the step that failed | ❌ | ✅ In code. Each task is a job with its own retries, and tasks can be added while it runs |
| **Run with the rights of a user** (Row-Level Security) | ✅ | ❌ | ❌ |
| **Export and import of large files** (CSV, JSON lines, Parquet in S3) | ✅ A step of a workflow | ❌ Your own code | ❌ Your own code |
| **Encrypted payloads** | ✅ Also the results of steps | ❌ | ✅ |
| **Rate limits** | ✅ For each worker process | ❌ | ❌ |
| **Concurrency limits** | For each queue and worker process | For each queue and client | ✅ Also over all clients, and by a part of the job |
| **Keep jobs in order, or do many at once** | ❌ | ❌ | ✅ Sequences and batches |
| **Unique jobs** | By a key you choose; can also debounce or coalesce | By arguments, period, queue and state | the same |
| **Cancel a running job** | ❌ Only one that waits | ✅ | ✅ |
| **Pause** | Queue, target or flag | Queue | Queue |
| **Missed schedules** | ✅ The latest one runs | ❌ Schedules are in memory | ✅ |
| **Jobs of a crashed worker run again after** | 1 minute | 1 hour | About a minute |
| **UI** | ✅ With OpenID Connect sign-in and the logs of all containers | ✅ With a password, or behind your own sign-in | the same |
| **Helpers for tests** | ❌ | ✅ | ✅ |
| **Jobs in a second** that do nothing ([setup](../benchmarks/worker/README.md)) | About 25,000 with 500 slots | About 48,000 with 500 slots | Not measured |
| **License** | MIT or Apache-2.0, everything | MPL-2.0 | Commercial, from $125 a month |

#### What graphpg-worker does better

- **Workflows without code**, in an editor in the browser, with approvals, emails and calls to your APIs.
- **Large exports and imports without code**, between a query or table and files in S3, with the rights of a user and a bucket for each customer.
- **[No storage keys](worker-user-storage.md).** The worker gets a token of the user from your identity provider, and trades it for keys that work for one file.
- **It starts from your data.** A change of a row can start a workflow in the same transaction, and the workflow can run with the rights of the person who made the change.
- **No client library.** Whatever can run SQL can add, cancel, pause and replay jobs.
- **Everything is free**: workflows, encryption, single sign-on and schedules that survive a restart.

#### What River does better

- **Throughput** with very short jobs and hundreds of slots, about twice as much.
- **Control over how jobs run together**: limits over all clients, jobs in order, batches (all in Pro).
- **More languages** for jobs that are functions, and helpers to test them.
- **Running jobs can be cancelled.**

### When each fits better

- **River fits better** when your jobs are functions in Go, or another language it has a client for, when you have thousands of very short jobs a second, or when you need the limits and sequences of Pro.

- **`graphile-worker` fits better** when your team already runs Node.js/TypeScript services and wants workers to execute **in-process JavaScript functions** using existing npm libraries, Prisma/Drizzle TypeScript helpers or SDKs directly inside the worker process without HTTP calls.
- **Hasura (`v2`) fits better** if you already manage schemas, permissions and one-off webhook events through Hasura's Console and Metadata APIs.
- **`graphpg-worker` fits better** when you want to keep your application logic in **PostgreSQL functions or HTTP services in any language**, want a web UI + OIDC SSO + Prometheus and OpenTelemetry out of the box with no paid tier, and want a single small Rust binary that pairs natively with graphpg's schema and authentication conventions.

## Frequently asked questions

### How does graphpg compare to PostGraphile v5 and Grafast v1.2?
Both read PostgreSQL catalogs to serve GraphQL and rely on PostgreSQL Row-Level Security. **PostGraphile v5** runs on Node.js with JavaScript/TypeScript plugins and custom Grafast step plans; **graphpg** is a single static Rust binary with no plugin runtime, serving both GraphQL and typed OpenAPI 3.1 REST, built-in Streamable HTTP `/mcp` tools, hybrid search, PostgreSQL 19 auto-adaptation, and `graphpg-worker`.

### Does graphpg replace Hasura or Hasura DDN v3?
For teams centered on **PostgreSQL** who want code-first SQL migrations, generated SDL + OpenAPI 3.1 contracts, native `/mcp` tools, and RLS authorization without maintaining separate metadata files, graphpg replaces Hasura with a smaller operational footprint. Hasura DDN still fits better when you need a click-to-configure web Console, federated connectors across many non-PostgreSQL warehouses, or PromptQL.

### Should I choose graphpg or PostgREST for a PostgreSQL REST API?
Choose **PostgREST** if you need decades-mature REST conventions, custom media types, or token-selected database roles. Choose **graphpg** if you want both GraphQL and REST from the same engine, nested writes in one transaction, keyset cursor pagination, strict OpenAPI 3.1 schemas pinned in CI, and native hybrid search or `/mcp` endpoints.

### Does graphpg work with PostgreSQL 18 and PostgreSQL 19?
Yes. One `graphpg` binary detects `server_version_num` at startup and uses PostgreSQL 19 features automatically (`ON CONFLICT DO SELECT`, `WAIT FOR LSN`, `COPY FORMAT json`, `IGNORE NULLS` windows, JSONPath string methods) while remaining fully compatible with PostgreSQL 18.

## Where graphpg is a fit

- You want a **small, self-contained service** that you configure rather than program, deployed as a binary or container.
- Your authorization already lives in **PostgreSQL** (roles, grants, Row-Level Security) and you want the APIs to follow it.
- You use recent PostgreSQL features (temporal keys, `JSON_TABLE`, composite and range types) and want them in the schema without hand-written SQL.
- You run it as a **subgraph** behind a federation router.

## Performance

Throughput depends on your schema, indexes and hardware far more than on the server. graphpg compiles each request to one statement, as PostgREST does, so the difference is usually small next to the database's own work. The one published comparison is [against PostgREST](#throughput-against-postgrest), with its caveats. For benchmarking graphpg on your own schema, see [../benchmarks/](../benchmarks/README.md), and run the other tool against the same database, queries and hardware.

## Sources

- PostgREST: [documentation](https://docs.postgrest.org/en/stable/), in particular [tables and views](https://docs.postgrest.org/en/stable/references/api/tables_views.html), [resource embedding](https://docs.postgrest.org/en/stable/references/api/resource_embedding.html), [pagination and count](https://docs.postgrest.org/en/stable/references/api/pagination_count.html), [aggregate functions](https://docs.postgrest.org/en/stable/references/api/aggregate_functions.html), [functions](https://docs.postgrest.org/en/stable/references/api/functions.html), [preferences](https://docs.postgrest.org/en/stable/references/api/preferences.html), [media type handlers](https://docs.postgrest.org/en/stable/references/api/media_type_handlers.html), [OpenAPI](https://docs.postgrest.org/en/stable/references/api/openapi.html), [authentication](https://docs.postgrest.org/en/stable/references/auth.html), [errors](https://docs.postgrest.org/en/stable/references/errors.html), [schemas](https://docs.postgrest.org/en/stable/references/api/schemas.html), [observability](https://docs.postgrest.org/en/stable/references/observability.html) and [configuration](https://docs.postgrest.org/en/stable/references/configuration.html).
- River: [features of Pro](https://riverqueue.com/pro), [documentation](https://riverqueue.com/docs), in particular [workflows](https://riverqueue.com/docs/pro/workflows), [concurrency limits](https://riverqueue.com/docs/pro/concurrency-limits), [encrypted jobs](https://riverqueue.com/docs/pro/encrypted-jobs) and [maintenance services](https://riverqueue.com/docs/maintenance-services), and its [source](https://github.com/riverqueue/river).
- Graphile Worker: [documentation](https://worker.graphile.org/docs) (job keys, `add_jobs`, `forbiddenFlags`, cron backfill, Worker Pro).
- `apalis`: [repository](https://github.com/apalis-dev/apalis) (`apalis-postgres`, `apalis-cron`, `apalis-board`).
- graphpg: the [REST API guide](rest-api.md), the [GraphQL API guide](graphql-api.md), the [Background worker guide](worker.md) and [configuration](configuration.md); the REST and worker behaviour described there are covered by the integration test suites.
