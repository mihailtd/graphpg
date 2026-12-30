//! Signing in to the board with a browser: a username and password, or an OAuth 2.0 / OpenID
//! Connect provider (authorization code with PKCE).
//!
//! Sessions are signed cookies, so nothing is stored and several `board` processes that share
//! `session_secret` accept each other's.

use crate::auth::{OidcError, OidcVerifier};
use crate::config::{BoardAuthConfig, BoardConfig, OAuthLogin, OidcBoardAuth, PasswordLogin};
use crate::secure_url::SecureUrl;
use axum::http::{header, HeaderMap, HeaderValue};
use base64::prelude::{Engine as _, BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OnceCell, Semaphore};

const SESSION_COOKIE: &str = "graphpg_worker_session";
const FLOW_COOKIE: &str = "graphpg_worker_oauth";
/// How long someone has to sign in at the provider.
const FLOW_TTL: Duration = Duration::from_secs(600);
/// Password checks at a time. A wrong password keeps its place for `WRONG_PASSWORD_DELAY`, which
/// limits guessing to a few attempts a second however many connections are used.
const PASSWORD_CHECKS: usize = 4;
const WRONG_PASSWORD_DELAY: Duration = Duration::from_secs(1);
const PASSWORD_WAIT: Duration = Duration::from_secs(5);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq)]
pub enum PasswordError {
    Wrong,
    /// Too many attempts at the moment.
    Busy,
}

/// Why signing in with the provider failed. The page explains it; the log has the details.
#[derive(Debug, PartialEq, Eq)]
pub enum OAuthError {
    /// The provider, or the person at its page, refused.
    Denied(String),
    /// The answer belongs to no sign-in this browser started in the last minutes.
    Expired,
    Failed(String),
}

impl OAuthError {
    /// The value of `?signin=` that the page turns into a message.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Denied(_) => "denied",
            Self::Expired => "expired",
            Self::Failed(_) => "failed",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Signed<T> {
    exp: i64,
    data: T,
}

/// What must survive the trip to the provider and back.
#[derive(Debug, Serialize, Deserialize)]
struct Flow {
    state: String,
    nonce: String,
    verifier: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    id_token: Option<String>,
    access_token: Option<String>,
}

pub struct Login {
    password: Option<PasswordLogin>,
    oauth: Option<OAuthClient>,
    key: Vec<u8>,
    ttl: Duration,
    https: bool,
    checks: Arc<Semaphore>,
}

impl Login {
    /// `None` when neither a password nor an OAuth provider is configured.
    pub fn new(board: &BoardConfig) -> Option<Self> {
        let auth = board.auth.as_ref()?;
        if auth.password.is_none() && auth.oauth.is_none() {
            return None;
        }
        let public_url = board
            .public_url
            .as_deref()
            .unwrap_or_default()
            .trim_end_matches('/');
        Some(Self {
            password: auth.password.clone(),
            oauth: auth
                .oauth
                .clone()
                .map(|config| OAuthClient::new(config, public_url)),
            key: session_key(auth),
            ttl: auth.session_ttl.0,
            https: public_url.starts_with("https://"),
            checks: Arc::new(Semaphore::new(PASSWORD_CHECKS)),
        })
    }

    pub fn has_password(&self) -> bool {
        self.password.is_some()
    }

    pub fn has_oauth(&self) -> bool {
        self.oauth.is_some()
    }

    pub async fn check_password(
        &self,
        username: &str,
        password: &str,
    ) -> Result<(), PasswordError> {
        let Some(expected) = &self.password else {
            return Err(PasswordError::Wrong);
        };
        let place = tokio::time::timeout(PASSWORD_WAIT, Arc::clone(&self.checks).acquire_owned())
            .await
            .map_err(|_| PasswordError::Busy)?
            .expect("the semaphore is never closed");
        // Both are always compared, so the time taken does not tell which one is wrong
        let name_ok = same(&expected.username, username);
        let password_ok = same(&expected.password, password);
        if name_ok & password_ok {
            return Ok(());
        }
        // In a task of its own: hanging up must not free the place early
        tokio::spawn(async move {
            tokio::time::sleep(WRONG_PASSWORD_DELAY).await;
            drop(place);
        });
        Err(PasswordError::Wrong)
    }

    /// Checks an `Authorization: Basic` header; `None` when there is none.
    pub async fn check_basic(&self, headers: &HeaderMap) -> Option<Result<(), PasswordError>> {
        self.password.as_ref()?;
        let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let (scheme, encoded) = raw.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("basic") {
            return None;
        }
        let decoded = BASE64_STANDARD
            .decode(encoded.trim())
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_default();
        let (username, password) = decoded.split_once(':').unwrap_or_default();
        Some(self.check_password(username, password).await)
    }

    /// The cookie of a new session for `user`.
    pub fn start_session(&self, user: &str, headers: &HeaderMap) -> HeaderValue {
        let value = self.sign(SESSION_COOKIE, &user, self.ttl);
        self.cookie(SESSION_COOKIE, &value, self.ttl, headers)
    }

    pub fn end_session(&self, headers: &HeaderMap) -> HeaderValue {
        self.cookie(SESSION_COOKIE, "", Duration::ZERO, headers)
    }

    /// Who the session cookie of a request belongs to.
    pub fn session_user(&self, headers: &HeaderMap) -> Option<String> {
        self.open(SESSION_COOKIE, read_cookie(headers, SESSION_COOKIE)?)
    }

    /// The provider's page to send the browser to, and the cookie to send along.
    pub async fn start_oauth(
        &self,
        headers: &HeaderMap,
    ) -> Result<(String, HeaderValue), OAuthError> {
        let client = self.oauth_client()?;
        let flow = Flow {
            state: random_token(),
            nonce: random_token(),
            verifier: random_token(),
        };
        let url = client.authorization_url(&flow).await?;
        let value = self.sign(FLOW_COOKIE, &flow, FLOW_TTL);
        Ok((url, self.cookie(FLOW_COOKIE, &value, FLOW_TTL, headers)))
    }

    /// Finishes a sign-in at the provider; answers with the person's name.
    pub async fn finish_oauth(
        &self,
        query: &CallbackQuery,
        headers: &HeaderMap,
    ) -> Result<String, OAuthError> {
        let client = self.oauth_client()?;
        let flow: Flow = read_cookie(headers, FLOW_COOKIE)
            .and_then(|value| self.open(FLOW_COOKIE, value))
            .ok_or(OAuthError::Expired)?;
        if !same(&flow.state, query.state.as_deref().unwrap_or_default()) {
            return Err(OAuthError::Expired);
        }
        if let Some(error) = &query.error {
            let description = query.error_description.as_deref().unwrap_or_default();
            return Err(OAuthError::Denied(format!("{error} {description}")));
        }
        let code = query
            .code
            .as_deref()
            .ok_or_else(|| OAuthError::Failed("the provider sent no code".into()))?;
        client.redeem(code, &flow).await
    }

    pub fn end_oauth(&self, headers: &HeaderMap) -> HeaderValue {
        self.cookie(FLOW_COOKIE, "", Duration::ZERO, headers)
    }

    /// The page to return to from the provider.
    pub fn page_url(&self) -> String {
        match &self.oauth {
            Some(client) => format!("{}/", client.public_url),
            None => "/".into(),
        }
    }

    fn oauth_client(&self) -> Result<&OAuthClient, OAuthError> {
        self.oauth
            .as_ref()
            .ok_or_else(|| OAuthError::Failed("board.auth.oauth is not configured".into()))
    }

    fn cookie(
        &self,
        name: &str,
        value: &str,
        max_age: Duration,
        headers: &HeaderMap,
    ) -> HeaderValue {
        let https = self.https
            || headers
                .get("x-forwarded-proto")
                .is_some_and(|proto| proto.as_bytes().starts_with(b"https"));
        let secure = if https { "; Secure" } else { "" };
        let age = max_age.as_secs();
        HeaderValue::from_str(&format!(
            "{name}={value}; Path=/; Max-Age={age}; HttpOnly; SameSite=Lax{secure}"
        ))
        .expect("cookies are ASCII")
    }

    /// `purpose` is signed too, so one kind of cookie never passes for another.
    fn sign<T: Serialize>(&self, purpose: &str, data: &T, ttl: Duration) -> String {
        let ttl = i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX);
        let exp = chrono::Utc::now().timestamp().saturating_add(ttl);
        let body = serde_json::to_vec(&Signed { exp, data }).expect("serializable");
        let body = BASE64_URL_SAFE_NO_PAD.encode(body);
        let mac = self.mac(purpose, &body).finalize().into_bytes();
        format!("{body}.{}", BASE64_URL_SAFE_NO_PAD.encode(mac))
    }

    fn open<T: DeserializeOwned>(&self, purpose: &str, value: &str) -> Option<T> {
        let (body, mac) = value.split_once('.')?;
        let mac = BASE64_URL_SAFE_NO_PAD.decode(mac).ok()?;
        self.mac(purpose, body).verify_slice(&mac).ok()?;
        let body = BASE64_URL_SAFE_NO_PAD.decode(body).ok()?;
        let signed: Signed<T> = serde_json::from_slice(&body).ok()?;
        (signed.exp > chrono::Utc::now().timestamp()).then_some(signed.data)
    }

    fn mac(&self, purpose: &str, body: &str) -> Hmac<Sha256> {
        let mut mac = hmac(&self.key);
        mac.update(purpose.as_bytes());
        mac.update(b"=");
        mac.update(body.as_bytes());
        mac
    }
}

/// The credentials are part of the key: changing them ends every session.
fn session_key(auth: &BoardAuthConfig) -> Vec<u8> {
    let secret = match &auth.session_secret {
        Some(secret) => secret.clone(),
        None => random_token(),
    };
    let password = auth.password.as_ref().map(|p| (&p.username, &p.password));
    let oauth = auth.oauth.as_ref().map(|o| (&o.issuer, &o.client_id));
    let mut mac = hmac(secret.as_bytes());
    mac.update(&serde_json::to_vec(&(password, oauth)).expect("serializable"));
    mac.finalize().into_bytes().to_vec()
}

fn hmac(key: &[u8]) -> Hmac<Sha256> {
    Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length")
}

/// Compares hashes, so the time taken tells nothing about where or whether lengths differ.
fn same(expected: &str, actual: &str) -> bool {
    let key = random_token();
    let mut mac = hmac(key.as_bytes());
    mac.update(expected.as_bytes());
    let expected = mac.finalize().into_bytes();
    let mut mac = hmac(key.as_bytes());
    mac.update(actual.as_bytes());
    mac.verify_slice(&expected).is_ok()
}

/// 256 random bits in URL-safe characters (43 of them, the least a PKCE verifier may have).
fn random_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the operating system provides random numbers");
    BASE64_URL_SAFE_NO_PAD.encode(bytes)
}

fn read_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value))
}

struct Endpoints {
    authorization: SecureUrl,
    token: SecureUrl,
    userinfo: Option<SecureUrl>,
    /// Whether the client secret goes into the form instead of a Basic header.
    secret_in_form: bool,
}

struct OAuthClient {
    config: OAuthLogin,
    public_url: String,
    verifier: OidcVerifier,
    http: reqwest::Client,
    endpoints: OnceCell<Endpoints>,
}

impl OAuthClient {
    fn new(config: OAuthLogin, public_url: &str) -> Self {
        let verifier = OidcVerifier::new(OidcBoardAuth {
            issuer: config.issuer.clone(),
            audience: vec![config.client_id.clone()],
            jwks_uri: None,
            leeway_seconds: 30,
            required_claim: None,
        });
        Self {
            config,
            public_url: public_url.to_string(),
            verifier,
            // No redirects: the code and the secret go to the token endpoint and nowhere else
            http: reqwest::Client::builder()
                .timeout(HTTP_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(concat!("graphpg-worker/", env!("CARGO_PKG_VERSION")))
                .build()
                .expect("reqwest HTTP client"),
            endpoints: OnceCell::new(),
        }
    }

    fn redirect_uri(&self) -> String {
        format!("{}/auth/callback", self.public_url)
    }

    /// Discovered on first use and kept; tried again after a failure.
    async fn endpoints(&self) -> Result<&Endpoints, OAuthError> {
        self.endpoints
            .get_or_try_init(|| async {
                let metadata = self.verifier.metadata().await?;
                let endpoint = |name: &str| match metadata.get(name).and_then(Value::as_str) {
                    Some(url) => {
                        SecureUrl::parse(url).map_err(|err| format!("`{name}` `{url}` {err}"))
                    }
                    None => Err(format!("the provider announces no `{name}`")),
                };
                let methods = metadata
                    .get("token_endpoint_auth_methods_supported")
                    .and_then(Value::as_array);
                Ok(Endpoints {
                    authorization: endpoint("authorization_endpoint")?,
                    token: endpoint("token_endpoint")?,
                    userinfo: endpoint("userinfo_endpoint").ok(),
                    secret_in_form: methods.is_some_and(|m| {
                        !m.contains(&"client_secret_basic".into())
                            && m.contains(&"client_secret_post".into())
                    }),
                })
            })
            .await
            .map_err(OAuthError::Failed)
    }

    async fn authorization_url(&self, flow: &Flow) -> Result<String, OAuthError> {
        let endpoints = self.endpoints().await?;
        let challenge = BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(flow.verifier.as_bytes()));
        let mut url = reqwest::Url::parse(endpoints.authorization.as_str())
            .map_err(|e| OAuthError::Failed(format!("authorization_endpoint: {e}")))?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.config.client_id)
            .append_pair("redirect_uri", &self.redirect_uri())
            .append_pair("scope", &self.config.scopes.join(" "))
            .append_pair("state", &flow.state)
            .append_pair("nonce", &flow.nonce)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(url.into())
    }

    /// Exchanges the code for an ID token, checks it, and answers with the person's name.
    async fn redeem(&self, code: &str, flow: &Flow) -> Result<String, OAuthError> {
        let endpoints = self.endpoints().await?;
        let redirect_uri = self.redirect_uri();
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &redirect_uri),
            ("client_id", &self.config.client_id),
            ("code_verifier", &flow.verifier),
        ];
        let mut request = self.http.post(endpoints.token.as_str());
        if let Some(secret) = &self.config.client_secret {
            if endpoints.secret_in_form {
                form.push(("client_secret", secret));
            } else {
                // Both parts are form-encoded first (RFC 6749, section 2.3.1)
                request = request.basic_auth(
                    form_encode(&self.config.client_id),
                    Some(form_encode(secret)),
                );
            }
        }
        let response = request
            .header(header::ACCEPT, "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|e| OAuthError::Failed(format!("token endpoint: {e}")))?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|e| OAuthError::Failed(format!("token endpoint: {e}")))?;
        if !status.is_success() {
            // An OAuth error says what to fix (`invalid_client`); it holds no secrets
            let body: Value = serde_json::from_slice(&body).unwrap_or_default();
            return Err(OAuthError::Failed(format!(
                "token endpoint: HTTP {status}, error {}, {}",
                body["error"], body["error_description"]
            )));
        }
        let tokens: TokenResponse = serde_json::from_slice(&body)
            .map_err(|_| OAuthError::Failed("token endpoint: not a token response".into()))?;
        let id_token = tokens.id_token.ok_or_else(|| {
            OAuthError::Failed("no ID token: board.auth.oauth.scopes needs `openid`".into())
        })?;
        let claims = self
            .verifier
            .verify_token(&id_token)
            .await
            .map_err(|e| match e {
                OidcError::Unauthenticated(m)
                | OidcError::Forbidden(m)
                | OidcError::Unavailable(m) => OAuthError::Failed(format!("ID token: {m}")),
            })?;
        let subject = check_claims(&claims, &flow.nonce, &self.config.client_id)?;
        if let Some(name) = display_name(&claims) {
            return Ok(name);
        }
        // Some providers (ZITADEL by default) keep names out of the ID token
        let profile = match (&endpoints.userinfo, &tokens.access_token) {
            (Some(url), Some(token)) => self.userinfo(url, token).await,
            _ => None,
        };
        Ok(profile
            .filter(|p| p.get("sub").and_then(Value::as_str) == Some(subject.as_str()))
            .and_then(|p| display_name(&p))
            .unwrap_or(subject))
    }

    async fn userinfo(&self, url: &SecureUrl, token: &str) -> Option<Map<String, Value>> {
        let response = self
            .http
            .get(url.as_str())
            .bearer_auth(token)
            .send()
            .await
            .ok()?;
        response.error_for_status().ok()?.json().await.ok()
    }
}

/// Checks what a signature, issuer and audience leave open; answers with the subject.
fn check_claims(
    claims: &Map<String, Value>,
    nonce: &str,
    client_id: &str,
) -> Result<String, OAuthError> {
    let text = |name: &str| claims.get(name).and_then(Value::as_str);
    if !same(nonce, text("nonce").unwrap_or_default()) {
        return Err(OAuthError::Failed("ID token: wrong nonce".into()));
    }
    if text("azp").is_some_and(|azp| azp != client_id) {
        return Err(OAuthError::Failed("ID token: for another client".into()));
    }
    match text("sub") {
        Some(subject) if !subject.is_empty() => Ok(subject.to_string()),
        _ => Err(OAuthError::Failed("ID token: no `sub`".into())),
    }
}

fn display_name(claims: &Map<String, Value>) -> Option<String> {
    ["preferred_username", "email", "name"]
        .iter()
        .filter_map(|claim| claims.get(*claim)?.as_str())
        .find(|name| !name.is_empty())
        .map(str::to_string)
}

fn form_encode(value: &str) -> String {
    let mut url = reqwest::Url::parse("http://x").expect("valid URL");
    url.query_pairs_mut().append_key_only(value);
    url.query().unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn login(auth: Value) -> Login {
        let board = json!({ "public_url": "https://jobs.example.com/", "auth": auth });
        Login::new(&serde_json::from_value(board).unwrap()).unwrap()
    }

    fn with_cookie(cookie: &HeaderValue) -> HeaderMap {
        let pair = cookie.to_str().unwrap().split(';').next().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("other=1; {pair}")).unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn sessions_are_signed_and_end_with_the_credentials() {
        let auth = |password: &str| {
            json!({ "session_secret": "s".repeat(32),
                    "password": { "username": "ops", "password": password } })
        };
        let first = login(auth("one"));
        let none = HeaderMap::new();
        let cookie = first.start_session("ops", &none);
        assert!(cookie.to_str().unwrap().ends_with("SameSite=Lax; Secure"));
        let headers = with_cookie(&cookie);
        assert_eq!(first.session_user(&headers).as_deref(), Some("ops"));
        // Another process with the same settings accepts it, one with a new password does not
        assert!(login(auth("one")).session_user(&headers).is_some());
        assert!(login(auth("two")).session_user(&headers).is_none());

        // Neither an old session, nor a changed one, nor another kind of cookie is accepted
        assert!(first
            .open::<String>(
                SESSION_COOKIE,
                &first.sign(SESSION_COOKIE, &"ops", Duration::ZERO)
            )
            .is_none());
        let value = first.sign(SESSION_COOKIE, &"ops", FLOW_TTL);
        assert!(first.open::<String>(FLOW_COOKIE, &value).is_none());
        let (_, mac) = value.split_once('.').unwrap();
        let forged = BASE64_URL_SAFE_NO_PAD.encode(r#"{"exp":99999999999,"data":"root"}"#);
        assert!(first
            .open::<String>(SESSION_COOKIE, &format!("{forged}.{mac}"))
            .is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn password_guessing_is_slowed_down() {
        let (right, wrong) = (random_token(), random_token());
        let login = login(json!({ "password": { "username": "ops", "password": right } }));
        let start = tokio::time::Instant::now();
        for _ in 0..20 {
            assert_eq!(
                login.check_password("ops", &wrong).await,
                Err(PasswordError::Wrong)
            );
        }
        assert!(start.elapsed() >= Duration::from_secs(4), "{start:?}");
        assert_eq!(
            login.check_password("other", &right).await,
            Err(PasswordError::Wrong)
        );
        assert_eq!(login.check_password("ops", &right).await, Ok(()));
    }

    #[test]
    fn id_token_must_answer_this_sign_in() {
        let claims = |value: Value| value.as_object().unwrap().clone();
        let (nonce, other) = (random_token(), random_token());
        let good = claims(json!({ "sub": "1", "nonce": nonce, "azp": "board" }));
        assert_eq!(check_claims(&good, &nonce, "board"), Ok("1".into()));
        assert!(check_claims(&good, &other, "board").is_err());
        assert!(check_claims(&good, &nonce, "other").is_err());
        assert!(check_claims(&claims(json!({ "sub": "1" })), &nonce, "board").is_err());
        assert!(check_claims(&claims(json!({ "nonce": nonce })), &nonce, "board").is_err());
    }

    #[test]
    fn form_encoding_covers_reserved_characters() {
        assert_eq!(form_encode("a:b c&d=é"), "a%3Ab+c%26d%3D%C3%A9");
    }
}
