#!/usr/bin/env python3
"""Sets up ZITADEL for the bucket-sso example, through its API. Can be run again.

    ZITADEL_URL=https://auth.example.com ZITADEL_PAT=… ./setup-zitadel.py > .env
    ZITADEL_URL=https://auth.example.com ZITADEL_PAT=… ./setup-zitadel.py --remove

ZITADEL_PAT is a personal access token of an instance owner (IAM_OWNER). The output has secrets.
--remove deletes the three organizations that this made, and leaves impersonation switched on.
"""

import base64
import json
import os
import secrets
import sys
import urllib.error
import urllib.request

URL = os.environ["ZITADEL_URL"].rstrip("/")
PAT = os.environ["ZITADEL_PAT"]


def call(method, path, body=None, org=None, may_fail=()):
    headers = {"authorization": f"Bearer {PAT}", "content-type": "application/json"}
    if org:
        headers["x-zitadel-orgid"] = org
    data = json.dumps(body or {}).encode() if method != "GET" else None
    request = urllib.request.Request(URL + path, data, headers, method=method)
    try:
        with urllib.request.urlopen(request) as answer:
            return json.load(answer)
    except urllib.error.HTTPError as err:
        text = err.read().decode()
        if err.code in may_fail:
            return None
        sys.exit(f"{method} {path}: {err.code} {text}")


def say(text):
    print(text, file=sys.stderr)


def organization(name):
    query = {"queries": [{"nameQuery": {"name": name, "method": "TEXT_QUERY_METHOD_EQUALS"}}]}
    found = call("POST", "/v2/organizations/_search", query).get("result")
    return found[0]["id"] if found else call("POST", "/v2/organizations", {"name": name})["organizationId"]


if sys.argv[1:] == ["--remove"]:
    for name in ("bucket-sso-acme", "bucket-sso-globex", "bucket-sso"):
        query = {"queries": [{"nameQuery": {"name": name, "method": "TEXT_QUERY_METHOD_EQUALS"}}]}
        for found in call("POST", "/v2/organizations/_search", query).get("result", []):
            call("DELETE", "/management/v1/orgs/me", org=found["id"])
            say(f"{name}: deleted")
    sys.exit()


def user(name, org):
    query = {"queries": [{"userNameQuery": {"userName": name, "method": "TEXT_QUERY_METHOD_EQUALS"}}]}
    found = call("POST", "/management/v1/users/_search", query, org).get("result")
    return found[0]["id"] if found else None


def named(path, name, org):
    query = {"queries": [{"nameQuery": {"name": name, "method": "TEXT_QUERY_METHOD_EQUALS"}}]}
    found = call("POST", f"{path}/_search", query, org).get("result")
    return found[0] if found else None


# 1. Allow impersonation, which is off by default. Keep the other settings.
settings = call("GET", "/v2/settings/security")["settings"]
if not settings.get("enableImpersonation"):
    call("PUT", "/v2/settings/security", {**settings, "enableImpersonation": True})
    say("impersonation: switched on")

# 2. Two projects. Their ids are the audiences of tokens: those for the storage are no good for
#    the API, and the other way round.
own = organization("bucket-sso")


def project(name):
    found = named("/management/v1/projects", name, own)
    return found["id"] if found else call("POST", "/management/v1/projects", {"name": name}, own)["id"]


api, storage = project("api"), project("storage")

# 3. The account of the worker, with access tokens that are JWTs
worker = user("graphpg-worker", own)
if not worker:
    account = {
        "userName": "graphpg-worker",
        "name": "graphpg-worker",
        "accessTokenType": "ACCESS_TOKEN_TYPE_JWT",
    }
    worker = call("POST", "/management/v1/users/machine", account, own)["userId"]
secret = call("PUT", f"/management/v1/users/{worker}/secret", {}, own)

# 4. The customers. The worker may act for their users, but not for those of other organizations,
#    and not for administrators.
password = os.environ.get("USER_PASSWORD") or secrets.token_urlsafe(18) + "aA1!"
customers = {}
for name, person in (("bucket-sso-acme", "ann"), ("bucket-sso-globex", "gus")):
    org = organization(name)
    member = {"userId": worker, "roles": ["ORG_END_USER_IMPERSONATOR"]}
    call("POST", "/management/v1/orgs/me/members", member, org, may_fail=(409,))
    of = user(person + "-sso", org)
    if not of:
        human = {
            "username": person + "-sso",
            "organization": {"orgId": org},
            "profile": {"givenName": person.title(), "familyName": "Example"},
            "email": {"email": f"{person}@example.com", "isVerified": True},
            "password": {"password": password, "changeRequired": False},
        }
        of = call("POST", "/v2/users/human", human)["userId"]
    else:
        change = {"newPassword": {"password": password, "changeRequired": False}}
        call("POST", f"/v2/users/{of}/password", change)
    customers[person] = (org, of)

# 5. The application that people sign in to
app = named(f"/management/v1/projects/{api}/apps", "app", own)
if app:
    client = app["oidcConfig"]["clientId"]
else:
    config = {
        "name": "app",
        "redirectUris": ["http://127.0.0.1:9777/callback"],
        "responseTypes": ["OIDC_RESPONSE_TYPE_CODE"],
        "grantTypes": ["OIDC_GRANT_TYPE_AUTHORIZATION_CODE"],
        "appType": "OIDC_APP_TYPE_NATIVE",
        "authMethodType": "OIDC_AUTH_METHOD_TYPE_NONE",
        "accessTokenType": "OIDC_TOKEN_TYPE_JWT",
        "devMode": True,
    }
    client = call("POST", f"/management/v1/projects/{api}/apps/oidc", config, own)["clientId"]

# 6. The application through which the worker exchanges tokens. A service account alone may not.
exchange = named(f"/management/v1/projects/{storage}/apps", "worker-exchange", own)
if exchange:
    path = f"/management/v1/projects/{storage}/apps/{exchange['id']}/oidc_config/_generate_client_secret"
    exchange = {**call("POST", path, {}, own), "clientId": exchange["oidcConfig"]["clientId"]}
else:
    config = {
        "name": "worker-exchange",
        # ZITADEL wants a sign-in next to the token exchange. Nobody signs in to this one.
        "redirectUris": ["https://localhost/unused"],
        "responseTypes": ["OIDC_RESPONSE_TYPE_CODE"],
        "grantTypes": ["OIDC_GRANT_TYPE_AUTHORIZATION_CODE", "OIDC_GRANT_TYPE_TOKEN_EXCHANGE"],
        "appType": "OIDC_APP_TYPE_WEB",
        "authMethodType": "OIDC_AUTH_METHOD_TYPE_BASIC",
        "accessTokenType": "OIDC_TOKEN_TYPE_JWT",
    }
    exchange = call("POST", f"/management/v1/projects/{storage}/apps/oidc", config, own)

for key, value in {
    "ISSUER": URL,
    "API_PROJECT": api,
    "STORAGE_PROJECT": storage,
    "APP_CLIENT_ID": client,
    "WORKER_USER_ID": worker,
    "WORKER_CLIENT_ID": secret["clientId"],
    "WORKER_CLIENT_SECRET": secret["clientSecret"],
    "EXCHANGE_CLIENT_ID": exchange["clientId"],
    "EXCHANGE_CLIENT_SECRET": exchange["clientSecret"],
    "USER_PASSWORD": password,
    "STS_SIGNING_KEY": base64.b64encode(secrets.token_bytes(32)).decode(),
    "ACME_ORG": customers["ann"][0],
    "ANN_ID": customers["ann"][1],
    "GLOBEX_ORG": customers["gus"][0],
    "GUS_ID": customers["gus"][1],
}.items():
    print(f"{key}='{value}'")
say(f"projects {api} and {storage}, worker {worker}, customers {customers}")
