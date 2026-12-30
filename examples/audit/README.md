# Audit: who changed what

A shop in PostgreSQL, a separate audit database, [graphpg](../../README.md) in front of both, [`graphpg-worker`](../../docs/worker.md) between them, and an S3 storage for old changes.

```bash
docker compose up -d
```

| | |
| :--- | :--- |
| <http://localhost:4000/graphiql> | the API of the shop: needs a token, `./token.sh alice` |
| <http://localhost:4001/graphiql> | the API of the audit |
| <http://localhost:8081> | the worker UI |

Then follow [Try it](../../docs/audit.md#try-it): change something with and without the API, ask who it was, and archive it.

- [`shop.sql`](shop.sql): the application's tables, which know nothing of the audit
- [`audit.sql`](audit.sql): the audit table, and the function that moves old changes to Parquet files
- [`graphpg-worker.yaml`](graphpg-worker.yaml): the workflows that keep each change, and the monthly archive

The passwords and keys in these files are for trying things out on your own computer.

`docker compose down -v` removes everything.
