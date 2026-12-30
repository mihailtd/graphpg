#!/bin/sh
# Prints a token of this example for a user: ./token.sh alice
b64() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
body="$(printf '{"alg":"HS256","typ":"JWT"}' | b64).$(printf '{"iss":"https://example.com","aud":"shop","sub":"%s","exp":%s}' "${1:?a user}" $(($(date +%s) + 86400)) | b64)"
printf '%s.%s\n' "$body" "$(printf '%s' "$body" | openssl dgst -sha256 -hmac only-for-this-example-0123456789abcdef -binary | b64)"
