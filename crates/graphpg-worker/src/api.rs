//! What the worker UI (`packages/worker-ui`) shows: queues, targets, jobs, schedules and workers.
//!
//! Everything comes from PostgreSQL and the configuration, not from this process, so a board that
//! runs no jobs shows the same as a worker does.

use crate::config::{normalize_cron, CatchUp, TargetConfig, WorkerConfig};
use crate::db;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use cron::Schedule;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};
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

    let counts = sqlx::query(
        "SELECT job_type, status, count(*) AS total FROM apalis.jobs GROUP BY job_type, status",
    )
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
            }),
            queue: Some(target.queue().to_string()),
            paused: paused_targets.remove(name),
        })
        .collect();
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
            .flatten(),
        result,
    }
}

/// Jobs, newest first: ids are ULIDs, so their order is the order in which jobs were added.
pub async fn jobs(pool: &PgPool, query: &JobsQuery) -> Result<JobPage, sqlx::Error> {
    let limit = query.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let set = |value: &Option<String>| value.clone().filter(|v| !v.is_empty());
    let rows = sqlx::query(
        "SELECT id, job_type, job, status, attempts, max_attempts, priority, run_at, lock_at,
                lock_by, done_at, idempotency_key, last_result
         FROM apalis.jobs
         WHERE ($1::text IS NULL OR job_type = $1)
           AND ($2::text IS NULL OR status = $2)
           AND ($3::text IS NULL OR id < $3)
         ORDER BY id DESC
         LIMIT $4",
    )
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

pub async fn job_by_id(pool: &PgPool, id: &str) -> Result<Option<Job>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, job_type, job, status, attempts, max_attempts, priority, run_at, lock_at,
                lock_by, done_at, idempotency_key, last_result
         FROM apalis.jobs WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| job(&row, true)))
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
    Ok(config
        .worker
        .schedules
        .iter()
        .map(|(name, schedule)| {
            let queue = config
                .worker
                .targets
                .get(&schedule.target)
                .map(|target| target.queue().to_string())
                .unwrap_or_default();
            // The first start records its own time, which is not a run: slots are whole seconds
            let last_run = last_runs
                .get(name)
                .copied()
                .filter(|slot| slot.timestamp_subsec_nanos() == 0);
            ScheduleOverview {
                name: name.clone(),
                cron: schedule.cron.clone(),
                timezone: schedule.timezone.clone(),
                target: schedule.target.clone(),
                catch_up: schedule.catch_up,
                last_run,
                last_job: last_run.and_then(|slot| last_jobs.remove(&schedule_job_key(name, slot))),
                next_run: next_run(&schedule.cron, &schedule.timezone, now),
                paused: paused_targets.contains_key(&schedule.target)
                    || paused_queues.contains_key(&queue),
                queue,
            }
        })
        .collect())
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
