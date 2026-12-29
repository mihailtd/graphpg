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

        let depth = format!(
            "SELECT job_type, {} AS status, COUNT(*)::bigint AS total FROM apalis.jobs GROUP BY 1, 2",
            shown_status(schema, "jobs")
        );
        if let Ok(rows) = sqlx::query(AssertSqlSafe(depth)).fetch_all(pool).await {
            out.push_str("# HELP graphpg_worker_queue_depth Number of jobs in apalis.jobs by queue and state.\n");
            out.push_str("# TYPE graphpg_worker_queue_depth gauge\n");
            for row in rows {
                let queue: String = row.get("job_type");
                let state: String = row.get("status");
                let total: i64 = row.get("total");
                out.push_str(&format!(
                    "graphpg_worker_queue_depth{{queue=\"{}\",state=\"{}\"}} {}\n",
                    escape_label(&queue),
                    escape_label(&state),
                    total
                ));
            }
        }

        if let Ok(active) = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*)::bigint FROM apalis.workers WHERE last_seen > now() - make_interval(secs => $1)",
        )
        .bind(dead_after.as_secs_f64())
        .fetch_one(pool)
        .await
        {
            out.push_str("# HELP graphpg_worker_active_workers Workers with a recent heartbeat (heartbeat_interval * missed_heartbeats).\n");
            out.push_str("# TYPE graphpg_worker_active_workers gauge\n");
            out.push_str(&format!("graphpg_worker_active_workers {active}\n"));
        }

        out
    }
}

fn escape_label(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}
