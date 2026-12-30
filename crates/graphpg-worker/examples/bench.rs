//! How many jobs a worker does in a second, and how soon it starts one: see
//! `benchmarks/worker/README.md`.
//!
//! The jobs do nothing, so this measures the queue. It has a queue of its own, and deletes only the
//! jobs of that.

use graphpg_worker::config::{load_from_str, InstallMode, Mode};
use graphpg_worker::db::setup_database;
use graphpg_worker::jobs::{Handlers, Job, Jobs, Run};
use graphpg_worker::worker::run_with_handlers;
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::error::Error;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

/// The jobs of one insert.
const INSERT: u64 = 5_000;
/// One job at a time, to measure how soon it starts.
const SINGLE_JOBS: u64 = 500;
const PAUSE: Duration = Duration::from_millis(10);

#[derive(Serialize, Deserialize)]
struct Noop {
    /// When it was added, in microseconds, for those that measure that.
    added: Option<u64>,
}

impl Job for Noop {
    const TARGET: &'static str = "noop";
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |time| time.as_micros() as u64)
}

fn setting<T: std::str::FromStr>(name: &str, default: T) -> Result<T, String> {
    match std::env::var(name) {
        Ok(text) => text
            .parse()
            .map_err(|_| format!("{name} is not valid: {text}")),
        Err(_) => Ok(default),
    }
}

/// Waits until PostgreSQL has `jobs` of the queue as done.
async fn stored(pool: &PgPool, queue: &str, jobs: u64) -> Result<(), sqlx::Error> {
    loop {
        let done: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM apalis.jobs WHERE job_type = $1 AND status = 'Done'",
        )
        .bind(queue)
        .fetch_one(pool)
        .await?;
        if done as u64 >= jobs {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let url = std::env::var("DATABASE_URL").map_err(|_| "set DATABASE_URL")?;
    let jobs: u64 = setting("JOBS", 50_000)?;
    let concurrency: usize = setting("CONCURRENCY", 500)?;
    let connections: u32 = setting("CONNECTIONS", 50)?;
    let limit = Duration::from_secs(setting("LIMIT_SECONDS", 60)?);

    let pool = PgPoolOptions::new()
        .max_connections(connections)
        .connect(&url)
        .await?;
    setup_database(&pool, "graphpg_worker", InstallMode::Auto).await?;
    let queue = format!("bench_{}", now());
    let config = load_from_str(&format!(
        "worker:
  role: worker
  queues: {{ {queue}: {{ concurrency: {concurrency} }} }}
  targets: {{ noop: {{ kind: rust, queue: {queue} }} }}
board: {{ listen: '127.0.0.1:0' }}
telemetry: {{ logs: {{ store: {{ enabled: false }} }} }}"
    ))?;

    let started = Instant::now();
    let mut added = 0;
    while added < jobs {
        let some = INSERT.min(jobs - added);
        sqlx::query(
            "SELECT count(graphpg_worker.enqueue($1, 'noop', '{\"added\": null}'::jsonb))
             FROM generate_series(1, $2)",
        )
        .bind(&queue)
        .bind(some as i64)
        .execute(&pool)
        .await?;
        added += some;
    }
    let seconds = started.elapsed().as_secs_f64();
    println!(
        "added:   {jobs} jobs in {seconds:.2}s, {:.0} jobs/s",
        jobs as f64 / seconds
    );
    sqlx::query("ANALYZE apalis.jobs").execute(&pool).await?;

    let done = Arc::new(AtomicU64::new(0));
    let delays = Arc::new(Mutex::new(Vec::new()));
    let (count, times) = (done.clone(), delays.clone());
    let handlers = Handlers::new().handle(move |job: Noop, _: Run| {
        if let Some(added) = job.added {
            let delay = now().saturating_sub(added);
            times.lock().expect("no panic with the lock").push(delay);
        }
        count.fetch_add(1, Ordering::Relaxed);
        async { Ok(()) }
    });
    let (stop, stopped) = oneshot::channel::<()>();
    let started = Instant::now();
    let worker = tokio::spawn(run_with_handlers(
        pool.clone(),
        config.clone(),
        Mode::Prod,
        handlers,
        async move {
            let _ = stopped.await;
        },
    ));

    let mut last = 0;
    let mut in_time = true;
    let mut next = Instant::now() + Duration::from_secs(2);
    while done.load(Ordering::Relaxed) < jobs {
        if worker.is_finished() || started.elapsed() > limit {
            in_time = false;
            break;
        }
        if Instant::now() >= next {
            let count = done.load(Ordering::Relaxed);
            println!("         {:.0} jobs/s", (count - last) as f64 / 2.0);
            last = count;
            next += Duration::from_secs(2);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    if in_time {
        stored(&pool, &queue, jobs).await?;
        let seconds = started.elapsed().as_secs_f64();
        println!(
            "done:    {jobs} jobs in {seconds:.2}s, {:.0} jobs/s",
            jobs as f64 / seconds
        );

        let add = Jobs::new(&config);
        for _ in 0..SINGLE_JOBS {
            let job = Noop { added: Some(now()) };
            add.add(&job).enqueue(&pool).await?;
            tokio::time::sleep(PAUSE).await;
        }
        stored(&pool, &queue, jobs + SINGLE_JOBS).await?;
        let mut delays = delays.lock().expect("no panic with the lock").clone();
        delays.sort_unstable();
        let at = |part: usize| delays[(delays.len() - 1) * part / 100] as f64 / 1000.0;
        println!(
            "started: p50 {:.1} ms, p95 {:.1} ms, p99 {:.1} ms after the insert began",
            at(50),
            at(95),
            at(99)
        );
    } else {
        let count = done.load(Ordering::Relaxed);
        let seconds = started.elapsed().as_secs_f64();
        println!(
            "stopped: {count} of {jobs} jobs in {seconds:.2}s, {:.0} jobs/s",
            count as f64 / seconds
        );
    }

    let _ = stop.send(());
    worker.await??;
    for sql in [
        "DELETE FROM apalis.jobs WHERE job_type = $1",
        "DELETE FROM apalis.workers WHERE worker_type = $1",
    ] {
        sqlx::query(sql).bind(&queue).execute(&pool).await?;
    }
    Ok(())
}
