//! Workflows that are stored in the database (made in the UI or through the API), and what runs
//! wait for.

use crate::changes::{self, Trigger};
use crate::db::quote_ident;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgPool, Row};
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct StoredWorkflow {
    pub name: String,
    pub version: i32,
    pub definition: Value,
    pub created_at: DateTime<Utc>,
    pub created_by: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Version {
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub created_by: Option<String>,
}

fn stored(row: &sqlx::postgres::PgRow) -> StoredWorkflow {
    StoredWorkflow {
        name: row.get("name"),
        version: row.get("version"),
        definition: row.get("definition"),
        created_at: row.get("created_at"),
        created_by: row.get("created_by"),
    }
}

/// The newest version of every workflow, or of the one called `name`.
pub async fn workflows(
    pool: &PgPool,
    schema: &str,
    name: Option<&str>,
) -> Result<Vec<StoredWorkflow>, sqlx::Error> {
    let sql = format!(
        "SELECT v.* FROM {schema}.workflows w
         JOIN {schema}.workflow_versions v ON v.name = w.name AND v.version = w.version
         WHERE w.deleted_at IS NULL AND ($1::text IS NULL OR w.name = $1)
         ORDER BY v.name",
        schema = quote_ident(schema)
    );
    let rows = sqlx::query(AssertSqlSafe(sql))
        .bind(name)
        .fetch_all(pool)
        .await?;
    Ok(rows.iter().map(stored).collect())
}

pub async fn workflow(
    pool: &PgPool,
    schema: &str,
    name: &str,
    version: Option<i32>,
) -> Result<Option<StoredWorkflow>, sqlx::Error> {
    let newest = workflows(pool, schema, Some(name)).await?.pop();
    let (Some(newest), Some(version)) = (&newest, version) else {
        return Ok(newest);
    };
    if newest.version == version {
        return Ok(Some(newest.clone()));
    }
    let sql = format!(
        "SELECT * FROM {}.workflow_versions WHERE name = $1 AND version = $2",
        quote_ident(schema)
    );
    let row = sqlx::query(AssertSqlSafe(sql))
        .bind(name)
        .bind(version)
        .fetch_optional(pool)
        .await?;
    Ok(row.as_ref().map(stored))
}

pub async fn versions(
    pool: &PgPool,
    schema: &str,
    name: &str,
) -> Result<Vec<Version>, sqlx::Error> {
    let sql = format!(
        "SELECT version, created_at, created_by FROM {}.workflow_versions
         WHERE name = $1 ORDER BY version DESC LIMIT 200",
        quote_ident(schema)
    );
    let rows = sqlx::query(AssertSqlSafe(sql))
        .bind(name)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| Version {
            version: row.get("version"),
            created_at: row.get("created_at"),
            created_by: row.get("created_by"),
        })
        .collect())
}

pub async fn definition(
    pool: &PgPool,
    schema: &str,
    name: &str,
    version: i32,
) -> Result<Option<Value>, sqlx::Error> {
    let sql = format!(
        "SELECT definition FROM {}.workflow_versions WHERE name = $1 AND version = $2",
        quote_ident(schema)
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(name)
        .bind(version)
        .fetch_optional(pool)
        .await
}

pub async fn queue(pool: &PgPool, schema: &str, name: &str) -> Result<Option<String>, sqlx::Error> {
    let sql = format!(
        "SELECT v.definition->>'queue' FROM {schema}.workflows w
         JOIN {schema}.workflow_versions v ON v.name = w.name AND v.version = w.version
         WHERE w.deleted_at IS NULL AND w.name = $1",
        schema = quote_ident(schema)
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(name)
        .fetch_optional(pool)
        .await
}

pub struct RunVersion {
    pub version: i32,
    pub deleted: bool,
}

/// The version that the run of the job started with, or the newest for a run that starts now.
pub async fn version_for_run(
    pool: &PgPool,
    schema: &str,
    name: &str,
    job_id: &str,
) -> Result<Option<RunVersion>, sqlx::Error> {
    let sql = format!(
        "SELECT w.deleted_at IS NOT NULL AS deleted, coalesce(
             (SELECT r.version FROM {schema}.workflow_runs r WHERE r.job_id = $2), w.version
         ) AS version
         FROM {schema}.workflows w WHERE w.name = $1",
        schema = quote_ident(schema)
    );
    let row = sqlx::query(AssertSqlSafe(sql))
        .bind(name)
        .bind(job_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|row| RunVersion {
        version: row.get("version"),
        deleted: row.get("deleted"),
    }))
}

/// What a change is based on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    /// The workflow must not exist.
    New,
    Version(i32),
    /// Whatever there is: for definitions that are kept elsewhere, as code.
    Any,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Saved {
    Version(i32),
    /// Someone else changed it: the version there is now, if any.
    Conflict(Option<i32>),
}

/// Stores a new version, unless it is the same as the current one.
pub async fn save(
    pool: &PgPool,
    schema: &str,
    name: &str,
    base: Base,
    definition: &Value,
    triggers: &[Trigger],
    user: Option<&str>,
) -> Result<Saved, sqlx::Error> {
    let s = quote_ident(schema);
    let mut tx = pool.begin().await?;
    lock(&mut tx, schema, name).await?;
    let sql = format!(
        "SELECT w.version, w.deleted_at IS NOT NULL AS deleted, v.definition
         FROM {s}.workflows w
         JOIN {s}.workflow_versions v ON v.name = w.name AND v.version = w.version
         WHERE w.name = $1"
    );
    let row = sqlx::query(AssertSqlSafe(sql))
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?;
    let (last, deleted, before) = match &row {
        Some(row) => (
            row.get("version"),
            row.get("deleted"),
            row.get("definition"),
        ),
        None => (0, true, Value::Null),
    };
    let current: Option<i32> = (!deleted).then_some(last);
    let fits = match base {
        Base::New => current.is_none(),
        Base::Version(version) => current == Some(version),
        Base::Any => true,
    };
    if !fits {
        return Ok(Saved::Conflict(current));
    }
    if current.is_some() && before == *definition {
        return Ok(Saved::Version(last));
    }

    let version = last + 1;
    let sql = format!(
        "WITH version AS (
             INSERT INTO {s}.workflow_versions (name, version, definition, created_by)
             VALUES ($1, $2, $3, $4)
         )
         INSERT INTO {s}.workflows (name, version) VALUES ($1, $2)
         ON CONFLICT (name) DO UPDATE SET version = excluded.version, deleted_at = NULL"
    );
    sqlx::query(AssertSqlSafe(sql))
        .bind(name)
        .bind(version)
        .bind(definition)
        .bind(user)
        .execute(&mut *tx)
        .await?;
    if deleted || before["schedule"] != definition["schedule"] {
        // A new schedule has no missed runs
        let sql = format!(
            "INSERT INTO {s}.schedule_state (name, last_slot) VALUES ($1, now())
             ON CONFLICT (name) DO UPDATE SET last_slot = now(), updated_at = now()"
        );
        sqlx::query(AssertSqlSafe(sql))
            .bind(schedule_name(name))
            .execute(&mut *tx)
            .await?;
    }
    changes::install(&mut tx, schema, name, triggers).await?;
    tx.commit().await?;
    Ok(Saved::Version(version))
}

/// Deletes a workflow, whose versions stay. Its runs end when they are next tried.
pub async fn delete(
    pool: &PgPool,
    schema: &str,
    name: &str,
    base: Base,
) -> Result<Saved, sqlx::Error> {
    let mut tx = pool.begin().await?;
    lock(&mut tx, schema, name).await?;
    let sql = format!(
        "SELECT version FROM {}.workflows WHERE name = $1 AND deleted_at IS NULL",
        quote_ident(schema)
    );
    let current: Option<i32> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(version) =
        current.filter(|version| base == Base::Any || base == Base::Version(*version))
    else {
        return Ok(Saved::Conflict(current));
    };
    let sql = format!(
        "UPDATE {}.workflows SET deleted_at = now() WHERE name = $1",
        quote_ident(schema)
    );
    sqlx::query(AssertSqlSafe(sql))
        .bind(name)
        .execute(&mut *tx)
        .await?;
    changes::install(&mut tx, schema, name, &[]).await?;
    tx.commit().await?;
    Ok(Saved::Version(version))
}

async fn lock(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    schema: &str,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("{schema}.workflow:{name}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The name of a workflow's own schedule in `schedule_state` and in the keys of its jobs.
pub fn schedule_name(workflow: &str) -> String {
    format!("workflow:{workflow}")
}

pub enum Received {
    Signal(Value),
    Timeout,
    Waiting(DateTime<Utc>),
}

/// Has the step of a run wait for a signal, or tells what came of it.
///
/// Signals that were sent since the run started count too, each for one step.
pub async fn wait(
    pool: &PgPool,
    schema: &str,
    job_id: &str,
    step: &str,
    key: &str,
    timeout: Duration,
) -> Result<Received, sqlx::Error> {
    let s = quote_ident(schema);
    let mut tx = pool.begin().await?;
    // The same lock as in `signal`: it either finds the wait, or this finds the signal
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("signal:{key}"))
        .execute(&mut *tx)
        .await?;
    let sql = format!(
        "INSERT INTO {s}.workflow_waits (job_id, step, key, expires_at)
         VALUES ($1, $2, $3, now() + make_interval(secs => $4))
         ON CONFLICT (job_id, step) DO NOTHING"
    );
    sqlx::query(AssertSqlSafe(sql))
        .bind(job_id)
        .bind(step)
        .bind(key)
        .bind(timeout.as_secs_f64())
        .execute(&mut *tx)
        .await?;
    let sql = format!(
        "UPDATE {s}.workflow_waits w SET signal_id = found.id, payload = found.payload
         FROM (
             SELECT g.id, g.payload FROM {s}.signals g
             JOIN {s}.workflow_runs r ON r.job_id = $1
             WHERE g.key = $3 AND g.sent_at >= r.started_at
               AND NOT EXISTS (
                   SELECT FROM {s}.workflow_waits o WHERE o.job_id = $1 AND o.signal_id = g.id
               )
             ORDER BY g.id LIMIT 1
         ) found
         WHERE w.job_id = $1 AND w.step = $2 AND w.signal_id IS NULL"
    );
    sqlx::query(AssertSqlSafe(sql))
        .bind(job_id)
        .bind(step)
        .bind(key)
        .execute(&mut *tx)
        .await?;
    let sql = format!(
        "SELECT signal_id, payload, expires_at, expires_at <= clock_timestamp() AS expired
         FROM {s}.workflow_waits WHERE job_id = $1 AND step = $2"
    );
    let row = sqlx::query(AssertSqlSafe(sql))
        .bind(job_id)
        .bind(step)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(if row.get::<Option<i64>, _>("signal_id").is_some() {
        Received::Signal(row.get::<Option<Value>, _>("payload").unwrap_or_default())
    } else if row.get("expired") {
        Received::Timeout
    } else {
        Received::Waiting(row.get("expires_at"))
    })
}

/// Sends a signal, and returns how many runs waited for it.
pub async fn signal(
    pool: &PgPool,
    schema: &str,
    key: &str,
    payload: &Value,
) -> Result<i32, sqlx::Error> {
    let sql = format!("SELECT {}.signal($1, $2)", quote_ident(schema));
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(key)
        .bind(payload)
        .fetch_one(pool)
        .await
}

/// Deletes the results of a run that is over.
pub async fn forget_results(pool: &PgPool, schema: &str, job_id: &str) -> Result<(), sqlx::Error> {
    let sql = format!(
        "WITH waits AS (
             UPDATE {schema}.workflow_waits SET payload = NULL WHERE job_id = $1
         )
         UPDATE {schema}.workflow_steps SET output = NULL WHERE job_id = $1",
        schema = quote_ident(schema)
    );
    sqlx::query(AssertSqlSafe(sql))
        .bind(job_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The stored workflows with a schedule. One that cannot be read counts as none.
pub async fn schedules(
    pool: &PgPool,
    schema: &str,
) -> Result<Vec<crate::schedules::Scheduled>, sqlx::Error> {
    let sql = format!(
        "SELECT w.name, v.definition->>'queue' AS queue, v.definition->'schedule' AS schedule
         FROM {schema}.workflows w
         JOIN {schema}.workflow_versions v ON v.name = w.name AND v.version = w.version
         WHERE w.deleted_at IS NULL AND v.definition ? 'schedule'
         ORDER BY w.name",
        schema = quote_ident(schema)
    );
    let rows = sqlx::query(AssertSqlSafe(sql)).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            Some(crate::schedules::Scheduled {
                workflow: row.get("name"),
                queue: row.get("queue"),
                schedule: serde_json::from_value(row.get("schedule")).ok()?,
            })
        })
        .collect())
}
