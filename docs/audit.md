# Audit: who changed what

> Since 1.10.0.

An audit answers questions about the past: who changed this order, when, from what to what, and in which request. It needs no code in your application and no columns in its tables:

1. The database notices each change, whoever makes it: the API, a script or somebody in `psql`.
2. [`graphpg-worker`](worker.md) keeps it in **a database of its own**, where the application cannot reach it.
3. Once a month, old changes move to **Parquet files in S3**.

```
application ──▶ graphpg ──▶ shop database ──trigger──▶ graphpg-worker ──▶ graphpg ──▶ audit database ──▶ Parquet in S3
```

## Try it

The [audit example](../examples/audit) has all of it: a shop, an audit database, both with graphpg in front, the worker, and an S3 storage on your own computer.

```bash
git clone https://github.com/mihailtd/graphpg && cd graphpg/examples/audit
docker compose up -d
```

**1. Change something as Alice.** `token.sh` makes a token for the example:

```bash
curl http://localhost:4000/graphql -H "authorization: Bearer $(./token.sh alice)" -H 'content-type: application/json' \
  -d '{"query":"mutation { createCustomer(input: { name: \"Ada\", email: \"ada@example.com\" }) { customer { id } } }"}'
```

**2. Change it without the API**, as a script or an administrator would:

```bash
docker compose exec shop-db psql -U postgres shop -c "UPDATE customers SET email = 'ada@example.org'"
```

**3. Ask who it was.** The audit has an API like any database behind graphpg:

```bash
curl http://localhost:4001/graphql -H 'content-type: application/json' \
  -d '{"query":"{ changesConnection(orderBy: [ID_ASC]) { nodes { operation tableName rowId userId dbLogin requestId oldRow newRow } } }"}'
```

The first change has `"userId": "alice"`, a request ID, and `"dbLogin": "shop_api"`, the login of graphpg. The second has no user, since nobody signed in, but `"dbLogin": "postgres"` says which login of the database made it.

**4. Archive.** This runs on the first of each month and keeps one whole month in the database. To see it now, make the changes look old and start it by hand:

```bash
docker compose exec audit-db psql -U postgres audit -c "UPDATE changes SET changed_at = changed_at - interval '3 months'"
curl -X POST http://localhost:8081/api/v1/graphpg/workflows/archive_changes/run -H 'content-type: application/json' -d '{"payload":{}}'
```

A moment later the table is empty, and the changes are in the bucket:

```bash
docker compose exec audit-db psql -U postgres audit \
  -c "SELECT r['operation'], r['user_id'], r['new_row'] FROM read_parquet('s3://audit/changes/*/*.parquet') r"
```

`docker compose down -v` removes everything.

## Who made a change

Every write through graphpg tells PostgreSQL, for the length of its transaction, who and what it comes from. The trigger that starts a workflow puts it in the payload:

| `.payload.context` | What it is | Through the API | In `psql` or a script |
| :--- | :--- | :--- | :--- |
| `user` | `sub` of the token | yes, when signed in | – |
| `role` | the PostgreSQL role of the request (`auth.roles`) | yes, when signed in | after `SET ROLE` |
| `login` | the login of the database session | graphpg's | yes, their own |
| `requestId` | the `X-Request-Id` of the request, also in graphpg's logs | yes | – |
| `traceId` | the [trace](observability.md#traces) of the request | with traces | – |
| `transactionId` | the transaction, the same for all its changes | yes | yes |

`worker.changes.context` has other names, and more: any claim of the token, and any setting of the session. It replaces the six above:

```yaml
worker:
  changes:
    context:
      who: user
      clinic: jwt.org.id                  # a claim, or a path in one
      app: setting.application_name       # a setting of the session
      request: request_id
      trace: trace_id
```

Steps then read `.payload.context.clinic`. The editor completes these names and reports others. `context: {}` keeps nothing.

[Event triggers](events.md#change-events) of graphpg have the same six in `context`, so webhooks know them too.

**What to rely on.** `login` comes from PostgreSQL itself. The others are settings of the session: nobody can set them through the API, but someone who may run their own SQL can write anything in them. Give such people a login of their own, and `login` tells them apart.

## How the example works

- **The shop knows nothing of it.** Its [schema](../examples/audit/shop.sql) has customers, orders and a role. The triggers come from the worker.
- **One workflow for each table**, all with the same step: [`graphpg-worker.yaml`](../examples/audit/graphpg-worker.yaml) writes it once and repeats it with a YAML alias. To audit another table, add four lines:

  ```yaml
      audit_products:
        kind: workflow
        queue: audit
        on_change: { table: products }
        steps: *record
  ```

- **No change is lost, none is kept twice.** The run is added in the transaction of the change. While the audit database is away, runs are tried again, and `record_change` ignores a run that it has already.
- **The audit cannot be edited through its API.** graphpg logs in there as `recorder`, a role that may read changes and add them with the function `record_change`, not update or delete them ([`audit.sql`](../examples/audit/audit.sql)). Only administrators of the audit database can. Files in a bucket with [object lock](https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-lock.html) cannot be changed by them either.
- **The export is a function**, `archive_changes`, which graphpg offers as the mutation `archiveChanges`. For each whole month it writes one Parquet file with [pg_duckdb](foreign-data.md#parquet-csv-and-json-with-pg_duckdb) and deletes its rows, in one transaction: when writing fails, the rows stay.

## Before production

- Give the audit API [tokens](authentication.md) of its own, no public port, and the worker its token in `worker.graphql.audit.headers`.
- Put the keys of S3 in your secret store, not in a SQL file.
- **Whole rows are kept**, also columns that hold passwords or health data. Leave them out in the step: `change: (.payload | del(.old.password_hash, .new.password_hash))`. The run keeps its payload in the shop database until [retention](worker-configuration.md) removes it.
- An audit keeps what people may ask you to delete. Decide how long, for the database and for the files (a lifecycle rule of the bucket).
- Reads are not audited: PostgreSQL has no trigger for them. For those, use [pgAudit](https://www.pgaudit.org) and the logs of PostgreSQL.
- A bulk import of 100,000 rows makes 100,000 runs. `TRUNCATE` makes none: do not grant it.
