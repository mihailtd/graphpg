//! OIDC / JWKS JWT verification for the board and its API.

use crate::config::{OidcBoardAuth, RequiredClaim};
use crate::secure_url::SecureUrl;
use jsonwebtoken::jwk::{Jwk, PublicKeyUse};
use jsonwebtoken::{decode, decode_header, Algorithm, AlgorithmFamily, DecodingKey, Validation};
use serde_json::{Map, Value};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

const ASYMMETRIC: [Algorithm; 9] = [
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];
const KEYS_MAX_AGE: Duration = Duration::from_secs(600);
const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OidcError {
    Unauthenticated(String),
    Forbidden(String),
    Unavailable(String),
}

struct VerifyKey {
    kid: Option<String>,
    alg: Option<Algorithm>,
    family: AlgorithmFamily,
    key: DecodingKey,
}

#[derive(Default)]
struct KeySet {
    keys: Vec<VerifyKey>,
    fetched: Option<Instant>,
}

/// Verifies OAuth 2.0 / OIDC JWT access tokens against an issuer's JWKS.
pub struct OidcVerifier {
    issuer: String,
    audience: Vec<String>,
    configured_jwks_uri: Option<SecureUrl>,
    leeway_seconds: u64,
    required_claim: Option<RequiredClaim>,
    http: reqwest::Client,
    current: RwLock<Arc<KeySet>>,
    refresh_state: tokio::sync::Mutex<(Option<SecureUrl>, Option<Instant>)>,
}

impl OidcVerifier {
    pub fn new(cfg: OidcBoardAuth) -> Self {
        let http = reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() > 10 {
                    attempt.error("too many redirects")
                } else if SecureUrl::parse(attempt.url().as_str()).is_ok() {
                    attempt.follow()
                } else {
                    attempt.error("a redirect to an address without https://")
                }
            }))
            .user_agent(concat!("graphpg-worker/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest HTTP client");
        Self {
            issuer: cfg.issuer,
            audience: cfg.audience,
            configured_jwks_uri: cfg.jwks_uri,
            leeway_seconds: cfg.leeway_seconds,
            required_claim: cfg.required_claim,
            http,
            current: RwLock::new(Arc::new(KeySet::default())),
            refresh_state: tokio::sync::Mutex::new((None, None)),
        }
    }

    /// Validates a Bearer JWT and evaluates `required_claim` if configured.
    pub async fn verify_token(&self, token: &str) -> Result<Map<String, Value>, OidcError> {
        let header = decode_header(token)
            .map_err(|e| OidcError::Unauthenticated(format!("invalid JWT header: {e}")))?;

        if !ASYMMETRIC.contains(&header.alg) {
            return Err(OidcError::Unauthenticated(format!(
                "unsupported JWT algorithm `{:?}`",
                header.alg
            )));
        }

        let key_set = self.get_keys(header.kid.as_deref()).await?;
        let candidates = matching_keys(&key_set.keys, header.kid.as_deref(), header.alg);
        if candidates.is_empty() {
            return Err(OidcError::Unauthenticated(
                "no matching signing key for token".into(),
            ));
        }

        let mut validation = Validation::new(header.alg);
        validation.leeway = self.leeway_seconds;
        validation.set_issuer(&[self.issuer.as_str()]);
        let aud_refs: Vec<&str> = self.audience.iter().map(String::as_str).collect();
        validation.set_audience(&aud_refs);
        validation.validate_exp = true;
        validation.validate_nbf = true;

        let mut last_err = None;
        let mut claims_opt = None;
        for vk in candidates {
            match decode::<Map<String, Value>>(token, &vk.key, &validation) {
                Ok(data) => {
                    claims_opt = Some(data.claims);
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }

        let claims = match claims_opt {
            Some(c) => c,
            None => {
                let msg = last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "invalid signature".into());
                return Err(OidcError::Unauthenticated(msg));
            }
        };

        if let Some(req) = &self.required_claim {
            if !matches_required_claim(&claims, req) {
                return Err(OidcError::Forbidden(format!(
                    "token lacks required claim `{}` containing `{}`",
                    req.path, req.contains
                )));
            }
        }

        Ok(claims)
    }

    async fn get_keys(&self, kid: Option<&str>) -> Result<Arc<KeySet>, OidcError> {
        let current = self.current.read().expect("jwks lock poisoned").clone();
        let fresh = current.fetched.is_some_and(|t| t.elapsed() < KEYS_MAX_AGE);
        let has_kid = match kid {
            Some(k) => current.keys.iter().any(|vk| vk.kid.as_deref() == Some(k)),
            None => !current.keys.is_empty(),
        };
        if fresh && has_kid {
            return Ok(current);
        }

        self.refresh_keys().await?;
        Ok(self.current.read().expect("jwks lock poisoned").clone())
    }

    async fn refresh_keys(&self) -> Result<(), OidcError> {
        let mut state = self.refresh_state.lock().await;
        if state.1.is_some_and(|t| t.elapsed() < MIN_REFRESH_INTERVAL)
            && !self
                .current
                .read()
                .expect("jwks lock poisoned")
                .keys
                .is_empty()
        {
            return Ok(());
        }

        let uri = match (&self.configured_jwks_uri, &state.0) {
            (Some(u), _) | (None, Some(u)) => u.clone(),
            (None, None) => {
                let discovered = self.discover().await.map_err(OidcError::Unavailable)?;
                state.0 = Some(discovered.clone());
                discovered
            }
        };

        let body = self
            .fetch_json(&uri)
            .await
            .map_err(OidcError::Unavailable)?;
        let keys = parse_jwks(&body).map_err(OidcError::Unavailable)?;
        if keys.is_empty() {
            return Err(OidcError::Unavailable(format!(
                "`{uri}` contains no usable asymmetric signing keys"
            )));
        }
        state.1 = Some(Instant::now());
        *self.current.write().expect("jwks lock poisoned") = Arc::new(KeySet {
            keys,
            fetched: Some(Instant::now()),
        });
        Ok(())
    }

    async fn discover(&self) -> Result<SecureUrl, String> {
        let meta = self.metadata().await?;
        let jwks = meta
            .get("jwks_uri")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("`{}` announces no `jwks_uri`", self.issuer))?;
        SecureUrl::parse(jwks).map_err(|err| format!("discovered `jwks_uri` `{jwks}` {err}"))
    }

    /// The issuer's published metadata (OpenID Connect Discovery or RFC 8414).
    pub(crate) async fn metadata(&self) -> Result<Value, String> {
        let issuer_trimmed = self.issuer.trim_end_matches('/');
        let parsed = reqwest::Url::parse(&self.issuer)
            .map_err(|e| format!("invalid issuer URL `{}`: {e}", self.issuer))?;
        let origin = parsed.origin().ascii_serialization();
        let path = parsed.path().trim_end_matches('/');

        let candidates = [
            format!("{issuer_trimmed}/.well-known/openid-configuration"),
            format!("{origin}/.well-known/oauth-authorization-server{path}"),
        ];
        let mut errors = Vec::new();
        for url in candidates {
            let url = SecureUrl::parse(&url).map_err(|err| format!("`{url}` {err}"))?;
            let meta = match self.fetch_json(&url).await {
                Ok(v) => v,
                Err(e) => {
                    errors.push(e);
                    continue;
                }
            };
            if meta.get("issuer").and_then(Value::as_str) != Some(self.issuer.as_str()) {
                return Err(format!("`{url}` issuer does not match `{}`", self.issuer));
            }
            return Ok(meta);
        }
        Err(format!(
            "failed OIDC discovery for `{}`: {}",
            self.issuer,
            errors.join("; ")
        ))
    }

    async fn fetch_json(&self, url: &SecureUrl) -> Result<Value, String> {
        let resp = self
            .http
            .get(url.as_str())
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|e| match e.is_redirect() {
                true => format!("`{url}` redirects to an address without https://, or too often"),
                false => format!("`{url}`: {e}"),
            })?;
        if !resp.status().is_success() {
            return Err(format!("`{url}` returned HTTP {}", resp.status()));
        }
        resp.json::<Value>()
            .await
            .map_err(|e| format!("`{url}` invalid JSON: {e}"))
    }
}

fn matching_keys<'a>(
    keys: &'a [VerifyKey],
    kid: Option<&str>,
    alg: Algorithm,
) -> Vec<&'a VerifyKey> {
    let family = alg.family();
    keys.iter()
        .filter(|vk| {
            let kid_ok = match (kid, vk.kid.as_deref()) {
                (Some(expected), Some(actual)) => expected == actual,
                (Some(_), None) => true,
                (None, _) => true,
            };
            let alg_ok = vk.alg.map(|a| a == alg).unwrap_or(true);
            kid_ok && alg_ok && vk.family == family
        })
        .collect()
}

fn parse_jwks(body: &Value) -> Result<Vec<VerifyKey>, String> {
    let arr = body
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| "JWKS missing `keys` array".to_string())?;
    Ok(arr
        .iter()
        .filter_map(|raw| {
            let jwk: Jwk = serde_json::from_value(raw.clone()).ok()?;
            if matches!(jwk.common.public_key_use, Some(PublicKeyUse::Encryption)) {
                return None;
            }
            let alg = jwk
                .common
                .key_algorithm
                .and_then(|a| Algorithm::try_from(a).ok());
            let key = DecodingKey::from_jwk(&jwk).ok()?;
            let family = key.family();
            if family == AlgorithmFamily::Hmac {
                return None;
            }
            Some(VerifyKey {
                kid: jwk.common.key_id.clone(),
                alg,
                family,
                key,
            })
        })
        .collect())
}

/// Evaluates a required claim against a decoded JWT claims map.
///
/// Supports top-level keys containing dots/colons (like ZITADEL's
/// `urn:zitadel:iam:org:project:roles`) as well as nested dot paths (`app.roles`),
/// matching strings, JSON arrays of strings, or ZITADEL role objects (`{"platform_admin": {...}}`).
pub fn matches_required_claim(claims: &Map<String, Value>, req: &RequiredClaim) -> bool {
    let val = if let Some(direct) = claims.get(&req.path) {
        Some(direct)
    } else {
        let mut cursor: Option<&Value> = None;
        for (idx, seg) in req.path.split('.').enumerate() {
            cursor = if idx == 0 {
                claims.get(seg)
            } else {
                cursor.and_then(|v| v.get(seg))
            };
        }
        cursor
    };

    let Some(val) = val else {
        return false;
    };

    match val {
        Value::String(s) => s == &req.contains,
        Value::Array(arr) => arr
            .iter()
            .any(|item| item.as_str() == Some(req.contains.as_str())),
        Value::Object(map) => map.contains_key(&req.contains),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn keys_never_come_from_an_unencrypted_address() {
        let away = axum::response::Redirect::temporary("http://keys.example.com/");
        let app = axum::Router::new().fallback(move || async move { away });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let verifier = |issuer: &str| {
            OidcVerifier::new(OidcBoardAuth {
                issuer: issuer.into(),
                audience: vec!["a".into()],
                jwks_uri: None,
                leeway_seconds: 30,
                required_claim: None,
            })
        };
        let err = verifier(&issuer).metadata().await.unwrap_err();
        assert!(
            err.contains("redirects to an address without https://"),
            "{err}"
        );
        let err = verifier("http://idp.example.com")
            .metadata()
            .await
            .unwrap_err();
        assert!(err.contains("must use https://"), "{err}");
    }

    #[test]
    fn matches_required_claim_variants() {
        let claims: Map<String, Value> = serde_json::from_value(json!({
            "role": "platform_admin",
            "groups": ["ops", "platform_admin"],
            "urn:zitadel:iam:org:project:roles": {
                "platform_admin": { "org_1": "innovi" }
            },
            "app": { "roles": ["viewer", "platform_admin"] }
        }))
        .unwrap();

        assert!(matches_required_claim(
            &claims,
            &RequiredClaim {
                path: "role".into(),
                contains: "platform_admin".into()
            }
        ));
        assert!(matches_required_claim(
            &claims,
            &RequiredClaim {
                path: "groups".into(),
                contains: "platform_admin".into()
            }
        ));
        assert!(matches_required_claim(
            &claims,
            &RequiredClaim {
                path: "urn:zitadel:iam:org:project:roles".into(),
                contains: "platform_admin".into()
            }
        ));
        assert!(matches_required_claim(
            &claims,
            &RequiredClaim {
                path: "app.roles".into(),
                contains: "platform_admin".into()
            }
        ));
        assert!(!matches_required_claim(
            &claims,
            &RequiredClaim {
                path: "urn:zitadel:iam:org:project:roles".into(),
                contains: "clinic_user".into()
            }
        ));
        assert!(!matches_required_claim(
            &claims,
            &RequiredClaim {
                path: "missing.path".into(),
                contains: "platform_admin".into()
            }
        ));
    }
}
