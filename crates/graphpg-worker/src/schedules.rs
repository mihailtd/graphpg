//! Workflows that run by themselves (`schedule` in their definition).
//!
//! Unlike the schedules of the configuration these change while the worker runs, so every worker
//! process looks at them all the time. The key of a job has the time it is for: whichever process
//! is first adds it, and the others find it there.

use crate::api::schedule_job_key;
use crate::config::{normalize_cron, QueueConfig, WorkerConfig, WorkflowSchedule};
use crate::db;
use crate::sealing::Sealer;
use crate::store::{self, schedule_name};
use crate::worker::missed_slot;
use chrono::{DateTime, TimeDelta, Utc};
use chrono_tz::Tz;
use cron::Schedule;
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::str::FromStr;
use std::time::Duration;
use tokio::sync::watch;

const INTERVAL: Duration = Duration::from_secs(2);
/// With `catch_up: none`, how late a run may be: for the time between two looks and a restart.
const LATE: TimeDelta = TimeDelta::seconds(60);

pub struct Scheduled {
    pub workflow: String,
    pub queue: String,
    pub schedule: WorkflowSchedule,
}

/// The workflows with a schedule, of the configuration and of the database.
pub async fn list(pool: &PgPool, config: &WorkerConfig) -> Result<Vec<Scheduled>, sqlx::Error> {
    let targets = &config.worker.targets;
    let mut all: Vec<Scheduled> = targets
        .iter()
        .filter_map(|(name, target)| {
            let workflow = target.workflow()?;
            Some(Scheduled {
                workflow: name.clone(),
                queue: workflow.queue.clone(),
                schedule: workflow.schedule.clone()?,
            })
        })
        .collect();
    let stored = store::schedules(pool, &config.worker.schema).await?;
    all.extend(
        stored
            .into_iter()
            .filter(|scheduled| !targets.contains_key(&scheduled.workflow)),
    );
    Ok(all)
}

pub async fn run(pool: PgPool, config: WorkerConfig, mut shutdown: watch::Receiver<bool>) {
    let mut failing = false;
    loop {
        match look(&pool, &config, Utc::now()).await {
            Ok(()) => failing = false,
            Err(err) => {
                if !failing {
                    tracing::warn!(error = %err, "the schedules of workflows cannot be read");
                }
                failing = true;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(INTERVAL) => {}
            _ = shutdown.wait_for(|v| *v) => return,
        }
    }
}

async fn look(pool: &PgPool, config: &WorkerConfig, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    let all = list(pool, config).await?;
    if all.is_empty() {
        return Ok(());
    }
    let schema = &config.worker.schema;
    let slots: BTreeMap<String, DateTime<Utc>> = db::list_schedule_slots(pool, schema).await?;
    let queues = config.effective_queues();
    for scheduled in all {
        let name = schedule_name(&scheduled.workflow);
        let Some(last) = slots.get(&name).copied() else {
            db::record_schedule_slot(pool, schema, &name, now).await?;
            continue;
        };
        let schedule = &scheduled.schedule;
        let (Ok(cron), Ok(tz)) = (
            Schedule::from_str(&normalize_cron(&schedule.cron)),
            Tz::from_str(&schedule.timezone),
        ) else {
            continue;
        };
        let Some(slot) = missed_slot(&cron, tz, Some(last), now, crate::config::CatchUp::Latest)
        else {
            continue;
        };
        if schedule.catch_up == crate::config::CatchUp::Latest || now - slot <= LATE {
            let max_attempts = queues
                .get(&scheduled.queue)
                .map_or(10, QueueConfig::effective_max_attempts);
            db::enqueue_job(
                pool,
                schema,
                &scheduled.queue,
                &scheduled.workflow,
                &Sealer::of(config).seal(&schedule.payload),
                now,
                Some(&schedule_job_key(&name, slot)),
                0,
                max_attempts,
            )
            .await?;
            tracing::debug!(workflow = %scheduled.workflow, %slot, "added a scheduled run");
        }
        db::record_schedule_slot(pool, schema, &name, slot).await?;
    }
    Ok(())
}
