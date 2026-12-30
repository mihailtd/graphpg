# Worker UI (`graphpg-worker`)

The [background worker](worker.md) has a web UI: see what runs, why something failed, run it again, pause what makes trouble, and make [workflows](worker-workflows.md). It is part of the binary, and needs nothing besides PostgreSQL.

![The overview: counts of waiting, running, retrying, failed and paused jobs, and the queues with buttons to replay failed jobs and to pause](../packages/website/src/public/worker/overview.webp)

- [Turn it on](#turn-it-on)
- [The pages](#the-pages)
- [Security and fail-closed startup](#security-and-fail-closed-startup)
- [Logs of all containers](#logs-of-all-containers)
- [API](#api)

## Turn it on

In `--mode dev` it is on, without a login, at <http://127.0.0.1:8081>. In production, turn it on and choose how people sign in:

```yaml
# graphpg-worker.yaml
board:
  enabled: true
  listen: 0.0.0.0:8081          # default: 127.0.0.1:8081, not reachable from outside a container
```

```bash
docker run -d -p 8081:8081 \
  -e DATABASE_URL=postgres://user:pass@host.docker.internal/mydb \
  -e BOARD_USERNAME=ops -e BOARD_PASSWORD="$BOARD_PASSWORD" \
  -v "$PWD/graphpg-worker.yaml:/app/graphpg-worker.yaml:ro" \
  ghcr.io/mihailtd/graphpg-worker:1.11.0 --mode prod
```

| You want | Set |
| :--- | :--- |
| One shared login | [`BOARD_USERNAME` and `BOARD_PASSWORD`](#username-and-password) |
| Your company's sign-in (ZITADEL, Keycloak, Entra ID, …) | [`BOARD_PUBLIC_URL`, `BOARD_OAUTH_ISSUER`, `BOARD_OAUTH_CLIENT_ID`](#single-sign-on-with-oauth--openid-connect) |
| People see everything but do not change workflows | `board.edit_workflows: false` |
| The UI in a container of its own | [`--role board`](worker-deployment.md#several-containers-role), and `--role worker` for the others |

Put it behind HTTPS. All URLs of the page are relative, so a proxy can serve it below a path such as `/jobs/`.

## The pages

| Page | Shows | You can |
| :--- | :--- | :--- |
| **Overview** | how many jobs wait, run, are retried or failed | replay the failed jobs of a queue, pause and resume a queue |
| **Workflows** | [workflows](worker-workflows.md) with their graph, versions and runs | run, edit, duplicate and pause them |
| **Queues**, **Targets** | what is configured, and what is paused | pause and resume: a pause reaches every worker within 2 seconds |
| **Jobs** | every job with its payload, attempts and error; for a run, the result of each step | replay a failed job, cancel one that waits, send the signal it waits for |
| **Schedules** | the last and next run of each schedule | – (those of the configuration file are changed there) |
| **Workers** | the processes and when they last reported | – |
| **A job** | its payload, result and steps, and with [traces](observability.md#the-worker) a *View trace* button and a link to the request that started it | cancel, replay |
| **Logs** | the [logs of all containers](#logs-of-all-containers), also those of one job | search, and filter by level |

## Security and fail-closed startup

- In `--mode dev`, `board.enabled` defaults to `true`.
- In `--mode prod`, `board.enabled` defaults to `false`. Enabling it, or the role `board`, **refuses to start** without a login: at least one of `password`, `oauth`, `bearer_token`, `trusted_header` or `oidc` below `board.auth`.
- With `password` or `oauth`, the page itself is public and shows the sign-in form; it holds no data. All of `/api/` needs a session. With the other methods, the page is protected as well.

### Username and password

![The sign-in page of the worker UI](../packages/website/src/public/worker/sign-in.webp)

Two environment variables are enough:

```bash
BOARD_USERNAME=ops
BOARD_PASSWORD=<a long random password>
```

People sign in on the page; scripts can use HTTP Basic authentication (`curl -u ops:... https://jobs.example.com/api/v1/graphpg/overview`). After a wrong password, further attempts are slowed down to about four a second for everyone together. Serve the board over HTTPS, as the password is sent to it.

### Single sign-on with OAuth / OpenID Connect

The board signs people in itself, without a proxy such as `oauth2-proxy` (authorization code flow with PKCE). It works with any OpenID Connect provider that has a discovery document and signs ID tokens with an asymmetric key: ZITADEL (tested), Keycloak, Auth0, Entra ID and others.

```bash
BOARD_PUBLIC_URL=https://jobs.example.com        # where people open the board
BOARD_OAUTH_ISSUER=https://auth.example.com
BOARD_OAUTH_CLIENT_ID=...
BOARD_OAUTH_CLIENT_SECRET=...                    # leave out for a public client (PKCE only)
```

At the provider, register a web application with the redirect URI `<BOARD_PUBLIC_URL>/auth/callback`. In ZITADEL: *Project → New application → Web*, method *PKCE* (no secret) or *Code*.

> **Everyone who can sign in to that client can use the board**, including its buttons: there are no roles yet. Whoever can change workflows can run any SQL that the worker's database user may run, and send requests with the worker's connections. So treat a sign-in like that user's password, and give the worker [a restricted role](worker-deployment.md#installing-with-a-restricted-role). Limit who that is at the provider, in ZITADEL with *Check authorization on authentication* in the project's settings. Do not use a provider where anyone can make an account, such as Google, without such a limit.

### Sessions

- A session is a signed cookie that lasts `board.auth.session_ttl` (12 hours). Signing out removes it from the browser, but does not sign out at the provider. Someone removed at the provider keeps access until their session ends.
- Without `BOARD_SESSION_SECRET`, a restart signs everyone out. Set it (`openssl rand -hex 32`) to keep sessions, and to the same value when several `board` containers run behind one address.
- To end all sessions at once, change the secret or the password.
- Changes asked for by a page of another site are refused, also with a password, a proxy's sign-in or no sign-in at all.
- Scripts that use a session cookie must send the header `x-graphpg-board: 1` with requests that change something.

The same settings exist in the [configuration file](worker-configuration.md) (`board.public_url`, `board.auth.password`, `board.auth.oauth`); the variables win. Prefer the variables for secrets: `${VAR}` in the file breaks when a value has characters that mean something in YAML.

### Other methods

- **`board.auth.bearer_token`** and **`board.auth.trusted_header`** are for scripts, and for a proxy that signs people in. With `trusted_header`, only that proxy may reach `board.listen`: anyone else could send the header.
- **`board.auth.oidc`** validates asymmetric Bearer JWTs (`RS*`, `PS*`, `ES256/384`, `EdDSA`) via OIDC discovery + JWKS caching, checks `issuer` and `audience`, and optionally enforces `required_claim` (supporting scalar strings, arrays, dot-paths, and role maps such as ZITADEL's `urn:zitadel:iam:org:project:roles`), returning `401` for invalid tokens and `403` when the claim does not match.

## Logs of all containers

![The logs of one job that failed, with the time, level, message and container](../packages/website/src/public/worker/logs.webp)

Every process writes its logs to its output, as before, and also to the table `graphpg_worker.logs`, which the *Logs* page shows. This is for a quick look at the last days. For more, send the logs to a log system, from the containers' output or over OTLP ([observability](observability.md#logs-of-the-worker)).

```yaml
telemetry:
  logs:
    level: info
    store:
      enabled: true             # default
      retention: 7d             # 1h to 30d
      max_size_mb: 500          # over this size, the oldest hours go first
```

PostgreSQL has no indexes that expire rows. The table has one partition for each hour instead, and once a minute a worker drops those that are too old or too much. That takes no `DELETE`, no `VACUUM` and no extension.

- Logs are written in batches, once a second. If PostgreSQL is slow or away, up to 10,000 entries wait in memory and further ones are only in the output. Jobs never wait for logs.
- They hold job ids, targets, times and errors, not payloads. An error of a `sql` or `http` target can quote a value.
- Use the same `store` settings in all containers: each of them applies its own.

## API

The UI uses these endpoints below `/api/v1/graphpg`, which scripts can use too:

- `GET /api/v1/graphpg/overview` — queues with their job counts, workers and pauses; targets; paused flags
- `GET /api/v1/graphpg/jobs?queue=&status=&before=&limit=50` — newest first; `next` in the answer is the `before` of the next page
- `GET /api/v1/graphpg/jobs/{id}` (with `trace` and `origin_trace` when traces are exported), `GET /api/v1/graphpg/schedules`, `GET /api/v1/graphpg/workers`
- `GET`, `PUT` and `DELETE /api/v1/graphpg/workflows/{workflow}` ([as code](worker-workflows.md#in-the-ui-or-as-code)), `GET /api/v1/graphpg/workflows/{workflow}/yaml?version=`
- `POST /api/v1/graphpg/signals/{name}` with `{ "payload": … }`, `POST /api/v1/graphpg/jobs/{id}/cancel`
- `GET /api/v1/graphpg/workflows`, `GET /api/v1/graphpg/workflows/{workflow}/runs?before=`, `POST /api/v1/graphpg/workflows/{workflow}/run` with `{ "payload": …, "key": … }`
- `GET /api/v1/graphpg/logs?level=&job=&search=&before=&limit=200` — `level=warn` includes errors
- `POST /api/v1/graphpg/jobs/{id}/replay`
- `POST /api/v1/graphpg/queues/{queue}/replay?limit=100`
- `GET /api/v1/graphpg/targets/paused`, `POST /api/v1/graphpg/targets/{target}/pause`, `POST /api/v1/graphpg/targets/{target}/resume`
- `GET /api/v1/graphpg/queues/paused`, `POST /api/v1/graphpg/queues/{queue}/pause`, `POST /api/v1/graphpg/queues/{queue}/resume`
- `GET /api/v1/graphpg/flags/paused`, `POST /api/v1/graphpg/flags/{flag}/pause`, `POST /api/v1/graphpg/flags/{flag}/resume`

The JSON API of [`apalis-board`](https://github.com/apalis-dev/apalis-board) is served under `/api/v1/*` as well, with the live log stream at `/api/v1/events`.
