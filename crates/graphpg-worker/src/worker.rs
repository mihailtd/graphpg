//! Apalis worker monitor, queue workers, cron catch-up, retention cleanup, and HTTP lifecycle.

use crate::config::{normalize_cron, CatchUp, Mode, QueueConfig, RetryConfig, WorkerConfig};
use crate::db;
use crate::executor::{
    compute_backoff_delay, ExecutionError, JobEnvelope, JobExecutor, PauseCache,
};
use crate::metrics::WorkerMetrics;
use crate::server::build_router;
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

#[derive(Clone)]
struct QueueName {
    name: String,
}

#[derive(Clone)]
struct QueueRetry {
    retry: RetryConfig,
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
    let batch_size = qcfg.batch_size.unwrap_or(worker_cfg.worker.batch_size);
    let pg_cfg = PgConfig::default()
        .queue(queue)
        .batch_size(batch_size)
        .heartbeat_interval(worker_cfg.worker.heartbeat_interval.0)
        .missed_heartbeats(worker_cfg.worker.missed_heartbeats);
    PostgresStorage::new(pool).with_config(pg_cfg)
}

fn with_pubsub_and_poll(
    storage: PostgresStorage<JobEnvelope>,
    poll_interval: std::time::Duration,
) -> PollWith<PostgresStorage<JobEnvelope>, Strategy> {
    let pool = storage.pool().clone();
    let namespace = storage.config().queue.to_string();
    let strategy = Strategy::new()
        .stream(Pubsub::new(pool, namespace))
        .interval(poll_interval);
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
    let attempt_num = attempt.current();
    match executor
        .execute(
            &queue.name,
            &id_str,
            attempt_num,
            retry_cfg.retry.max_attempts,
            envelope,
        )
        .await
    {
        Ok(()) => Ok(()),
        Err(ExecutionError::Abort(msg)) => {
            tracing::error!(queue = %queue.name, task_id = %id_str, error = %msg, "job aborted");
            Err(AbortError::new(ExecutionError::Abort(msg)).into())
        }
        Err(ExecutionError::Snooze { delay, reason }) => {
            if let Err(err) = db::schedule_snooze_delay(&pool, &id_str, delay).await {
                tracing::warn!(queue = %queue.name, task_id = %id_str, error = %err, "failed to schedule snooze delay");
            }
            tracing::debug!(queue = %queue.name, task_id = %id_str, delay_ms = delay.as_millis(), reason = %reason, "job snoozed");
            Err(ExecutionError::Retryable(reason).into())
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
    let key = format!("cron:{}:{}", ctx.schedule_name, slot.to_rfc3339());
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

/// Runs all queue workers, cron schedulers, retention loop, and Axum board server until `shutdown` resolves.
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
    db::setup_database(&pool, &config.worker.schema, config.worker.install).await?;

    let metrics = Arc::new(WorkerMetrics::new());
    let executor = Arc::new(JobExecutor::new(pool.clone(), &config, metrics.clone()));
    let pause_cache: Arc<PauseCache> = executor.pause_cache();
    let queues = config.effective_queues();
    let board_enabled = config.board_enabled(mode);

    let mut board_storages = Vec::with_capacity(queues.len());
    let mut monitor = Monitor::new();

    for (queue_name, qcfg) in &queues {
        let storage = make_storage(&pool, queue_name, qcfg, &config);
        board_storages.push((queue_name.clone(), storage.clone()));

        let qname = queue_name.clone();
        let qcfg_cloned = qcfg.clone();
        let retry = qcfg.effective_retry();
        let exec_cloned = executor.clone();
        let pool_cloned = pool.clone();
        let poll_interval = config.worker.poll_interval.0;

        if let Some(rl) = qcfg_cloned.rate_limit.clone() {
            monitor = monitor.register(move |idx| {
                WorkerBuilder::new(format!("graphpg-worker-{qname}-{idx}"))
                    .backend(with_pubsub_and_poll(storage.clone(), poll_interval))
                    .data(exec_cloned.clone())
                    .data(pool_cloned.clone())
                    .data(QueueName {
                        name: qname.clone(),
                    })
                    .data(QueueRetry {
                        retry: retry.clone(),
                    })
                    .concurrency(qcfg_cloned.concurrency)
                    .timeout(qcfg_cloned.timeout.0)
                    .enable_tracing()
                    .catch_panic()
                    .rate_limit(rl.max, rl.per.0)
                    .build(handle_job)
            });
        } else {
            monitor = monitor.register(move |idx| {
                WorkerBuilder::new(format!("graphpg-worker-{qname}-{idx}"))
                    .backend(with_pubsub_and_poll(storage.clone(), poll_interval))
                    .data(exec_cloned.clone())
                    .data(pool_cloned.clone())
                    .data(QueueName {
                        name: qname.clone(),
                    })
                    .data(QueueRetry {
                        retry: retry.clone(),
                    })
                    .concurrency(qcfg_cloned.concurrency)
                    .timeout(qcfg_cloned.timeout.0)
                    .enable_tracing()
                    .catch_panic()
                    .build(handle_job)
            });
        }
    }

    let now = Utc::now();
    for (sched_name, scfg) in &config.worker.schedules {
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
            payload: scfg.payload.clone(),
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

        monitor = monitor.register(move |idx| {
            let backend = CronScheduler::new(schedule.clone()).with_timezone(tz);
            WorkerBuilder::new(format!("graphpg-cron-{sname}-{idx}"))
                .backend(backend)
                .data(ctx.clone())
                .enable_tracing()
                .catch_panic()
                .build(handle_cron_tick)
        });
    }

    let router = build_router(
        pool.clone(),
        &config,
        metrics,
        board_storages,
        broadcaster,
        board_enabled,
        Some(pause_cache),
    );

    let listener = TcpListener::bind(&config.board.listen)
        .await
        .map_err(|source| RuntimeError::Bind {
            addr: config.board.listen.clone(),
            source,
        })?;
    let bound_addr = listener.local_addr()?;
    tracing::info!(addr = %bound_addr, board_enabled, "HTTP server listening");

    let (tx, mut rx) = watch::channel(false);
    tokio::spawn(async move {
        shutdown.await;
        let _ = tx.send(true);
    });

    if config.worker.retention.enabled {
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
            }
        });
    }

    let mut server_rx = rx.clone();
    let server_fut = axum::serve(listener, router).with_graceful_shutdown(async move {
        let _ = server_rx.wait_for(|v| *v).await;
    });

    let shutdown_grace = config.worker.shutdown_grace.0;
    let monitor_fut = monitor
        .shutdown_timeout(shutdown_grace)
        .run_with_signal(async move {
            let _ = rx.wait_for(|v| *v).await;
            Ok(())
        });

    let (server_res, monitor_res) = tokio::join!(server_fut, monitor_fut);
    server_res?;
    monitor_res.map_err(|e| RuntimeError::Monitor(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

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
