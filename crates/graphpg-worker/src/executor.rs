//! Job envelope, exponential backoff, target pausing, and target execution (`http` and `sql`).

use crate::config::{RetryConfig, TargetConfig, UnknownTargetPolicy, WorkerConfig};
use crate::db::{self, quote_ident, PauseSnapshot};
use crate::metrics::{JobOutcome, WorkerMetrics};
use crate::redirects::{self, Follow};
use crate::session::Session;
use crate::signing::sign_webhook;
use crate::telemetry;
use crate::workflow::Workflows;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, PgPool};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tracing::{Instrument, Span};

const PAUSE_CACHE_TTL: Duration = Duration::from_secs(2);

/// Payload envelope stored inside `apalis.jobs.job` as JSON.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JobEnvelope {
    pub target: String,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<String>,
    /// The W3C trace of the request, or the run, that added the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traceparent: Option<String>,
    /// The user whose request, or run, added the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<Session>,
}

#[derive(Debug, Error)]
pub enum ExecutionError {
    #[error("{0}")]
    Retryable(String),
    #[error("{0}")]
    Abort(String),
    #[error("{reason}")]
    Snooze { delay: Duration, reason: String },
}

#[derive(Debug, Serialize)]
struct WebhookBody<'a> {
    id: &'a str,
    queue: &'a str,
    target: &'a str,
    attempt: usize,
    payload: &'a serde_json::Value,
}

/// Short-lived cache of paused targets, queues, and flags backed by `<schema>.paused_*`.
pub struct PauseCache {
    pool: PgPool,
    schema: String,
    state: RwLock<Option<(Instant, PauseSnapshot)>>,
}

impl PauseCache {
    pub fn new(pool: PgPool, schema: impl Into<String>) -> Self {
        Self {
            pool,
            schema: schema.into(),
            state: RwLock::new(None),
        }
    }

    pub fn invalidate(&self) {
        *self.state.write().expect("pause cache lock poisoned") = None;
    }

    pub async fn pause_reason(
        &self,
        queue: &str,
        target: &str,
        flags: &[String],
    ) -> Option<String> {
        {
            let guard = self.state.read().expect("pause cache lock poisoned");
            if let Some((fetched_at, snapshot)) = guard.as_ref() {
                if fetched_at.elapsed() < PAUSE_CACHE_TTL {
                    return match_pause_reason(snapshot, queue, target, flags);
                }
            }
        }
        match db::load_pause_snapshot(&self.pool, &self.schema).await {
            Ok(snapshot) => {
                let reason = match_pause_reason(&snapshot, queue, target, flags);
                *self.state.write().expect("pause cache lock poisoned") =
                    Some((Instant::now(), snapshot));
                reason
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to refresh pause cache");
                None
            }
        }
    }
}

fn match_pause_reason(
    snapshot: &PauseSnapshot,
    queue: &str,
    target: &str,
    flags: &[String],
) -> Option<String> {
    if snapshot.queues.contains(queue) {
        return Some(format!("queue `{queue}` is paused"));
    }
    if snapshot.targets.contains(target) {
        return Some(format!("target `{target}` is paused"));
    }
    for flag in flags {
        if snapshot.flags.contains(flag.as_str()) {
            return Some(format!("flag `{flag}` is paused"));
        }
    }
    None
}

/// Marks the span of a run as failed unless it ends by itself.
struct Unfinished(Option<Span>);

impl Drop for Unfinished {
    fn drop(&mut self) {
        if let Some(span) = self.0.take() {
            span.record("otel.status_code", "ERROR");
            span.record("otel.status_message", "stopped before it was done");
        }
    }
}

pub struct JobExecutor {
    pool: PgPool,
    http: reqwest::Client,
    targets: BTreeMap<String, TargetConfig>,
    default_timeout: Duration,
    unknown_target: UnknownTargetPolicy,
    unknown_target_snooze: Duration,
    schema: String,
    pause_recheck_interval: Duration,
    pause_cache: Arc<PauseCache>,
    metrics: Arc<WorkerMetrics>,
    workflows: Workflows,
}

impl JobExecutor {
    pub fn new(pool: PgPool, config: &WorkerConfig, metrics: Arc<WorkerMetrics>) -> Self {
        let pause_cache = Arc::new(PauseCache::new(pool.clone(), config.worker.schema.clone()));
        Self {
            workflows: Workflows::new(pool.clone(), config),
            pool,
            http: redirects::client(Follow::SameServerAndRequest),
            targets: config.worker.targets.clone(),
            default_timeout: Duration::from_secs(30),
            unknown_target: config.worker.unknown_target,
            unknown_target_snooze: config.worker.unknown_target_snooze.0,
            schema: config.worker.schema.clone(),
            pause_recheck_interval: config.worker.pause_recheck_interval.0,
            pause_cache,
            metrics,
        }
    }

    pub fn pause_cache(&self) -> Arc<PauseCache> {
        self.pause_cache.clone()
    }

    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Runs a job. `first`: it did not start before. Also returns the span of the try, if it came
    /// to one, for what is still to say about it.
    pub async fn execute(
        &self,
        queue: &str,
        task_id: &str,
        attempt: usize,
        first: bool,
        max_attempts: i32,
        envelope: JobEnvelope,
    ) -> (Span, Result<(), ExecutionError>) {
        let mut span = Span::none();
        let result = self
            .run(
                queue,
                task_id,
                attempt,
                first,
                max_attempts,
                envelope,
                &mut span,
            )
            .await;
        (span, result)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        queue: &str,
        task_id: &str,
        attempt: usize,
        first: bool,
        max_attempts: i32,
        envelope: JobEnvelope,
        span: &mut Span,
    ) -> Result<(), ExecutionError> {
        let started = Instant::now();
        let target_name = envelope.target.clone();

        if let Some(reason) = self
            .pause_cache
            .pause_reason(queue, &target_name, &envelope.flags)
            .await
        {
            self.metrics
                .record(queue, &target_name, JobOutcome::Snoozed, started.elapsed());
            return Err(ExecutionError::Snooze {
                delay: self.pause_recheck_interval,
                reason,
            });
        }

        let found = match self.targets.get(&target_name) {
            None | Some(TargetConfig::Workflow(_)) => {
                match self.workflows.find(&target_name, task_id).await {
                    Ok(found) => found,
                    Err(err) => {
                        let outcome = outcome(&err, attempt, max_attempts);
                        self.metrics
                            .record(queue, &target_name, outcome, started.elapsed());
                        return Err(err);
                    }
                }
            }
            Some(_) => None,
        };
        // Those of the database run in the queue they were added to: it may have changed since
        let stored = found.is_some() && !self.targets.contains_key(&target_name);
        let target = self.targets.get(&target_name);
        if target.is_none() && !stored {
            return match self.unknown_target {
                UnknownTargetPolicy::Snooze => {
                    self.metrics.record(
                        queue,
                        &target_name,
                        JobOutcome::Snoozed,
                        started.elapsed(),
                    );
                    Err(ExecutionError::Snooze {
                        delay: self.unknown_target_snooze,
                        reason: format!(
                            "unknown target `{target_name}`; snoozing for rolling deploy"
                        ),
                    })
                }
                UnknownTargetPolicy::Abort => {
                    self.metrics
                        .record(queue, &target_name, JobOutcome::Dead, started.elapsed());
                    Err(ExecutionError::Abort(format!(
                        "unknown target `{target_name}`"
                    )))
                }
            };
        }

        if let Some(target) = target.filter(|target| target.queue() != queue) {
            self.metrics
                .record(queue, &target_name, JobOutcome::Dead, started.elapsed());
            return Err(ExecutionError::Abort(format!(
                "target `{target_name}` belongs to queue `{}`, not `{queue}`",
                target.queue()
            )));
        }

        *span = tracing::info_span!(
            "job.run",
            otel.name = %format_args!("run {target_name}"),
            otel.kind = "consumer",
            otel.status_code = tracing::field::Empty,
            otel.status_message = tracing::field::Empty,
            // Not `messaging.*`: collectors name such spans after the queue
            queue,
            job_id = task_id,
            target = %target_name,
            attempt,
            outcome = tracing::field::Empty,
            trace_id = tracing::field::Empty,
        );
        let origin = envelope.traceparent.as_deref();
        telemetry::join_trace(span, &self.pool, &self.schema, task_id, first, origin).await;
        // A run that takes too long is dropped
        let mut unfinished = Unfinished(Some(span.clone()));

        let work = async {
            match target {
                Some(TargetConfig::Http {
                    url,
                    secret,
                    headers,
                    timeout,
                    retry_4xx,
                    ..
                }) => {
                    self.execute_http(
                        queue,
                        task_id,
                        attempt,
                        &envelope,
                        url,
                        secret.as_deref(),
                        headers,
                        timeout.map(|d| d.0).unwrap_or(self.default_timeout),
                        *retry_4xx,
                    )
                    .await
                }
                Some(TargetConfig::Sql {
                    role,
                    statement,
                    statement_timeout,
                    pass_payload,
                    ..
                }) => {
                    self.execute_sql(
                        role.as_deref(),
                        statement,
                        statement_timeout.map(|d| d.0),
                        *pass_payload,
                        &envelope.payload,
                    )
                    .await
                }
                Some(TargetConfig::Workflow(_)) | None => match &found {
                    Some(found) => {
                        self.workflows
                            .run(
                                found,
                                &target_name,
                                task_id,
                                attempt,
                                &envelope.payload,
                                envelope.session.as_ref(),
                            )
                            .await
                    }
                    None => Err(ExecutionError::Abort(format!(
                        "`{target_name}` is not a workflow"
                    ))),
                },
            }
        };
        let res = telemetry::as_run(task_id, origin, work)
            .instrument(span.clone())
            .await;
        unfinished.0 = None;

        let outcome = match &res {
            Ok(()) => JobOutcome::Completed,
            Err(err) => outcome(err, attempt, max_attempts),
        };
        span.record("outcome", outcome.as_str());
        if let Err(err @ (ExecutionError::Abort(_) | ExecutionError::Retryable(_))) = &res {
            span.record("otel.status_code", "ERROR");
            span.record("otel.status_message", tracing::field::display(err));
        }
        self.metrics
            .record(queue, &target_name, outcome, started.elapsed());
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_http(
        &self,
        queue: &str,
        task_id: &str,
        attempt: usize,
        envelope: &JobEnvelope,
        url: &str,
        secret: Option<&str>,
        headers: &BTreeMap<String, String>,
        timeout: Duration,
        retry_4xx: bool,
    ) -> Result<(), ExecutionError> {
        let body_bytes = serde_json::to_vec(&WebhookBody {
            id: task_id,
            queue,
            target: &envelope.target,
            attempt,
            payload: &envelope.payload,
        })
        .map_err(|e| ExecutionError::Abort(format!("failed to serialize webhook body: {e}")))?;

        let timestamp = Utc::now().timestamp();
        let mut req = self
            .http
            .post(url)
            .timeout(timeout)
            .header("content-type", "application/json")
            .header("webhook-id", task_id)
            .header("webhook-timestamp", timestamp.to_string());

        if let Some(traceparent) = telemetry::traceparent() {
            req = req.header("traceparent", traceparent);
        }
        if let Some(secret) = secret {
            let sig = sign_webhook(secret, task_id, timestamp, &body_bytes);
            req = req.header("webhook-signature", sig);
        }
        for (k, v) in headers {
            req = req.header(k, v);
        }

        let resp = req
            .body(body_bytes)
            .send()
            .await
            .map_err(|e| ExecutionError::Retryable(format!("HTTP request failed: {e}")))?;

        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        if let Some(to) = redirects::target(status, resp.url(), resp.headers()) {
            return Err(ExecutionError::Abort(format!(
                "target `{}` sends the job on to {to}, where the worker does not follow: set its `url` to that address if it is right",
                envelope.target
            )));
        }

        let err_msg = format!("target `{}` returned HTTP {}", envelope.target, status);
        let code = status.as_u16();
        if status.is_client_error() && !retry_4xx && code != 408 && code != 429 {
            Err(ExecutionError::Abort(err_msg))
        } else {
            Err(ExecutionError::Retryable(err_msg))
        }
    }

    async fn execute_sql(
        &self,
        role: Option<&str>,
        statement: &str,
        statement_timeout: Option<Duration>,
        pass_payload: bool,
        payload: &serde_json::Value,
    ) -> Result<(), ExecutionError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ExecutionError::Retryable(format!("begin tx failed: {e}")))?;

        db::set_origin(&mut tx)
            .await
            .map_err(|e| ExecutionError::Retryable(format!("set_config failed: {e}")))?;

        if let Some(role) = role {
            let set_role = format!("SET LOCAL ROLE {}", quote_ident(role));
            sqlx::query(AssertSqlSafe(set_role))
                .execute(&mut *tx)
                .await
                .map_err(|e| ExecutionError::Retryable(format!("SET LOCAL ROLE failed: {e}")))?;
        }

        if let Some(timeout) = statement_timeout {
            let ms = timeout.as_millis().max(1).min(i64::MAX as u128);
            let set_timeout = format!("SET LOCAL statement_timeout = '{ms}ms'");
            sqlx::query(AssertSqlSafe(set_timeout))
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    ExecutionError::Retryable(format!("SET LOCAL statement_timeout failed: {e}"))
                })?;
        }

        let exec_res = if pass_payload {
            sqlx::query(AssertSqlSafe(statement.to_string()))
                .bind(sqlx::types::Json(payload))
                .execute(&mut *tx)
                .await
        } else {
            sqlx::query(AssertSqlSafe(statement.to_string()))
                .execute(&mut *tx)
                .await
        };

        if let Err(err) = exec_res {
            return Err(classify_sql_error(err));
        }

        tx.commit()
            .await
            .map_err(|e| ExecutionError::Retryable(format!("commit tx failed: {e}")))?;
        Ok(())
    }
}

fn outcome(err: &ExecutionError, attempt: usize, max_attempts: i32) -> JobOutcome {
    match err {
        ExecutionError::Abort(_) => JobOutcome::Dead,
        ExecutionError::Snooze { .. } => JobOutcome::Snoozed,
        ExecutionError::Retryable(_) if (attempt as i32) >= max_attempts => JobOutcome::Dead,
        ExecutionError::Retryable(_) => JobOutcome::Retry,
    }
}

fn classify_sql_error(err: sqlx::Error) -> ExecutionError {
    if let sqlx::Error::Database(db_err) = &err {
        if let Some(code) = db_err.code() {
            // Class 22/23/42 constraint, syntax, or privilege errors are non-retryable.
            let c = code.as_ref();
            if c.starts_with("22") || c.starts_with("23") || c.starts_with("42") {
                return ExecutionError::Abort(format!("SQL error ({c}): {db_err}"));
            }
        }
    }
    ExecutionError::Retryable(format!("SQL execution failed: {err}"))
}

/// Computes exponential backoff `backoff * 2^(attempt - 1)` (1-indexed),
/// capped at `max_backoff`, with optional ±20% jitter.
pub fn compute_backoff_delay(retry: &RetryConfig, attempt: usize) -> Duration {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let shift = attempt.saturating_sub(1).min(20) as u32;
    let factor = 1u128 << shift;
    let base_ms = retry.backoff.0.as_millis().saturating_mul(factor);
    let cap_ms = retry.max_backoff.0.as_millis().max(1);
    let capped_ms = base_ms.min(cap_ms) as f64;

    let final_ms = if retry.jitter {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64;
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mixed = nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        // Deterministic pseudo-random factor in [0.80, 1.20].
        let unit = (mixed % 401) as f64 / 1000.0;
        let multiplier = 0.8 + unit;
        (capped_ms * multiplier).clamp(1.0, cap_ms as f64)
    } else {
        capped_ms.max(1.0)
    };

    Duration::from_millis(final_ms.round() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HumanDuration;

    #[test]
    fn computes_exponential_backoff_and_caps_at_max() {
        let retry = RetryConfig {
            max_attempts: 6,
            backoff: HumanDuration(Duration::from_secs(2)),
            max_backoff: HumanDuration(Duration::from_secs(10)),
            jitter: false,
        };
        assert_eq!(compute_backoff_delay(&retry, 1), Duration::from_secs(2));
        assert_eq!(compute_backoff_delay(&retry, 2), Duration::from_secs(4));
        assert_eq!(compute_backoff_delay(&retry, 3), Duration::from_secs(8));
        assert_eq!(compute_backoff_delay(&retry, 4), Duration::from_secs(10));
        assert_eq!(compute_backoff_delay(&retry, 10), Duration::from_secs(10));

        let jittered = RetryConfig {
            jitter: true,
            ..retry
        };
        let d = compute_backoff_delay(&jittered, 1);
        assert!(
            d >= Duration::from_millis(1600) && d <= Duration::from_millis(2400),
            "{d:?}"
        );
    }
}
