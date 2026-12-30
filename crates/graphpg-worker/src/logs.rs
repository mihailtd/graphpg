//! The logs of every process in one table, `<schema>.logs`, which the UI shows.
//!
//! [`channel`] makes a `tracing` layer and the receiver of what it records. Events wait in memory
//! (a bounded queue: logging never waits for the database) and [`run`] writes them in batches. The
//! table has one partition an hour, so logs expire by dropping partitions, without a `DELETE`.

use crate::config::LogStoreConfig;
use crate::db::quote_ident;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::{AssertSqlSafe, PgPool, Row};
use std::fmt::Debug;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber;
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::NoSubscriber;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

/// Events kept in memory while the database is slow or away; more are dropped and counted.
const CAPACITY: usize = 10_000;
const BATCH: usize = 500;
const FLUSH_EVERY: Duration = Duration::from_secs(1);
const MAINTAIN_EVERY: Duration = Duration::from_secs(60);
const SHUTDOWN_FLUSH: Duration = Duration::from_secs(3);
/// Longest text kept of a message or a field.
const MAX_TEXT: usize = 4096;
/// Target of this module's own events, which only go to the process's output: storing them could
/// log again.
const OWN_TARGET: &str = "graphpg_worker::log_store";

const DEFAULT_PAGE: i64 = 200;
const MAX_PAGE: i64 = 1000;

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    at: DateTime<Utc>,
    level: &'static str,
    target: String,
    message: String,
    job_id: Option<String>,
    fields: Map<String, Value>,
}

/// Sends events to the writer.
pub struct LogLayer {
    sender: mpsc::Sender<LogEntry>,
    dropped: Arc<AtomicU64>,
}

/// What the layer recorded, for [`run`].
pub struct LogReceiver {
    receiver: mpsc::Receiver<LogEntry>,
    dropped: Arc<AtomicU64>,
}

pub fn channel() -> (LogLayer, LogReceiver) {
    let (sender, receiver) = mpsc::channel(CAPACITY);
    let dropped = Arc::new(AtomicU64::new(0));
    (
        LogLayer {
            sender,
            dropped: dropped.clone(),
        },
        LogReceiver { receiver, dropped },
    )
}

#[derive(Default)]
struct Fields(Map<String, Value>);

impl Fields {
    fn text(&mut self, field: &Field, value: &str) {
        self.0
            .insert(field.name().to_string(), Value::String(clean(value)));
    }
}

/// `text` as PostgreSQL can store it, and not longer than [`MAX_TEXT`].
fn clean(text: &str) -> String {
    let mut text = text.replace('\0', "");
    if text.len() > MAX_TEXT {
        let end = (0..=MAX_TEXT)
            .rev()
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(0);
        text.truncate(end);
        text.push('…');
    }
    text
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.text(field, &format!("{value:?}"));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.text(field, value);
    }
    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.text(field, &value.to_string());
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().to_string(), value.into());
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_string(), value.into());
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.0.insert(field.name().to_string(), value.into());
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().to_string(), value.into());
    }
}

/// The job a span is about.
struct SpanJob(String);
/// The trace of a run, of its span.
struct SpanTrace(String);

fn remember<S>(fields: &Fields, id: &Id, ctx: &Context<'_, S>)
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let Some(span) = ctx.span(id) else { return };
    if let Some(job) = job_of(fields) {
        span.extensions_mut().replace(SpanJob(job));
    }
    if let Some(trace) = fields.0.get("trace_id").and_then(Value::as_str) {
        span.extensions_mut().replace(SpanTrace(trace.to_string()));
    }
}

fn job_of(fields: &Fields) -> Option<String> {
    ["task_id", "job_id"]
        .iter()
        .find_map(|name| fields.0.get(*name)?.as_str().map(str::to_string))
}

impl<S> Layer<S> for LogLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        remember(&fields, id, &ctx);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        values.record(&mut fields);
        remember(&fields, id, &ctx);
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        if meta.target() == OWN_TARGET || meta.target().starts_with("sqlx") {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        let job_id = job_of(&fields).or_else(|| {
            ctx.event_scope(event)?
                .find_map(|span| span.extensions().get::<SpanJob>().map(|job| job.0.clone()))
        });
        let trace = ctx.event_scope(event).and_then(|mut scope| {
            scope.find_map(|span| Some(span.extensions().get::<SpanTrace>()?.0.clone()))
        });
        if let Some(trace) = trace {
            fields.0.entry("trace_id").or_insert(Value::String(trace));
        }
        let message = match fields.0.remove("message") {
            Some(Value::String(message)) => message,
            _ => String::new(),
        };
        let entry = LogEntry {
            at: Utc::now(),
            level: meta.level().as_str(),
            target: meta.target().to_string(),
            message,
            job_id,
            fields: fields.0,
        };
        if self.sender.try_send(entry).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The name of this process in the logs: the container's.
fn instance() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("pid-{}", std::process::id()))
}

async fn stop_signal(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|v| *v).await;
}

/// Stores what `logs` receives until `shutdown`, and drops the logs that expired.
pub async fn run(
    pool: PgPool,
    schema: String,
    config: LogStoreConfig,
    mut logs: LogReceiver,
    mut shutdown: watch::Receiver<bool>,
) {
    let instance = instance();
    let mut batch: Vec<LogEntry> = Vec::with_capacity(BATCH);
    let mut maintain = tokio::time::interval(MAINTAIN_EVERY);
    let mut failing = false;
    let mut closing = shutdown.clone();
    loop {
        let mut stopping = false;
        tokio::select! {
            _ = maintain.tick() => {
                if let Err(error) = maintain_logs(&pool, &schema, &config).await {
                    tracing::warn!(target: OWN_TARGET, %error, "expired logs were not removed; trying again in a minute");
                }
            }
            received = logs.receiver.recv_many(&mut batch, BATCH) => {
                if received == 0 {
                    return;
                }
                // Fill the batch for a moment: one insert instead of many
                let deadline = tokio::time::Instant::now() + FLUSH_EVERY;
                while batch.len() < BATCH {
                    let missing = BATCH - batch.len();
                    tokio::select! {
                        more = logs.receiver.recv_many(&mut batch, missing) => {
                            if more == 0 { break; }
                        }
                        _ = tokio::time::sleep_until(deadline) => break,
                        _ = stop_signal(&mut closing) => break,
                    }
                }
            }
            _ = stop_signal(&mut shutdown) => stopping = true,
        }
        if stopping {
            let rest = async {
                loop {
                    while batch.len() < BATCH {
                        match logs.receiver.try_recv() {
                            Ok(entry) => batch.push(entry),
                            Err(_) => break,
                        }
                    }
                    if batch.is_empty() {
                        return;
                    }
                    let _ = store(&pool, &schema, &config, &instance, &batch).await;
                    batch.clear();
                }
            };
            let _ = tokio::time::timeout(SHUTDOWN_FLUSH, rest).await;
            return;
        }
        if batch.is_empty() {
            continue;
        }
        let dropped = logs.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            batch.push(LogEntry {
                at: Utc::now(),
                level: "WARN",
                target: OWN_TARGET.to_string(),
                message: format!("{dropped} log entries were not stored: too many at once"),
                job_id: None,
                fields: Map::new(),
            });
        }
        let stored = store(&pool, &schema, &config, &instance, &batch).await;
        if stored.is_err() {
            logs.dropped
                .fetch_add(batch.len() as u64, Ordering::Relaxed);
        }
        report(&mut failing, stored);
        batch.clear();
    }
}

/// Says once that logs are not stored, and once that they are again.
fn report(failing: &mut bool, result: Result<(), sqlx::Error>) {
    match result {
        Ok(()) if *failing => {
            *failing = false;
            tracing::info!(target: OWN_TARGET, "logs are stored in PostgreSQL again");
        }
        Err(error) if !*failing => {
            *failing = true;
            tracing::warn!(target: OWN_TARGET, %error, "logs cannot be stored in PostgreSQL; they are only in this output");
        }
        _ => {}
    }
}

async fn store(
    pool: &PgPool,
    schema: &str,
    config: &LogStoreConfig,
    instance: &str,
    batch: &[LogEntry],
) -> Result<(), sqlx::Error> {
    match insert(pool, schema, instance, batch).await {
        // No partition for this hour: the last maintenance did not run
        Err(sqlx::Error::Database(err)) if err.code().as_deref() == Some("23514") => {
            maintain_logs(pool, schema, config).await?;
            insert(pool, schema, instance, batch).await
        }
        other => other,
    }
}

async fn insert(
    pool: &PgPool,
    schema: &str,
    instance: &str,
    batch: &[LogEntry],
) -> Result<(), sqlx::Error> {
    // The clock of a container can be off, and entries can have waited: their time stays within the
    // partitions there are
    let sql = format!(
        "INSERT INTO {}.logs (at, level, target, message, job_id, fields, instance)
         SELECT greatest(least(r.at, now()), date_trunc('hour', now(), 'UTC') - interval '1 hour'),
                r.level, r.target, r.message, r.job_id, r.fields, $2
         FROM jsonb_to_recordset($1)
              AS r(at timestamptz, level text, target text, message text, job_id text, fields jsonb)",
        quote_ident(schema)
    );
    sqlx::query(AssertSqlSafe(sql))
        .bind(sqlx::types::Json(batch))
        .bind(instance)
        .execute(pool)
        .with_subscriber(NoSubscriber::default())
        .await?;
    Ok(())
}

/// Makes the partitions of this hour and the next, and drops those past `retention` or, oldest
/// first, over `max_size_mb`.
pub async fn maintain_logs(
    pool: &PgPool,
    schema: &str,
    config: &LogStoreConfig,
) -> Result<(), sqlx::Error> {
    let sql = format!(
        "SELECT {}.maintain_logs(make_interval(secs => $1), $2)",
        quote_ident(schema)
    );
    sqlx::query(AssertSqlSafe(sql))
        .bind(config.retention.0.as_secs_f64())
        .bind(i64::from(config.max_size_mb) * 1024 * 1024)
        .execute(pool)
        .with_subscriber(NoSubscriber::default())
        .await?;
    Ok(())
}

#[derive(Debug, Deserialize, Default)]
pub struct LogsQuery {
    /// This level and those more severe.
    pub level: Option<String>,
    pub job: Option<String>,
    /// Text in the message, the instance, the job id or the fields.
    pub search: Option<String>,
    /// Continue after this entry (`next` of the previous page).
    pub before: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct LogPage {
    pub logs: Vec<StoredLog>,
    pub next: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct StoredLog {
    pub id: String,
    pub at: DateTime<Utc>,
    pub level: String,
    pub target: String,
    pub message: String,
    pub job_id: Option<String>,
    pub instance: String,
    pub fields: Value,
}

fn cursor(entry: &StoredLog) -> String {
    format!("{}_{}", entry.at.timestamp_micros(), entry.id)
}

fn parse_cursor(cursor: &str) -> Option<(DateTime<Utc>, i64)> {
    let (at, id) = cursor.split_once('_')?;
    Some((
        DateTime::from_timestamp_micros(at.parse().ok()?)?,
        id.parse().ok()?,
    ))
}

/// Logs of every process, newest first.
pub async fn list(pool: &PgPool, schema: &str, query: &LogsQuery) -> Result<LogPage, sqlx::Error> {
    const LEVELS: [&str; 5] = ["ERROR", "WARN", "INFO", "DEBUG", "TRACE"];
    let set = |value: &Option<String>| value.clone().filter(|v| !v.is_empty());
    let levels = set(&query.level).map(|level| {
        let last = LEVELS.iter().position(|l| l.eq_ignore_ascii_case(&level));
        LEVELS[..=last.unwrap_or(LEVELS.len() - 1)].to_vec()
    });
    let (before_at, before_id) = query.before.as_deref().and_then(parse_cursor).unzip();
    let limit = query.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let sql = format!(
        "SELECT id::text AS id, at, level, target, message, job_id, instance, fields
         FROM {}.logs
         WHERE ($1::text[] IS NULL OR level = ANY($1))
           AND ($2::text IS NULL OR job_id = $2)
           AND ($3::text IS NULL OR strpos(lower(concat_ws(' ', message, instance, job_id, fields)), lower($3)) > 0)
           AND ($4::timestamptz IS NULL OR (at, id) < ($4, $5))
         ORDER BY at DESC, id DESC
         LIMIT $6",
        quote_ident(schema)
    );
    // A search for something rare reads every partition
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = '10s'")
        .execute(&mut *tx)
        .await?;
    let rows = sqlx::query(AssertSqlSafe(sql))
        .bind(levels)
        .bind(set(&query.job))
        .bind(set(&query.search))
        .bind(before_at)
        .bind(before_id)
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let page = usize::try_from(limit).unwrap_or(usize::MAX);
    let more = rows.len() > page;
    let logs: Vec<StoredLog> = rows
        .iter()
        .take(page)
        .map(|row| StoredLog {
            id: row.get("id"),
            at: row.get("at"),
            level: row.get("level"),
            target: row.get("target"),
            message: row.get("message"),
            job_id: row.get("job_id"),
            instance: row.get("instance"),
            fields: row.get("fields"),
        })
        .collect();
    let next = logs.last().filter(|_| more).map(cursor);
    Ok(LogPage { logs, next })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn records_events_with_the_job_of_their_span() {
        let (layer, mut logs) = channel();
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info_span!("task", task_id = "job-1", attempt = 1).in_scope(|| {
                tracing::info!(rows = 3, step = "save", "stored\0");
            });
            tracing::warn!(job_id = %"job-2", "second");
            tracing::warn!("{}", "é".repeat(9000));
            tracing::error!(target: "sqlx::query", "not stored");
            tracing::error!(target: OWN_TARGET, "not stored");
        });
        let first = logs.receiver.try_recv().unwrap();
        assert_eq!(first.message, "stored");
        assert_eq!(first.level, "INFO");
        assert_eq!(first.job_id.as_deref(), Some("job-1"));
        assert_eq!(first.fields["rows"], 3);
        assert_eq!(first.fields["step"], "save");
        let second = logs.receiver.try_recv().unwrap();
        assert_eq!(second.job_id.as_deref(), Some("job-2"));
        let long = logs.receiver.try_recv().unwrap();
        assert!(long.message.len() <= MAX_TEXT + '…'.len_utf8());
        assert!(logs.receiver.try_recv().is_err());
    }

    #[test]
    fn a_full_queue_drops_instead_of_waiting() {
        let (layer, logs) = channel();
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            for n in 0..CAPACITY + 5 {
                tracing::info!(n, "many");
            }
        });
        assert_eq!(logs.dropped.load(Ordering::Relaxed), 5);
    }
}
