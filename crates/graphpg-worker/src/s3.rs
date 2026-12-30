//! Files of workflows, in S3 or a storage with its API.

use crate::config::{ContentKind, S3Connection, S3Operation, S3SignIn};
use crate::workflow::{decode, send, status_error, StepError, MAX_FILE};
use base64::prelude::{Engine, BASE64_STANDARD};
use chrono::Utc;
use reqwest::{StatusCode, Url};
use rusty_s3::actions::ListObjectsV2;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde_json::{json, Value};
use std::time::Duration;

/// How long a signed request may take to start.
pub(crate) const SIGNED_FOR: Duration = Duration::from_secs(5 * 60);
pub(crate) const TIMEOUT: Duration = Duration::from_secs(120);
const LINK_FOR: Duration = Duration::from_secs(15 * 60);
/// How long the keys of a sign-in work, unless a link needs more.
const KEYS_FOR: Duration = Duration::from_secs(60 * 60);
/// Who the storage sees when a step runs as the system.
const WORKER: &str = "graphpg-worker";
/// Pages of 1,000 objects.
const MAX_PAGES: usize = 10;

pub(crate) struct Operation<'a> {
    pub operation: S3Operation,
    pub key: &'a str,
    pub content: Option<Value>,
    pub kind: ContentKind,
    pub content_type: Option<&'a str>,
    pub expires: Option<Duration>,
}

/// A bucket, and keys for what a step does with it.
#[derive(Clone)]
pub(crate) struct Store {
    pub http: reqwest::Client,
    pub bucket: Bucket,
    pub credentials: Credentials,
}

impl Store {
    /// `bucket`: that of the user, instead of that of the connection. `user`: whom the step runs as.
    pub async fn open(
        http: &reqwest::Client,
        connection: &S3Connection,
        bucket: Option<&str>,
        user: Option<&str>,
        operation: S3Operation,
        key: &str,
        expires: Option<Duration>,
    ) -> Result<Self, StepError> {
        let invalid = |err: String| StepError::abort("the bucket is not configured correctly", err);
        let name = bucket.unwrap_or(&connection.bucket);
        // The name becomes a part of the address
        let is_name = |c: char| c.is_ascii_alphanumeric() || ['-', '.', '_'].contains(&c);
        if name.is_empty() || !name.chars().all(is_name) || name.starts_with('.') {
            return Err(invalid(format!("`{name}` is not the name of a bucket")));
        }
        if operation != S3Operation::List {
            if key.is_empty() {
                return Err(StepError::abort("`key` is empty", ""));
            }
            // Would be another object, even of another bucket
            if key
                .split(['/', '\\'])
                .any(|part| part == "." || part == "..")
            {
                return Err(StepError::abort(
                    "`key` cannot have `.` or `..` in its path",
                    key,
                ));
            }
        }
        let endpoint = Url::parse(&connection.endpoint).map_err(|err| invalid(err.to_string()))?;
        let style = if connection.path_style {
            UrlStyle::Path
        } else {
            UrlStyle::VirtualHost
        };
        let bucket = Bucket::new(endpoint, style, name.to_string(), connection.region.clone())
            .map_err(|err| invalid(err.to_string()))?;
        let credentials = match &connection.sign_in {
            Some(sign_in) => {
                let policy = policy(sign_in, name, operation, key);
                let life = expires.unwrap_or(KEYS_FOR).max(KEYS_FOR);
                keys(http, sign_in, &policy, user, life).await?
            }
            None => Credentials::new(
                connection.access_key_id.clone(),
                connection.secret_access_key.clone(),
            ),
        };
        Ok(Self {
            http: http.clone(),
            bucket,
            credentials,
        })
    }
}

/// Allows one operation with one object, or to list one folder.
fn policy(sign_in: &S3SignIn, bucket: &str, operation: S3Operation, key: &str) -> String {
    // `aws-cn` and others have names of their own
    let role = sign_in.role_arn.as_deref().unwrap_or_default();
    let partition = role.split(':').nth(1).unwrap_or("aws");
    let bucket = format!("arn:{partition}:s3:::{bucket}");
    // These mean something in a policy
    let key: String = key
        .chars()
        .map(|c| match c {
            '*' | '?' | '$' => format!("${{{c}}}"),
            c => c.to_string(),
        })
        .collect();
    let object = format!("{bucket}/{key}");
    let statement = match operation {
        S3Operation::Get | S3Operation::Import | S3Operation::Presign => {
            json!({ "Effect": "Allow", "Action": ["s3:GetObject"], "Resource": [object] })
        }
        S3Operation::Put | S3Operation::Export | S3Operation::PresignPut => json!({
            "Effect": "Allow",
            "Action": ["s3:PutObject", "s3:AbortMultipartUpload"],
            "Resource": [object]
        }),
        S3Operation::Delete => {
            json!({ "Effect": "Allow", "Action": ["s3:DeleteObject"], "Resource": [object] })
        }
        S3Operation::List => json!({
            "Effect": "Allow",
            "Action": ["s3:ListBucket"],
            "Resource": [bucket],
            "Condition": { "StringEquals": { "s3:prefix": [key] } }
        }),
    };
    let policy = json!({ "Version": "2012-10-17", "Statement": [statement] }).to_string();
    // The service takes only some characters as they are
    let mut ascii = String::with_capacity(policy.len());
    for c in policy.chars() {
        if c.is_ascii() {
            ascii.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                ascii.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    ascii
}

/// Asks the token service for keys.
async fn keys(
    http: &reqwest::Client,
    sign_in: &S3SignIn,
    policy: &str,
    user: Option<&str>,
    life: Duration,
) -> Result<Credentials, StepError> {
    let token = match (user, &sign_in.as_user) {
        (Some(user), Some(as_user)) => {
            crate::oauth::user_token(http, &sign_in.oauth, as_user, user)
                .await
                .map_err(|refused| {
                    let message = "the worker cannot sign in for the storage as the user";
                    if refused.for_good {
                        StepError::abort(message, refused.reason)
                    } else {
                        StepError::retry(message, refused.reason)
                    }
                })?
        }
        _ => crate::oauth::token(http, &sign_in.oauth)
            .await
            .map_err(|err| StepError::retry("the worker cannot sign in for the storage", err))?,
    };
    let who: String = user
        .unwrap_or(WORKER)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "_=,.@-".contains(*c))
        .take(64)
        .collect();
    let life = life.as_secs().to_string();
    let mut form = vec![
        ("Action", "AssumeRoleWithWebIdentity"),
        ("Version", "2011-06-15"),
        // At least two characters
        ("RoleSessionName", if who.len() < 2 { WORKER } else { &who }),
        ("WebIdentityToken", &token),
        ("DurationSeconds", &life),
        ("Policy", policy),
    ];
    if let Some(role) = &sign_in.role_arn {
        form.push(("RoleArn", role));
    }
    let request = http.post(sign_in.url.as_str()).timeout(TIMEOUT).form(&form);
    let (status, _, body) = send(request, MAX_FILE).await?;
    let body = String::from_utf8_lossy(&body);
    if !status.is_success() {
        let body = Value::from(body);
        return Err(status_error("the token service", status, &body));
    }
    let field = |name: &str| {
        let (_, rest) = body.split_once(&format!("<{name}>"))?;
        let (value, _) = rest.split_once(&format!("</{name}>"))?;
        Some(value.trim().to_string()).filter(|value| !value.is_empty())
    };
    match (
        field("AccessKeyId"),
        field("SecretAccessKey"),
        field("SessionToken"),
    ) {
        (Some(id), Some(secret), Some(token)) => Ok(Credentials::new_with_token(id, secret, token)),
        _ => Err(StepError::abort(
            "the token service answered without keys",
            "",
        )),
    }
}

pub(crate) async fn run(store: &Store, operation: Operation<'_>) -> Result<Value, StepError> {
    let Store {
        http,
        bucket,
        credentials,
    } = store;
    let (credentials, key) = (Some(credentials), operation.key);

    match operation.operation {
        S3Operation::Get => {
            let url = bucket.get_object(credentials, key).sign(SIGNED_FOR);
            let (status, headers, body) = send(http.get(url).timeout(TIMEOUT), MAX_FILE).await?;
            check(status, &body)?;
            let kind = headers.get("content-type").and_then(|v| v.to_str().ok());
            Ok(json!({
                "key": key,
                "size": body.len(),
                "content_type": kind,
                "content": decode(operation.kind, body),
            }))
        }
        S3Operation::Put => {
            let content = operation.content.unwrap_or_default();
            let (body, kind) = match content {
                Value::String(text) if operation.kind == ContentKind::Base64 => {
                    let body = BASE64_STANDARD
                        .decode(text)
                        .map_err(|err| StepError::abort("`content` is not base64", err))?;
                    (body, "application/octet-stream")
                }
                Value::String(text) => (text.into_bytes(), "text/plain; charset=utf-8"),
                value => (value.to_string().into_bytes(), "application/json"),
            };
            let size = body.len();
            let url = bucket.put_object(credentials, key).sign(SIGNED_FOR);
            let request = http
                .put(url)
                .timeout(TIMEOUT)
                .header("content-type", operation.content_type.unwrap_or(kind))
                .body(body);
            let (status, _, body) = send(request, MAX_FILE).await?;
            check(status, &body)?;
            Ok(json!({ "key": key, "size": size }))
        }
        S3Operation::Delete => {
            let url = bucket.delete_object(credentials, key).sign(SIGNED_FOR);
            let (status, _, body) = send(http.delete(url).timeout(TIMEOUT), MAX_FILE).await?;
            if status != StatusCode::NOT_FOUND {
                check(status, &body)?;
            }
            Ok(json!({ "key": key }))
        }
        S3Operation::Presign => {
            let time = operation.expires.unwrap_or(LINK_FOR);
            let url = bucket.get_object(credentials, key).sign(time);
            Ok(json!({ "key": key, "url": url.as_str(), "expires_at": Utc::now() + time }))
        }
        S3Operation::PresignPut => {
            let time = operation.expires.unwrap_or(LINK_FOR);
            let url = bucket.put_object(credentials, key).sign(time);
            Ok(json!({ "key": key, "url": url.as_str(), "expires_at": Utc::now() + time }))
        }
        S3Operation::Export | S3Operation::Import => {
            Err(StepError::abort("a transfer needs a transaction", ""))
        }
        S3Operation::List => {
            let mut objects = Vec::new();
            let mut next: Option<String> = None;
            for _ in 0..MAX_PAGES {
                let mut action = bucket.list_objects_v2(credentials);
                // Also an empty one: a sign-in may allow only that
                action.with_prefix(key);
                if let Some(next) = next.take() {
                    action.with_continuation_token(next);
                }
                let request = http.get(action.sign(SIGNED_FOR)).timeout(TIMEOUT);
                let (status, _, body) = send(request, MAX_FILE).await?;
                check(status, &body)?;
                let page = ListObjectsV2::parse_response(&String::from_utf8_lossy(&body))
                    .map_err(|err| StepError::abort("the answer is not from an S3 API", err))?;
                objects.extend(page.contents.into_iter().map(|object| {
                    json!({
                        "key": object.key,
                        "size": object.size,
                        "last_modified": object.last_modified,
                        "etag": object.etag.map(|etag| etag.trim_matches('"').to_string()),
                    })
                }));
                next = page.next_continuation_token;
                if next.is_none() {
                    break;
                }
            }
            Ok(json!({ "objects": objects, "truncated": next.is_some() }))
        }
    }
}

pub(crate) fn check(status: StatusCode, body: &[u8]) -> Result<(), StepError> {
    if status.is_success() {
        return Ok(());
    }
    let body = Value::from(String::from_utf8_lossy(body));
    Err(match status {
        StatusCode::NOT_FOUND => StepError::abort("the object or bucket does not exist", body),
        _ => status_error("the storage", status, &body),
    })
}
