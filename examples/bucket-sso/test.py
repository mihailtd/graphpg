#!/usr/bin/env python3
"""Two people of two companies sign in, ask for an export, and get at their own bucket only.

    set -a; . ./.env; set +a
    ZITADEL_PAT=… ./test.py

ZITADEL_PAT is for an account that takes the place of the sign-in page, where people type their
password. It exists during the test only.
"""

import base64
import hashlib
import json
import os
import secrets
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

E = os.environ
ISSUER, S3 = E["ISSUER"], E.get("S3_URL", "http://localhost:8333")
GRAPHPG = E.get("GRAPHPG_URL", "http://localhost:4000")
CALLBACK = "http://127.0.0.1:9777/callback"


class Stay(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_):
        return None


opener = urllib.request.build_opener(Stay)


def http(method, url, body=None, headers=None):
    request = urllib.request.Request(url, body, headers or {}, method=method)
    try:
        with opener.open(request) as answer:
            return answer.status, answer.headers, answer.read()
    except urllib.error.HTTPError as err:
        return err.code, err.headers, err.read()


def api(method, path, body=None, token=E["ZITADEL_PAT"]):
    headers = {"authorization": f"Bearer {token}", "content-type": "application/json"}
    status, _, text = http(method, ISSUER + path, json.dumps(body).encode() if body else None, headers)
    assert status < 300, (path, status, text)
    return json.loads(text)


def form(url, values):
    status, _, text = http("POST", url, urllib.parse.urlencode(values).encode())
    return status, text.decode()


class LoginClient:
    """An account that may take the place of ZITADEL's sign-in page. It is deleted after the test."""

    def __enter__(self):
        name = f"bucket-sso-test-{secrets.token_hex(4)}"
        self.id = api("POST", "/management/v1/users/machine", {"userName": name, "name": name})["userId"]
        try:
            api("POST", "/admin/v1/members", {"userId": self.id, "roles": ["IAM_LOGIN_CLIENT"]})
            until = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 600))
            path = f"/management/v1/users/{self.id}/pats"
            self.token = api("POST", path, {"expirationDate": until})["token"]
            time.sleep(2)  # ZITADEL applies the role a moment later
        except BaseException:
            self.__exit__()
            raise
        return self

    def __exit__(self, *_):
        api("DELETE", f"/management/v1/users/{self.id}")


def sign_in(name, page):
    """The authorization code flow with PKCE, as an application does it."""
    verifier = secrets.token_urlsafe(48)
    digest = hashlib.sha256(verifier.encode()).digest()
    query = {
        "client_id": E["APP_CLIENT_ID"],
        "redirect_uri": CALLBACK,
        "response_type": "code",
        "scope": f"openid urn:zitadel:iam:user:resourceowner urn:zitadel:iam:org:project:id:{E['API_PROJECT']}:aud",
        "code_challenge": base64.urlsafe_b64encode(digest).rstrip(b"=").decode(),
        "code_challenge_method": "S256",
    }
    login = {"x-zitadel-login-client": page.id}
    _, headers, _ = http("GET", f"{ISSUER}/oauth/v2/authorize?{urllib.parse.urlencode(query)}", None, login)
    asked = urllib.parse.parse_qs(urllib.parse.urlparse(headers["location"]).query)
    request = (asked.get("authRequest") or asked.get("authRequestID"))[0]
    checks = {"user": {"loginName": name}, "password": {"password": E["USER_PASSWORD"]}}
    session = api("POST", "/v2/sessions", {"checks": checks}, page.token)
    session = {"sessionId": session["sessionId"], "sessionToken": session["sessionToken"]}
    back = api("POST", f"/v2/oidc/auth_requests/{request}", {"session": session}, page.token)["callbackUrl"]
    code = urllib.parse.parse_qs(urllib.parse.urlparse(back).query)["code"][0]
    values = {
        "grant_type": "authorization_code",
        "code": code,
        "redirect_uri": CALLBACK,
        "client_id": E["APP_CLIENT_ID"],
        "code_verifier": verifier,
    }
    status, text = form(f"{ISSUER}/oauth/v2/token", values)
    assert status == 200, text
    return json.loads(text)["access_token"]


def graphql(token, query):
    headers = {"authorization": f"Bearer {token}", "content-type": "application/json"}
    _, _, text = http("POST", GRAPHPG + "/graphql", json.dumps({"query": query}).encode(), headers)
    answer = json.loads(text)
    assert "errors" not in answer, answer
    return answer["data"]


def assume(token):
    values = {
        "Action": "AssumeRoleWithWebIdentity",
        "Version": "2011-06-15",
        "RoleArn": "arn:aws:iam::000000000000:role/customer-files",
        "RoleSessionName": "test",
        "WebIdentityToken": token,
    }
    return form(S3 + "/", values)


def say(text):
    print("ok:", text)


with LoginClient() as page:
    tokens = {name: sign_in(name, page) for name in ("ann-sso", "gus-sso")}

for person, org, item in (("ann-sso", E["ACME_ORG"], "anvil"), ("gus-sso", E["GLOBEX_ORG"], "globe")):
    token = tokens[person]
    graphql(token, f'mutation {{ createOrder(input: {{ item: "{item}", price: "12.50" }}) {{ order {{ id }} }} }}')
    made = graphql(token, "mutation { createOrderExport(input: {}) { orderExport { id } } }")
    number = made["createOrderExport"]["orderExport"]["id"]
    for _ in range(100):
        rows = graphql(token, "{ orderExports { id downloadUrl uploadUrl } }")["orderExports"]
        mine = next(row for row in rows if row["id"] == number)
        if mine["uploadUrl"]:
            break
        time.sleep(0.1)
    else:
        sys.exit(f"{person}: no export came, see the worker's logs")
    assert f"/files-{org}/" in mine["downloadUrl"], mine["downloadUrl"]
    status, _, body = http("GET", mine["downloadUrl"])
    assert status == 200 and body[:4] == b"PAR1", status
    other = "globe" if item == "anvil" else "anvil"
    assert item.encode() in body and other.encode() not in body
    say(f"{person} downloads the orders of their company from its bucket")

    status, _, body = http("PUT", mine["uploadUrl"], b"item,price\n")
    assert status == 200, body
    say(f"{person} uploads a file with the link")
    status, _, _ = http("GET", mine["uploadUrl"])
    moved = mine["uploadUrl"].replace("/incoming/", "/exports/")
    assert status == 403 and http("PUT", moved, b"x")[0] == 403
    say("the link does nothing else")

    status, text = assume(token)
    assert status in (400, 403) and "AccessKeyId" not in text, text
    say(f"the storage refuses {person}'s own token: only the worker can exchange one")
