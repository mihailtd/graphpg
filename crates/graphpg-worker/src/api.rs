//! What the worker UI (`packages/worker-ui`) shows: queues, targets, jobs, schedules and workers.
//!
//! Everything comes from PostgreSQL and the configuration, not from this process, so a board that
//! runs no jobs shows the same as a worker does.

use crate::config::{
    normalize_cron, CatchUp, HttpMethod, QueueConfig, StepAction, StepConfig, TargetConfig,
    WorkerConfig, WorkflowDefinition,
};
use crate::db::{self, quote_ident};
use crate::sealing::{self, Sealer};
use crate::store::{self, schedule_name};
use crate::telemetry;
use crate::{editor, schedules};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use cron::Schedule;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, PgPool, Row};
use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;
use std::time::Duration;

const DEFAULT_PAGE: i64 = 50;
const MAX_PAGE: i64 = 200;

#[derive(Debug, Clone, Serialize)]
pub struct Pause {
    pub paused_at: DateTime<Utc>,
    pub reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Overview {
    pub version: &'static str,
    pub role: &'static str,
    /// Whether this process runs jobs (its live log is empty of them otherwise).
    pub runs_jobs: bool,
    /// Whether this process stores its logs, for all to see in the UI.
    pub stores_logs: bool,
    pub queues: Vec<QueueOverview>,
    pub targets: Vec<TargetOverview>,
    pub paused_flags: Vec<db::PausedFlag>,
}

#[derive(Debug, Default, Serialize)]
pub struct QueueOverview {
    pub name: String,
    /// Whether the configuration of this process has the queue (another worker's may instead).
    pub configured: bool,
    /// Jobs each worker process runs at once.
    pub concurrency: Option<usize>,
    /// Workers with a recent heartbeat.
    pub workers: i64,
    pub paused: Option<Pause>,
    /// Number of jobs by status.
    pub jobs: BTreeMap<String, i64>,
}

#[derive(Debug, Serialize)]
pub struct TargetOverview {
    pub name: String,
    pub configured: bool,
    pub kind: Option<&'static str>,
    pub queue: Option<String>,
    pub paused: Option<Pause>,
}

#[derive(Debug, Deserialize, Default)]
pub struct JobsQuery {
    pub queue: Option<String>,
    pub status: Option<String>,
    /// Continue after this job id (`next` of the previous page).
    pub before: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct JobPage {
    pub jobs: Vec<Job>,
    /// `before` of the next page, if there is one.
    pub next: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Job {
    pub id: String,
    pub queue: String,
    pub target: Option<String>,
    pub status: String,
    pub cancelled: bool,
    /// A run of a workflow that goes on at `run_at`, or when it gets a signal.
    pub waiting: bool,
    pub attempts: i32,
    pub max_attempts: i32,
    pub priority: i32,
    pub run_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub done_at: Option<DateTime<Utc>>,
    pub worker: Option<String>,
    pub idempotency_key: Option<String>,
    pub flags: Vec<String>,
    /// Only of a single job.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    pub result: Option<Value>,
    /// Only of a single job: the version of its workflow, if that is one of the database.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<i32>,
    /// Only of a single job of a workflow: the steps that started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<StepRun>>,
    /// Only of a single job: the trace of its run, and that of the request or run that added it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<TraceLink>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_trace: Option<TraceLink>,
    /// Only of a single job: the user whose request led to it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct TraceLink {
    pub id: String,
    /// With `telemetry.traces.url`.
    pub url: Option<String>,
}

fn trace_link(traceparent: &str, config: &WorkerConfig) -> Option<TraceLink> {
    let id = telemetry::recorded_trace_id(traceparent)?;
    let url = config.telemetry.traces.url.as_deref();
    Some(TraceLink {
        id: id.to_string(),
        url: url.map(|url| url.replace("{trace_id}", id)),
    })
}

#[derive(Debug, Serialize)]
pub struct StepRun {
    pub name: String,
    /// `running`, `waiting`, `done`, `skipped`, `not_reached` or `failed`.
    pub status: String,
    pub attempts: i32,
    pub output: Option<Value>,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
pub struct WorkflowOverview {
    pub name: String,
    pub description: Option<String>,
    /// `config`, or `database` for those made in the UI or through the API.
    pub source: &'static str,
    pub version: Option<i32>,
    pub schedule: Option<String>,
    /// The table whose changes start it.
    pub on_change: Option<String>,
    pub queue: String,
    pub paused: bool,
    pub steps: Vec<StepOverview>,
    /// Runs that are still in the database.
    pub runs: i64,
    pub failed: i64,
    pub last_run: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
pub struct StepOverview {
    pub name: String,
    pub kind: &'static str,
    pub when: Option<String>,
    /// What the step works on: a target, a host, a format. Never URLs or headers, which can hold
    /// secrets.
    pub detail: Option<String>,
    /// Its expressions and its query or statement, by field.
    pub code: BTreeMap<&'static str, String>,
}

#[derive(Debug, Serialize)]
pub struct WorkflowRun {
    pub id: String,
    pub status: String,
    pub cancelled: bool,
    pub waiting: bool,
    /// Of workflows of the database.
    pub version: Option<i32>,
    pub attempts: i32,
    pub max_attempts: i32,
    pub run_at: DateTime<Utc>,
    pub started_at: DateTime<Utc>,
    pub done_at: Option<DateTime<Utc>>,
    /// The step it is at, or failed at.
    pub step: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WorkflowRunPage {
    pub runs: Vec<WorkflowRun>,
    pub next: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ScheduleOverview {
    pub name: String,
    pub cron: String,
    pub timezone: String,
    pub target: String,
    pub queue: String,
    pub catch_up: CatchUp,
    pub last_run: Option<DateTime<Utc>>,
    /// The job of `last_run`, until retention deletes it.
    pub last_job: Option<ScheduleJob>,
    pub next_run: Option<DateTime<Utc>>,
    /// The job is still queued on time, and waits: its target or queue is paused.
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScheduleJob {
    pub id: String,
    pub status: String,
}

#[derive(Debug, Serialize)]
pub struct WorkerOverview {
    pub id: String,
    pub queue: String,
    pub last_seen: DateTime<Utc>,
    pub alive: bool,
    pub running: i64,
}

async fn pauses(
    pool: &PgPool,
    schema: &str,
) -> Result<(BTreeMap<String, Pause>, BTreeMap<String, Pause>), sqlx::Error> {
    let queues = db::list_paused_queues(pool, schema).await?;
    let targets = db::list_paused_targets(pool, schema).await?;
    Ok((
        queues
            .into_iter()
            .map(|q| (q.queue, pause(q.paused_at, q.reason)))
            .collect(),
        targets
            .into_iter()
            .map(|t| (t.target, pause(t.paused_at, t.reason)))
            .collect(),
    ))
}

fn pause(paused_at: DateTime<Utc>, reason: Option<String>) -> Pause {
    Pause { paused_at, reason }
}

pub async fn overview(
    pool: &PgPool,
    config: &WorkerConfig,
    dead_after: Duration,
) -> Result<Overview, sqlx::Error> {
    let schema = &config.worker.schema;
    let mut queues: BTreeMap<String, QueueOverview> = config
        .effective_queues()
        .into_iter()
        .map(|(name, queue)| {
            let overview = QueueOverview {
                configured: true,
                concurrency: Some(queue.concurrency),
                ..Default::default()
            };
            (name, overview)
        })
        .collect();
    let (paused_queues, mut paused_targets) = pauses(pool, schema).await?;
    for (name, pause) in paused_queues {
        queues.entry(name).or_default().paused = Some(pause);
    }

    let counts = sqlx::query(AssertSqlSafe(format!(
        "SELECT job_type, {} AS status, count(*) AS total FROM apalis.jobs GROUP BY 1, 2",
        shown_status(schema, "jobs")
    )))
    .fetch_all(pool)
    .await?;
    for row in counts {
        queues
            .entry(row.get("job_type"))
            .or_default()
            .jobs
            .insert(row.get("status"), row.get("total"));
    }
    let workers = sqlx::query(
        "SELECT worker_type, count(*) AS total FROM apalis.workers
         WHERE last_seen > now() - make_interval(secs => $1) GROUP BY worker_type",
    )
    .bind(dead_after.as_secs_f64())
    .fetch_all(pool)
    .await?;
    for row in workers {
        queues.entry(row.get("worker_type")).or_default().workers = row.get("total");
    }

    let mut targets: Vec<TargetOverview> = config
        .worker
        .targets
        .iter()
        .map(|(name, target)| TargetOverview {
            name: name.clone(),
            configured: true,
            kind: Some(match target {
                TargetConfig::Http { .. } => "http",
                TargetConfig::Sql { .. } => "sql",
                TargetConfig::Workflow(_) => "workflow",
                TargetConfig::Rust { .. } => "rust",
            }),
            queue: Some(target.queue().to_string()),
            paused: paused_targets.remove(name),
        })
        .collect();
    for workflow in store::workflows(pool, schema, None).await? {
        if !config.worker.targets.contains_key(&workflow.name) {
            targets.push(TargetOverview {
                configured: true,
                kind: Some("workflow"),
                queue: workflow.definition["queue"].as_str().map(str::to_string),
                paused: paused_targets.remove(&workflow.name),
                name: workflow.name,
            });
        }
    }
    // Paused but not configured here: still listed, so that it can be resumed
    targets.extend(
        paused_targets
            .into_iter()
            .map(|(name, pause)| TargetOverview {
                name,
                configured: false,
                kind: None,
                queue: None,
                paused: Some(pause),
            }),
    );

    Ok(Overview {
        version: env!("CARGO_PKG_VERSION"),
        role: config.worker.role.as_str(),
        runs_jobs: config.worker.role.runs_jobs(),
        stores_logs: config.telemetry.logs.store.enabled,
        queues: queues
            .into_iter()
            .map(|(name, queue)| QueueOverview { name, ..queue })
            .collect(),
        targets,
        paused_flags: db::list_paused_flags(pool, schema).await?,
    })
}

fn job(row: &PgRow, with_payload: bool) -> Job {
    // Another apalis application can share the table, with jobs of any encoding
    let mut envelope: Value =
        serde_json::from_slice(row.get::<&[u8], _>("job")).unwrap_or(Value::Null);
    let result: Option<Value> = row.get("last_result");
    Job {
        id: row.get("id"),
        queue: row.get("job_type"),
        target: envelope["target"].as_str().map(str::to_string),
        status: row.get("status"),
        // What `cancel` stores
        cancelled: result.as_ref().is_some_and(|r| r["Err"] == "cancelled"),
        waiting: row.get("waiting"),
        attempts: row.get("attempts"),
        max_attempts: row.get("max_attempts"),
        priority: row.get::<Option<i32>, _>("priority").unwrap_or(0),
        run_at: row.get("run_at"),
        started_at: row.get("lock_at"),
        done_at: row.get("done_at"),
        worker: row.get("lock_by"),
        idempotency_key: row.get("idempotency_key"),
        flags: envelope["flags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|flag| flag.as_str().map(str::to_string))
            .collect(),
        payload: with_payload
            .then(|| envelope.get_mut("payload").map(Value::take))
            .flatten()
            .map(sealing::shown),
        result,
        version: None,
        steps: None,
        trace: None,
        origin_trace: None,
        user: None,
    }
}

/// Whether the job, in the table called `jobs`, is a run that waits.
fn waiting(schema: &str, jobs: &str) -> String {
    format!(
        "({jobs}.status IN ('Failed', 'Pending') AND {jobs}.attempts < {jobs}.max_attempts AND EXISTS (
            SELECT FROM {}.workflow_steps w WHERE w.job_id = {jobs}.id AND w.status = 'waiting'
        ))",
        quote_ident(schema)
    )
}

/// The status of the job, or `Waiting` for a run that waits: apalis stores that as `Failed`.
pub(crate) fn shown_status(schema: &str, jobs: &str) -> String {
    format!(
        "CASE WHEN {} THEN 'Waiting' ELSE {jobs}.status END",
        waiting(schema, jobs)
    )
}

/// Jobs, newest first: ids are ULIDs, so their order is the order in which jobs were added.
pub async fn jobs(pool: &PgPool, schema: &str, query: &JobsQuery) -> Result<JobPage, sqlx::Error> {
    let limit = query.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let set = |value: &Option<String>| value.clone().filter(|v| !v.is_empty());
    let sql = format!(
        "SELECT id, job_type, job, status, attempts, max_attempts, priority, run_at, lock_at,
                lock_by, done_at, idempotency_key, last_result, {waiting} AS waiting
         FROM apalis.jobs
         WHERE ($1::text IS NULL OR job_type = $1)
           AND ($2::text IS NULL OR {status} = $2)
           AND ($3::text IS NULL OR id < $3)
         ORDER BY id DESC
         LIMIT $4",
        waiting = waiting(schema, "jobs"),
        status = shown_status(schema, "jobs"),
    );
    let rows = sqlx::query(AssertSqlSafe(sql))
        .bind(set(&query.queue))
        .bind(set(&query.status))
        .bind(set(&query.before))
        .bind(limit + 1)
        .fetch_all(pool)
        .await?;
    let page = usize::try_from(limit).unwrap_or(usize::MAX);
    let more = rows.len() > page;
    let jobs: Vec<Job> = rows.iter().take(page).map(|row| job(row, false)).collect();
    let next = jobs.last().filter(|_| more).map(|job| job.id.clone());
    Ok(JobPage { jobs, next })
}

pub async fn job_by_id(
    pool: &PgPool,
    config: &WorkerConfig,
    id: &str,
) -> Result<Option<Job>, sqlx::Error> {
    let schema = &config.worker.schema;
    let sql = format!(
        "SELECT id, job_type, job, status, attempts, max_attempts, priority, run_at, lock_at,
                lock_by, done_at, idempotency_key, last_result, {} AS waiting,
                (SELECT version FROM {}.workflow_runs r WHERE r.job_id = jobs.id) AS version
         FROM apalis.jobs WHERE id = $1",
        waiting(schema, "jobs"),
        quote_ident(schema)
    );
    let row = sqlx::query(AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else { return Ok(None) };
    let sql = format!(
        "SELECT step, status, attempts, output, error, started_at, finished_at
         FROM {}.workflow_steps WHERE job_id = $1 ORDER BY position, step",
        quote_ident(schema)
    );
    let steps: Vec<StepRun> = sqlx::query(AssertSqlSafe(sql))
        .bind(id)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|row| StepRun {
            name: row.get("step"),
            status: row.get("status"),
            attempts: row.get("attempts"),
            output: row.get::<Option<Value>, _>("output").map(sealing::shown),
            error: row.get("error"),
            started_at: row.get("started_at"),
            finished_at: row.get("finished_at"),
        })
        .collect();
    let trace = telemetry::of_run(pool, schema, id).await?;
    let envelope: Value = serde_json::from_slice(row.get::<&[u8], _>("job")).unwrap_or_default();
    let link = |traceparent: &str| trace_link(traceparent, config);
    Ok(Some(Job {
        trace: trace.as_deref().and_then(link),
        origin_trace: envelope["traceparent"].as_str().and_then(link),
        user: envelope["session"]["user"].as_str().map(str::to_string),
        version: row.get("version"),
        steps: (!steps.is_empty()).then_some(steps),
        ..job(&row, true)
    }))
}

fn step_overview(step: &StepConfig, config: &WorkerConfig) -> StepOverview {
    let mut code: BTreeMap<&'static str, String> = step
        .action
        .expressions()
        .into_iter()
        .map(|(field, code)| (field, code.to_string()))
        .collect();
    code.extend(
        step.action
            .templates()
            .into_iter()
            .map(|(field, code)| (field, code.to_string())),
    );
    let only = |names: Vec<&String>, name: &Option<String>| {
        name.clone().or_else(|| names.first().map(|n| (*n).clone()))
    };
    let worker = &config.worker;
    let detail = match &step.action {
        StepAction::Parse { format, .. } => serde_json::to_value(format)
            .ok()
            .and_then(|format| format["type"].as_str().map(str::to_string)),
        StepAction::Map { .. } | StepAction::If { .. } => None,
        StepAction::Graphql {
            endpoint, query, ..
        } => {
            code.insert("query", query.clone());
            only(worker.graphql.keys().collect(), endpoint)
        }
        StepAction::Http {
            method,
            url,
            connection,
            ..
        } => {
            let host = connection.clone().or_else(|| {
                let url = reqwest::Url::parse(url).ok()?;
                url.host_str().map(str::to_string)
            });
            let method: &HttpMethod = method;
            Some(format!(
                "{} {}",
                method.as_str(),
                host.as_deref().unwrap_or("link")
            ))
        }
        StepAction::Sql {
            statement, role, ..
        } => {
            code.insert("statement", statement.clone());
            role.as_ref().map(|role| format!("as {role}"))
        }
        StepAction::Enqueue { target, .. } => Some(target.clone()),
        StepAction::Email { connection, .. } => only(worker.smtp.keys().collect(), connection),
        StepAction::S3 {
            connection,
            operation,
            ..
        } => {
            let operation = serde_json::to_value(operation).unwrap_or_default();
            let bucket = only(worker.s3.keys().collect(), connection).unwrap_or_default();
            Some(format!(
                "{} {bucket}",
                operation.as_str().unwrap_or_default()
            ))
        }
        StepAction::Rust { function, .. } => Some(function.clone()),
        StepAction::Delay { duration, .. } => duration.map(|duration| duration.to_string()),
        StepAction::Wait { timeout, .. } => Some(format!("up to {timeout}")),
    };
    StepOverview {
        name: step.name.clone(),
        kind: step.action.kind(),
        when: step.when.clone(),
        detail,
        code,
    }
}

/// All workflows, with a summary of their runs.
pub async fn workflows(
    pool: &PgPool,
    config: &WorkerConfig,
) -> Result<Vec<WorkflowOverview>, sqlx::Error> {
    let schema = &config.worker.schema;
    let (paused_queues, paused_targets) = pauses(pool, schema).await?;
    let sql = format!(
        "SELECT r.workflow, count(*) AS runs, max(r.started_at) AS last_run,
                count(*) FILTER (WHERE j.status = 'Killed'
                    AND j.last_result IS DISTINCT FROM jsonb_build_object('Err', 'cancelled')) AS failed
         FROM {}.workflow_runs r JOIN apalis.jobs j ON j.id = r.job_id
         GROUP BY r.workflow",
        quote_ident(schema)
    );
    let mut runs: HashMap<String, PgRow> = sqlx::query(AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|row| (row.get("workflow"), row))
        .collect();
    let targets = &config.worker.targets;
    let mut all: Vec<(String, Option<i32>, WorkflowDefinition)> = targets
        .iter()
        .filter_map(|(name, target)| Some((name.clone(), None, target.workflow()?.clone())))
        .collect();
    for stored in store::workflows(pool, schema, None).await? {
        if !targets.contains_key(&stored.name) {
            match serde_json::from_value(stored.definition) {
                Ok(workflow) => all.push((stored.name, Some(stored.version), workflow)),
                Err(err) => {
                    tracing::warn!(workflow = %stored.name, error = %err, "a stored workflow cannot be read");
                }
            }
        }
    }
    all.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(all
        .into_iter()
        .map(|(name, version, workflow)| {
            let row = runs.remove(&name);
            WorkflowOverview {
                paused: paused_targets.contains_key(&name)
                    || paused_queues.contains_key(&workflow.queue),
                name,
                description: workflow.description,
                source: if version.is_some() {
                    "database"
                } else {
                    "config"
                },
                version,
                schedule: workflow.schedule.map(|schedule| schedule.cron),
                on_change: workflow.on_change.map(|change| change.table),
                queue: workflow.queue,
                steps: workflow
                    .steps
                    .iter()
                    .map(|s| step_overview(s, config))
                    .collect(),
                runs: row.as_ref().map_or(0, |row| row.get("runs")),
                failed: row.as_ref().map_or(0, |row| row.get("failed")),
                last_run: row.and_then(|row| row.get("last_run")),
            }
        })
        .collect())
}

/// Runs of a workflow that started, newest first.
pub async fn workflow_runs(
    pool: &PgPool,
    schema: &str,
    workflow: &str,
    before: Option<&str>,
) -> Result<WorkflowRunPage, sqlx::Error> {
    let sql = format!(
        "SELECT r.job_id, r.version, r.started_at, {waiting} AS waiting, j.status, j.attempts, j.max_attempts, j.run_at, j.done_at,
                j.last_result IS NOT DISTINCT FROM jsonb_build_object('Err', 'cancelled') AS cancelled,
                (SELECT s.step FROM {schema}.workflow_steps s
                 WHERE s.job_id = r.job_id AND s.status IN ('running', 'failed', 'waiting')
                 ORDER BY s.position DESC LIMIT 1) AS step
         FROM {schema}.workflow_runs r JOIN apalis.jobs j ON j.id = r.job_id
         WHERE r.workflow = $1 AND ($2::text IS NULL OR r.job_id < $2)
         ORDER BY r.job_id DESC
         LIMIT $3",
        waiting = waiting(schema, "j"),
        schema = quote_ident(schema)
    );
    let mut runs: Vec<WorkflowRun> = sqlx::query(AssertSqlSafe(sql))
        .bind(workflow)
        .bind(before.filter(|before| !before.is_empty()))
        .bind(DEFAULT_PAGE + 1)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|row| WorkflowRun {
            id: row.get("job_id"),
            status: row.get("status"),
            cancelled: row.get("cancelled"),
            waiting: row.get("waiting"),
            version: row.get("version"),
            attempts: row.get("attempts"),
            max_attempts: row.get("max_attempts"),
            run_at: row.get("run_at"),
            started_at: row.get("started_at"),
            done_at: row.get("done_at"),
            step: row.get("step"),
        })
        .collect();
    let page = usize::try_from(DEFAULT_PAGE).unwrap_or(usize::MAX);
    let more = runs.len() > page;
    runs.truncate(page);
    let next = runs.last().filter(|_| more).map(|run| run.id.clone());
    Ok(WorkflowRunPage { runs, next })
}

#[derive(Debug, Deserialize, Default)]
pub struct RunWorkflow {
    #[serde(default)]
    pub payload: Value,
    /// Runs with the same key are one run.
    pub key: Option<String>,
}

/// Adds a run and returns its job id.
pub async fn run_workflow(
    pool: &PgPool,
    config: &WorkerConfig,
    name: &str,
    run: &RunWorkflow,
) -> Result<String, editor::Error> {
    let workflow = editor::find(pool, config, name).await?;
    let payload = workflow
        .payload(run.payload.clone())
        .map_err(editor::Error::Invalid)?;
    let max_attempts = config
        .effective_queues()
        .get(&workflow.queue)
        .map_or(10, QueueConfig::effective_max_attempts);
    let key = run.key.as_deref().filter(|key| !key.is_empty());
    Ok(db::enqueue_job(
        pool,
        &config.worker.schema,
        &workflow.queue,
        name,
        &Sealer::of(config).seal(&payload),
        Utc::now(),
        key,
        0,
        max_attempts,
    )
    .await?)
}

/// The idempotency key of the job a schedule adds for `slot`: one job however many workers run.
pub fn schedule_job_key(schedule: &str, slot: DateTime<Utc>) -> String {
    format!("cron:{schedule}:{}", slot.to_rfc3339())
}

/// The first slot of a (validated) schedule after `now`.
fn next_run(cron: &str, timezone: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let schedule = Schedule::from_str(&normalize_cron(cron)).ok()?;
    let tz = Tz::from_str(timezone).ok()?;
    let next = schedule.after(&now.with_timezone(&tz)).next()?;
    Some(next.with_timezone(&Utc))
}

pub async fn schedules(
    pool: &PgPool,
    config: &WorkerConfig,
) -> Result<Vec<ScheduleOverview>, sqlx::Error> {
    let schema = &config.worker.schema;
    let last_runs = db::list_schedule_slots(pool, schema).await?;
    let (paused_queues, paused_targets) = pauses(pool, schema).await?;
    let keys: Vec<String> = last_runs
        .iter()
        .map(|(name, slot)| schedule_job_key(name, *slot))
        .collect();
    let mut last_jobs: HashMap<String, ScheduleJob> = sqlx::query(
        "SELECT id, status, idempotency_key FROM apalis.jobs WHERE idempotency_key = ANY($1)",
    )
    .bind(keys)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|row| {
        let job = ScheduleJob {
            id: row.get("id"),
            status: row.get("status"),
        };
        (row.get("idempotency_key"), job)
    })
    .collect();

    let now = Utc::now();
    let mut overview =
        |name: &str, cron: &str, timezone: &str, target: &str, queue: String, catch_up| {
            // The first start records its own time, which is not a run: slots are whole seconds
            let last_run = last_runs
                .get(name)
                .copied()
                .filter(|slot| slot.timestamp_subsec_nanos() == 0);
            ScheduleOverview {
                name: name.to_string(),
                cron: cron.to_string(),
                timezone: timezone.to_string(),
                target: target.to_string(),
                catch_up,
                last_run,
                last_job: last_run.and_then(|slot| last_jobs.remove(&schedule_job_key(name, slot))),
                next_run: next_run(cron, timezone, now),
                paused: paused_targets.contains_key(target) || paused_queues.contains_key(&queue),
                queue,
            }
        };
    let mut all: Vec<ScheduleOverview> = config
        .worker
        .schedules
        .iter()
        .map(|(name, s)| {
            let target = config.worker.targets.get(&s.target);
            let queue = target.map(|target| target.queue().to_string());
            let queue = queue.unwrap_or_default();
            overview(name, &s.cron, &s.timezone, &s.target, queue, s.catch_up)
        })
        .collect();
    for scheduled in schedules::list(pool, config).await? {
        let (name, s) = (schedule_name(&scheduled.workflow), scheduled.schedule);
        let (workflow, queue) = (&scheduled.workflow, scheduled.queue);
        all.push(overview(
            &name,
            &s.cron,
            &s.timezone,
            workflow,
            queue,
            s.catch_up,
        ));
    }
    Ok(all)
}

/// The workers seen in the last day, those alive first.
pub async fn workers(
    pool: &PgPool,
    dead_after: Duration,
) -> Result<Vec<WorkerOverview>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT w.id, w.worker_type, w.last_seen,
                w.last_seen > now() - make_interval(secs => $1) AS alive,
                (SELECT count(*) FROM apalis.jobs j
                 WHERE j.lock_by = w.id AND j.status = 'Running') AS running
         FROM apalis.workers w
         WHERE w.last_seen > now() - interval '1 day'
         ORDER BY alive DESC, w.worker_type, w.last_seen DESC
         LIMIT 500",
    )
    .bind(dead_after.as_secs_f64())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| WorkerOverview {
            id: row.get("id"),
            queue: row.get("worker_type"),
            last_seen: row.get("last_seen"),
            alive: row.get("alive"),
            running: row.get("running"),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn next_run_follows_the_time_zone() {
        let now = Utc.with_ymd_and_hms(2026, 7, 1, 5, 0, 0).unwrap();
        assert_eq!(
            next_run("0 9 * * *", "UTC", now),
            Some(Utc.with_ymd_and_hms(2026, 7, 1, 9, 0, 0).unwrap())
        );
        // 09:00 in Bucharest is 06:00 UTC in summer
        assert_eq!(
            next_run("0 9 * * *", "Europe/Bucharest", now),
            Some(Utc.with_ymd_and_hms(2026, 7, 1, 6, 0, 0).unwrap())
        );
        assert_eq!(next_run("not a cron", "UTC", now), None);
    }
}
