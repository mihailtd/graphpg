# Orders: workflows with an approval

A small shop in PostgreSQL, [graphpg](../../README.md) in front of it, [`graphpg-worker`](../../docs/worker.md), and a mailbox that catches every email.

```bash
docker compose up -d
curl -X PUT http://localhost:8081/api/v1/graphpg/workflows/order_approval \
  -H 'content-type: application/yaml' --data-binary @order_approval.yaml
```

| | |
| :--- | :--- |
| <http://localhost:8081> | the worker UI |
| <http://localhost:8025> | the mailbox |
| <http://localhost:4000/graphiql> | graphpg |

Then follow [Try it](../../docs/worker-workflows.md#try-it-orders-that-need-an-approval) from step 2: send orders, approve one, and replay one that failed.

- [`schema.sql`](schema.sql): the tables, and the trigger that starts an approval for each new order
- [`graphpg-worker.yaml`](graphpg-worker.yaml): queues, connections, the workflow `import_order` and a nightly schedule
- [`order_approval.yaml`](order_approval.yaml): the workflow to add, and to change in the UI

It has no logins and is for trying things out on your own computer.

`docker compose down -v` removes everything.
