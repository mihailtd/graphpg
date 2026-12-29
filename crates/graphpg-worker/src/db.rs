//! PostgreSQL setup, `apalis-postgres` migrations, and the `graphpg_worker` SQL façade.

use crate::config::InstallMode;
use apalis_postgres::PostgresStorage;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool, Row};
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("apalis storage setup failed: {0}")]
    Apalis(#[from] apalis_postgres::Error),
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("{0}")]
    ManualInstallMissing(String),
}

/// Conflict strategy when `idempotency_key` matches an existing job in the same queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKeyMode {
    /// Keep the existing job unchanged (`ON CONFLICT DO NOTHING`).
    #[default]
    Dedupe,
    /// While `Pending`, update payload, `run_at`, `priority`, and `max_attempts` (debounce).
    Replace,
    /// While `Pending`, update payload, `priority`, and `max_attempts`, keeping the original `run_at`.
    PreserveRunAt,
}

impl JobKeyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dedupe => "dedupe",
            Self::Replace => "replace",
            Self::PreserveRunAt => "preserve_run_at",
        }
    }
}

/// Batch item accepted by [`enqueue_many_jobs`].
#[derive(Debug, Clone, Serialize)]
pub struct NewJob<'a> {
    pub queue: &'a str,
    pub target: &'a str,
    pub payload: serde_json::Value,
    pub run_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<&'a str>,
    pub priority: i32,
    pub max_attempts: i32,
    pub job_key_mode: JobKeyMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PausedTarget {
    pub target: String,
    pub paused_at: DateTime<Utc>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PausedQueue {
    pub queue: String,
    pub paused_at: DateTime<Utc>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PausedFlag {
    pub flag: String,
    pub paused_at: DateTime<Utc>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PauseSnapshot {
    pub targets: HashSet<String>,
    pub queues: HashSet<String>,
    pub flags: HashSet<String>,
}

pub fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Renders the idempotent DDL installing the `graphpg_worker` SQL façade and operational tables.
pub fn render_facade_sql(schema: &str) -> String {
    let s = quote_ident(schema);
    let schema_literal = format!("'{}'", schema.replace('\'', "''"));
    format!(
        r#"CREATE SCHEMA IF NOT EXISTS {s};

CREATE TABLE IF NOT EXISTS {s}.paused_targets (
    target text PRIMARY KEY,
    paused_at timestamptz NOT NULL DEFAULT now(),
    reason text
);

CREATE TABLE IF NOT EXISTS {s}.paused_queues (
    queue text PRIMARY KEY,
    paused_at timestamptz NOT NULL DEFAULT now(),
    reason text
);

CREATE TABLE IF NOT EXISTS {s}.paused_flags (
    flag text PRIMARY KEY,
    paused_at timestamptz NOT NULL DEFAULT now(),
    reason text
);

CREATE TABLE IF NOT EXISTS {s}.schedule_state (
    name text PRIMARY KEY,
    last_slot timestamptz NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- Logs of every process, in one partition an hour (`maintain_logs` makes and drops them)
CREATE TABLE IF NOT EXISTS {s}.logs (
    at timestamptz NOT NULL,
    id bigserial,
    level text NOT NULL,
    target text NOT NULL,
    message text NOT NULL,
    job_id text,
    instance text NOT NULL,
    fields jsonb NOT NULL DEFAULT '{{}}'::jsonb,
    PRIMARY KEY (at, id)
) PARTITION BY RANGE (at);
CREATE INDEX IF NOT EXISTS logs_job_id_idx ON {s}.logs (job_id, at DESC) WHERE job_id IS NOT NULL;

-- Runs of `kind: workflow` targets. A run is a job: its queue retries, pauses and replays it
CREATE TABLE IF NOT EXISTS {s}.workflow_runs (
    job_id text PRIMARY KEY,
    workflow text NOT NULL,
    started_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS workflow_runs_workflow_idx ON {s}.workflow_runs (workflow, job_id DESC);
CREATE TABLE IF NOT EXISTS {s}.workflow_steps (
    job_id text NOT NULL REFERENCES {s}.workflow_runs ON DELETE CASCADE,
    step text NOT NULL,
    position integer NOT NULL,
    status text NOT NULL,
    attempts integer NOT NULL DEFAULT 1,
    output jsonb,
    error text,
    started_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz,
    PRIMARY KEY (job_id, step)
);

DROP FUNCTION IF EXISTS {s}.enqueue(text, text, jsonb, timestamptz, text, integer, integer);
DROP FUNCTION IF EXISTS {s}.enqueue(text, text, jsonb, timestamptz, text, integer, integer, text);

CREATE OR REPLACE FUNCTION {s}.enqueue(
    p_queue text,
    p_target text,
    p_payload jsonb DEFAULT '{{}}'::jsonb,
    p_run_at timestamptz DEFAULT now(),
    p_idempotency_key text DEFAULT NULL,
    p_priority integer DEFAULT 0,
    p_max_attempts integer DEFAULT 10,
    p_job_key_mode text DEFAULT 'dedupe',
    p_flags text[] DEFAULT ARRAY[]::text[]
) RETURNS text
LANGUAGE plpgsql
VOLATILE
AS $$
DECLARE
    v_id text;
    v_job bytea;
    v_run_at timestamptz := coalesce(p_run_at, now());
    v_priority integer := coalesce(p_priority, 0);
    v_mode text := coalesce(p_job_key_mode, 'dedupe');
BEGIN
    IF p_queue IS NULL OR btrim(p_queue) = '' THEN
        RAISE EXCEPTION 'queue cannot be empty' USING ERRCODE = '22023';
    END IF;
    IF p_target IS NULL OR btrim(p_target) = '' THEN
        RAISE EXCEPTION 'target cannot be empty' USING ERRCODE = '22023';
    END IF;
    IF p_max_attempts IS NULL OR p_max_attempts < 1 THEN
        RAISE EXCEPTION 'max_attempts must be >= 1' USING ERRCODE = '22023';
    END IF;
    IF v_mode NOT IN ('dedupe', 'replace', 'preserve_run_at') THEN
        RAISE EXCEPTION 'invalid job_key_mode: %', v_mode USING ERRCODE = '22023';
    END IF;

    v_job := convert_to(
        jsonb_build_object(
            'target', p_target,
            'payload', coalesce(p_payload, '{{}}'::jsonb),
            'flags', to_jsonb(coalesce(p_flags, ARRAY[]::text[]))
        )::text,
        'UTF8'
    );

    INSERT INTO apalis.jobs (
        id,
        job_type,
        job,
        status,
        attempts,
        max_attempts,
        run_at,
        priority,
        idempotency_key
    )
    VALUES (
        apalis.generate_ulid(),
        p_queue,
        v_job,
        'Pending',
        0,
        p_max_attempts,
        v_run_at,
        v_priority,
        p_idempotency_key
    )
    ON CONFLICT (job_type, idempotency_key) DO NOTHING
    RETURNING id INTO v_id;

    IF v_id IS NULL AND p_idempotency_key IS NOT NULL THEN
        IF v_mode = 'replace' THEN
            UPDATE apalis.jobs
            SET
                job = v_job,
                run_at = v_run_at,
                priority = v_priority,
                max_attempts = p_max_attempts
            WHERE job_type = p_queue
              AND idempotency_key = p_idempotency_key
              AND status = 'Pending'
            RETURNING id INTO v_id;

            IF v_id IS NOT NULL AND v_run_at <= now() THEN
                PERFORM pg_notify(
                    'apalis::job::insert',
                    json_build_object(
                        'job_type', p_queue,
                        'id', v_id,
                        'run_at', v_run_at
                    )::text
                );
            END IF;
        ELSIF v_mode = 'preserve_run_at' THEN
            UPDATE apalis.jobs
            SET
                job = v_job,
                priority = v_priority,
                max_attempts = p_max_attempts
            WHERE job_type = p_queue
              AND idempotency_key = p_idempotency_key
              AND status = 'Pending'
            RETURNING id INTO v_id;
        END IF;

        IF v_id IS NULL THEN
            SELECT id INTO v_id
            FROM apalis.jobs
            WHERE job_type = p_queue AND idempotency_key = p_idempotency_key;
        END IF;
    END IF;

    RETURN v_id;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.enqueue_many(
    p_jobs jsonb
) RETURNS text[]
LANGUAGE plpgsql
VOLATILE
AS $$
DECLARE
    v_ids text[];
BEGIN
    IF p_jobs IS NULL OR jsonb_typeof(p_jobs) <> 'array' THEN
        RAISE EXCEPTION 'p_jobs must be a JSON array' USING ERRCODE = '22023';
    END IF;

    SELECT coalesce(
        array_agg(
            {s}.enqueue(
                elem ->> 'queue',
                elem ->> 'target',
                coalesce(elem -> 'payload', '{{}}'::jsonb),
                coalesce((elem ->> 'run_at')::timestamptz, now()),
                elem ->> 'idempotency_key',
                coalesce((elem ->> 'priority')::integer, 0),
                coalesce((elem ->> 'max_attempts')::integer, 10),
                coalesce(elem ->> 'job_key_mode', 'dedupe'),
                CASE
                    WHEN jsonb_typeof(elem -> 'flags') = 'array' THEN
                        coalesce(ARRAY(SELECT jsonb_array_elements_text(elem -> 'flags')), ARRAY[]::text[])
                    ELSE ARRAY[]::text[]
                END
            )
            ORDER BY ord
        ),
        ARRAY[]::text[]
    )
    INTO v_ids
    FROM jsonb_array_elements(p_jobs) WITH ORDINALITY AS t(elem, ord);

    RETURN v_ids;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.cancel(
    p_queue text,
    p_idempotency_key text
) RETURNS boolean
LANGUAGE plpgsql
VOLATILE
AS $$
BEGIN
    IF p_idempotency_key IS NULL OR btrim(p_idempotency_key) = '' THEN
        RETURN false;
    END IF;

    UPDATE apalis.jobs
    SET
        status = 'Killed',
        done_at = now(),
        last_result = jsonb_build_object('Err', 'cancelled')
    WHERE job_type = p_queue
      AND idempotency_key = p_idempotency_key
      AND status IN ('Pending', 'Queued');

    RETURN FOUND;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.reschedule(
    p_queue text,
    p_idempotency_key text,
    p_run_at timestamptz
) RETURNS boolean
LANGUAGE plpgsql
VOLATILE
AS $$
DECLARE
    v_id text;
BEGIN
    IF p_idempotency_key IS NULL OR btrim(p_idempotency_key) = '' THEN
        RETURN false;
    END IF;

    UPDATE apalis.jobs
    SET run_at = p_run_at
    WHERE job_type = p_queue
      AND idempotency_key = p_idempotency_key
      AND status = 'Pending'
    RETURNING id INTO v_id;

    IF v_id IS NULL THEN
        RETURN false;
    END IF;

    IF p_run_at <= now() THEN
        PERFORM pg_notify(
            'apalis::job::insert',
            json_build_object(
                'job_type', p_queue,
                'id', v_id,
                'run_at', p_run_at
            )::text
        );
    END IF;

    RETURN true;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.replay(
    p_job_id text
) RETURNS boolean
LANGUAGE plpgsql
VOLATILE
AS $$
DECLARE
    v_queue text;
BEGIN
    UPDATE apalis.jobs
    SET
        status = 'Pending',
        attempts = 0,
        run_at = now(),
        done_at = NULL,
        lock_by = NULL,
        lock_at = NULL,
        last_result = NULL
    WHERE id = p_job_id
      AND status IN ('Killed', 'Failed')
    RETURNING job_type INTO v_queue;

    IF v_queue IS NULL THEN
        RETURN false;
    END IF;

    PERFORM pg_notify(
        'apalis::job::insert',
        json_build_object(
            'job_type', v_queue,
            'id', p_job_id,
            'run_at', now()
        )::text
    );

    RETURN true;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.replay_queue(
    p_queue text,
    p_limit integer DEFAULT 100
) RETURNS integer
LANGUAGE plpgsql
VOLATILE
AS $$
DECLARE
    v_count integer := 0;
    v_id text;
BEGIN
    FOR v_id IN
        WITH picked AS (
            SELECT id
            FROM apalis.jobs
            WHERE job_type = p_queue
              AND status IN ('Killed', 'Failed')
              -- What `cancel` stores: cancelled jobs stay cancelled.
              AND last_result IS DISTINCT FROM jsonb_build_object('Err', 'cancelled')
            ORDER BY run_at ASC, id ASC
            LIMIT greatest(coalesce(p_limit, 100), 0)
            FOR UPDATE SKIP LOCKED
        )
        UPDATE apalis.jobs j
        SET
            status = 'Pending',
            attempts = 0,
            run_at = now(),
            done_at = NULL,
            lock_by = NULL,
            lock_at = NULL,
            last_result = NULL
        FROM picked
        WHERE j.id = picked.id
        RETURNING j.id
    LOOP
        v_count := v_count + 1;
        PERFORM pg_notify(
            'apalis::job::insert',
            json_build_object(
                'job_type', p_queue,
                'id', v_id,
                'run_at', now()
            )::text
        );
    END LOOP;

    RETURN v_count;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.pause_target(
    p_target text,
    p_reason text DEFAULT NULL
) RETURNS void
LANGUAGE plpgsql
VOLATILE
AS $$
BEGIN
    IF p_target IS NULL OR btrim(p_target) = '' THEN
        RAISE EXCEPTION 'target cannot be empty' USING ERRCODE = '22023';
    END IF;

    INSERT INTO {s}.paused_targets (target, paused_at, reason)
    VALUES (p_target, now(), p_reason)
    ON CONFLICT (target) DO UPDATE
    SET paused_at = now(), reason = EXCLUDED.reason;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.resume_target(
    p_target text
) RETURNS boolean
LANGUAGE plpgsql
VOLATILE
AS $$
BEGIN
    DELETE FROM {s}.paused_targets WHERE target = p_target;
    RETURN FOUND;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.pause_queue(
    p_queue text,
    p_reason text DEFAULT NULL
) RETURNS void
LANGUAGE plpgsql
VOLATILE
AS $$
BEGIN
    IF p_queue IS NULL OR btrim(p_queue) = '' THEN
        RAISE EXCEPTION 'queue cannot be empty' USING ERRCODE = '22023';
    END IF;

    INSERT INTO {s}.paused_queues (queue, paused_at, reason)
    VALUES (p_queue, now(), p_reason)
    ON CONFLICT (queue) DO UPDATE
    SET paused_at = now(), reason = EXCLUDED.reason;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.resume_queue(
    p_queue text
) RETURNS boolean
LANGUAGE plpgsql
VOLATILE
AS $$
BEGIN
    DELETE FROM {s}.paused_queues WHERE queue = p_queue;
    RETURN FOUND;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.pause_flag(
    p_flag text,
    p_reason text DEFAULT NULL
) RETURNS void
LANGUAGE plpgsql
VOLATILE
AS $$
BEGIN
    IF p_flag IS NULL OR btrim(p_flag) = '' THEN
        RAISE EXCEPTION 'flag cannot be empty' USING ERRCODE = '22023';
    END IF;

    INSERT INTO {s}.paused_flags (flag, paused_at, reason)
    VALUES (p_flag, now(), p_reason)
    ON CONFLICT (flag) DO UPDATE
    SET paused_at = now(), reason = EXCLUDED.reason;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.resume_flag(
    p_flag text
) RETURNS boolean
LANGUAGE plpgsql
VOLATILE
AS $$
BEGIN
    DELETE FROM {s}.paused_flags WHERE flag = p_flag;
    RETURN FOUND;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.cleanup(
    p_completed_retention interval DEFAULT interval '7 days',
    p_dead_retention interval DEFAULT interval '30 days'
) RETURNS integer
LANGUAGE plpgsql
VOLATILE
AS $$
DECLARE
    v_deleted integer;
BEGIN
    DELETE FROM apalis.jobs
    WHERE (
        status = 'Done'
        AND coalesce(done_at, run_at) < now() - p_completed_retention
    ) OR (
        (status = 'Killed' OR (status = 'Failed' AND attempts >= max_attempts))
        AND coalesce(done_at, run_at) < now() - p_dead_retention
    );

    GET DIAGNOSTICS v_deleted = ROW_COUNT;

    DELETE FROM {s}.workflow_runs r
    WHERE NOT EXISTS (SELECT 1 FROM apalis.jobs j WHERE j.id = r.job_id);

    RETURN v_deleted;
END;
$$;

-- As its owner, since a worker of a manual installation may not create tables
CREATE OR REPLACE FUNCTION {s}.maintain_logs(
    p_retention interval,
    p_max_bytes bigint
) RETURNS void
LANGUAGE plpgsql
VOLATILE
SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_hour timestamptz := date_trunc('hour', now(), 'UTC');
    v_current text := 'logs_' || to_char(v_hour AT TIME ZONE 'UTC', 'YYYYMMDDHH24');
    v_from timestamptz;
    v_name text;
    v_size bigint;
    v_total bigint := 0;
BEGIN
    -- One process at a time; the others find the work done
    IF NOT pg_try_advisory_xact_lock(hashtext({schema_literal} || '.maintain_logs')) THEN
        RETURN;
    END IF;
    PERFORM set_config('lock_timeout', '5s', true);

    FOR i IN -1..1 LOOP
        v_from := v_hour + make_interval(hours => i);
        v_name := 'logs_' || to_char(v_from AT TIME ZONE 'UTC', 'YYYYMMDDHH24');
        IF to_regclass(format('%I.%I', {schema_literal}, v_name)) IS NULL THEN
            EXECUTE format(
                'CREATE TABLE {s}.%I PARTITION OF {s}.logs FOR VALUES FROM (%L) TO (%L)',
                v_name, v_from, v_from + interval '1 hour'
            );
        END IF;
    END LOOP;

    -- Newest first: what is left once the size is reached is older
    FOR v_name, v_size IN
        SELECT c.relname, pg_total_relation_size(c.oid)
        FROM pg_inherits i
        JOIN pg_class c ON c.oid = i.inhrelid
        WHERE i.inhparent = '{s}.logs'::regclass
        ORDER BY c.relname DESC
    LOOP
        v_total := v_total + v_size;
        IF v_name > v_current THEN
            CONTINUE;
        ELSIF v_name = v_current THEN
            IF v_total > p_max_bytes THEN
                EXECUTE format('TRUNCATE {s}.%I', v_name);
            END IF;
        ELSIF v_total > p_max_bytes
            OR v_name < 'logs_' || to_char((now() - p_retention) AT TIME ZONE 'UTC', 'YYYYMMDDHH24')
        THEN
            EXECUTE format('DROP TABLE {s}.%I', v_name);
        END IF;
    END LOOP;
END;
$$;
REVOKE ALL ON FUNCTION {s}.maintain_logs(interval, bigint) FROM PUBLIC;
"#
    )
}

/// Runs the `apalis-postgres` migrations with `apalis` first on the search path.
///
/// Some of them create objects without naming a schema (`generate_ulid()`, the `pgcrypto` and
/// `hstore` extensions). On the default path those go to `public`, where a role that does not own
/// the database may not create anything (PostgreSQL 15+). They run on a connection of their own, so
/// that the path never reaches the statements of `sql` targets on the worker's pool.
async fn setup_apalis(pool: &PgPool) -> Result<(), DbError> {
    let setup_pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query(
                    "SELECT set_config('search_path', concat_ws(', ', 'apalis', nullif(current_setting('search_path'), '')), false)",
                )
                .execute(conn)
                .await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await?;
    let res = PostgresStorage::setup(&setup_pool).await;
    setup_pool.close().await;
    Ok(res?)
}

/// Installs or verifies the `apalis` tables and `graphpg_worker` SQL façade.
pub async fn setup_database(
    pool: &PgPool,
    schema: &str,
    install: InstallMode,
) -> Result<(), DbError> {
    match install {
        InstallMode::Auto => {
            // Serialize concurrent worker startups against `apalis.jobs` & façade DDL.
            let lock_key = format!("graphpg_worker:setup:{schema}");
            let mut conn = pool.acquire().await?;
            sqlx::query("SELECT pg_advisory_lock(hashtext($1))")
                .bind(&lock_key)
                .execute(&mut *conn)
                .await?;
            let setup_res = async {
                setup_apalis(pool).await?;
                let ddl = render_facade_sql(schema);
                sqlx::raw_sql(AssertSqlSafe(ddl))
                    .execute(&mut *conn)
                    .await?;
                Ok::<(), DbError>(())
            }
            .await;
            let _ = sqlx::query("SELECT pg_advisory_unlock(hashtext($1))")
                .bind(&lock_key)
                .execute(&mut *conn)
                .await;
            setup_res?;
        }
        InstallMode::Manual => {
            let exists: Option<String> = sqlx::query_scalar("SELECT to_regprocedure($1)::text")
                .bind(format!(
                    "{}.enqueue(text,text,jsonb,timestamptz,text,integer,integer,text,text[])",
                    quote_ident(schema)
                ))
                .fetch_one(pool)
                .await?;
            let queues_tbl: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
                .bind(format!("{}.paused_queues", quote_ident(schema)))
                .fetch_one(pool)
                .await?;
            let flags_tbl: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
                .bind(format!("{}.paused_flags", quote_ident(schema)))
                .fetch_one(pool)
                .await?;
            let logs_fn: Option<String> = sqlx::query_scalar("SELECT to_regprocedure($1)::text")
                .bind(format!(
                    "{}.maintain_logs(interval,bigint)",
                    quote_ident(schema)
                ))
                .fetch_one(pool)
                .await?;
            if exists.is_none() || queues_tbl.is_none() || flags_tbl.is_none() || logs_fn.is_none()
            {
                return Err(DbError::ManualInstallMissing(format!(
                    "worker.install is `manual` and `{schema}` schema objects are missing or outdated; run `graphpg-worker sql` to install or upgrade the schema"
                )));
            }
        }
    }
    Ok(())
}

/// Enqueues a job through the SQL façade with `JobKeyMode::Dedupe`.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_job(
    pool: &PgPool,
    schema: &str,
    queue: &str,
    target: &str,
    payload: &serde_json::Value,
    run_at: DateTime<Utc>,
    idempotency_key: Option<&str>,
    priority: i32,
    max_attempts: i32,
) -> Result<String, sqlx::Error> {
    enqueue_job_with_mode(
        pool,
        schema,
        queue,
        target,
        payload,
        run_at,
        idempotency_key,
        priority,
        max_attempts,
        JobKeyMode::Dedupe,
    )
    .await
}

/// Enqueues a job through the SQL façade with an explicit [`JobKeyMode`].
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_job_with_mode(
    pool: &PgPool,
    schema: &str,
    queue: &str,
    target: &str,
    payload: &serde_json::Value,
    run_at: DateTime<Utc>,
    idempotency_key: Option<&str>,
    priority: i32,
    max_attempts: i32,
    mode: JobKeyMode,
) -> Result<String, sqlx::Error> {
    enqueue_job_with_flags(
        pool,
        schema,
        queue,
        target,
        payload,
        run_at,
        idempotency_key,
        priority,
        max_attempts,
        mode,
        &[],
    )
    .await
}

/// Enqueues a job through the SQL façade with an explicit [`JobKeyMode`] and dynamic pause flags.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_job_with_flags(
    pool: &PgPool,
    schema: &str,
    queue: &str,
    target: &str,
    payload: &serde_json::Value,
    run_at: DateTime<Utc>,
    idempotency_key: Option<&str>,
    priority: i32,
    max_attempts: i32,
    mode: JobKeyMode,
    flags: &[&str],
) -> Result<String, sqlx::Error> {
    let flags_vec: Vec<String> = flags.iter().map(|s| (*s).to_string()).collect();
    let sql = format!(
        "SELECT {}.enqueue($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        quote_ident(schema)
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(queue)
        .bind(target)
        .bind(sqlx::types::Json(payload))
        .bind(run_at)
        .bind(idempotency_key)
        .bind(priority)
        .bind(max_attempts)
        .bind(mode.as_str())
        .bind(flags_vec)
        .fetch_one(pool)
        .await
}

/// Enqueues multiple jobs in a single SQL statement via `<schema>.enqueue_many`.
pub async fn enqueue_many_jobs(
    pool: &PgPool,
    schema: &str,
    jobs: &[NewJob<'_>],
) -> Result<Vec<String>, sqlx::Error> {
    let sql = format!("SELECT {}.enqueue_many($1)", quote_ident(schema));
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(sqlx::types::Json(jobs))
        .fetch_one(pool)
        .await
}

pub async fn cancel_job(
    pool: &PgPool,
    schema: &str,
    queue: &str,
    idempotency_key: &str,
) -> Result<bool, sqlx::Error> {
    let sql = format!("SELECT {}.cancel($1, $2)", quote_ident(schema));
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(queue)
        .bind(idempotency_key)
        .fetch_one(pool)
        .await
}

pub async fn reschedule_job(
    pool: &PgPool,
    schema: &str,
    queue: &str,
    idempotency_key: &str,
    run_at: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let sql = format!("SELECT {}.reschedule($1, $2, $3)", quote_ident(schema));
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(queue)
        .bind(idempotency_key)
        .bind(run_at)
        .fetch_one(pool)
        .await
}

/// Updates `run_at` for an in-flight job prior to returning a retryable error from `apalis`.
pub async fn schedule_retry_delay(
    pool: &PgPool,
    job_id: &str,
    delay: Duration,
) -> Result<(), sqlx::Error> {
    let secs = delay.as_secs_f64().max(0.001);
    sqlx::query("UPDATE apalis.jobs SET run_at = now() + make_interval(secs => $2) WHERE id = $1")
        .bind(job_id)
        .bind(secs)
        .execute(pool)
        .await?;
    Ok(())
}

/// Pushes `run_at` forward and increments `max_attempts` by 1 so snoozing never exhausts retries.
pub async fn schedule_snooze_delay(
    pool: &PgPool,
    job_id: &str,
    delay: Duration,
) -> Result<(), sqlx::Error> {
    let secs = delay.as_secs_f64().max(0.001);
    sqlx::query(
        "UPDATE apalis.jobs SET run_at = now() + make_interval(secs => $2), max_attempts = max_attempts + 1 WHERE id = $1",
    )
    .bind(job_id)
    .bind(secs)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn replay_job(pool: &PgPool, schema: &str, job_id: &str) -> Result<bool, sqlx::Error> {
    let sql = format!("SELECT {}.replay($1)", quote_ident(schema));
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(job_id)
        .fetch_one(pool)
        .await
}

pub async fn replay_queue(
    pool: &PgPool,
    schema: &str,
    queue: &str,
    limit: i32,
) -> Result<i32, sqlx::Error> {
    let sql = format!("SELECT {}.replay_queue($1, $2)", quote_ident(schema));
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(queue)
        .bind(limit)
        .fetch_one(pool)
        .await
}

pub async fn pause_target(
    pool: &PgPool,
    schema: &str,
    target: &str,
    reason: Option<&str>,
) -> Result<(), sqlx::Error> {
    let sql = format!("SELECT {}.pause_target($1, $2)", quote_ident(schema));
    sqlx::query(AssertSqlSafe(sql))
        .bind(target)
        .bind(reason)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn resume_target(pool: &PgPool, schema: &str, target: &str) -> Result<bool, sqlx::Error> {
    let sql = format!("SELECT {}.resume_target($1)", quote_ident(schema));
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(target)
        .fetch_one(pool)
        .await
}

pub async fn list_paused_targets(
    pool: &PgPool,
    schema: &str,
) -> Result<Vec<PausedTarget>, sqlx::Error> {
    let sql = format!(
        "SELECT target, paused_at, reason FROM {}.paused_targets ORDER BY target",
        quote_ident(schema)
    );
    let rows = sqlx::query(AssertSqlSafe(sql)).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| PausedTarget {
            target: r.get("target"),
            paused_at: r.get("paused_at"),
            reason: r.get("reason"),
        })
        .collect())
}

pub async fn list_paused_target_names(
    pool: &PgPool,
    schema: &str,
) -> Result<HashSet<String>, sqlx::Error> {
    let sql = format!("SELECT target FROM {}.paused_targets", quote_ident(schema));
    let names: Vec<String> = sqlx::query_scalar(AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?;
    Ok(names.into_iter().collect())
}

pub async fn pause_queue(
    pool: &PgPool,
    schema: &str,
    queue: &str,
    reason: Option<&str>,
) -> Result<(), sqlx::Error> {
    let sql = format!("SELECT {}.pause_queue($1, $2)", quote_ident(schema));
    sqlx::query(AssertSqlSafe(sql))
        .bind(queue)
        .bind(reason)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn resume_queue(pool: &PgPool, schema: &str, queue: &str) -> Result<bool, sqlx::Error> {
    let sql = format!("SELECT {}.resume_queue($1)", quote_ident(schema));
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(queue)
        .fetch_one(pool)
        .await
}

pub async fn list_paused_queues(
    pool: &PgPool,
    schema: &str,
) -> Result<Vec<PausedQueue>, sqlx::Error> {
    let sql = format!(
        "SELECT queue, paused_at, reason FROM {}.paused_queues ORDER BY queue",
        quote_ident(schema)
    );
    let rows = sqlx::query(AssertSqlSafe(sql)).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| PausedQueue {
            queue: r.get("queue"),
            paused_at: r.get("paused_at"),
            reason: r.get("reason"),
        })
        .collect())
}

pub async fn pause_flag(
    pool: &PgPool,
    schema: &str,
    flag: &str,
    reason: Option<&str>,
) -> Result<(), sqlx::Error> {
    let sql = format!("SELECT {}.pause_flag($1, $2)", quote_ident(schema));
    sqlx::query(AssertSqlSafe(sql))
        .bind(flag)
        .bind(reason)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn resume_flag(pool: &PgPool, schema: &str, flag: &str) -> Result<bool, sqlx::Error> {
    let sql = format!("SELECT {}.resume_flag($1)", quote_ident(schema));
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(flag)
        .fetch_one(pool)
        .await
}

pub async fn list_paused_flags(
    pool: &PgPool,
    schema: &str,
) -> Result<Vec<PausedFlag>, sqlx::Error> {
    let sql = format!(
        "SELECT flag, paused_at, reason FROM {}.paused_flags ORDER BY flag",
        quote_ident(schema)
    );
    let rows = sqlx::query(AssertSqlSafe(sql)).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| PausedFlag {
            flag: r.get("flag"),
            paused_at: r.get("paused_at"),
            reason: r.get("reason"),
        })
        .collect())
}

pub async fn load_pause_snapshot(
    pool: &PgPool,
    schema: &str,
) -> Result<PauseSnapshot, sqlx::Error> {
    let s = quote_ident(schema);
    let sql = format!(
        "SELECT 'target' AS kind, target AS name FROM {s}.paused_targets
         UNION ALL
         SELECT 'queue' AS kind, queue AS name FROM {s}.paused_queues
         UNION ALL
         SELECT 'flag' AS kind, flag AS name FROM {s}.paused_flags"
    );
    let rows = sqlx::query(AssertSqlSafe(sql)).fetch_all(pool).await?;
    let mut snapshot = PauseSnapshot::default();
    for row in rows {
        let kind: String = row.get("kind");
        let name: String = row.get("name");
        match kind.as_str() {
            "target" => {
                snapshot.targets.insert(name);
            }
            "queue" => {
                snapshot.queues.insert(name);
            }
            "flag" => {
                snapshot.flags.insert(name);
            }
            _ => {}
        }
    }
    Ok(snapshot)
}

pub async fn last_schedule_slot(
    pool: &PgPool,
    schema: &str,
    name: &str,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    let sql = format!(
        "SELECT last_slot FROM {}.schedule_state WHERE name = $1",
        quote_ident(schema)
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(name)
        .fetch_optional(pool)
        .await
}

/// The last slot of every schedule that ever ran.
pub async fn list_schedule_slots(
    pool: &PgPool,
    schema: &str,
) -> Result<BTreeMap<String, DateTime<Utc>>, sqlx::Error> {
    let sql = format!(
        "SELECT name, last_slot FROM {}.schedule_state",
        quote_ident(schema)
    );
    let rows = sqlx::query(AssertSqlSafe(sql)).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get("name"), r.get("last_slot")))
        .collect())
}

pub async fn record_schedule_slot(
    pool: &PgPool,
    schema: &str,
    name: &str,
    slot: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let sql = format!(
        "INSERT INTO {}.schedule_state (name, last_slot, updated_at)
         VALUES ($1, $2, now())
         ON CONFLICT (name) DO UPDATE
         SET last_slot = GREATEST({}.schedule_state.last_slot, EXCLUDED.last_slot),
             updated_at = now()",
        quote_ident(schema),
        quote_ident(schema)
    );
    sqlx::query(AssertSqlSafe(sql))
        .bind(name)
        .bind(slot)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn cleanup_jobs(
    pool: &PgPool,
    schema: &str,
    completed: Duration,
    dead: Duration,
) -> Result<i32, sqlx::Error> {
    let sql = format!(
        "SELECT {}.cleanup(make_interval(secs => $1), make_interval(secs => $2))",
        quote_ident(schema)
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(completed.as_secs_f64())
        .bind(dead.as_secs_f64())
        .fetch_one(pool)
        .await
}

/// Deletes the registrations of `graphpg-worker` instances gone for a day (each start adds its
/// own), except those a job still refers to (`apalis.jobs.lock_by`).
pub async fn cleanup_workers(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let res = sqlx::query(
        "DELETE FROM apalis.workers w
         WHERE w.id LIKE 'graphpg-worker-%'
           AND w.last_seen < now() - interval '1 day'
           AND NOT EXISTS (SELECT FROM apalis.jobs j WHERE j.lock_by = w.id)",
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_facade_with_quoted_schema() {
        let ddl = render_facade_sql("custom_worker");
        assert!(ddl.contains("CREATE SCHEMA IF NOT EXISTS \"custom_worker\""));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".enqueue("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".enqueue_many("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".cancel("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".reschedule("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".replay("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".replay_queue("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".pause_target("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".resume_target("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".pause_queue("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".resume_queue("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".pause_flag("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".resume_flag("));
        assert!(ddl.contains("CREATE OR REPLACE FUNCTION \"custom_worker\".cleanup("));
        assert!(ddl.contains("CREATE TABLE IF NOT EXISTS \"custom_worker\".paused_targets"));
        assert!(ddl.contains("CREATE TABLE IF NOT EXISTS \"custom_worker\".paused_queues"));
        assert!(ddl.contains("CREATE TABLE IF NOT EXISTS \"custom_worker\".paused_flags"));
        assert!(ddl.contains("CREATE TABLE IF NOT EXISTS \"custom_worker\".schedule_state"));
    }
}
