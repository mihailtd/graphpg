# Performance and operations

graphpg generates one SQL statement per request, for GraphQL and REST alike (lateral joins and JSON aggregation, so nested selections don't cause N+1 queries). How fast it runs depends on the indexes and settings of your database, and what a request may cost is bounded by the [safety limits](configuration.md#safety-limits).

## Database-level tuning

graphpg is generic. It reads what the database has (tables, constraints, indexes and their operator classes, extensions) and generates SQL that PostgreSQL can serve with them. It never creates indexes or changes settings, and it doesn't prefer one migration tool over another. Everything below is optional. Apply it with whatever manages your schema; graphpg picks it up on its next introspection (index changes) or connection (settings).

Settings can be set for a database (`ALTER DATABASE app SET ...`), for the role graphpg connects as (`ALTER ROLE api SET ...`), or in `postgresql.conf`.

### Prepared statements

Values, page sizes (`first`, `last`), `offset` and search limits are bound as parameters. The SQL of an operation depends only on its shape: the fields selected and which arguments are passed. Each pooled connection caches its prepared statements, so paging with different sizes reuses one statement and skips parsing and planning.

After five executions of a statement, PostgreSQL may switch to a *generic plan*, which doesn't know the parameter values. It keeps planning per execution when the generic plan is estimated to cost more. That is usually the case for ordered, limited queries, because a generic plan must assume a much larger `LIMIT`. To force one behaviour, set `plan_cache_mode` (`auto`, `force_custom_plan` or `force_generic_plan`) for the database or graphpg's role, or on PostgreSQL 19+ inspect `genericPlanCalls` vs `customPlanCalls` in `graphpg advise --statements` and stabilize plans per query ID with `pg_plan_advice` / `pg_stash_advice` without changing SQL. With `debug.explain: true` (dev only), `EXPLAIN (ANALYZE, BUFFERS, SERIALIZE, MEMORY)` automatically adds `IO` on PostgreSQL 19+.

**Memory.** Each cached statement holds its plan in the connection's PostgreSQL backend: `database.statement_cache` (512 per connection by default; `0` for none) bounds them. A few hundred distinct operations, a typical application, fit. With very many distinct operations on a wide schema (a crawl of every field of 177 FHIR tables: 150,000 statements), the backends of a 20-connection pool held about 3.8 GB at 512, 2.7 GB at 64: lower it there, or lower `pool_size`. Each backend also caches the catalog of the tables it touched, around 100 MB per backend on that schema, whatever the cache size.

**Many relations in one row.** Relations of a row are compiled as `LEFT JOIN` / `LEFT JOIN LATERAL` up to `MAX_SCOPE_JOINS = 7` (staying under PostgreSQL's `join_collapse_limit = 8` including the base table) and correlated scalar subqueries past that: as flat joins, a wide row (such as a clinical entity with dozens of foreign keys) caused PostgreSQL's planner to explore factorial join orders. Both forms read related rows through foreign-key indexes once per parent row.

### Connections and pagination

| To get | Do this at the database level |
| :--- | :--- |
| Each page is an index seek, not a sort of all matching rows | An index matching the order, key last: `orderBy: [CREATED_AT_DESC]` on a table keyed by `id` → `CREATE INDEX ON messages (created_at DESC, id)`. `last`/`before` pages read the same index backwards. |
| Fast pages of a nested connection or a `condition` | Equality columns first: `(forum_id, created_at DESC, id)` serves `forum.messagesConnection(orderBy: [CREATED_AT_DESC])` |
| Mixed directions (`[FEATURED_DESC, CREATED_AT_ASC]`) | An index with the same mixed directions: `(featured DESC, created_at, id)` |
| Nullable sort columns | Nothing: graphpg uses PostgreSQL's default NULL order (last ascending, first descending), which plain indexes already have. An index declared with other `NULLS FIRST/LAST` is not used for that order. |

`offset` skips rows by reading them, so its cost grows with the offset; cursors don't. `totalCount`, `aggregates` and `groupedAggregates` read every matching row (in one scan together), so their cost follows the `filter`: indexes on the filtered columns keep it down.

The exception is a root connection's `distinctCount`. PostgreSQL computes `count(DISTINCT x)` by sorting the values, in one process. graphpg instead counts the distinct values (`SELECT count(*) FROM (SELECT DISTINCT x ...)`), a hash aggregate that parallel workers share. It costs one more scan, but over 10M rows with `totalCount` it runs in 0.4 s instead of 1.6 s (PostgreSQL 18, 24 cores). Grouped and nested distinct counts keep `count(DISTINCT x)`, which is faster per group. Percentiles (`median`, `percentile`) sort their group's values in one process; on large tables, filter them down, or precompute them in a materialized view.

### Aggregates on columnar storage

A single `groupedAggregates` is a plain `GROUP BY`, which columnar storage and indexes can answer without reading rows. Nothing needs configuring; graphpg uses what the database has:

| Table | 2 million rows, grouped with a count and an average |
| :--- | :--- |
| Ordinary table, parallel workers | 62 ms |
| TimescaleDB columnstore | 4 ms (55 ms in the earlier form) |
| Search results from a ParadeDB index | 5 ms (70 ms in the earlier form) |

Measured with made-up data on PostgreSQL 18 with 3 to 4 cores. On ordinary tables, several groupings and the totals of one connection still share one scan. On a columnstore they are separate queries, which is faster there.

**pg_duckdb** helps with heavy questions: several distinct counts and a median over 2 million rows took 185 ms instead of 950 ms. graphpg does not switch to it by itself, because DuckDB computes averages in floating point where PostgreSQL is exact, and the same request must not change its answer. It also cannot run graphpg's own statements. Let it fill a table that graphpg serves: see [heavy calculations with pg_duckdb](foreign-data.md#heavy-calculations-over-your-own-tables).

### Fuzzy search (`pg_trgm`)

| To get | Do this at the database level |
| :--- | :--- |
| Fuzzy search on a column at all | A trigram index on it: `CREATE INDEX ON users USING gin (name gin_trgm_ops)` (or `gist_trgm_ops`) |
| The best matches without sorting every match | A **GiST** index (`gist_trgm_ops`). It returns rows nearest-first (`<->>`) and stops after `first + 1`. A **GIN** index finds every match, which is then sorted: faster to build and update, and fine while a query matches few rows, but slower for short, broad typeahead queries on large tables. |
| Looser or stricter matching when `minSimilarity` is not passed | `pg_trgm.word_similarity_threshold` (default 0.6), e.g. `ALTER DATABASE app SET pg_trgm.word_similarity_threshold = 0.4` |

### Semantic search (`pgvector`)

| To get | Do this at the database level |
| :--- | :--- |
| Semantic search on a column at all | A vector index: `CREATE INDEX ON docs USING hnsw (embedding vector_cosine_ops)` (or `ivfflat`, pgvectorscale `diskann`, VectorChord `vchordrq` / `vchordg`). graphpg uses the index's operator class (`vector_cosine_ops`, `vector_l2_ops`, `vector_ip_ops`) for both the distance it orders by and the score it returns. |
| `first` hits when `first` is above 40, or when `condition`/`filter` excludes many rows | pgvector 1.0: nothing to do. HNSW scans are iterative by default (`hnsw.iterative_scan = strict_order`): the scan keeps reading the index until `first + 1` rows pass, up to `hnsw.max_scan_tuples` (20,000). pgvector 0.8: set it yourself, `ALTER DATABASE app SET hnsw.iterative_scan = relaxed_order` (graphpg re-sorts the hits by score, so the relaxed order is safe); otherwise a scan returns at most `hnsw.ef_search` rows (40), and none at all when the filter passes few of them. For IVFFlat, 1.0 probes `sqrt(lists)` lists by default; use `ivfflat.iterative_scan` for filtered searches. |
| A fast `minScore` | Nothing: graphpg drops the hits scoring below `minScore` after the index scan's limit, not in its `WHERE`. A distance condition in the `WHERE` makes iterative scans read up to `hnsw.max_scan_tuples` index entries whenever fewer than `first + 1` rows pass it (26 ms instead of 0.07 ms on 50,000 rows in our test). Hand-written SQL should do the same, as pgvector 1.0's upgrade notes say. |
| Exact results | No index: every row is compared, which is exact but reads the whole table |

### BM25 search (ParadeDB) and hybrid search

- BM25 search needs a ParadeDB index (`USING paradedb`, or `USING bm25`). graphpg orders by `pdb.score`, which the index serves.
- Hybrid search is offered when a table has a vector index and a lexical one (BM25, or trigram if there's no BM25), and a single-column primary key. Each ranking takes its 50 best candidates (or `first + 1` if more) among the rows passing `condition`/`filter`, so the settings above for each ranking apply to it too.

### Full-text search

- A GIN or GiST index with `tsvector_ops` on a `tsvector` column, or on a `to_tsvector(...)` expression, gives a `<list>FullTextSearch` field. Queries use the document's own text search configuration (`to_tsvector('english', ...)`), else `default_text_search_config`: set it per database (`ALTER DATABASE app SET default_text_search_config = 'pg_catalog.french'`).
- `highlight` (`ts_headline`) needs the text the document is built from: it is read from the index expression or from a generated column's expression (`GENERATED ALWAYS AS (to_tsvector(...)) STORED`). A document column a trigger maintains has no highlights.
- `globalSearch` searches each table by its full-text index, or its trigram index when it has none, and merges the hits by score.

### Server settings

- **`jit = off`.** graphpg's statements are short, and an index serves most of them. JIT compilation starts on plans estimated above `jit_above_cost`, such as a grouped aggregate over a whole table, and its compile time is then often longer than what it saves. PostgreSQL 19 turns JIT off by default. On PostgreSQL 18 (`jit = on` by default), turning it off made a 100,000-row grouped aggregate 3–11% faster and the `anti=` (no related rows) list 6% faster in the [benchmark](../benchmarks/pg19/README.md), and changed nothing else: `ALTER ROLE api SET jit = off`.
- **TOAST compression.** Large `text` and `jsonb` values (over about 2 KB) are compressed. PostgreSQL 19 uses `lz4` by default instead of `pglz`. `lz4` compresses much faster, but reads are not automatically faster. On the benchmark's highly repetitive 2.6 KB bodies, PostgreSQL 18 read 50-row pages 10–15% *faster* with `pglz`. Measure on your own data before changing `default_toast_compression` or a column's `SET COMPRESSION`.

Writes wait for the WAL flush at commit, so their throughput follows the disk: `pg_test_fsync` (in PostgreSQL's `bin`) measures it, and a busy disk shared with other work shows up as slower mutations first.

### Isolation, retries and locks

- Mutations run at the database's `default_transaction_isolation` (per database or role: `ALTER ROLE app SET default_transaction_isolation = 'serializable'`). Operations failing with a serialization failure (`40001`) or a deadlock (`40P01`) are run again, up to 10 times with jittered backoff, when they ran in a transaction of their own.
- `connectOrCreate` by a unique key is safe under concurrency: two requests creating the same new key both get the row, and neither fails with `23505`. On PostgreSQL 19 it is one `INSERT ... ON CONFLICT DO SELECT`. On PostgreSQL 18 the insert gives way with `ON CONFLICT DO NOTHING`, and the statement runs once more to read the row the other request committed (under `REPEATABLE READ` and `SERIALIZABLE`, PostgreSQL raises `40001` instead and the operation is retried).
- `expectedVersion` locks the row (`SELECT ... FOR UPDATE`) before writing it.
- Statement timeouts and other settings are the database's: the engine sets none.

### Temporal keys

A `PERIOD` foreign key is served by a GiST index on the referencing columns and period (`CREATE INDEX ON entries USING gist (account_id, valid_at)`, `btree_gist` for the scalar columns); the `WITHOUT OVERLAPS` key's own GiST index serves `asOf` lookups and `history`.

## Exports

`POST /export` is for a download that someone waits for: a table as CSV, or the rows another program reads now.

```bash
curl -X POST https://api.example.com/export \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"query": "{ ordersConnection(filter: { status: { equalTo: \"paid\" } }) { nodes { id total } } }", "format": "csv"}'
```

It returns the rows the user may see, by Row-Level Security, with no limit on how many. graphpg holds only a few thousand of them at a time.

**A slow client holds no database connection.** graphpg reads the rows in one transaction while the client keeps up. When the client stops reading for a second, graphpg gives the connection back, and continues after the last row once the client reads again. After 30 seconds without reading, the export ends.

- While the client keeps up, the export is a snapshot: all rows are as they were at the start. After a pause, it goes on with the rows as they are then. No row is sent twice unless it moves in the sort order meanwhile. Sort by something that does not change, such as the primary key, when that matters.
- This needs a table or view with a primary key ([declared with `@primaryKey`](views.md) for most views). Exports of a function, a view without a key, or a table with `INHERITS` children keep their connection to the end, or for 30 seconds without a reading client.
- An export that ends early is visibly incomplete: the transfer fails, and NDJSON has a last line `{"error": "..."}`.
- An export has no `last` and no `offset`; use `first`, `after` and `before`.

A request that finds every connection of the pool in use waits up to 30 seconds for one, then gets a `503`.

For regular or very large exports, a [workflow](worker-workflows.md) is the better place: it runs on a schedule, is repeated when it fails, and nobody has to wait for it.

## Operations

- **Request cache**: a document is parsed and validated once; an operation run again with the same variables reuses its compiled SQL. Both are bounded, emptied on schema reloads, and pre-warmed at startup/reload from `graphql.persisted_queries.manifest` so persisted operations serve without cold-start planning latency. (Compiled statements depend on variable values — enum values, which fields an input sets, list lengths — so they are not shared across values.)
- **Estimated counts**: `totalCount(estimate: true)` reads table statistics (`reltuples`, summed over partitions) without conditions and the planner's `EXPLAIN` estimate with them; nested connections count exactly.
- **Streaming exports**: `POST /export` with a query whose single root field is a connection streams its nodes as NDJSON (`"format": "ndjson"`, the default), a JSON array (`"format": "json"`), or CSV (`"format": "csv"`). See [exports](#exports).
- **COPY imports**: `POST /import/<Type>` with `Create<Type>Input` rows, one JSON object per line: checked like mutation input, streamed into a binary `COPY` of a staging table and inserted in one statement, in one transaction. Constraint violations are reported as in mutations. A line can be up to 16 MB. An import holds a connection while it runs, so it ends, with nothing imported, when the client sends too slowly: when graphpg has waited for it for more than 30 seconds in all, plus one second for each KB received.
- **Read replicas**: `DATABASE_REPLICA_URLS` (comma-separated). Replicas that are standbys (`pg_is_in_recovery()`, checked every 10 s) serve queries round-robin; mutations run on the primary and return its WAL position in `X-WAL-Position`. A client sending it back as `X-Min-WAL-Position` reads from a replica once it has replayed that position, else falls back to the primary. On PostgreSQL 19+, setting `database.replica_wait_timeout` (e.g. `50ms`) issues `WAIT FOR LSN '...' WITH (MODE 'standby_replay', TIMEOUT '...', NO_THROW)` so standbys serve bursty read-your-writes traffic without falling back to the primary when lag is small.
- **Atomic `connectOrCreate` (PostgreSQL 19+)**: `connectOrCreate` compiles to a single `INSERT ... ON CONFLICT (<key>) DO SELECT RETURNING ...` when `where` matches a valid unique key and `create` sets the same values, avoiding the 2-CTE `23505` concurrency race and dead tuples under contention.
- **REST**: lists use the same keyset pagination and statements as GraphQL connections, so the same indexes serve both (`GET /rest/messages?order=-createdAt&first=20` wants `(created_at DESC, id)`). `X-Total-Count` is opt-in (`Prefer: count=exact`) because it scans every matching row; aggregates (`/aggregate`) read the filtered rows once, whatever the number of functions and groups; `include` paths are nested lateral joins and cost like GraphQL's nested connections (counted by `limits.cost`).
- **Limits**: `limits.statement_timeout` is set on every pooled connection, so a runaway statement is cancelled (`STATEMENT_TIMEOUT`) instead of holding a connection; `limits.cost` and `limits.depth` reject expensive operations before any SQL is compiled.
- **Observability**: statements carry sqlcommenter comments (`/*application='graphpg',graphql_operation='GetUsers',graphql_type='query'*/`, or `rest_resource='posts',rest_method='GET'` for REST; `database.sql_comments: false` turns them off). GraphQL requests run in `graphql.parse`, `graphql.plan`, `graphql.compile` and `graphql.execute` tracing spans, REST requests in `rest.execute`, exported over OTLP with the `otel` cargo feature and `OTEL_EXPORTER_OTLP_ENDPOINT`.
- **Startup advice**: at startup (and with the `advise` subcommand) the engine reports foreign keys no index leads with, tables without a primary key, and orderable columns no index leads with.
- **Comment hints**: optional lines in SQL comments, versioned with migrations: `@name <GraphQLName>` names a table's type, a column's field, a function's field or a type; `@deprecated [reason]` deprecates a column's field, a function's fields, or a table's root fields and the relation fields leading to it; `@notNull` declares a view's column, a composite attribute or a function's result never null. The config (`deprecated:` on entities, columns and functions) wins over them.
