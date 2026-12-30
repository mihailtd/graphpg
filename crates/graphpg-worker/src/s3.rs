//! Files of workflows, in S3 or a storage with its API.

use crate::config::{ContentKind, S3Connection, S3Operation};
use crate::workflow::{decode, send, status_error, StepError, MAX_FILE};
use base64::prelude::{Engine, BASE64_STANDARD};
use chrono::Utc;
use reqwest::{StatusCode, Url};
use rusty_s3::actions::ListObjectsV2;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde_json::{json, Value};
use std::time::Duration;

/// How long a signed request may take to start.
const SIGNED_FOR: Duration = Duration::from_secs(5 * 60);
const TIMEOUT: Duration = Duration::from_secs(120);
const LINK_FOR: Duration = Duration::from_secs(15 * 60);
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

pub(crate) async fn run(
    http: &reqwest::Client,
    connection: &S3Connection,
    operation: Operation<'_>,
) -> Result<Value, StepError> {
    let invalid = |err: String| StepError::abort("the bucket is not configured correctly", err);
    let endpoint = Url::parse(&connection.endpoint).map_err(|err| invalid(err.to_string()))?;
    let style = if connection.path_style {
        UrlStyle::Path
    } else {
        UrlStyle::VirtualHost
    };
    let (name, region) = (connection.bucket.clone(), connection.region.clone());
    let bucket =
        Bucket::new(endpoint, style, name, region).map_err(|err| invalid(err.to_string()))?;
    let credentials = Credentials::new(
        connection.access_key_id.clone(),
        connection.secret_access_key.clone(),
    );
    let (bucket, credentials, key) = (&bucket, Some(&credentials), operation.key);
    if key.is_empty() && operation.operation != S3Operation::List {
        return Err(StepError::abort("`key` is empty", ""));
    }
    // Would be another object, even of another bucket
    if operation.operation != S3Operation::List
        && key
            .split(['/', '\\'])
            .any(|part| part == "." || part == "..")
    {
        return Err(StepError::abort(
            "`key` cannot have `.` or `..` in its path",
            key,
        ));
    }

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
        S3Operation::List => {
            let mut objects = Vec::new();
            let mut next: Option<String> = None;
            for _ in 0..MAX_PAGES {
                let mut action = bucket.list_objects_v2(credentials);
                if !key.is_empty() {
                    action.with_prefix(key);
                }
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

fn check(status: StatusCode, body: &[u8]) -> Result<(), StepError> {
    if status.is_success() {
        return Ok(());
    }
    let body = Value::from(String::from_utf8_lossy(body));
    Err(match status {
        StatusCode::NOT_FOUND => StepError::abort("the object or bucket does not exist", body),
        _ => status_error("the storage", status, &body),
    })
}
