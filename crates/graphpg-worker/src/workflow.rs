//! Workflows: targets made of steps, each of which gets the results of those before it.
//!
//! A run is a job, so queues, retries, pauses, schedules and replays work as for any target. The
//! result of every step is stored (`<schema>.workflow_steps`), and a run that is tried again does
//! not repeat what it did outside of this process. Steps that only compute run again, so that a
//! corrected expression counts when a failed run is replayed.
//!
//! What a step fails with has two parts: a summary for the job and the logs, and the details, which
//! can hold data of the run and are only stored with the step.

use crate::config::{
    GraphqlEndpoint, HttpMethod, QueueConfig, StepAction, StepConfig, TargetConfig, WorkerConfig,
};
use crate::db::{self, quote_ident, JobKeyMode, NewJob};
use crate::executor::ExecutionError;
use crate::jq::Program;
use crate::parse;
use chrono::{DateTime, Utc};
use reqwest::{StatusCode, Url};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sqlx::{AssertSqlSafe, Executor, PgPool, Postgres, Row};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Largest result of a step, and largest answer read over HTTP.
const MAX_OUTPUT: usize = 10 * 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const ENQUEUE_CHUNK: usize = 1000;
/// Errors of graphpg that pass by themselves.
const RETRYABLE_CODES: [&str; 8] = [
    "AUTH_UNAVAILABLE",
    "DATABASE_UNAVAILABLE",
    "INTERNAL_SERVER_ERROR",
    "RATE_LIMITED",
    "SCHEMA_CHANGED",
    "SOURCE_UNAVAILABLE",
    "STALE_VERSION",
    "STATEMENT_TIMEOUT",
];

struct StepError {
    retry: bool,
    summary: String,
    details: String,
}

impl StepError {
    fn abort(summary: impl Into<String>, details: impl ToString) -> Self {
        Self {
            retry: false,
            summary: summary.into(),
            details: details.to_string(),
        }
    }

    fn retry(summary: impl Into<String>, details: impl ToString) -> Self {
        Self {
            retry: true,
            ..Self::abort(summary, details)
        }
    }
}

impl From<sqlx::Error> for StepError {
    fn from(err: sqlx::Error) -> Self {
        let code = err.as_database_error().and_then(|e| e.code());
        match code.as_deref() {
            // What the statement or its data did wrong stays wrong
            Some(code)
                if ["22", "23", "42"]
                    .iter()
                    .any(|class| code.starts_with(class)) =>
            {
                Self::abort(format!("SQL error {code}"), err)
            }
            Some(code) => Self::retry(format!("SQL error {code}"), err),
            None => Self::retry("the database is unavailable", err),
        }
    }
}

struct Step {
    name: String,
    when: Option<Program>,
    action: StepAction,
    /// The expression of the action, and the second one of `http` (`params`, `body`).
    programs: HashMap<&'static str, Program>,
}

impl Step {
    fn new(config: &StepConfig) -> Result<Self, String> {
        let compile = |code: &str| {
            Program::compile(code).map_err(|err| format!("step `{}`: {err}", config.name))
        };
        Ok(Self {
            name: config.name.clone(),
            when: config.when.as_deref().map(compile).transpose()?,
            action: config.action.clone(),
            programs: config
                .action
                .expressions()
                .into_iter()
                .map(|(field, code)| Ok((field, compile(code)?)))
                .collect::<Result<_, String>>()?,
        })
    }

    fn eval(&self, field: &str, context: &Value) -> Result<Option<Value>, StepError> {
        self.programs
            .get(field)
            .map(|program| program.run(context))
            .transpose()
            .map_err(|err| StepError::abort(format!("the expression in `{field}` failed"), err))
    }

    /// The values of all expressions; `None` when the step is skipped.
    fn inputs(&self, context: &Value) -> Result<Option<Inputs>, StepError> {
        if let Some(when) = &self.when {
            let when = when
                .run(context)
                .map_err(|err| StepError::abort("the expression in `when` failed", err))?;
            if matches!(when, Value::Null | Value::Bool(false)) {
                return Ok(None);
            }
        }
        Ok(Some(match &self.action {
            StepAction::Parse { format, .. } => {
                let from = self.eval("from", context)?;
                let Some(Value::String(text)) = from else {
                    return Err(StepError::abort("`from` is not a text", ""));
                };
                Inputs::Result(parse::parse(format, &text).map_err(|err| {
                    StepError::abort("the text does not have the expected format", err)
                })?)
            }
            StepAction::Map { .. } => {
                Inputs::Result(self.eval("expression", context)?.unwrap_or_default())
            }
            StepAction::Graphql { .. } => Inputs::One(self.eval("variables", context)?),
            StepAction::Http { .. } => Inputs::Http {
                params: self.eval("params", context)?,
                body: self.eval("body", context)?,
            },
            StepAction::Sql { .. } => Inputs::One(self.eval("params", context)?),
            StepAction::Enqueue { .. } => Inputs::One(self.eval("payloads", context)?),
        }))
    }
}

/// What the expressions of a step made.
enum Inputs {
    /// The step is done with that.
    Result(Value),
    One(Option<Value>),
    Http {
        params: Option<Value>,
        body: Option<Value>,
    },
}

#[derive(Serialize)]
struct StepRow {
    step: String,
    position: usize,
    status: &'static str,
    output: Option<Value>,
    error: Option<String>,
    started_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
}

struct Workflow {
    steps: Vec<Arc<Step>>,
    keep_outputs: bool,
}

pub struct Workflows {
    pool: PgPool,
    schema: String,
    http: reqwest::Client,
    config: WorkerConfig,
    /// Compiled when the first run needs them.
    compiled: OnceLock<BTreeMap<String, Result<Workflow, String>>>,
}

impl Workflows {
    pub fn new(pool: PgPool, http: reqwest::Client, config: &WorkerConfig) -> Self {
        Self {
            pool,
            schema: config.worker.schema.clone(),
            http,
            config: config.clone(),
            compiled: OnceLock::new(),
        }
    }

    fn workflow(&self, name: &str) -> Result<&Workflow, ExecutionError> {
        self.compiled
            .get_or_init(|| {
                let targets = self.config.worker.targets.iter();
                targets
                    .filter_map(|(name, target)| match target {
                        TargetConfig::Workflow {
                            steps,
                            keep_outputs,
                            ..
                        } => {
                            let steps = steps.iter().map(|s| Step::new(s).map(Arc::new)).collect();
                            let workflow = |steps| Workflow {
                                steps,
                                keep_outputs: *keep_outputs,
                            };
                            Some((name.clone(), Result::map(steps, workflow)))
                        }
                        _ => None,
                    })
                    .collect()
            })
            .get(name)
            .ok_or_else(|| ExecutionError::Abort(format!("`{name}` is not a workflow")))?
            .as_ref()
            .map_err(|err| ExecutionError::Abort(err.clone()))
    }

    /// Runs the steps, apart from those that already had their effect.
    pub async fn run(
        &self,
        name: &str,
        job_id: &str,
        attempt: usize,
        payload: &Value,
    ) -> Result<(), ExecutionError> {
        let workflow = self.workflow(name)?;
        let state_error =
            |err| ExecutionError::Retryable(format!("the state of the run is unavailable: {err}"));
        let mut done = self.start(name, job_id).await.map_err(state_error)?;
        let mut context = Arc::new(json!({
            "payload": payload,
            "steps": {},
            "job": { "id": job_id, "workflow": name, "attempt": attempt },
        }));
        // Results that cost nothing to make again are stored with the next write
        let mut unsaved = Vec::new();

        for (position, step) in workflow.steps.iter().enumerate() {
            let output = match done
                .remove(&step.name)
                .filter(|_| step.action.has_effects())
            {
                Some(output) => output,
                None => {
                    let mut row = StepRow {
                        step: step.name.clone(),
                        position,
                        status: "running",
                        output: None,
                        error: None,
                        started_at: Utc::now(),
                        finished_at: None,
                    };
                    match self
                        .run_step(step, job_id, &context, &mut row, &mut unsaved)
                        .await
                    {
                        Ok(output) => output,
                        Err(err) => {
                            row.status = "failed";
                            row.finished_at = Some(Utc::now());
                            row.error = Some(if err.details.is_empty() {
                                err.summary.clone()
                            } else {
                                format!("{}: {}", err.summary, err.details).replace('\0', "")
                            });
                            unsaved.push(row);
                            if let Err(err) = self.save(&self.pool, job_id, &unsaved).await {
                                tracing::warn!(job_id, error = %err, "the failed step could not be stored");
                            }
                            let message = format!("step `{}`: {}", step.name, err.summary);
                            return Err(if err.retry {
                                ExecutionError::Retryable(message)
                            } else {
                                ExecutionError::Abort(message)
                            });
                        }
                    }
                }
            };
            Arc::make_mut(&mut context)["steps"][&step.name] = output;
        }

        self.save(&self.pool, job_id, &unsaved)
            .await
            .map_err(state_error)?;
        if !workflow.keep_outputs {
            let sql = format!(
                "UPDATE {}.workflow_steps SET output = NULL WHERE job_id = $1",
                quote_ident(&self.schema)
            );
            sqlx::query(AssertSqlSafe(sql))
                .bind(job_id)
                .execute(&self.pool)
                .await
                .map_err(state_error)?;
        }
        Ok(())
    }

    /// Runs one step and stores its result, or leaves it in `unsaved`.
    async fn run_step(
        &self,
        step: &Arc<Step>,
        job_id: &str,
        context: &Arc<Value>,
        row: &mut StepRow,
        unsaved: &mut Vec<StepRow>,
    ) -> Result<Value, StepError> {
        let inputs = {
            // Large documents take a while: not on the threads that serve everything else
            let (step, context) = (step.clone(), context.clone());
            tokio::task::spawn_blocking(move || step.inputs(&context))
                .await
                .map_err(|err| StepError::abort("the expressions crashed", err))??
        };
        let finish = |row: &mut StepRow, status, output: Value| {
            row.status = status;
            row.finished_at = Some(Utc::now());
            row.output = Some(output);
        };
        let started = |row: &StepRow| StepRow {
            step: row.step.clone(),
            position: row.position,
            status: "running",
            output: None,
            error: None,
            started_at: row.started_at,
            finished_at: None,
        };
        let input = match inputs {
            None => {
                finish(row, "skipped", Value::Null);
                unsaved.push(std::mem::replace(row, started(row)));
                return Ok(Value::Null);
            }
            Some(Inputs::Result(output)) => {
                let output = storable(output)?;
                finish(row, "done", output.clone());
                unsaved.push(std::mem::replace(row, started(row)));
                return Ok(output);
            }
            Some(input) => input,
        };

        unsaved.push(started(row));
        self.save(&self.pool, job_id, unsaved).await?;
        unsaved.clear();

        let output = match (&step.action, input) {
            (
                StepAction::Graphql {
                    endpoint, query, ..
                },
                Inputs::One(variables),
            ) => {
                let endpoint = self
                    .config
                    .worker
                    .graphql_endpoint(endpoint.as_deref())
                    .map_err(|err| StepError::abort(err, ""))?;
                self.graphql(endpoint, query, variables).await?
            }
            (
                StepAction::Http {
                    method,
                    url,
                    headers,
                    timeout,
                    ..
                },
                Inputs::Http { params, body },
            ) => {
                let url = request_url(url, params)?;
                let timeout = timeout.map_or(HTTP_TIMEOUT, |t| t.0);
                let key = format!("{job_id}:{}", step.name);
                self.request(*method, url, headers, timeout, &key, body)
                    .await?
            }
            (
                StepAction::Sql {
                    statement,
                    role,
                    statement_timeout,
                    rows,
                    ..
                },
                Inputs::One(params),
            ) => {
                // The result is stored in the transaction of the statement: both happen, or neither
                let mut tx = self.pool.begin().await?;
                if let Some(role) = role {
                    let sql = format!("SET LOCAL ROLE {}", quote_ident(role));
                    sqlx::query(AssertSqlSafe(sql)).execute(&mut *tx).await?;
                }
                if let Some(timeout) = statement_timeout {
                    let sql = format!(
                        "SET LOCAL statement_timeout = '{}ms'",
                        timeout.0.as_millis().max(1)
                    );
                    sqlx::query(AssertSqlSafe(sql)).execute(&mut *tx).await?;
                }
                let params = params.map(sqlx::types::Json);
                let output = if *rows {
                    let statement = statement.trim().trim_end_matches(';');
                    let sql = format!(
                        "WITH result AS ({statement}\n) SELECT coalesce(jsonb_agg(to_jsonb(result)), '[]') FROM result"
                    );
                    let query = sqlx::query_scalar::<_, Value>(AssertSqlSafe(sql));
                    match params {
                        Some(params) => query.bind(params).fetch_one(&mut *tx).await?,
                        None => query.fetch_one(&mut *tx).await?,
                    }
                } else {
                    let query = sqlx::query(AssertSqlSafe(statement.clone()));
                    let result = match params {
                        Some(params) => query.bind(params).execute(&mut *tx).await?,
                        None => query.execute(&mut *tx).await?,
                    };
                    json!({ "affected": result.rows_affected() })
                };
                let output = storable(output)?;
                if role.is_some() {
                    sqlx::query("SET LOCAL ROLE NONE").execute(&mut *tx).await?;
                }
                finish(row, "done", output.clone());
                self.save(&mut *tx, job_id, std::slice::from_ref(row))
                    .await?;
                tx.commit().await?;
                return Ok(output);
            }
            (StepAction::Enqueue { target, .. }, Inputs::One(payloads)) => {
                self.enqueue(job_id, &step.name, target, payloads).await?
            }
            _ => return Err(StepError::abort("the step has the wrong inputs", "")),
        };
        let output = storable(output)?;
        finish(row, "done", output.clone());
        self.save(&self.pool, job_id, std::slice::from_ref(row))
            .await?;
        Ok(output)
    }

    /// Notes the run, and returns the results it already has.
    async fn start(
        &self,
        workflow: &str,
        job_id: &str,
    ) -> Result<HashMap<String, Value>, sqlx::Error> {
        let schema = quote_ident(&self.schema);
        let sql = format!(
            "WITH run AS (
                 INSERT INTO {schema}.workflow_runs (job_id, workflow) VALUES ($1, $2)
                 ON CONFLICT (job_id) DO NOTHING
             )
             SELECT step, output FROM {schema}.workflow_steps
             WHERE job_id = $1 AND status = 'done'"
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(job_id)
            .bind(workflow)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let output: Option<Value> = row.get("output");
                (row.get("step"), output.unwrap_or_default())
            })
            .collect())
    }

    async fn save<'e>(
        &self,
        connection: impl Executor<'e, Database = Postgres>,
        job_id: &str,
        rows: &[StepRow],
    ) -> Result<(), sqlx::Error> {
        if rows.is_empty() {
            return Ok(());
        }
        // A step can be in `rows` twice, as running and as failed: only the last counts
        let sql = format!(
            "INSERT INTO {}.workflow_steps AS s
                 (job_id, step, position, status, output, error, started_at, finished_at)
             SELECT DISTINCT ON (r.value->>'step')
                    $1, r.value->>'step', (r.value->>'position')::int, r.value->>'status',
                    r.value->'output', r.value->>'error',
                    (r.value->>'started_at')::timestamptz, (r.value->>'finished_at')::timestamptz
             FROM jsonb_array_elements($2) WITH ORDINALITY AS r(value, n)
             ORDER BY r.value->>'step', r.n DESC
             ON CONFLICT (job_id, step) DO UPDATE SET
                 position = excluded.position, status = excluded.status, output = excluded.output,
                 error = excluded.error, started_at = excluded.started_at,
                 finished_at = excluded.finished_at,
                 attempts = s.attempts
                     + (excluded.status = 'running' OR s.status <> 'running')::int",
            quote_ident(&self.schema)
        );
        sqlx::query(AssertSqlSafe(sql))
            .bind(job_id)
            .bind(sqlx::types::Json(rows))
            .execute(connection)
            .await?;
        Ok(())
    }

    async fn graphql(
        &self,
        endpoint: &GraphqlEndpoint,
        query: &str,
        variables: Option<Value>,
    ) -> Result<Value, StepError> {
        let mut request = self.http.post(&endpoint.url).timeout(endpoint.timeout.0);
        for (name, value) in &endpoint.headers {
            request = request.header(name, value);
        }
        let body = json!({ "query": query, "variables": variables.unwrap_or_else(|| json!({})) });
        let (status, body) = send(request.json(&body)).await?;
        let mut body = serde_json::from_slice::<Value>(&body).unwrap_or_default();

        let errors = body.get("errors").and_then(Value::as_array);
        if let Some(first) = errors.and_then(|errors| errors.first()) {
            let code = first["extensions"]["code"].as_str();
            let summary = format!(
                "the GraphQL API answered with an error ({})",
                code.map_or_else(|| status.to_string(), str::to_string)
            );
            let details = body["errors"].to_string();
            return Err(
                if retryable(status) || code.is_some_and(|c| RETRYABLE_CODES.contains(&c)) {
                    StepError::retry(summary, details)
                } else {
                    StepError::abort(summary, details)
                },
            );
        }
        if !status.is_success() {
            return Err(status_error("the GraphQL API", status, &body));
        }
        match body.get_mut("data") {
            Some(data) if !data.is_null() => Ok(data.take()),
            _ => Err(StepError::abort(
                "the answer is not from a GraphQL API",
                "it has no `data`",
            )),
        }
    }

    async fn request(
        &self,
        method: HttpMethod,
        url: Url,
        headers: &BTreeMap<String, String>,
        timeout: Duration,
        key: &str,
        body: Option<Value>,
    ) -> Result<Value, StepError> {
        let method = match method {
            HttpMethod::Get => reqwest::Method::GET,
            HttpMethod::Post => reqwest::Method::POST,
            HttpMethod::Put => reqwest::Method::PUT,
            HttpMethod::Patch => reqwest::Method::PATCH,
            HttpMethod::Delete => reqwest::Method::DELETE,
        };
        let mut request = self
            .http
            .request(method, url)
            .timeout(timeout)
            .header("idempotency-key", key);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if let Some(body) = body {
            // A text is sent as it is, with the content type of `headers`
            request = match body {
                Value::String(text) => request.body(text),
                body => request.json(&body),
            };
        }
        let (status, body) = send(request).await?;
        let body = serde_json::from_slice(&body)
            .unwrap_or_else(|_| Value::from(String::from_utf8_lossy(&body)));
        if !status.is_success() {
            return Err(status_error("the server", status, &body));
        }
        Ok(json!({ "status": status.as_u16(), "body": body }))
    }

    async fn enqueue(
        &self,
        job_id: &str,
        step: &str,
        target: &str,
        payloads: Option<Value>,
    ) -> Result<Value, StepError> {
        let payloads = match payloads {
            Some(Value::Array(payloads)) => payloads,
            Some(Value::Null) | None => Vec::new(),
            Some(payload) => vec![payload],
        };
        let queue = self
            .config
            .worker
            .targets
            .get(target)
            .map(TargetConfig::queue)
            .ok_or_else(|| StepError::abort(format!("unknown target `{target}`"), ""))?;
        let max_attempts = self
            .config
            .effective_queues()
            .get(queue)
            .map_or(10, QueueConfig::effective_max_attempts);
        let run_at = Utc::now();
        let count = payloads.len();
        // The same keys when the step runs again: no job is added twice
        let keys: Vec<String> = (0..count)
            .map(|n| format!("workflow:{job_id}:{step}:{n}"))
            .collect();
        let jobs: Vec<NewJob<'_>> = payloads
            .into_iter()
            .zip(&keys)
            .map(|(payload, key)| NewJob {
                queue,
                target,
                payload,
                run_at,
                idempotency_key: Some(key),
                priority: 0,
                max_attempts,
                job_key_mode: JobKeyMode::Dedupe,
                flags: Vec::new(),
            })
            .collect();
        for chunk in jobs.chunks(ENQUEUE_CHUNK) {
            db::enqueue_many_jobs(&self.pool, &self.schema, chunk).await?;
        }
        Ok(json!({ "jobs": count }))
    }
}

fn retryable(status: StatusCode) -> bool {
    status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
}

fn status_error(who: &str, status: StatusCode, body: &Value) -> StepError {
    let summary = format!("{who} answered {status}");
    if retryable(status) {
        StepError::retry(summary, body)
    } else {
        StepError::abort(summary, body)
    }
}

/// The status and body of the answer, of at most [`MAX_OUTPUT`].
async fn send(request: reqwest::RequestBuilder) -> Result<(StatusCode, Vec<u8>), StepError> {
    let failed = |err: reqwest::Error| {
        if err.is_builder() {
            StepError::abort("the request is not valid", err)
        } else {
            StepError::retry("the request failed", err)
        }
    };
    let mut response = request.send().await.map_err(failed)?;
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if body.len() + chunk.len() > MAX_OUTPUT {
            return Err(StepError::abort("the answer is larger than 10 MB", ""));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, body))
}

/// `template` with the `{name}` of its path replaced, and the other `params` as query string.
fn request_url(template: &str, params: Option<Value>) -> Result<Url, StepError> {
    let invalid = |details: String| StepError::abort("the URL cannot be made", details);
    let mut params = match params {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(params)) => params,
        Some(_) => return Err(invalid("`params` is not an object".into())),
    };
    let text = |value: Value| match value {
        Value::String(text) => text,
        value => value.to_string(),
    };
    // Whole segments are set by the URL library, which encodes them: a value cannot leave its place
    let mut url = Url::parse(template).map_err(|err| invalid(err.to_string()))?;
    let path = url.path().replace("%7B", "{").replace("%7D", "}");
    if path.contains('{') {
        let mut segments = Vec::new();
        for segment in path.split('/').skip(1) {
            let mut filled = String::new();
            let mut rest = segment;
            while let Some((before, after)) = rest.split_once('{') {
                let (name, after) = after
                    .split_once('}')
                    .ok_or_else(|| invalid("a `{` is not closed".into()))?;
                let value = params
                    .remove(name)
                    .filter(|value| !value.is_null())
                    .map(text)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| invalid(format!("`params` has no `{name}`")))?;
                filled.push_str(before);
                filled.push_str(&value);
                rest = after;
            }
            filled.push_str(rest);
            if filled == "." || filled == ".." {
                return Err(invalid("a part of the path is `.` or `..`".into()));
            }
            segments.push(filled);
        }
        url.path_segments_mut()
            .map_err(|()| invalid("it has no path".into()))?
            .clear()
            .extend(segments);
    }
    if !params.is_empty() {
        let mut query = url.query_pairs_mut();
        for (name, value) in params {
            match value {
                Value::Null => {}
                Value::Array(values) => {
                    for value in values {
                        query.append_pair(&name, &text(value));
                    }
                }
                value => {
                    query.append_pair(&name, &text(value));
                }
            }
        }
    }
    Ok(url)
}

/// `value` if it is not too large, without the NUL characters that PostgreSQL cannot store.
fn storable(mut value: Value) -> Result<Value, StepError> {
    fn clean(value: &mut Value) {
        match value {
            Value::String(text) => text.retain(|c| c != '\0'),
            Value::Array(values) => values.iter_mut().for_each(clean),
            Value::Object(map) => {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(key, mut value)| {
                        clean(&mut value);
                        (key.replace('\0', ""), value)
                    })
                    .collect();
            }
            _ => {}
        }
    }
    let text = value.to_string();
    if text.len() > MAX_OUTPUT {
        return Err(StepError::abort("the result is larger than 10 MB", ""));
    }
    if text.contains("\\u0000") {
        clean(&mut value);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_take_parameters_without_leaving_their_place() {
        let url = |template, params| {
            request_url(template, Some(params))
                .map(|url| url.to_string())
                .map_err(|err| err.details)
        };
        assert_eq!(
            url(
                "https://api.test/v1/orders/{id}/x-{n}?a=1",
                json!({"id": "a/b?c#d %2e", "n": 5, "tag": ["x", "y&z"], "none": null})
            ),
            Ok("https://api.test/v1/orders/a%2Fb%3Fc%23d%20%252e/x-5?a=1&tag=x&tag=y%26z".into())
        );
        for id in [json!(".."), json!("."), json!(""), json!(null)] {
            assert!(url("https://api.test/{id}/x", json!({ "id": id })).is_err());
        }
        assert!(url("https://api.test/{id}", json!({})).is_err());
        assert!(url("https://api.test/", json!([1])).is_err());
    }

    #[test]
    fn results_can_be_stored() {
        let Ok(value) = storable(json!({"a\0": ["b\0c", {"d": "\0"}]})) else {
            panic!("storable");
        };
        assert_eq!(value, json!({"a": ["bc", {"d": ""}]}));
        assert!(storable(json!("x".repeat(MAX_OUTPUT))).is_err());
    }
}
