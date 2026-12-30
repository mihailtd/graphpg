# Workflows (`graphpg-worker`)

A workflow is a target made of steps, each of which gets the results of those before it: read a message, look something up, choose a branch, wait for somebody, save it, send an email. You make it in a visual editor in the browser, or write it as YAML. A run is a job, so everything in the [worker guide](worker.md) works for it as well: queues, retries, pauses, schedules, idempotency keys and the [UI](worker-ui.md).

![The editor: an order is loaded; if it is large, a manager is asked by email and the workflow waits for the approval; then it is confirmed or cancelled. The panel on the right has the GraphQL mutation of the selected step.](../packages/website/src/public/worker/editor.webp)

- [Try it: orders that need an approval](#try-it-orders-that-need-an-approval)
- [Make one in the editor](#make-one-in-the-editor)
- [A workflow in the configuration file](#a-workflow-in-the-configuration-file)
- [In the UI or as code](#in-the-ui-or-as-code)
- [Inputs and schedule](#inputs-and-schedule)
- [Start when rows change](#start-when-rows-change)
  - [Example: a patient cancels an appointment](#example-a-patient-cancels-an-appointment)
- [Order, branches and waiting](#order-branches-and-waiting)
- [Steps](#steps)
- [Connections](#connections)
- [Example: embed new documents](#example-embed-new-documents)
- [Formats](#formats)
- [Failures and repeats](#failures-and-repeats)
- [What is stored](#what-is-stored)

## Try it: orders that need an approval

The [orders example](../examples/orders) has a small shop in PostgreSQL, graphpg, the worker, and a mailbox that catches every email:

```bash
git clone https://github.com/mihailtd/graphpg && cd graphpg/examples/orders
docker compose up -d
```

**1. Add the workflow.** Orders over 1,000 need an approval, small ones go through. [`order_approval.yaml`](../examples/orders/order_approval.yaml) describes it. Send it to the worker, and open it at <http://localhost:8081/#/workflows/order_approval>:

```bash
curl -X PUT http://localhost:8081/api/v1/graphpg/workflows/order_approval \
  -H 'content-type: application/yaml' --data-binary @order_approval.yaml
```

**2. Send two orders** to the other workflow, `import_order`. It is in [`graphpg-worker.yaml`](../examples/orders/graphpg-worker.yaml), reads a message, and saves the order with its customer and products in one [nested upsert](graphql-api.md#nested-upserts):

```bash
curl http://localhost:8081/api/v1/graphpg/workflows/import_order/run -H 'content-type: application/json' \
  -d '{"payload": {"text": "ORD|P-1001\nCUS|C-7|Ann Example|ann@example.com\nLIN|1|SKU-1|Desk lamp|2|40"}}'

curl http://localhost:8081/api/v1/graphpg/workflows/import_order/run -H 'content-type: application/json' \
  -d '{"payload": {"text": "ORD|P-1002\nCUS|C-8|Ben Sample|ben@example.com\nLIN|1|SKU-3|Standing desk|3|690"}}'
```

Nothing calls `order_approval`: a [trigger](../examples/orders/schema.sql) on the table `orders` starts it for every new order, in the transaction that saves the order.

**3. Look at the runs.** P-1001 is confirmed at once. P-1002 waits, and the mailbox at <http://localhost:8025> has the question to the manager:

![A run in the UI: the steps order, large and ask are done, and the step approval is waiting](../packages/website/src/public/worker/run.webp)

**4. Approve it**, with *Send it now* on the page of the run, from SQL, or over HTTP. The order is confirmed, and Ben gets an email:

```bash
curl http://localhost:8081/api/v1/graphpg/signals/approved:P-1002 -H 'content-type: application/json' \
  -d '{"payload": {"by": "manager"}}'
```

**5. Make one fail**, with a message that has no lines. The page of the run shows which step failed, what it got, and why. *Replay* runs it again from there, with the newest version of the workflow:

```bash
curl http://localhost:8081/api/v1/graphpg/workflows/import_order/run -H 'content-type: application/json' \
  -d '{"payload": {"text": "ORD|P-1003\nCUS|C-8|Ben Sample"}}'
```

![A failed run in the UI: the step message is done, the step order failed, and there is a button to replay it](../packages/website/src/public/worker/failed-run.webp)

## Make one in the editor

1. Add what steps connect to (graphpg, a mail server, a bucket) to the configuration file, under [`worker.graphql`, `worker.smtp` and so on](#connections). The secrets stay there; workflows only name the connection.
2. *Workflows* → *New workflow*. Give it a name and a queue. Under *Inputs*, say what a run is started with: the UI makes a form of it.
3. *Add a step…*, and connect the boxes by dragging from the bottom of one to the top of the next. *If* and *Wait for a signal* have two exits.
4. Select a step to fill in its form. A GraphQL step knows the schema of your API: choose a query or mutation under *Start from a query or mutation*, and press *Write it*; Ctrl+Space completes fields. Fields marked *jq* take an expression, such as `.payload.reference` for an input or `.steps.order` for the result of the step `order`.
5. *Save*, then *Run*. **A run is real**: it calls the APIs and changes the database, so try a new workflow against a test system.

To change a workflow of the configuration file, *Duplicate* it: the copy can be edited.

## A workflow in the configuration file

```yaml
worker:
  queues:
    imports: { concurrency: 4, timeout: 60s }

  graphql:                      # the GraphQL APIs that steps call
    graphpg:
      url: http://graphpg:4000/graphql
      headers: { authorization: "Bearer ${GRAPHPG_TOKEN}" }

  targets:
    import_purchase:
      kind: workflow
      queue: imports
      description: Saves a purchase message with its customer and products
      steps:
        - name: message
          kind: parse
          from: .payload.text
          format: { type: delimited, separators: ["|"], key_by_first: true }

        - name: purchase
          kind: map
          expression: |
            .steps.message as $m | {
              reference: $m.ORD[0][1],
              customer: {
                create: { code: $m.CUS[0][1], name: $m.CUS[0][2] },
                onConflict: { key: "CODE" }
              },
              purchaseLine: {
                create: [$m.LIN[] | {
                  position: (.[1] | tonumber),
                  quantity: (.[3] | tonumber),
                  product: { create: { sku: .[2] }, onConflict: { key: "SKU" } }
                }],
                onConflict: { key: "PRIMARY_KEY" },
                deleteOthers: true
              }
            }

        - name: save
          kind: graphql
          query: |
            mutation ($input: CreatePurchaseInput!) {
              createPurchase(input: $input, onConflict: { key: REFERENCE }) { purchase { id } }
            }
          variables: "{ input: .steps.purchase }"
```

It turns this message into one [nested upsert](graphql-api.md#nested-upserts), which can be sent any number of times:

```text
ORD|P-1001
CUS|C-7|Ann Example
LIN|1|SKU-1|5
LIN|2|SKU-2|120
```

Start a run like any job, in the same transaction as your own changes if you like, or over HTTP. The answer comes once the message is stored in PostgreSQL, so a sender may then forget it:

```sql
SELECT graphpg_worker.enqueue('imports', 'import_purchase', jsonb_build_object('text', $1));
```

```bash
curl https://jobs.example.com/api/v1/graphpg/workflows/import_purchase/run \
  -H "authorization: Bearer $BOARD_BEARER_TOKEN" -H 'content-type: application/json' \
  -d '{"payload": {"text": "ORD|P-1001"}, "key": "message-1"}'
```

Runs with the same `key` are one run.

## In the UI or as code

A workflow lives in one of two places, and can do the same in both:

| | Configuration file | Database |
| :--- | :--- | :--- |
| Made | under `worker.targets`, in your repository | in the UI, or sent as YAML by a script |
| Changed by | a new version of the file and a restart | saving: new runs use it at once, on every worker |
| In the UI | shown, not changed; *Duplicate* makes a copy to edit | *Edit*, with every version kept, to look at or restore |

Names are unique: the UI does not save a workflow with the name of a target in the file. `enqueue` steps and schedules in the file can only name targets of the file; workflows in the database can start both, and so can SQL.

The editor is on the *Workflows* page. Steps are boxes that you connect; the selected one has a form. For `graphql` steps it knows the schema of the API: it completes and checks fields as you type, writes a query or mutation to start from, and makes inputs of its variables. It completes names in jq expressions and templates, and shows mistakes before you save. If somebody else saved in the meantime, it asks before it replaces their version.

**Everyone who can use the board can edit workflows**, and so call the configured APIs and run SQL as the worker's database user. Turn that off with `board.edit_workflows: false`. Secrets stay in the configuration: a workflow only names the connection that has them.

To keep workflows as code without a restart, download one as YAML in the UI, and send it back from a script:

```bash
curl -X PUT https://jobs.example.com/api/v1/graphpg/workflows/welcome \
  -H "authorization: Bearer $BOARD_BEARER_TOKEN" -H 'content-type: application/yaml' \
  --data-binary @welcome.yaml
```

The file has what is below the name of a workflow in `worker.targets`, without `kind`. A definition has at most 512 KB, with YAML aliases expanded. A run stays with the version it started with; replaying it takes the newest.

## Inputs and schedule

```yaml
      inputs:                   # what the payload has; the UI makes a form of it
        - { name: email, required: true, description: Of the new customer }
        - { name: days, type: number, default: 14 }     # string (default), number, boolean, json
      schedule:                 # optional: also runs by itself
        cron: "0 6 * * *"
        timezone: Europe/Vienna
        payload: { email: team@example.com }
```

Steps get them as `.payload.email`, to pass on as GraphQL variables for example. A run with a missing or wrong input is refused over HTTP, and fails at once when it was added with SQL.

## Start when rows change

> Since 1.8.0.

A workflow can run for each row of a table that is added, changed or deleted. As in graphpg, the database is the source of truth: the worker reads its tables, columns and types, and there is nothing to declare twice.

![The settings of a workflow: the table orders, when a row is added or changed, and its columns with their types](../packages/website/src/public/worker/on-change.webp)

In the editor, open *Workflow settings* and turn on *Runs when rows of a table change*. Or in YAML:

```yaml
      on_change:
        table: public.orders              # or orders, when only one is called so
        operations: [insert, update]      # default: insert, update, delete
        columns: [status]                 # updates count only when one of these changes
```

Steps get the change as their payload. `old` is `null` for an insert, `new` for a delete:

```json
{
  "id": "0d9f…", "createdAt": "2026-12-29T09:12:37Z", "op": "update",
  "table": { "schema": "public", "name": "orders" },
  "old": { "id": 1, "status": "new", "customer_id": 7 },
  "new": { "id": 1, "status": "paid", "customer_id": 7 },
  "context": { "user": "alice", "role": "staff", "login": "graphpg", "requestId": "7c1e…", "traceId": "4bf9…", "transactionId": "812" }
}
```

- **It says who made the change.** `.payload.context` has the user, the request and more, and you [choose what](audit.md#who-made-a-change) (since 1.10.0). The [audit example](audit.md) keeps it in a database of its own.
- **Typed by the database.** The editor completes `.payload.new.` with the columns, and shows a problem when the table, a column or a field such as `.payload.new.statsu` does not exist. The fields have the names of the columns.
- **In the transaction of the change.** Saving the workflow puts triggers on the table, and they add the run. A change that is rolled back starts nothing, and a committed one always does.
- **One run for each row.** An import of 10,000 rows adds 10,000 runs; the queue's `concurrency` decides how many go on at once.
- **Beware of loops.** A workflow that writes to its own table starts itself again. Name the `columns` that matter, and write to others.
- **Which containers look at the tables.** The editor reads them all when it is opened. Workers only check, when they start and every 30 seconds, that the triggers of the workflows are there, so a table that a migration made again gets them back. Runs need no such look.
- **Rights.** The role of the worker has to own the tables, or be a member of the role that does, and `worker.install` has to be `auto`. Without that, use an [event trigger of graphpg](events.md#start-a-workflow) or [`enqueue`](worker-jobs.md) in a trigger of your own.
- **Same workflows everywhere.** Workers that share a `worker.schema` need the same workflows in their configuration files: a worker that starts removes triggers of workflows it does not know.

### Example: a patient cancels an appointment

A patient may delete their own appointments, and nobody else's. When they do, the practice gets an email. That takes a policy and a workflow, and no code of your own: no endpoint, no permission check, no queue.

**The rule, in the database.** graphpg runs each request as the role `patient`, with the claims of the person's token ([authentication](authentication.md)):

```sql
CREATE TABLE appointments (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  patient_id text NOT NULL,
  starts_at timestamptz NOT NULL,
  practice_email text NOT NULL
);

ALTER TABLE appointments ENABLE ROW LEVEL SECURITY;
CREATE POLICY own ON appointments TO patient
  USING (patient_id = current_setting('request.jwt.claims', true)::jsonb ->> 'sub');
GRANT SELECT, DELETE ON appointments TO patient;
```

**What follows from it, in the worker.** Made in the editor, or as YAML:

```yaml
worker:
  smtp: { mail: { url: "${SMTP_URL}", from: "clinic@example.com" } }
  targets:
    appointment_cancelled:
      kind: workflow
      queue: default
      on_change: { table: public.appointments, operations: [delete] }
      steps:
        - name: tell_practice
          kind: email
          to: .payload.old.practice_email
          subject: Appointment {{ payload.old.id }} was cancelled
          text: "The appointment on {{ payload.old.starts_at }} was cancelled."
```

**What happens** when patient A, signed in, uses the API that graphpg generated:

| Request of patient A | Answer | Workflow |
| :--- | :--- | :--- |
| `DELETE /rest/appointments/1`, their own | `200` | One run, one email to the practice |
| `DELETE /rest/appointments/2`, of patient B | `404`: for patient A it does not exist | Nothing |

The same holds for GraphQL, for an AI agent with patient A's token, and for any client you add later: the rule is in the database, and what it lets through starts the workflow. Add steps to go on from there: offer the time to the waiting list, wait for an answer, tell a calendar over HTTP.

The example is an illustration. For an application of this kind in full, see [Innovi Care](https://innovi.care), a platform for medical practices and their patients that is built on graphpg.

### Row-Level Security

Policies decide **which changes can happen**, not what the workflow gets to see:

| | Does Row-Level Security apply? |
| :--- | :--- |
| Whether the change happens | **Yes.** A user can only start the workflow with rows that their policies let them write. A refused write starts nothing. |
| What is in the payload | **No.** It is the whole row, also columns that the user may not read. |
| What the steps do | **With [`run_as: user`](#run-with-the-rights-of-the-user).** Otherwise they run as the worker, or as the identity of their connection. |
| Who can start it | Users need no rights on the worker's tables, and so cannot make runs up. |

So when a workflow acts for a user:

- Do not send `.payload.new` on as it is. Pick the fields: `{ id: .payload.new.id, status: .payload.new.status }`.
- Give the steps [the rights of the user](#run-with-the-rights-of-the-user). Where that is not possible, limit what they read with a filter such as `patientId: { eq: $patient }` and `.payload.new.patient_id`, or `.payload.context.user` for whoever made the change.
- Payloads and results are [stored](#what-is-stored), and shown to everybody who can open the [UI](worker-ui.md).

## Run with the rights of the user

With `run_as: user`, the steps of a run can do what the user who caused it can do, and nothing else. `SELECT * FROM appointments` returns the user's appointments, because Row-Level Security applies as it does to their own requests:

```yaml
worker:
  targets:
    appointment_cancelled:
      kind: workflow
      queue: default
      on_change: { table: appointments, operations: [delete] }
      run_as: user                 # for every step that does not say otherwise
      steps:
        - name: mine               # only what the user may see
          kind: graphql
          query: "{ appointments { id startsAt } }"
        - name: next_in_line       # an exception: other people's data
          kind: sql
          run_as: system
          rows: true
          statement: "SELECT id FROM waiting_list ORDER BY since LIMIT 1"
```

The user is the one whose request to graphpg made the change, or called the function that added the job. The job keeps their role and claims, not their token, so a run can wait for days after the token expired. Jobs that an `enqueue` step adds belong to the same user, when the step runs as the user.

| Step | What limits it |
| :--- | :--- |
| `sql`, `graphql` | Row-Level Security and the grants of the role |
| `s3`, `email`, `http` | the [`access` query](#who-may-use-a-connection) of the connection |
| `enqueue` | nothing: it passes the user on |
| the others | they reach nothing outside of the run |

**A step never falls back to more rights.** It fails when no signed-in user led to the run: with a schedule, a run started in the UI, a change made in `psql`, or an [event trigger](events.md) of graphpg. It also fails when the request is older than `worker.users.max_age` (7 days). A replayed run still belongs to its user.

The claims are those of the time of the request. If your policies look up what may change, such as whether an account is blocked, in a table instead of a claim, it counts for runs at once.

### Set it up

1. graphpg gives signed-in users a role: [`auth.roles.authenticated`](authentication.md#configuration).
2. For `sql` steps and `access` queries, the worker's database user can take that role: `GRANT authenticated TO graphpg_worker_login;`
3. For `graphql` steps, the worker has an account of its own at your identity provider, for example a machine user with a client secret in ZITADEL. Its access tokens have to be JWTs for the `audience` of graphpg:

    ```yaml
    # graphpg-worker.yaml
    worker:
      graphql:
        graphpg:
          url: http://graphpg:4000/graphql
          oauth:
            token_url: https://idp.example.com/oauth/v2/token
            client_id: ${WORKER_CLIENT_ID}
            client_secret: ${WORKER_CLIENT_SECRET}
            scope: openid
    ```

    The `token_url` must be `https://` (except on `localhost`), because the worker's secret is sent there.

    ```yaml
    # graphpg.yaml
    auth:
      worker:
        subject: "281472300000000001"   # `sub` of the worker's tokens
    ```

    ```sql
    -- to the database user of graphpg; both use the same database
    GRANT USAGE ON SCHEMA graphpg_worker TO authenticator;
    GRANT EXECUTE ON FUNCTION graphpg_worker.run_session(text) TO authenticator;
    ```

The worker then tells graphpg which run a request belongs to. graphpg checks the worker's token, reads the user's claims from the job, and applies them with the role that every user has. It refuses once the run is over. So nobody needs a key that can sign in as anyone, and whoever steals the worker's token can only act for users who have a run at that moment.

### Who may use a connection

A bucket or a mail server knows nothing of your users. `access` is a query that says what they may do, run with the rights of the user. `$1` is what they want to use and `$2` how:

```yaml
worker:
  s3:
    documents:
      # …
      access: "SELECT EXISTS (SELECT 1 FROM files WHERE key = $1)"
  smtp:
    mail:
      # …
      access: "SELECT $2 = 'send' AND EXISTS (SELECT 1 FROM patients WHERE email = $1)"
```

| Connection | `$1` | `$2` |
| :--- | :--- | :--- |
| `s3` | the key | `get` (also `import`), `put` (also `export` and `presign_put`), `delete`, `presign`, or `list` for each object found: a list only has those that are allowed |
| `smtp` | the address of each recipient | `send` |
| `http` | the whole address | `GET`, `POST`, … |

- Give each user a folder without a table: `SELECT starts_with($1, current_setting('request.jwt.claims')::jsonb ->> 'sub' || '/')`.
- To store a new file, add its row first, or allow `put` by folder.
- Without `access`, a step with `run_as: user` cannot use the connection. Steps that run as the system do not ask.

### Buckets with single sign-on

The worker can do without keys for the storage. It signs in at your identity provider, as the user or with its own account, and trades the token for keys that work for one file and end after an hour. `user_bucket` gives each customer a bucket of their own:

```yaml
worker:
  s3:
    customers:
      endpoint: https://s3.example.com
      user_bucket: "SELECT 'files-' || (current_setting('request.jwt.claims')::jsonb ->> 'org')"
      access: "SELECT $1 LIKE 'exports/%'"
      sign_in: { … }
```

[Files with the rights of the user](worker-user-storage.md) shows the whole setup, which providers and storages work, and an example to run. Steps that run as the system use `bucket`, not `user_bucket`.

### What it does not do

- **It limits what a workflow does by mistake, or with bad input. It does not limit who controls the worker.** The worker's database user and its secrets can do what they could before, so give that user no more rights than it needs.
- The payload of a change is still the whole row.
- A user can still do harm within their own rights, such as send a wrong email. Let a [`wait`](#order-branches-and-waiting) step ask first, above all when an AI agent makes the request.

## Order, branches and waiting

Without `needs`, a step starts after the one above it. With `needs`, a workflow is a graph:

```yaml
      steps:
        - { name: order, kind: graphql, query: "…", variables: "{ id: .payload.id }" }
        - { name: large, kind: if, condition: ".steps.order.orderById.total > 1000" }
        - { name: approval, kind: wait, needs: [large.yes], signal: '"approved:\(.payload.id)"', timeout: 3d }
        - { name: ship, kind: http, needs: [large.no, approval.received], url: https://shop.example.com/ship }
        - { name: cancel, kind: http, needs: [approval.timeout], url: https://shop.example.com/cancel }
```

- `needs: []` starts at once, `needs: [a, b]` after both. Steps that do not need each other run side by side, up to 8.
- `if` has the exits `yes` and `no`, `wait` has `received` and `timeout`. A step runs when at least one of its `needs` leads to it, and gets `null` for the results of steps that did not run.
- A step sees the results of the steps before it, not of those beside it.
- `delay` and `wait` take no worker: the run goes back to the queue and continues later, also after a restart. That does not count as an attempt, and the `timeout` of the queue starts again.
- There are no loops. For each item of a list, `enqueue` a run of another workflow.

A `wait` step ends when somebody sends its signal: in SQL, in the transaction of your change, over HTTP, or with the button in the UI.

```sql
SELECT graphpg_worker.signal('approved:42', '{"by": "ann"}');
```

```bash
curl https://jobs.example.com/api/v1/graphpg/signals/approved:42 \
  -H "authorization: Bearer $BOARD_BEARER_TOKEN" -H 'content-type: application/json' \
  -d '{"payload": {"by": "ann"}}'
```

A signal may come up to 7 days before the run waits for it. It reaches every run that waits for that name, so put an id in it.

## Steps

| `kind` | Does | Fields | Result |
| :--- | :--- | :--- | :--- |
| `parse` | reads a text | `from`, `format` | the text as JSON |
| `map` | reshapes data | `expression` | the value of the expression |
| `graphql` | runs a query or mutation of graphpg or another GraphQL API | `query`, `variables`, `endpoint` (when `worker.graphql` has several) | `data` of the answer |
| `http` | calls an HTTP API | `method` (`POST`), `url`, or `link` for an address that another step got; `connection` (in `worker.http`), `params`, `headers`, `body`, `response` (`auto`, `text`, `base64`), `timeout` (`30s`) | `{ status, body }` |
| `s3` | works on a bucket of S3 or a compatible storage | `operation` (`get`, `put`, `delete`, `list`, `presign` and `presign_put` for links, `export` and `import` for [rows](#export-and-import-rows)), `key`, `connection`, `as` (`auto`, `text`, `base64`), `content` and `content_type` for `put`, `expires` (`15m`) for links | `get`: `{ key, size, content_type, content }`; `list`: `{ objects, truncated }`, up to 10,000; `presign`, `presign_put`: `{ key, url, expires_at }`; `export`: `{ key, rows, size }`; `import`: `{ key, rows, affected }` |
| `rust` | calls a [function of your own worker program](worker-jobs.md#functions-in-workflows) | `function`, `input` (the payload when missing) | what the function returns |
| `email` | sends an email over SMTP | `to`, `subject`, `text`, `html`, `cc`, `reply_to`, `attachments` (a list of `{ name, content, type, base64 }`), `connection` | `{ message_id, recipients }` |
| `sql` | runs a statement on the worker's database | `statement`, `params` (bound as `$1`, jsonb), `role`, `statement_timeout`, `rows` | `{ affected }`, or the list of rows with `rows: true` |
| `enqueue` | adds a job for each item of a list | `target`, `payloads` | `{ jobs }` |
| `if` | chooses a [branch](#order-branches-and-waiting) | `condition` | `true` or `false` |
| `delay` | continues later | `for` (`2h`), or `until`: a time | – |
| `wait` | waits for a [signal](#order-branches-and-waiting) | `signal`: its name, `timeout` (`7d`, at most 366 days) | `{ outcome, payload }`: `received` or `timeout`, and what came with the signal |

`from`, `expression`, `variables`, `input`, `params`, `body`, `payloads`, `condition`, `link`, `key`, `content`, `to`, `cc`, `reply_to`, `attachments`, `until`, `signal` and `when` are [jq](https://jqlang.org/manual/) expressions, run inside the worker by [jaq](https://github.com/01mf02/jaq). Their input is:

An expression that does not end, or that calls itself too often, fails its step with a message. The limit is 1,000,000 steps, or 200,000 if the expression defines functions with arguments. Every round of a loop and every call of your functions is a step.

Memory is limited too: 256 MB for an expression, 64 MB for a single text or list, 8 MB for a text that `fromjson` reads, and 100,000 matches for a regular expression (`gsub`, `scan`, `match`). For larger data, [export and import rows](#export-and-import-rows), which streams them.

```json
{ "payload": {}, "steps": { "message": {}, "purchase": {} }, "job": { "id": "…", "workflow": "import_purchase", "attempt": 1 } }
```

- An expression has exactly one result. Put several in a list: `[.payload.items[] | .id]`.
- `when: .payload.items | length > 0` skips a step unless the expression is neither `false` nor `null`. The result of a skipped step is `null`.
- `params` of `http` fills `{name}` in the path of the `url`, and what is left goes to the query string. Values are encoded.
- For many records in one file, let one workflow parse it and `enqueue` a job for each group of records. Some hundred records in one mutation are much faster than one each.
- The expressions cannot read environment variables, and `graphpg-worker check` finds syntax errors in them.

`subject`, `text` and `html` of an email are templates with the same input, in the syntax of [Jinja](https://docs.rs/minijinja/latest/minijinja/syntax/index.html). Values in `html` are escaped:

```yaml
        - name: send
          kind: email
          to: .payload.email
          subject: "Your order {{ steps.order.orderById.number }}"
          html: |
            <p>Hello {{ payload.name }},</p>
            <ul>{% for line in steps.order.orderById.lines %}<li>{{ line.name }}</li>{% endfor %}</ul>
```

## Export and import rows

`export` stores the rows of a query in a file, and `import` puts the rows of a file into a table. The worker passes them on as they come, so files can be much larger than its memory. The format is CSV, JSON lines or Parquet, by the end of the key (`.csv`, `.jsonl`, `.parquet`) or by `format`.

```yaml
      steps:
        - name: export
          kind: s3
          operation: export
          key: '"exports/orders-" + .payload.month + ".parquet"'
          query: "SELECT * FROM orders WHERE month = $1->>'month' ORDER BY id"
          params: "{month: .payload.month}"
        - name: import
          kind: s3
          operation: import
          key: '"incoming/prices.csv"'
          table: public.prices
```

- **All or nothing.** A file appears once it is complete. An import is one transaction with the result of the step, so its rows are stored once, also when the job is tried again.
- **Give the queue enough time.** The `timeout` of a queue is `30s` by default. A transfer that takes longer is stopped and starts again from the beginning.
- `query` can only read. With `run_as: user` it finds the rows that the user may see, and an import can only add rows that they may add.
- `import` matches columns by name, and a column that the table does not have is an error. Columns that the file does not have get their default.
- To change the rows on the way, or to update existing ones, use `statement` instead of `table`. It runs for each group of up to 1,000 rows, with a list of them as `$1` (jsonb) and `params` as `$2`:

  ```sql
  INSERT INTO prices (sku, price)
  SELECT r->>'sku', (r->>'price')::numeric FROM jsonb_array_elements($1) AS r
  ON CONFLICT (sku) DO UPDATE SET price = excluded.price
  ```

- **CSV** has the names of the columns in the first line. An empty field is `NULL`, also with quotes around it.
- **Parquet** keeps whole numbers, `float`, `boolean`, dates, times and `bytea` as such, and has the rest as text. That includes `numeric`, to keep all digits: write `price::float8` in the query for a number. Files to import can be compressed with Snappy, Zstandard, gzip or LZ4, with row groups of up to 256 MB.
- A row can have up to 20 MB in CSV and JSON lines. Compressed files such as `.csv.gz` are not read.
- An export of more than 8 MB is sent in parts, and the worker removes them when it fails. If the worker itself crashes, they stay: let a lifecycle rule of the bucket delete incomplete uploads after a day.

To let a person upload a file, give them the link of `presign_put`. Their browser sends the file with `PUT` straight to the storage. The link does not limit the size.

## Connections

What steps connect to, with the secrets, is in the configuration. A step names one, or none when there is only one of its kind:

```yaml
worker:
  graphql:
    graphpg: { url: http://graphpg:4000/graphql, headers: { authorization: "Bearer ${GRAPHPG_TOKEN}" } }
  http:                         # `url` of a step is below this one
    models: { url: http://ollama:11434/api }
  smtp:
    mail: { url: "${SMTP_URL}", from: "Shop <orders@example.com>" }
  s3:
    files:
      endpoint: https://s3.eu-central-1.amazonaws.com
      region: eu-central-1
      bucket: documents
      access_key_id: ${S3_KEY}
      secret_access_key: ${S3_SECRET}
```

- `SMTP_URL` is `smtps://user:password@host:465`, or `smtp://user:password@host:587?tls=required` for STARTTLS.
- Requests of steps follow redirects only on the same server (or from `http://` to `https://` of the same host), so that keys and data do not reach another one. The error names the new address. An `http` step without a connection, headers or body has nothing to protect, and follows anywhere: links to files often need that.
- `graphql.<name>.schema` is a file with the schema (SDL), for the editor when the API does not allow introspection.

## Example: embed new documents

Every ten minutes, one workflow looks for documents without an embedding and starts a run of the other for each. That one reads the file from S3, has a model in [Ollama](https://ollama.com) make the vector, and saves it through graphpg:

```yaml
worker:
  queues:
    default: {}
    embeddings: { concurrency: 2, timeout: 5m }
  targets:
    new_documents:
      kind: workflow
      queue: default
      schedule: { cron: "*/10 * * * *" }
      steps:
        - name: documents
          kind: graphql
          query: |
            { documentConnection(first: 100, filter: { documentEmbedding: { none: {} } }) { nodes { databaseId } } }
        - name: embed
          kind: enqueue
          target: embed_document
          payloads: "[.steps.documents.documentConnection.nodes[] | { id: .databaseId }]"

    embed_document:
      kind: workflow
      queue: embeddings
      inputs: [{ name: id, type: number, required: true }]
      steps:
        - name: document
          kind: graphql
          query: "query ($id: Int!) { documentById(id: $id) { fileKey } }"
          variables: "{ id: .payload.id }"
        - { name: file, kind: s3, operation: get, key: .steps.document.documentById.fileKey, as: text }
        - name: embedding
          kind: http
          connection: models
          url: embed
          body: '{ model: "embeddinggemma", input: .steps.file.content }'
        - name: save
          kind: graphql
          query: |
            mutation ($input: CreateDocumentEmbeddingInput!) {
              createDocumentEmbedding(input: $input, onConflict: { key: PRIMARY_KEY, action: UPDATE }) {
                documentEmbedding { documentId }
              }
            }
          variables: "{ input: { documentId: .payload.id, embedding: .steps.embedding.body.embeddings[0] } }"
```

If an API of yours hands out the links to files, get one with a `graphql` or `http` step, and the file with `{ kind: http, method: GET, link: .steps.link.body.url, response: text }`.

## Formats

| `format.type` | Reads | Options |
| :--- | :--- | :--- |
| `json` | JSON | |
| `csv` | CSV; every row is an object, or a list with `header: false` | `delimiter` (`,`), `header` (`true`) |
| `delimited` | rows split at separators, one inside the other, such as `["\|", "^"]`: lists of lists, with the row's name at index 0 | `separators`, `row_separator` (any line ending), `key_by_first`: an object of the rows by their first field |
| `fixed_width` | lines with columns at fixed positions | `columns: [{ name, start, length }]`, `start` from 1 |
| `xml` | XML: an element is an object with its children, `@attribute` and `#text`, or just its text; repeated elements are a list | `lists`: elements that are a list even when there is one |

All values but those of `json` are texts: use `tonumber` in a `map` step.

## Failures and repeats

- A failed run follows the `retry` of its queue. Errors that would only happen again fail at once: a wrong expression or format, a refused request (`4xx`), invalid input for graphpg, a violated constraint. The database or an API being unavailable, `5xx`, `408` and `429` are tried again.
- **A run continues where it failed.** Requests and statements that succeeded are not repeated. When you replay it, `parse` and `map` steps run again, with the newest version of the workflow. So you can correct an expression and replay the failed runs.
- **A step can still happen twice**, when the worker stops between the request and storing its result. Make requests repeatable: `onConflict` in mutations, and the `idempotency-key` header (the same for every attempt) that `http` steps send. `sql` steps store their result in the transaction of the statement, and `enqueue` never adds a job twice. An email that is sent twice has the same `Message-ID`.
- The `timeout` of the queue is for all steps together.
- A result, and an answer over HTTP, can have up to 10 MB.

## What is stored

The payload and the result of every step are in PostgreSQL, and everyone who may use the board can read them, unless you [encrypt them](worker-jobs.md#encrypted-payloads). They are deleted with the job ([retention](worker-configuration.md)); with `keep_outputs: false`, the results are deleted as soon as the run succeeds. Files read with `s3` (`get`), links made with `presign` and `presign_put`, and `base64` answers of `GET` requests are not stored: a run that continues reads them again when it needs them. Errors in jobs and logs name the step and what went wrong. Their details, which can quote your data, are only stored with the step.

The job also has the role and the claims of the user whose request led to it. They are removed as soon as the job is done; only the user's ID stays, which is what the UI shows. A failed or cancelled job keeps them, so that it can be run again as that user, until `worker.users.max_age` (7 days) has passed.

Steps that run as the system use the account of their GraphQL endpoint, so graphpg sees one user for all of them. Give it just the permissions the workflows need.
