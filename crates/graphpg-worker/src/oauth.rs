//! Access tokens of the worker's own account, for the APIs that its workflows call.

use crate::config::{ClientCredentials, UserToken};
use crate::secure_url::SecureUrl;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Time before its end that a token is replaced.
const MARGIN: Duration = Duration::from_secs(60);
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
struct Answer {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
}

type Key = (SecureUrl, String, String);

/// By provider, account and scope.
static TOKENS: LazyLock<Mutex<HashMap<Key, (String, Instant)>>> = LazyLock::new(Mutex::default);

/// A token that is valid for a while, or why there is none (without secrets).
pub(crate) async fn token(
    http: &reqwest::Client,
    provider: &ClientCredentials,
) -> Result<String, String> {
    let key = (
        provider.token_url.clone(),
        provider.client_id.clone(),
        provider.scope.clone(),
    );
    // Held while asking: steps that run at the same time need one token
    let mut tokens = TOKENS.lock().await;
    if let Some((token, until)) = tokens.get(&key) {
        if *until > Instant::now() {
            return Ok(token.clone());
        }
    }
    let mut form = vec![("grant_type", "client_credentials")];
    if !provider.scope.is_empty() {
        form.push(("scope", &provider.scope));
    }
    let answer = http
        .post(provider.token_url.as_str())
        .timeout(TIMEOUT)
        .basic_auth(&provider.client_id, Some(&provider.client_secret))
        .form(&form)
        .send()
        .await
        .map_err(|err| err.without_url().to_string())?;
    let status = answer.status();
    if !status.is_success() {
        return Err(format!("the provider answered {status}"));
    }
    let answer: Answer = answer
        .json()
        .await
        .map_err(|_| "the provider answered without an access token".to_string())?;
    let life = Duration::from_secs(answer.expires_in.unwrap_or(0)).saturating_sub(MARGIN);
    tokens.insert(key, (answer.access_token.clone(), Instant::now() + life));
    Ok(answer.access_token)
}

/// Why there is no token for a user.
pub(crate) struct Refused {
    /// The provider said no, and would again.
    pub for_good: bool,
    pub reason: String,
}

/// A token of the user, for that of the worker. It is not kept: the provider is asked each time, so
/// a user who is locked there gets none.
pub(crate) async fn user_token(
    http: &reqwest::Client,
    provider: &ClientCredentials,
    user_token: &UserToken,
    user: &str,
) -> Result<String, Refused> {
    let again = |reason: String| Refused {
        for_good: false,
        reason,
    };
    let own = token(http, provider).await.map_err(again)?;
    let mut form = vec![
        (
            "grant_type",
            "urn:ietf:params:oauth:grant-type:token-exchange",
        ),
        ("subject_token", user),
        ("subject_token_type", &user_token.subject_token_type),
        ("actor_token", &own),
        (
            "actor_token_type",
            "urn:ietf:params:oauth:token-type:access_token",
        ),
        // The storage reads it, which it cannot with an opaque one
        (
            "requested_token_type",
            "urn:ietf:params:oauth:token-type:jwt",
        ),
    ];
    if !user_token.scope.is_empty() {
        form.push(("scope", &user_token.scope));
    }
    if let Some(audience) = &user_token.audience {
        form.push(("audience", audience));
    }
    let (id, secret) = match (&user_token.client_id, &user_token.client_secret) {
        (Some(id), Some(secret)) => (id, secret),
        _ => (&provider.client_id, &provider.client_secret),
    };
    let answer = http
        .post(provider.token_url.as_str())
        .timeout(TIMEOUT)
        .basic_auth(id, Some(secret))
        .form(&form)
        .send()
        .await
        .map_err(|err| again(err.without_url().to_string()))?;
    let status = answer.status();
    if !status.is_success() {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Problem {
            error: String,
            error_description: String,
        }
        let problem: Problem = answer.json().await.unwrap_or_default();
        return Err(Refused {
            for_good: status.is_client_error() && status.as_u16() != 429,
            reason: format!(
                "the provider answered {status} {} {}",
                problem.error, problem.error_description
            )
            .trim_end()
            .to_string(),
        });
    }
    let answer: Result<Answer, _> = answer.json().await;
    answer
        .map(|answer| answer.access_token)
        .map_err(|_| again("the provider answered without an access token".into()))
}
