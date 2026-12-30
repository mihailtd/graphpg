# Files with the rights of the user

A person asks for an export. [`graphpg-worker`](worker.md) reads only the rows that this person may see, and stores the file in the bucket of their company. For that, it gets a token **of this person** from your identity provider and trades it for storage keys. The keys end after an hour and work for one file only.

- **No storage keys to keep, rotate or lose.** The worker's configuration has none.
- **The storage checks the user itself.** With a mistake in your workflow or your SQL, the wrong bucket is still refused.
- **Locked people get nothing.** The provider is asked for each step, also when the job waited for days.

It is part of the worker, like everything else, under MIT or Apache-2.0.

![Your app, an OAuth provider and S3 storage above; graphpg, PostgreSQL and graphpg-worker on your servers below. Numbered arrows show the eight steps, which the list explains](../packages/website/src/public/diagrams/user-storage.svg)

1. Ann signs in, and the app gets a token.
2. The app asks graphpg for an export, with the token.
3. graphpg passes on who Ann is. PostgreSQL saves the change and a job.
4. The worker takes the job.
5. It reads the rows as Ann: only those that Ann may see.
6. It trades its own token for a token of Ann.
7. It trades that for keys to one file, and stores the file.
8. The app opens the file with a link that expires.

## Who checks what

| Step | Who checks | What |
| :--- | :--- | :--- |
| 1 | The OAuth provider | That it is Ann: password, passkey, second factor |
| 2 | graphpg | Signature, issuer, audience and expiry of the token ([authentication](authentication.md)) |
| 3 | PostgreSQL | Row-Level Security: which rows Ann may change |
| 4 | PostgreSQL | The change and its job are one transaction. The job keeps Ann's claims, not the token |
| 5 | PostgreSQL | The same policies again, for what the job reads |
| 5 | The worker | `access`: whether Ann may use this file. `user_bucket`: which bucket is Ann's |
| 6 | The OAuth provider | That the worker may act for Ann, and that Ann is still active |
| 7 | The storage | That it is a token of Ann, and that its own policy lets Ann into this bucket |
| 8 | The storage | That the link is for this file and operation, and has not expired |

The app's token is not stored. It may have expired when the job runs, and it is not meant for the storage.

## Two ways to sign in

| | As the user | As the worker |
| :--- | :--- | :--- |
| Settings | `sign_in` with `as_user` | `sign_in` without it |
| The storage gets | a token of the user | a token of the worker's account |
| Who picks the bucket | the worker, and the storage checks it | the worker alone |
| The worker's account | may impersonate users | needs no such right |
| Providers | [few](#which-providers-work) | nearly all |

Both ask for keys that are limited to one operation on one file. Steps that [run as the system](worker-workflows.md#run-with-the-rights-of-the-user) always sign in as the worker.

## Try it

The [bucket-sso example](../examples/bucket-sso) has all of this page: two companies with a person each, graphpg, the worker, and SeaweedFS as the storage. It needs a ZITADEL of yours, and a script sets that up.

## Set it up

With ZITADEL and SeaweedFS. The [script of the example](../examples/bucket-sso/setup-zitadel.py) does step 1 through the API of ZITADEL.

### 1. The identity provider

In the ZITADEL console:

1. **Allow impersonation:** *Default settings → Security settings → Allow Impersonation*. It is off by default, and applies to the whole instance.
2. **Make a project for the storage**, apart from that of your API. Its id is the audience of the tokens for the storage. So a token that the storage gets is refused by graphpg, and the other way round.
3. **Make a service account for the worker**, with *Access Token Type: JWT*, and generate a client secret.
4. **Let it act for your users:** in each customer's organization, add the account as a manager with the role *Org End User Impersonator* (`ORG_END_USER_IMPERSONATOR`). It works for people without administrator rights. The role `IAM_END_USER_IMPERSONATOR` of the instance is for all organizations at once. Prefer the first.
5. **Make an application in the storage's project** that may exchange tokens: type *Web*, authentication *Basic*, grant types *Authorization Code* and *Token Exchange*, access tokens as *JWT*. ZITADEL does not let the service account exchange tokens without it. It also wants a redirect address, which is never used.

You now have two pairs of an id and a secret: of the service account (`WORKER_…`) and of the application (`EXCHANGE_…`).

The claim with the company of a person comes with the scope `urn:zitadel:iam:user:resourceowner`. Your app asks for it when people sign in, and the worker when it exchanges tokens.

### 2. The storage

The storage has to trust the provider, and needs a role with a policy. In SeaweedFS that is one file, for `weed s3 -iam.config=iam.json`:

```json
{
  "sts": { "tokenDuration": "1h", "maxSessionLength": "12h", "issuer": "seaweedfs-sts", "signingKey": "<32 random bytes, base64>" },
  "providers": [{
    "name": "zitadel", "type": "oidc", "enabled": true,
    "config": {
      "issuer": "https://auth.example.com",
      "clientId": "<id of the storage's project>",
      "jwksUri": "https://auth.example.com/oauth/v2/keys"
    }
  }],
  "policies": [{
    "name": "OwnBucket",
    "document": { "Version": "2012-10-17", "Statement": [{
      "Effect": "Allow",
      "Action": ["s3:GetObject", "s3:PutObject", "s3:DeleteObject", "s3:AbortMultipartUpload", "s3:ListBucket"],
      "Resource": ["arn:aws:s3:::files-<org>", "arn:aws:s3:::files-<org>/*"],
      "Condition": { "StringEquals": { "urn:zitadel:iam:user:resourceowner:id": "<org>" } }
    }] }
  }],
  "roles": [{
    "roleName": "customer-files",
    "roleArn": "arn:aws:iam::000000000000:role/customer-files",
    "attachedPolicies": ["OwnBucket"],
    "trustPolicy": { "Version": "2012-10-17", "Statement": [{
      "Effect": "Allow",
      "Principal": { "Federated": "zitadel" },
      "Action": ["sts:AssumeRoleWithWebIdentity"],
      "Condition": { "StringEquals": { "oidc:client_id": "<EXCHANGE_CLIENT_ID>" } }
    }] }
  }]
}
```

- **The policy has a statement for each customer.** SeaweedFS cannot put a claim with `:` in its name into the name of a bucket, and those of ZITADEL have it. If your provider has a plain claim such as `org`, one statement is enough for all: `"arn:aws:s3:::files-${jwt:org}/*"`.
- **The trust policy lets only the worker in:** its application made the token. A token that your app got is refused, so nobody goes around the worker.
- **SeaweedFS takes each token once.** That fits `as_user`, which gets a new one each time. If steps also sign in as the worker, whose token is used until it expires, add `"jtiReplayProtectionEnabled": false` to the `config` of the provider.
- **Have an administrator with keys**, or SeaweedFS lets everybody in.
- Then make the buckets, `files-<org>`.

### 3. graphpg

It checks the tokens of your app, and gives signed-in people a role:

```yaml
# graphpg.yaml
auth:
  enabled: true
  issuer: https://auth.example.com
  audience: "<id of the API's project>"
  roles: { authenticated: app_user }
```

### 4. The database

A function says which company asks, and the policies use it. A row in `order_exports` is a wish for a file:

```sql
CREATE FUNCTION my_org() RETURNS text LANGUAGE sql STABLE AS $$
  SELECT nullif(current_setting('request.jwt.claims', true), '')::jsonb
         ->> 'urn:zitadel:iam:user:resourceowner:id'
$$;

CREATE TABLE order_exports (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  org text NOT NULL DEFAULT my_org(),
  download_url text
);

ALTER TABLE orders ENABLE ROW LEVEL SECURITY;
ALTER TABLE order_exports ENABLE ROW LEVEL SECURITY;
CREATE POLICY own ON orders USING (org = my_org());
CREATE POLICY own ON order_exports USING (org = my_org());
GRANT SELECT, INSERT ON orders TO app_user;
GRANT SELECT, INSERT, UPDATE ON order_exports TO app_user;

GRANT app_user TO graphpg_worker_login;   -- the database user of the worker
```

### 5. The worker

```yaml
# graphpg-worker.yaml
worker:
  queues: { files: { timeout: 10m } }
  s3:
    customers:
      endpoint: https://s3.example.com
      user_bucket: "SELECT 'files-' || my_org()"
      access: "SELECT $1 LIKE 'exports/%'"
      sign_in:
        url: https://s3.example.com        # the token service of the storage
        role_arn: arn:aws:iam::000000000000:role/customer-files
        oauth:                             # the account of the worker
          token_url: https://auth.example.com/oauth/v2/token
          client_id: ${WORKER_CLIENT_ID}
          client_secret: ${WORKER_CLIENT_SECRET}
          scope: "openid urn:zitadel:iam:org:project:id:<id of the storage's project>:aud"
        as_user:                           # exchanges its token for one of the user
          client_id: "${EXCHANGE_CLIENT_ID}"
          client_secret: ${EXCHANGE_CLIENT_SECRET}
          scope: "openid urn:zitadel:iam:user:resourceowner"
  targets:
    export_orders:
      kind: workflow
      queue: files
      on_change: { table: public.order_exports, operations: [insert] }
      run_as: user
      steps:
        - name: file
          kind: s3
          operation: export
          key: '"exports/orders-\(.payload.new.id).parquet"'
          query: SELECT id, item, price::float8 AS price FROM orders ORDER BY id
        - { name: link, kind: s3, operation: presign, key: .steps.file.key }
        - name: tell
          kind: sql
          statement: UPDATE order_exports SET download_url = $1->>'url' WHERE id = ($1->>'id')::bigint
          params: "{id: .payload.new.id, url: .steps.link.url}"
```

The app adds a row to `order_exports` through graphpg, and reads or [subscribes to](subscriptions.md) it until the link is there. `presign_put` makes a link to upload a file in the same way.

| Setting of `sign_in` | |
| :--- | :--- |
| `url` | The token service. It gets a token, so it must be `https://`, except on `localhost` |
| `role_arn` | The role to take. MinIO and AWS have ids of their own |
| `oauth` | The worker's account: `token_url`, `client_id`, `client_secret`, `scope`. Its access tokens must be JWTs |
| `as_user.client_id`, `client_secret` | The application that exchanges tokens. Leave them out if the worker's account may |
| `as_user.scope`, `audience` | What to ask for the user's token |
| `as_user.subject_token_type` | How the provider calls the id of a user. Default: that of ZITADEL |

### 6. Check it

Try what must fail as well. The example's [test](../examples/bucket-sso/test.py) does the first four:

| Try | Expect |
| :--- | :--- |
| Ann asks for an export | A link into the bucket of Ann's company, with its rows only |
| Read with the upload link, or change the file name in it | `403` from the storage |
| The app's own token at the storage | Refused |
| Gus, of another company, does the same | Another bucket, other rows |
| Lock Gus in ZITADEL, then start a job for Gus | The step fails: `User.NotActive` |
| Put the bucket of another company into `user_bucket` | The step fails: `403` from the storage |

## If it does not work

| Message | Reason |
| :--- | :--- |
| `invalid_client` … `no active client not found` | `as_user` has no `client_id` of an application with the grant type *Token Exchange* |
| `membership not found` | The person is an administrator, or the worker's account is not a manager in their organization |
| `User.NotActive` | The person is locked or deactivated |
| The storage refuses the token | Its `aud` is not the `clientId` of the provider there, it is not a JWT, or the storage cannot reach the keys of the provider |
| `403 AccessDenied` when the file is written | The role's policy does not fit the claims. Decode the token at the `token_url` and compare the names |
| `user_bucket` gives no bucket | The app did not ask for the scope with the company |

## Which providers work

**As the user**, the provider must give out a token for a user *by id*, because the user is not there when the job runs. That is an extension of [token exchange (RFC 8693)](https://www.rfc-editor.org/rfc/rfc8693), and few have it:

| Provider | As the user | As the worker |
| :--- | :--- | :--- |
| **ZITADEL** | ✅ Tested, with 4.23 | ✅ Tested |
| **Auth0** | Should work, not tested: a [custom token exchange](https://auth0.com/docs/authenticate/custom-token-exchange) with an Action that checks the caller and calls `setUserById`. Set `subject_token_type` to the one of your profile. Not in all plans | Should work, with an `audience` for the account |
| **Keycloak** | ❌ Only its old token exchange can, which is [a deprecated preview](https://www.keycloak.org/securing-apps/token-exchange) and has a parameter of its own | ✅ Tested. Add an audience mapper to the client |
| **Okta, authentik** | ❌ Their exchange needs a token of the user | Should work |
| **Microsoft Entra ID** | ❌ Its on-behalf-of flow needs a token of the user | Should work |
| Others with OpenID Connect | Ask for *impersonation* or *token exchange by user id* | Should work, with client credentials and access tokens that are JWTs |

With the others you do not lose much: `user_bucket` still comes from claims that graphpg has checked, and the keys still open one file only. What is missing is the second check, by the storage.

The storage needs `AssumeRoleWithWebIdentity` with a session policy:

| Storage | |
| :--- | :--- |
| **SeaweedFS** | ✅ Tested, with 4.59 |
| **AWS S3** | Should work, not tested. AWS must reach your provider over the internet. Its policies know `sub` and `aud`; other claims only as [session tags](https://docs.aws.amazon.com/IAM/latest/UserGuide/id_session-tags.html) |
| **MinIO** | Should work, not tested. Use a [role policy](https://docs.min.io/community/minio-object-store/administration/identity-access-management/oidc-access-management.html), with variables such as `${jwt:sub}` |
| **Ceph** | Should work, not tested, with its [STS](https://docs.ceph.com/en/latest/radosgw/STS/) |
| Without a token service, such as Cloudflare R2 | ❌ Use keys, with `user_bucket` and `access` |

## What to know about security

- **Protect the worker's secrets.** Whoever has both pairs can get a token for each person that the account may act for, and ZITADEL lets them choose the audience, your API's too. That is why the role is given for each organization, and never for administrators. If this is too much, sign in as the worker.
- **The job says who the user is.** graphpg writes it from the verified token. Whoever can write to the worker's tables, or set `request.user` in SQL, can name somebody else. Give nobody else the worker's database user.
- **The worker does not fall back.** When there is no token for the user, the step fails. It never uses its own token instead.
- **Tokens and keys are not stored**, and are not in logs. Links are not stored in the results of steps either. The example puts them into a table on purpose, where Row-Level Security protects them.
- **ZITADEL writes down who acted.** The token has the worker in its `act` claim, and the storage has the user's id as the name of the session.
- **Keys last an hour**, so a file has to be done by then. Links end with them. For up to 12 hours, set `expires` in the step, and allow the role sessions of that length.
- **A link works for whoever has it.** Keep `expires` short.
