//! Apalis worker monitor, queue workers, cron catch-up, retention cleanup, and HTTP lifecycle.

use crate::api::schedule_job_key;
use crate::changes;
use crate::config::{
    normalize_cron, CatchUp, InstallMode, Mode, QueueConfig, RetryConfig, WorkerConfig,
};
use crate::db;
use crate::executor::{
    compute_backoff_delay, ExecutionError, JobEnvelope, JobExecutor, PauseCache,
};
use crate::fetch::FairStorage;
use crate::jobs::Handlers;
use crate::logs::{self, LogReceiver};
use crate::metrics::WorkerMetrics;
use crate::schedules;
use crate::sealing::{self, Sealer};
use crate::server::{build_router, WorkerHealth};
use apalis::layers::tracing::{DefaultMakeSpan, DefaultOnRequest, DefaultOnResponse, TraceLayer};
use apalis::prelude::*;
use apalis_board::axum::sse::TracingBroadcaster;
use apalis_cron::{CronScheduler, Tick};
use apalis_postgres::{Config as PgConfig, PostgresStorage, Pubsub};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use cron::Schedule;
use sqlx::PgPool;
use std::future::Future;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Duration, Instant};
use tracing::{Instrument, Span};
use uuid::Uuid;

#[derive(Clone)]
struct QueueName {
    name: String,
}

#[derive(Clone)]
struct QueueRetry {
    retry: RetryConfig,
    timeout: Duration,
}

/// Delay before a failed worker starts again, doubled on each failure up to the maximum.
/// How long the end of the process waits for the last logs to be stored.
const LOG_STORE_GRACE: Duration = Duration::from_secs(5);
const RESTART_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RESTART_BACKOFF: Duration = Duration::from_secs(30);

/// Everything needed to build the worker of a queue, again after a failure.
#[derive(Clone)]
struct QueueWorker {
    /// `graphpg-worker-{queue}-{instance}`
    name: String,
    queue: String,
    config: QueueConfig,
    storage: PostgresStorage<JobEnvelope>,
    poll_interval: Duration,
    executor: Arc<JobExecutor>,
    pool: PgPool,
}

impl QueueWorker {
    fn monitor(&self, attempt: usize) -> Monitor {
        let this = self.clone();
        let builder = move || {
            WorkerBuilder::new(format!("{}-{attempt}", this.name))
                .backend(with_pubsub_and_poll(
                    this.storage.clone(),
                    &this.config,
                    this.poll_interval,
                ))
                .data(this.executor.clone())
                .data(this.pool.clone())
                .data(QueueName {
                    name: this.queue.clone(),
                })
                .data(QueueRetry {
                    retry: this.config.effective_retry(),
                    timeout: this.config.timeout.0,
                })
                // No layer may end a job early, such as `timeout`: apalis would store it as running,
                // for ever. The executor does that
                .concurrency(this.config.concurrency)
                .layer(job_tracing())
        };
        match self.config.rate_limit.clone() {
            Some(rl) => Monitor::new()
                .register(move |_| builder().rate_limit(rl.max, rl.per.0).build(handle_job)),
            None => Monitor::new().register(move |_| builder().build(handle_job)),
        }
    }
}

#[derive(Clone)]
struct CronJobContext {
    pool: PgPool,
    schema: String,
    schedule_name: String,
    queue: String,
    target: String,
    payload: serde_json::Value,
    max_attempts: i32,
}

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("database setup error: {0}")]
    Db(#[from] db::DbError),
    #[error("failed to bind HTTP listener on `{addr}`: {source}")]
    Bind {
        addr: String,
        #[source]
        source: std::io::Error,
    },
    #[error("worker monitor failed: {0}")]
    Monitor(String),
    #[error("HTTP server failed: {0}")]
    Server(#[from] std::io::Error),
}

pub fn make_storage(
    pool: &PgPool,
    queue: &str,
    qcfg: &QueueConfig,
    worker_cfg: &WorkerConfig,
) -> PostgresStorage<JobEnvelope> {
    let batch_size = qcfg.batch_size.or(worker_cfg.worker.batch_size);
    let pg_cfg = PgConfig::default()
        .queue(queue)
        .batch_size(batch_size.unwrap_or(qcfg.concurrency))
        .heartbeat_interval(worker_cfg.worker.heartbeat_interval.0)
        .missed_heartbeats(worker_cfg.worker.missed_heartbeats);
    PostgresStorage::new(pool).with_config(pg_cfg)
}

type JobTracing = TraceLayer<
    DefaultMakeSpan,
    DefaultOnRequest,
    DefaultOnResponse,
    fn(&BoxDynError, Duration, &Span),
>;

/// Traces of jobs whose events carry the job's id at the default log level too.
fn job_tracing() -> JobTracing {
    TraceLayer::new()
        .make_span_with(DefaultMakeSpan::new().level(tracing::Level::INFO))
        .on_failure(log_failure)
}

/// A job that was put off, such as a workflow that waits, is an error to apalis but not to people.
fn log_failure(error: &BoxDynError, latency: Duration, _: &Span) {
    let done_in = format_args!("{}ms", latency.as_millis());
    match error.downcast_ref() {
        Some(ExecutionError::Snooze { reason, .. }) => {
            tracing::info!(%done_in, %reason, "job put off");
        }
        _ => tracing::error!(%done_in, result = %error, "task.failed"),
    }
}

fn with_pubsub_and_poll(
    storage: PostgresStorage<JobEnvelope>,
    queue: &QueueConfig,
    poll_interval: std::time::Duration,
) -> PollWith<FairStorage<JobEnvelope>, Strategy> {
    let pool = storage.pool().clone();
    let namespace = storage.config().queue.to_string();
    let strategy = Strategy::new()
        .stream(Pubsub::new(pool, namespace))
        .interval(poll_interval);
    let storage = FairStorage::new(storage, queue.concurrency, queue.rate_limit.is_some());
    PollWith::new(storage, strategy)
}

async fn handle_job(
    envelope: JobEnvelope,
    task_id: TaskId,
    attempt: Attempt,
    queue: Data<QueueName>,
    retry_cfg: Data<QueueRetry>,
    pool: Data<PgPool>,
    executor: Data<Arc<JobExecutor>>,
) -> Result<(), BoxDynError> {
    let id_str = task_id.to_string();
    let mut attempt_num = attempt.current();
    if attempt_num > 1 {
        // apalis counts the times a job was put off as well
        match db::snoozes(&pool, executor.schema(), &id_str).await {
            Ok(snoozes) => attempt_num = attempt_num.saturating_sub(snoozes).max(1),
            Err(err) => {
                tracing::warn!(queue = %queue.name, task_id = %id_str, error = %err, "failed to count the snoozes");
            }
        }
    }
    let (span, result) = executor
        .execute(
            &queue.name,
            &id_str,
            attempt_num,
            attempt.current() <= 1,
            retry_cfg.retry.max_attempts,
            retry_cfg.timeout,
            envelope,
        )
        .await;
    let settled = async {
        match result {
            Ok(()) => Ok(()),
            Err(ExecutionError::Abort(msg)) => {
                tracing::error!(queue = %queue.name, task_id = %id_str, error = %msg, "job aborted");
                Err(AbortError::new(ExecutionError::Abort(msg)).into())
            }
            Err(ExecutionError::Snooze { delay, reason }) => {
                if let Err(err) =
                    db::schedule_snooze_delay(&pool, executor.schema(), &id_str, delay).await
                {
                    tracing::warn!(queue = %queue.name, task_id = %id_str, error = %err, "failed to schedule snooze delay");
                }
                tracing::debug!(queue = %queue.name, task_id = %id_str, delay_ms = delay.as_millis(), reason = %reason, "job snoozed");
                Err(ExecutionError::Snooze { delay, reason }.into())
            }
            Err(ExecutionError::Retryable(msg)) => {
                if (attempt_num as i32) >= retry_cfg.retry.max_attempts {
                    tracing::error!(
                        queue = %queue.name,
                        task_id = %id_str,
                        attempts = attempt_num,
                        error = %msg,
                        "job exhausted max_attempts; dead-lettering"
                    );
                    return Err(AbortError::new(ExecutionError::Abort(msg)).into());
                }
                let delay = compute_backoff_delay(&retry_cfg.retry, attempt_num);
                if let Err(err) = db::schedule_retry_delay(&pool, &id_str, delay).await {
                    tracing::warn!(queue = %queue.name, task_id = %id_str, error = %err, "failed to schedule retry backoff");
                }
                tracing::warn!(
                    queue = %queue.name,
                    task_id = %id_str,
                    attempt = attempt_num,
                    backoff_ms = delay.as_millis(),
                    error = %msg,
                    "job failed, scheduled retry"
                );
                Err(ExecutionError::Retryable(msg).into())
            }
        }
    };
    // Its log lines belong to the trace too
    settled.instrument(span).await
}

async fn handle_cron_tick(tick: Tick<Tz>, ctx: Data<CronJobContext>) -> Result<(), BoxDynError> {
    let ts =
        DateTime::<Utc>::from_timestamp(tick.get_timestamp() as i64, 0).unwrap_or_else(Utc::now);
    enqueue_schedule_slot(&ctx, ts, Utc::now()).await?;
    Ok(())
}

async fn enqueue_schedule_slot(
    ctx: &CronJobContext,
    slot: DateTime<Utc>,
    run_at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let key = schedule_job_key(&ctx.schedule_name, slot);
    db::enqueue_job(
        &ctx.pool,
        &ctx.schema,
        &ctx.queue,
        &ctx.target,
        &ctx.payload,
        run_at,
        Some(&key),
        0,
        ctx.max_attempts,
    )
    .await?;
    db::record_schedule_slot(&ctx.pool, &ctx.schema, &ctx.schedule_name, slot).await?;
    tracing::debug!(
        schedule = %ctx.schedule_name,
        target = %ctx.target,
        queue = %ctx.queue,
        idempotency_key = %key,
        "enqueued scheduled cron job"
    );
    Ok(())
}

/// Returns the most recent schedule slot in `(last_slot, now]` when `catch_up == CatchUp::Latest`.
pub fn missed_slot(
    schedule: &Schedule,
    tz: Tz,
    last_slot: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    catch_up: CatchUp,
) -> Option<DateTime<Utc>> {
    if catch_up == CatchUp::None {
        return None;
    }
    let last = last_slot?;
    if last >= now {
        return None;
    }
    let start_tz = last.with_timezone(&tz);
    let mut latest = None;
    for next_tz in schedule.after(&start_tz).take(100_000) {
        let next_utc = next_tz.with_timezone(&Utc);
        if next_utc > now {
            break;
        }
        latest = Some(next_utc);
    }
    latest
}

fn restart_backoff(failures: u32) -> Duration {
    RESTART_BACKOFF
        .saturating_mul(2u32.saturating_pow(failures))
        .min(MAX_RESTART_BACKOFF)
}

/// Runs the worker that `build` makes until shutdown, starting a new one when it fails.
///
/// apalis can restart a worker itself, but only at once: while the database is down that is a busy
/// loop. `build` gets the number of the start, for a name apalis has not seen yet.
async fn supervise(
    label: String,
    health: Arc<WorkerHealth>,
    grace: Duration,
    mut shutdown: watch::Receiver<bool>,
    build: impl Fn(usize) -> Monitor,
) -> Result<(), MonitorError> {
    let mut failures: u32 = 0;
    let mut attempt = 0;
    loop {
        let started = Instant::now();
        let (running, running_label) = (health.clone(), label.clone());
        let mut signal = shutdown.clone();
        let result = build(attempt)
            .on_event(move |_, event| {
                // Sent once the worker is registered, then on every heartbeat
                if matches!(event, Event::HeartBeat) && running.mark_running(&running_label) {
                    tracing::info!(worker = %running_label, "worker is running again");
                }
            })
            .shutdown_timeout(grace)
            .run_with_signal(async move {
                let _ = signal.wait_for(|v| *v).await;
                Ok(())
            })
            .await;
        if *shutdown.borrow() {
            return result;
        }

        health.mark_stopped(&label);
        if started.elapsed() >= MAX_RESTART_BACKOFF {
            failures = 0;
        }
        let delay = restart_backoff(failures);
        failures = failures.saturating_add(1);
        attempt += 1;
        let error = match result {
            Ok(()) => "ended without an error".to_string(),
            Err(err) => err.to_string(),
        };
        tracing::error!(worker = %label, %error, restart_in = ?delay, "worker stopped");
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = shutdown.wait_for(|v| *v) => return Ok(()),
        }
    }
}

/// Runs what the role asks for (queue workers, cron schedulers and the retention loop; the board)
/// and the HTTP server until `shutdown` resolves.
pub async fn run_with_shutdown<F>(
    pool: PgPool,
    config: WorkerConfig,
    mode: Mode,
    broadcaster: Option<Arc<Mutex<TracingBroadcaster>>>,
    shutdown: F,
) -> Result<(), RuntimeError>
where
    F: Future<Output = ()> + Send + 'static,
{
    run_with_logs(pool, config, mode, broadcaster, None, shutdown).await
}

/// Runs a worker with jobs written in Rust: see [`crate::jobs`].
pub async fn run_with_handlers<F>(
    pool: PgPool,
    config: WorkerConfig,
    mode: Mode,
    handlers: Handlers,
    shutdown: F,
) -> Result<(), RuntimeError>
where
    F: Future<Output = ()> + Send + 'static,
{
    run_all(pool, config, mode, None, None, handlers, shutdown).await
}

/// [`run_with_shutdown`], storing the `logs` of this process in PostgreSQL.
pub async fn run_with_logs<F>(
    pool: PgPool,
    config: WorkerConfig,
    mode: Mode,
    broadcaster: Option<Arc<Mutex<TracingBroadcaster>>>,
    logs: Option<LogReceiver>,
    shutdown: F,
) -> Result<(), RuntimeError>
where
    F: Future<Output = ()> + Send + 'static,
{
    let handlers = Handlers::new();
    run_all(pool, config, mode, broadcaster, logs, handlers, shutdown).await
}

async fn run_all<F>(
    pool: PgPool,
    config: WorkerConfig,
    mode: Mode,
    broadcaster: Option<Arc<Mutex<TracingBroadcaster>>>,
    logs: Option<LogReceiver>,
    handlers: Handlers,
    shutdown: F,
) -> Result<(), RuntimeError>
where
    F: Future<Output = ()> + Send + 'static,
{
    config.validate_start(mode).map_err(RuntimeError::Config)?;
    let runs_jobs = config.worker.role.runs_jobs();
    if runs_jobs {
        handlers.check(&config).map_err(RuntimeError::Config)?;
    }
    db::setup_database(&pool, &config.worker.schema, config.worker.install).await?;

    let metrics = Arc::new(WorkerMetrics::new());
    let executor = Arc::new(JobExecutor::new(
        pool.clone(),
        &config,
        metrics.clone(),
        handlers,
    ));
    let pause_cache: Arc<PauseCache> = executor.pause_cache();
    let queues = config.effective_queues();
    let board_enabled = config.board_enabled(mode);

    let mut board_storages = Vec::with_capacity(queues.len());
    // apalis refuses to register a name whose heartbeat is recent, so a name shared with another
    // instance, or with this one before a restart, would leave the queue without a worker.
    let instance = Uuid::now_v7().simple().to_string();
    let health = Arc::new(WorkerHealth::default());
    let grace = config.worker.shutdown_grace.0;
    let (tx, rx) = watch::channel(false);
    let mut workers = JoinSet::new();
    // Ends after the workers, whose last events it stores
    let (logs_tx, logs_rx) = watch::channel(false);
    let log_store = logs.map(|logs| {
        tokio::spawn(logs::run(
            pool.clone(),
            config.worker.schema.clone(),
            config.telemetry.logs.store.clone(),
            logs,
            logs_rx,
        ))
    });

    for (queue_name, qcfg) in &queues {
        let storage = make_storage(&pool, queue_name, qcfg, &config);
        board_storages.push((queue_name.clone(), storage.clone()));
        if !runs_jobs {
            continue;
        }

        let worker = QueueWorker {
            name: format!("graphpg-worker-{queue_name}-{instance}"),
            queue: queue_name.clone(),
            config: qcfg.clone(),
            storage,
            poll_interval: config.worker.poll_interval.0,
            executor: executor.clone(),
            pool: pool.clone(),
        };
        workers.spawn(supervise(
            format!("queue {queue_name}"),
            health.clone(),
            grace,
            rx.clone(),
            move |attempt| worker.monitor(attempt),
        ));
    }

    let sealer = Sealer::of(&config);
    if runs_jobs && sealer.seals() {
        let names = queues.keys().cloned().collect();
        tokio::spawn(sealing::run(
            pool.clone(),
            sealer.clone(),
            names,
            rx.clone(),
        ));
    }

    let now = Utc::now();
    for (sched_name, scfg) in config.worker.schedules.iter().filter(|_| runs_jobs) {
        let target = config
            .worker
            .targets
            .get(&scfg.target)
            .expect("validated target exists");
        let queue_name = target.queue().to_string();
        let max_attempts = queues
            .get(&queue_name)
            .map(QueueConfig::effective_max_attempts)
            .unwrap_or(10);
        let schedule =
            Schedule::from_str(&normalize_cron(&scfg.cron)).expect("validated cron expression");
        let tz = Tz::from_str(&scfg.timezone).expect("validated timezone");
        let sname = sched_name.clone();

        let ctx = CronJobContext {
            pool: pool.clone(),
            schema: config.worker.schema.clone(),
            schedule_name: sched_name.clone(),
            queue: queue_name,
            target: scfg.target.clone(),
            payload: sealer.seal(&scfg.payload),
            max_attempts,
        };

        // Check for missed slot on startup and record baseline slot if none exists yet.
        match db::last_schedule_slot(&pool, &config.worker.schema, sched_name).await {
            Ok(Some(last)) => {
                if let Some(slot) = missed_slot(&schedule, tz, Some(last), now, scfg.catch_up) {
                    if let Err(err) = enqueue_schedule_slot(&ctx, slot, now).await {
                        tracing::warn!(schedule = %sched_name, error = %err, "failed to enqueue missed cron slot");
                    } else {
                        tracing::info!(schedule = %sched_name, %slot, "caught up missed cron slot");
                    }
                }
            }
            Ok(None) => {
                let _ =
                    db::record_schedule_slot(&pool, &config.worker.schema, sched_name, now).await;
            }
            Err(err) => {
                tracing::warn!(schedule = %sched_name, error = %err, "failed to query last schedule slot");
            }
        }

        let cron_health = health.clone();
        let label = format!("schedule {sched_name}");
        let cron_label = label.clone();
        workers.spawn(supervise(
            label,
            health.clone(),
            grace,
            rx.clone(),
            move |attempt| {
                // Cron workers have no registration, and so no heartbeat
                cron_health.mark_running(&cron_label);
                let (schedule, ctx, sname) = (schedule.clone(), ctx.clone(), sname.clone());
                Monitor::new().register(move |_| {
                    let backend = CronScheduler::new(schedule.clone()).with_timezone(tz);
                    WorkerBuilder::new(format!("graphpg-cron-{sname}-{attempt}"))
                        .backend(backend)
                        .data(ctx.clone())
                        .enable_tracing()
                        .catch_panic()
                        .build(handle_cron_tick)
                })
            },
        ));
    }

    #[cfg(feature = "otel")]
    tokio::spawn(crate::metrics::export_queues(
        pool.clone(),
        config.worker.schema.clone(),
        crate::server::dead_after(&config),
        rx.clone(),
    ));

    if runs_jobs {
        tokio::spawn(schedules::run(pool.clone(), config.clone(), rx.clone()));
        if config.worker.install == InstallMode::Auto {
            tokio::spawn(changes::run(pool.clone(), config.clone(), rx.clone()));
        }
    }

    let router = build_router(
        pool.clone(),
        &config,
        metrics,
        board_storages,
        broadcaster,
        board_enabled,
        Some(pause_cache),
        health,
    );

    let listener = TcpListener::bind(&config.board.listen)
        .await
        .map_err(|source| RuntimeError::Bind {
            addr: config.board.listen.clone(),
            source,
        })?;
    let bound_addr = listener.local_addr()?;
    tracing::info!(addr = %bound_addr, role = config.worker.role.as_str(), board_enabled, "HTTP server listening");

    tokio::spawn(async move {
        shutdown.await;
        let _ = tx.send(true);
    });

    if runs_jobs {
        let (pool, schema) = (pool.clone(), config.worker.schema.clone());
        let max_age = config.worker.users.max_age.0;
        let every = max_age.clamp(Duration::from_secs(60), Duration::from_secs(3600));
        let mut stopped = rx.clone();
        tokio::spawn(async move {
            loop {
                if let Err(err) = db::forget_users(&pool, &schema, max_age).await {
                    tracing::warn!(error = %err, "removing the claims of users from old jobs failed");
                }
                tokio::select! {
                    _ = tokio::time::sleep(every) => {}
                    _ = stopped.wait_for(|v| *v) => break,
                }
            }
        });
    }

    if runs_jobs && config.worker.retention.enabled {
        let retention_pool = pool.clone();
        let retention_schema = config.worker.schema.clone();
        let retention_cfg = config.worker.retention.clone();
        let mut retention_rx = rx.clone();
        tokio::spawn(async move {
            loop {
                let should_run = tokio::select! {
                    _ = tokio::time::sleep(retention_cfg.interval.0) => true,
                    _ = retention_rx.wait_for(|v| *v) => false,
                };
                if !should_run {
                    break;
                }
                match db::cleanup_jobs(
                    &retention_pool,
                    &retention_schema,
                    retention_cfg.completed.0,
                    retention_cfg.dead.0,
                )
                .await
                {
                    Ok(deleted) if deleted > 0 => {
                        tracing::info!(deleted, "cleaned up expired jobs");
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!(error = %err, "retention cleanup failed");
                    }
                }
                if let Err(err) = db::cleanup_workers(&retention_pool).await {
                    tracing::warn!(error = %err, "cleanup of old worker registrations failed");
                }
            }
        });
    }

    let mut server_rx = rx.clone();
    let server_fut = axum::serve(listener, router).with_graceful_shutdown(async move {
        let _ = server_rx.wait_for(|v| *v).await;
    });

    let workers_fut = async {
        let mut result = Ok(());
        while let Some(joined) = workers.join_next().await {
            let outcome = match joined {
                Ok(outcome) => outcome.map_err(|e| e.to_string()),
                Err(err) => Err(err.to_string()),
            };
            result = result.and(outcome);
        }
        result
    };

    let (server_res, workers_res) = tokio::join!(server_fut, workers_fut);
    let _ = logs_tx.send(true);
    if let Some(log_store) = log_store {
        let _ = tokio::time::timeout(LOG_STORE_GRACE, log_store).await;
    }
    server_res?;
    workers_res.map_err(RuntimeError::Monitor)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn restart_backoff_doubles_up_to_the_maximum() {
        let secs: Vec<u64> = (0..7).map(|n| restart_backoff(n).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(restart_backoff(u32::MAX), MAX_RESTART_BACKOFF);
    }

    #[test]
    fn missed_slot_respects_catch_up_mode() {
        let sched = Schedule::from_str("0 * * * * *").unwrap(); // every minute
        let last = Utc.with_ymd_and_hms(2026, 12, 17, 10, 0, 0).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 17, 10, 3, 20).unwrap();

        assert_eq!(
            missed_slot(&sched, chrono_tz::UTC, Some(last), now, CatchUp::Latest),
            Some(Utc.with_ymd_and_hms(2026, 12, 17, 10, 3, 0).unwrap())
        );
        assert_eq!(
            missed_slot(&sched, chrono_tz::UTC, Some(last), now, CatchUp::None),
            None
        );
        assert_eq!(
            missed_slot(&sched, chrono_tz::UTC, None, now, CatchUp::Latest),
            None
        );
        let not_due = Utc.with_ymd_and_hms(2026, 12, 17, 10, 0, 30).unwrap();
        assert_eq!(
            missed_slot(&sched, chrono_tz::UTC, Some(last), not_due, CatchUp::Latest),
            None
        );
    }
}
