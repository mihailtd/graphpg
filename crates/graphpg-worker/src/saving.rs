//! Stores the results of jobs in the background.
//!
//! apalis stores results and takes new jobs in turns, so each waits for the disk of the other, and
//! the speed of a worker depends on how many jobs it takes at once. Here a task of its own stores
//! them: whatever has come in while it stored the last ones, in one transaction.

use apalis_core::backend::TaskResult;
use apalis_core::error::BoxDynError;
use apalis_core::task::Task;
use apalis_postgres::queries::{handle_results, lock_tasks, ResultPayload};
use futures::future::BoxFuture;
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;
use std::collections::HashSet;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tower::{Layer, Service};

/// The most to store in one statement.
const AT_ONCE: usize = 5_000;
/// Jobs with results that are not stored yet. More wait with their slot, so that the worker takes
/// no more jobs while PostgreSQL does not keep up.
const WAITING: usize = 10_000;
const RETRY: Duration = Duration::from_millis(100);
const MAX_RETRY: Duration = Duration::from_secs(5);
/// How often to try at shutdown. After that, another worker runs the jobs again.
const LAST_TRIES: u32 = 5;

pub enum Event {
    Started(String),
    Ended(ResultPayload),
}

/// The layer around jobs that reports them to the [`run`] of their worker.
#[derive(Clone)]
pub struct SaveLayer(mpsc::Sender<Event>);

#[derive(Clone)]
pub struct Save<S> {
    inner: S,
    events: mpsc::Sender<Event>,
}

impl<S> Layer<S> for SaveLayer {
    type Service = Save<S>;

    fn layer(&self, inner: S) -> Save<S> {
        Save {
            inner,
            events: self.0.clone(),
        }
    }
}

impl<S, Args> Service<Task<Args>> for Save<S>
where
    S: Service<Task<Args>>,
    S::Future: Send + 'static,
    S::Error: Into<BoxDynError>,
    S::Response: Serialize + Send,
{
    type Response = S::Response;
    type Error = BoxDynError;
    type Future = BoxFuture<'static, Result<S::Response, BoxDynError>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxDynError>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, task: Task<Args>) -> Self::Future {
        let events = self.events.clone();
        let context = task.ctx().clone();
        let run = self.inner.call(task);
        Box::pin(async move {
            let task_id = context.task_id().ok_or("the job has no id")?.clone();
            events.send(Event::Started(task_id.to_string())).await?;
            let result = run.await.map_err(Into::into);
            let stored = match &result {
                Ok(value) => serde_json::to_value(value).map_err(|err| err.to_string()),
                Err(err) => Err(err.to_string()),
            };
            let ended = TaskResult {
                task_id,
                attempt: context.attempt(),
                status: context.status(),
                result: stored,
            };
            events.send(Event::Ended(ended)).await?;
            result
        })
    }
}

/// The end of a [`run`]: once everything is stored that was reported before.
pub type Flush = oneshot::Sender<()>;

/// Starts to store what the jobs of `worker` report.
pub fn start(pool: PgPool, worker: String) -> (SaveLayer, mpsc::UnboundedSender<Flush>) {
    let (events, reported) = mpsc::channel(WAITING);
    let (flush, flushes) = mpsc::unbounded_channel();
    tokio::spawn(run(pool, worker, reported, flushes));
    (SaveLayer(events), flush)
}

async fn run(
    pool: PgPool,
    worker: String,
    mut events: mpsc::Receiver<Event>,
    mut flushes: mpsc::UnboundedReceiver<Flush>,
) {
    let mut batch = Vec::new();
    loop {
        let flush = tokio::select! {
            biased;
            count = events.recv_many(&mut batch, AT_ONCE) => {
                if count == 0 {
                    return;
                }
                None
            }
            flush = flushes.recv() => match flush {
                Some(flush) => Some(flush),
                // The worker is gone, but its last jobs may still report
                None => {
                    while events.recv_many(&mut batch, AT_ONCE).await > 0 {
                        save(&pool, &worker, &mut batch, Some(LAST_TRIES)).await;
                    }
                    return;
                }
            },
        };
        let tries = flush.as_ref().map(|_| LAST_TRIES);
        if flush.is_some() {
            while let Ok(event) = events.try_recv() {
                batch.push(event);
            }
        }
        save(&pool, &worker, &mut batch, tries).await;
        if let Some(flush) = flush {
            if let Err(err) = give_back(&pool, &worker).await {
                tracing::warn!(error = %err, "jobs that did not start wait until this worker counts as gone");
            }
            let _ = flush.send(());
        }
    }
}

/// Gives back jobs that did not start: apalis drops a fetch that is under way when it stops, though
/// PostgreSQL may have done it.
async fn give_back(pool: &PgPool, worker: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE apalis.jobs SET status = 'Pending', lock_by = NULL, lock_at = NULL
         WHERE lock_by = $1 AND status = 'Queued'",
    )
    .bind(worker)
    .execute(pool)
    .await?;
    Ok(())
}

/// Stores the batch and empties it. Without `tries`, until it works: a job that is not stored as
/// done would stay with a worker that lives.
async fn save(pool: &PgPool, worker: &str, batch: &mut Vec<Event>, tries: Option<u32>) {
    let mut ended = Vec::new();
    let mut started = Vec::new();
    for event in batch.drain(..) {
        match event {
            Event::Started(id) => started.push(id),
            Event::Ended(result) => ended.push(result),
        }
    }
    // Most are over by now
    let over: HashSet<String> = ended.iter().map(|r| r.task_id.to_string()).collect();
    started.retain(|id| !over.contains(id));
    if started.is_empty() && ended.is_empty() {
        return;
    }

    let mut delay = RETRY;
    let mut failures = 0;
    while let Err(err) = store(pool, worker, &started, &ended).await {
        // Such as text with a NUL, which no try will store
        if is_invalid(&err) && replace_invalid(pool, worker, &mut ended).await {
            continue;
        }
        failures += 1;
        // Later, it could take the job from a worker that has it by then
        started.clear();
        if tries.is_some_and(|tries| failures >= tries) {
            tracing::error!(error = %err, jobs = ended.len(), "the results of jobs could not be stored, they will run again");
            return;
        }
        tracing::warn!(error = %err, jobs = ended.len(), "the results of jobs could not be stored, trying again");
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(MAX_RETRY);
    }
}

async fn store(
    pool: &PgPool,
    worker: &str,
    started: &[String],
    ended: &[ResultPayload],
) -> Result<(), apalis_postgres::Error> {
    let mut tx = pool.begin().await?;
    for ended in ended.chunks(AT_ONCE) {
        let ended: Vec<_> = ended.iter().collect();
        handle_results(&mut *tx, &ended, worker).await?;
    }
    if !started.is_empty() {
        lock_tasks(&mut *tx, started, worker).await?;
    }
    tx.commit().await?;
    Ok(())
}

fn is_invalid(err: &apalis_postgres::Error) -> bool {
    match err {
        apalis_postgres::Error::Database(sqlx::Error::Database(err)) => {
            err.code().is_some_and(|code| code.starts_with("22"))
        }
        _ => false,
    }
}

/// Replaces results that PostgreSQL refuses. False if there are none.
async fn replace_invalid(pool: &PgPool, worker: &str, ended: &mut [ResultPayload]) -> bool {
    let mut replaced = false;
    for result in ended {
        let one = std::slice::from_ref(&*result);
        if let Err(err) = store(pool, worker, &[], one).await {
            if is_invalid(&err) {
                result.result = match &result.result {
                    Ok(_) => Ok(Value::Null),
                    Err(_) => Err(format!("the error could not be stored: {err}")),
                };
                replaced = true;
            }
        }
    }
    replaced
}
