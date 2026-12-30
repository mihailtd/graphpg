# Files with the rights of the user

Two companies, a person in each, and a bucket for each company. [`graphpg-worker`](../../docs/worker.md) exports orders as the person who asked. It has no storage keys: it gets a token of this person from ZITADEL and trades it for keys that work for one file. [The guide](../../docs/worker-user-storage.md) explains each part.

You need Docker with Compose, Python 3, and a ZITADEL that your computer reaches at an `https://` address, with a [personal access token](https://zitadel.com/docs/guides/integrate/service-users/personal-access-token) of an instance owner. Use one for trying things out: the script **switches on impersonation** for the whole instance and makes three organizations, `bucket-sso`, `bucket-sso-acme` and `bucket-sso-globex`.

```bash
export ZITADEL_URL=https://auth.example.com ZITADEL_PAT=…
./setup-zitadel.py > .env
docker compose up -d
```

```bash
set -a; . ./.env; set +a
./test.py
```

The test signs both people in, adds an order, asks for an export, and opens the links. It also tries what must not work. The runs are at <http://localhost:8081>.

- [`setup-zitadel.py`](setup-zitadel.py): projects, the worker's account, its right to impersonate, and the people
- [`iam.json`](iam.json): what SeaweedFS trusts, and who gets into which bucket
- [`schema.sql`](schema.sql): the tables and their Row-Level Security
- [`graphpg-worker.yaml`](graphpg-worker.yaml): the bucket, the sign-in and the workflow

To remove everything:

```bash
docker compose down -v
./setup-zitadel.py --remove
```

Then switch off *Default settings → Security settings → Allow Impersonation* in ZITADEL, if you do not need it.
