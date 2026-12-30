//! Prometheus metrics for `graphpg-worker`.

use crate::api::shown_status;
use sqlx::{AssertSqlSafe, PgPool, Row};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DURATION_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum JobOutcome {
    Completed,
    Retry,
    Dead,
    Snoozed,
}

impl JobOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Retry => "retry",
            Self::Dead => "dead",
            Self::Snoozed => "snoozed",
        }
    }
}

#[derive(Default)]
struct HistogramData {
    counts: [u64; DURATION_BUCKETS.len()],
    total_count: u64,
    sum_seconds: f64,
}

#[derive(Default)]
struct MetricsInner {
    jobs_total: BTreeMap<(String, String, JobOutcome), u64>,
    durations: BTreeMap<(String, String), HistogramData>,
}

pub struct WorkerMetrics {
    start_unix_seconds: f64,
    inner: Mutex<MetricsInner>,
}

impl Default for WorkerMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerMetrics {
    pub fn new() -> Self {
        let start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        Self {
            start_unix_seconds: start,
            inner: Mutex::new(MetricsInner::default()),
        }
    }

    pub fn record(&self, queue: &str, target: &str, outcome: JobOutcome, elapsed: Duration) {
        let secs = elapsed.as_secs_f64();
        #[cfg(feature = "otel")]
        if let Some(export) = export::current() {
            export.job(queue, target, outcome, secs);
        }
        let mut guard = self.inner.lock().expect("metrics mutex poisoned");
        *guard
            .jobs_total
            .entry((queue.to_string(), target.to_string(), outcome))
            .or_insert(0) += 1;
        let hist = guard
            .durations
            .entry((queue.to_string(), target.to_string()))
            .or_default();
        hist.total_count += 1;
        hist.sum_seconds += secs;
        for (idx, bound) in DURATION_BUCKETS.iter().enumerate() {
            if secs <= *bound {
                hist.counts[idx] += 1;
            }
        }
    }

    pub async fn render_prometheus(
        &self,
        pool: &PgPool,
        schema: &str,
        dead_after: Duration,
    ) -> String {
        let mut out = String::new();
        out.push_str("# HELP graphpg_worker_build_info Build metadata.\n");
        out.push_str("# TYPE graphpg_worker_build_info gauge\n");
        out.push_str(&format!(
            "graphpg_worker_build_info{{version=\"{}\"}} 1\n",
            env!("CARGO_PKG_VERSION")
        ));
        out.push_str("# HELP process_start_time_seconds Start time of the process since unix epoch in seconds.\n");
        out.push_str("# TYPE process_start_time_seconds gauge\n");
        out.push_str(&format!(
            "process_start_time_seconds {:.3}\n",
            self.start_unix_seconds
        ));

        {
            let guard = self.inner.lock().expect("metrics mutex poisoned");
            out.push_str("# HELP graphpg_worker_jobs_total Total jobs executed by outcome.\n");
            out.push_str("# TYPE graphpg_worker_jobs_total counter\n");
            for ((queue, target, outcome), count) in &guard.jobs_total {
                out.push_str(&format!(
                    "graphpg_worker_jobs_total{{queue=\"{}\",target=\"{}\",outcome=\"{}\"}} {}\n",
                    escape_label(queue),
                    escape_label(target),
                    outcome.as_str(),
                    count
                ));
            }

            out.push_str("# HELP graphpg_worker_job_duration_seconds Job execution duration.\n");
            out.push_str("# TYPE graphpg_worker_job_duration_seconds histogram\n");
            for ((queue, target), hist) in &guard.durations {
                let q = escape_label(queue);
                let t = escape_label(target);
                for (idx, bound) in DURATION_BUCKETS.iter().enumerate() {
                    out.push_str(&format!(
                        "graphpg_worker_job_duration_seconds_bucket{{queue=\"{q}\",target=\"{t}\",le=\"{bound}\"}} {}\n",
                        hist.counts[idx]
                    ));
                }
                out.push_str(&format!(
                    "graphpg_worker_job_duration_seconds_bucket{{queue=\"{q}\",target=\"{t}\",le=\"+Inf\"}} {}\n",
                    hist.total_count
                ));
                out.push_str(&format!(
                    "graphpg_worker_job_duration_seconds_sum{{queue=\"{q}\",target=\"{t}\"}} {:.6}\n",
                    hist.sum_seconds
                ));
                out.push_str(&format!(
                    "graphpg_worker_job_duration_seconds_count{{queue=\"{q}\",target=\"{t}\"}} {}\n",
                    hist.total_count
                ));
            }
        }

        if let Ok(depths) = queue_depths(pool, schema).await {
            out.push_str("# HELP graphpg_worker_queue_depth Number of jobs in apalis.jobs by queue and state.\n");
            out.push_str("# TYPE graphpg_worker_queue_depth gauge\n");
            for (queue, state, total) in depths {
                out.push_str(&format!(
                    "graphpg_worker_queue_depth{{queue=\"{}\",state=\"{}\"}} {}\n",
                    escape_label(&queue),
                    escape_label(&state),
                    total
                ));
            }
        }

        if let Ok(active) = active_workers(pool, dead_after).await {
            out.push_str("# HELP graphpg_worker_active_workers Workers with a recent heartbeat (heartbeat_interval * missed_heartbeats).\n");
            out.push_str("# TYPE graphpg_worker_active_workers gauge\n");
            out.push_str(&format!("graphpg_worker_active_workers {active}\n"));
        }

        out
    }
}

/// The number of jobs, by queue and state.
async fn queue_depths(
    pool: &PgPool,
    schema: &str,
) -> Result<Vec<(String, String, i64)>, sqlx::Error> {
    let sql = format!(
        "SELECT job_type, {} AS status, COUNT(*)::bigint AS total FROM apalis.jobs GROUP BY 1, 2",
        shown_status(schema, "jobs")
    );
    let rows = sqlx::query(AssertSqlSafe(sql)).fetch_all(pool).await?;
    Ok(rows
        .iter()
        .map(|row| (row.get("job_type"), row.get("status"), row.get("total")))
        .collect())
}

async fn active_workers(pool: &PgPool, dead_after: Duration) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM apalis.workers WHERE last_seen > now() - make_interval(secs => $1)",
    )
    .bind(dead_after.as_secs_f64())
    .fetch_one(pool)
    .await
}

#[cfg(feature = "otel")]
pub use export::{export_to, run as export_queues};

/// The same metrics as OpenTelemetry instruments. Prometheus names them as [`WorkerMetrics`] does.
#[cfg(feature = "otel")]
mod export {
    use super::{active_workers, queue_depths, JobOutcome, DURATION_BUCKETS};
    use opentelemetry::metrics::{Counter, Gauge, Histogram, Meter};
    use opentelemetry::KeyValue;
    use sqlx::PgPool;
    use std::collections::BTreeSet;
    use std::sync::OnceLock;
    use std::time::Duration;
    use tokio::sync::watch;

    static CURRENT: OnceLock<Export> = OnceLock::new();

    pub struct Export {
        jobs: Counter<u64>,
        duration: Histogram<f64>,
        depth: Gauge<i64>,
        workers: Gauge<i64>,
        interval: Duration,
    }

    pub fn current() -> Option<&'static Export> {
        CURRENT.get()
    }

    /// From now on, metrics go to `meter` too, which is read every `interval`.
    pub fn export_to(meter: &Meter, interval: Duration) {
        let export = Export {
            jobs: meter
                .u64_counter("graphpg_worker.jobs")
                .with_description("Total jobs executed by outcome.")
                .build(),
            duration: meter
                .f64_histogram("graphpg_worker.job.duration")
                .with_unit("s")
                .with_description("Job execution duration.")
                .with_boundaries(DURATION_BUCKETS.to_vec())
                .build(),
            depth: meter
                .i64_gauge("graphpg_worker.queue.depth")
                .with_description("Number of jobs in apalis.jobs by queue and state.")
                .build(),
            workers: meter
                .i64_gauge("graphpg_worker.active_workers")
                .with_description("Workers with a recent heartbeat.")
                .build(),
            interval,
        };
        let _ = CURRENT.set(export);
    }

    impl Export {
        pub fn job(&self, queue: &str, target: &str, outcome: JobOutcome, seconds: f64) {
            let of = [
                KeyValue::new("queue", queue.to_string()),
                KeyValue::new("target", target.to_string()),
                KeyValue::new("outcome", outcome.as_str()),
            ];
            self.jobs.add(1, &of);
            self.duration.record(seconds, &of[..2]);
        }
    }

    /// Reads what only the database knows before each export.
    pub async fn run(
        pool: PgPool,
        schema: String,
        dead_after: Duration,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let Some(export) = current() else { return };
        let mut before: BTreeSet<(String, String)> = BTreeSet::new();
        loop {
            if let Ok(depths) = queue_depths(&pool, &schema).await {
                // A gauge keeps its last value: states without jobs left are zero
                let mut gone = std::mem::take(&mut before);
                for (queue, state, total) in depths {
                    let key = (queue, state);
                    gone.remove(&key);
                    export.depth.record(total, &attributes(&key));
                    before.insert(key);
                }
                for key in gone {
                    export.depth.record(0, &attributes(&key));
                    before.insert(key);
                }
            }
            if let Ok(active) = active_workers(&pool, dead_after).await {
                export.workers.record(active, &[]);
            }
            tokio::select! {
                _ = tokio::time::sleep(export.interval) => {}
                _ = shutdown.wait_for(|v| *v) => return,
            }
        }
    }

    fn attributes((queue, state): &(String, String)) -> [KeyValue; 2] {
        [
            KeyValue::new("queue", queue.clone()),
            KeyValue::new("state", state.clone()),
        ]
    }
}

fn escape_label(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}
