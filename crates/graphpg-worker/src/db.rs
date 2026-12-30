//! PostgreSQL setup, `apalis-postgres` migrations, and the `graphpg_worker` SQL façade.

use crate::config::InstallMode;
use crate::session::Session;
use crate::telemetry;
use apalis_postgres::PostgresStorage;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgConnection, PgExecutor, PgPool, Row};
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
    let forget = quote_ident(&format!("{schema}_forget_user"));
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

-- Runs of `kind: workflow` targets. A run is a job: its queue retries, pauses and replays it
CREATE TABLE IF NOT EXISTS {s}.workflow_runs (
    job_id text PRIMARY KEY,
    workflow text NOT NULL,
    started_at timestamptz NOT NULL DEFAULT now()
);
-- Of workflows in `workflows`: a run that is tried again stays at its version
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

-- Workflows made in the UI or through the API; those of the configuration are not here
CREATE TABLE IF NOT EXISTS {s}.workflows (
    name text PRIMARY KEY,
    version integer NOT NULL,
    deleted_at timestamptz
);
CREATE TABLE IF NOT EXISTS {s}.workflow_versions (
    name text NOT NULL,
    version integer NOT NULL,
    definition jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    created_by text,
    PRIMARY KEY (name, version)
);

-- What `signal` was called with, for runs that come to wait for it later
CREATE TABLE IF NOT EXISTS {s}.signals (
    id bigserial PRIMARY KEY,
    key text NOT NULL,
    payload jsonb NOT NULL,
    sent_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS {s}.workflow_waits (
    job_id text NOT NULL REFERENCES {s}.workflow_runs ON DELETE CASCADE,
    step text NOT NULL,
    key text NOT NULL,
    expires_at timestamptz NOT NULL,
    signal_id bigint,
    payload jsonb,
    PRIMARY KEY (job_id, step)
);

-- How often a job was put off (paused, waiting), which does not count as a try
CREATE TABLE IF NOT EXISTS {s}.snoozes (
    job_id text PRIMARY KEY,
    count integer NOT NULL
);

-- The trace of each run: the W3C `traceparent` of its first try
CREATE TABLE IF NOT EXISTS {s}.traces (
    job_id text PRIMARY KEY,
    traceparent text NOT NULL
);

-- Even with IF NOT EXISTS, these lock their tables against the runs of other workers
DO $setup$
BEGIN
    IF NOT EXISTS (
        SELECT FROM pg_attribute
        WHERE attrelid = '{s}.workflow_runs'::regclass AND attname = 'replayed'
    ) THEN
        ALTER TABLE {s}.workflow_runs ADD COLUMN IF NOT EXISTS version integer;
        ALTER TABLE {s}.workflow_runs ADD COLUMN replayed boolean NOT NULL DEFAULT false;
    END IF;
    IF to_regclass('{s}.logs_job_id_idx') IS NULL THEN
        CREATE INDEX logs_job_id_idx ON {s}.logs (job_id, at DESC) WHERE job_id IS NOT NULL;
    END IF;
    IF to_regclass('{s}.workflow_runs_workflow_idx') IS NULL THEN
        CREATE INDEX workflow_runs_workflow_idx ON {s}.workflow_runs (workflow, job_id DESC);
    END IF;
    IF to_regclass('{s}.workflow_steps_waiting_idx') IS NULL THEN
        CREATE INDEX workflow_steps_waiting_idx ON {s}.workflow_steps (job_id) WHERE status = 'waiting';
    END IF;
    IF to_regclass('{s}.signals_key_idx') IS NULL THEN
        CREATE INDEX signals_key_idx ON {s}.signals (key, id);
    END IF;
    IF to_regclass('{s}.workflow_waits_key_idx') IS NULL THEN
        CREATE INDEX workflow_waits_key_idx ON {s}.workflow_waits (key) WHERE signal_id IS NULL;
    END IF;
END
$setup$;
DROP FUNCTION IF EXISTS {s}.enqueue(text, text, jsonb, timestamptz, text, integer, integer);
DROP FUNCTION IF EXISTS {s}.enqueue(text, text, jsonb, timestamptz, text, integer, integer, text);

-- The user of the request, or of the run, that this transaction belongs to: the role and claims
-- that graphpg set, as `{{user, at, settings: [[name, value]]}}`. NULL without a signed-in user.
-- `request.session` has the names of the settings, or in jobs that a run adds, all of this.
CREATE OR REPLACE FUNCTION {s}.current_session() RETURNS jsonb
LANGUAGE plpgsql
STABLE
AS $$
DECLARE
    v_session jsonb := nullif(current_setting('request.session', true), '')::jsonb;
    v_user text := nullif(current_setting('request.user', true), '');
BEGIN
    IF jsonb_typeof(v_session) = 'object' THEN
        RETURN v_session;
    END IF;
    IF v_session IS NULL OR v_user IS NULL THEN
        RETURN NULL;
    END IF;
    RETURN jsonb_build_object(
        'user', v_user,
        -- Of the sign-in that all began with, also in jobs that come of this one
        'at', coalesce(nullif(current_setting('request.session_at', true), '')::timestamptz, now()),
        'settings', (
            SELECT jsonb_agg(jsonb_build_array(n.name, current_setting(n.name, true)) ORDER BY n.ord)
            FROM jsonb_array_elements_text(v_session) WITH ORDINALITY AS n(name, ord)
        )
    );
END;
$$;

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
    -- Of the request, or the run, that adds the job
    v_trace text := nullif(current_setting('request.traceparent', true), '');
    v_session jsonb := {s}.current_session();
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
        (jsonb_build_object(
            'target', p_target,
            'payload', coalesce(p_payload, '{{}}'::jsonb),
            'flags', to_jsonb(coalesce(p_flags, ARRAY[]::text[]))
        ) || CASE
            WHEN v_trace IS NULL THEN '{{}}'::jsonb
            ELSE jsonb_build_object('traceparent', v_trace)
        END || CASE
            WHEN v_session IS NULL THEN '{{}}'::jsonb
            ELSE jsonb_build_object('session', v_session)
        END)::text,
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

-- For graphpg (`auth.worker`), which gives requests of a run the claims of its user: only while it
-- runs. Its database user needs EXECUTE; as the owner, so that it needs no rights on jobs.
CREATE OR REPLACE FUNCTION {s}.run_session(p_job_id text) RETURNS jsonb
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $$
    SELECT convert_from(job, 'UTF8')::jsonb -> 'session'
    FROM apalis.jobs
    -- `Queued` once a worker took it, and `Running` a moment after it began
    WHERE id = p_job_id AND status IN ('Queued', 'Running') AND lock_by IS NOT NULL
$$;
REVOKE ALL ON FUNCTION {s}.run_session(text) FROM PUBLIC;

-- `p_job` without the claims of its user, which can be personal. With `p_before`, only if the
-- user's request was before that.
CREATE OR REPLACE FUNCTION {s}.without_claims(p_job bytea, p_before timestamptz DEFAULT NULL)
RETURNS bytea
LANGUAGE plpgsql
STABLE
AS $$
DECLARE
    v_job jsonb;
BEGIN
    -- Most jobs have none, and need no reading
    IF position('"session"'::bytea IN p_job) = 0 THEN
        RETURN p_job;
    END IF;
    v_job := convert_from(p_job, 'UTF8')::jsonb;
    IF jsonb_typeof(v_job #> '{{session,settings}}') IS DISTINCT FROM 'array'
        OR v_job #> '{{session,settings}}' = '[]'::jsonb
        OR (v_job #>> '{{session,at}}')::timestamptz >= p_before
    THEN
        RETURN p_job;
    END IF;
    RETURN convert_to(jsonb_set(v_job, '{{session,settings}}', '[]'::jsonb)::text, 'UTF8');
EXCEPTION WHEN data_exception THEN
    -- A job of another application
    RETURN p_job;
END;
$$;

CREATE OR REPLACE FUNCTION {s}.forget_user() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    NEW.job := {s}.without_claims(NEW.job);
    RETURN NEW;
END;
$$;
DO $setup$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_trigger
        WHERE tgrelid = 'apalis.jobs'::regclass AND tgfoid = '{s}.forget_user()'::regprocedure
    ) THEN
        CREATE TRIGGER {forget} BEFORE UPDATE OF status ON apalis.jobs
        FOR EACH ROW WHEN (NEW.status = 'Done') EXECUTE FUNCTION {s}.forget_user();
    END IF;
END
$setup$;

-- Failed and cancelled jobs keep the claims to be run again, for as long as they can be used
CREATE OR REPLACE FUNCTION {s}.forget_users(p_max_age interval) RETURNS integer
LANGUAGE plpgsql
VOLATILE
AS $$
DECLARE
    v_changed integer;
BEGIN
    UPDATE apalis.jobs j
    SET job = f.job
    FROM (
        SELECT id, job AS old, {s}.without_claims(job, now() - p_max_age) AS job
        FROM apalis.jobs
        WHERE status NOT IN ('Queued', 'Running')
          AND position('"session"'::bytea IN job) > 0
    ) f
    WHERE j.id = f.id AND j.job = f.old AND f.job <> f.old;
    GET DIAGNOSTICS v_changed = ROW_COUNT;
    RETURN v_changed;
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

CREATE OR REPLACE FUNCTION {s}.cancel_job(
    p_job_id text
) RETURNS boolean
LANGUAGE plpgsql
VOLATILE
AS $$
BEGIN
    UPDATE apalis.jobs
    SET
        status = 'Killed',
        done_at = now(),
        last_result = jsonb_build_object('Err', 'cancelled')
    WHERE id = p_job_id
      AND (
          status IN ('Pending', 'Queued')
          -- Waits for its next try, or for what a workflow waits for
          OR (status = 'Failed' AND attempts < max_attempts)
      );

    RETURN FOUND;
END;
$$;

-- Lets the runs that wait for `p_key` go on, and returns how many there are. Runs that started
-- already but wait for it later get it too.
CREATE OR REPLACE FUNCTION {s}.signal(
    p_key text,
    p_payload jsonb DEFAULT '{{}}'::jsonb
) RETURNS integer
LANGUAGE plpgsql
VOLATILE
AS $$
DECLARE
    v_signal bigint;
    v_jobs text[];
    v_count integer;
    v_job record;
BEGIN
    IF p_key IS NULL OR btrim(p_key) = '' THEN
        RAISE EXCEPTION 'key cannot be empty' USING ERRCODE = '22023';
    END IF;
    PERFORM pg_advisory_xact_lock(hashtext('signal:' || p_key));

    -- Not `now()`, the start of the transaction: a run may have started since
    INSERT INTO {s}.signals (key, payload, sent_at)
    VALUES (p_key, coalesce(p_payload, '{{}}'::jsonb), clock_timestamp())
    RETURNING id INTO v_signal;

    -- One step of each run: the first that waits
    WITH next AS (
        SELECT DISTINCT ON (job_id) job_id, step
        FROM {s}.workflow_waits
        WHERE key = p_key AND signal_id IS NULL AND expires_at > now()
        ORDER BY job_id, expires_at, step
    ), woken AS (
        UPDATE {s}.workflow_waits w
        SET signal_id = v_signal, payload = coalesce(p_payload, '{{}}'::jsonb)
        FROM next
        WHERE w.job_id = next.job_id AND w.step = next.step
        RETURNING w.job_id
    )
    SELECT coalesce(array_agg(job_id ORDER BY job_id), ARRAY[]::text[]) INTO v_jobs FROM woken;
    v_count := cardinality(v_jobs);

    FOR v_job IN
        UPDATE apalis.jobs
        SET
            run_at = now(),
            -- As `Failed` it would not start before the next poll
            status = CASE WHEN status = 'Failed' THEN 'Pending' ELSE status END
        WHERE id = ANY (v_jobs)
          AND (status IN ('Pending', 'Queued', 'Running') OR (status = 'Failed' AND attempts < max_attempts))
        RETURNING id, job_type
    LOOP
        PERFORM pg_notify(
            'apalis::job::insert',
            json_build_object('job_type', v_job.job_type, 'id', v_job.id, 'run_at', now())::text
        );
    END LOOP;

    RETURN v_count;
END;
$$;

-- What `worker.changes.context` asks for, about the transaction of a change: its names, with where
-- each value comes from. Never fails: that would refuse the change
CREATE OR REPLACE FUNCTION {s}.change_context(p_sources jsonb) RETURNS jsonb
LANGUAGE plpgsql
STABLE
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_context jsonb := '{{}}'::jsonb;
    v_claims jsonb;
    v_name text;
    v_source text;
    v_value jsonb;
BEGIN
    FOR v_name, v_source IN SELECT key, value FROM jsonb_each_text(coalesce(p_sources, '{{}}'::jsonb)) LOOP
        IF v_source LIKE 'jwt.%' THEN
            IF v_claims IS NULL THEN
                BEGIN
                    v_claims := coalesce(nullif(current_setting('request.jwt.claims', true), ''), '{{}}')::jsonb;
                EXCEPTION WHEN data_exception THEN
                    v_claims := '{{}}'::jsonb;
                END;
            END IF;
            v_source := substr(v_source, 5);
            v_value := coalesce(v_claims -> v_source, v_claims #> string_to_array(v_source, '.'));
        ELSE
            v_value := to_jsonb(nullif(CASE
                WHEN v_source = 'user' THEN current_setting('request.user', true)
                -- Not `current_user`, which is the owner of the trigger's function
                WHEN v_source = 'role' THEN nullif(current_setting('role', true), 'none')
                WHEN v_source = 'login' THEN session_user::text
                WHEN v_source = 'request_id' THEN current_setting('request.id', true)
                WHEN v_source = 'trace_id' THEN split_part(current_setting('request.traceparent', true), '-', 2)
                WHEN v_source = 'transaction_id' THEN pg_current_xact_id()::text
                WHEN v_source LIKE 'setting.%' THEN current_setting(substr(v_source, 9), true)
            END, ''));
        END IF;
        v_context := v_context || jsonb_build_object(v_name, v_value);
    END LOOP;
    RETURN v_context;
END;
$$;

-- Of the triggers that workflows with `on_change` have. Runs with the rights of its owner: who
-- writes to such a table needs none on jobs.
CREATE OR REPLACE FUNCTION {s}.capture_change() RETURNS trigger
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_change jsonb := jsonb_build_object(
        'createdAt', now(),
        'table', jsonb_build_object('schema', TG_ARGV[3], 'name', TG_ARGV[4]),
        'op', lower(TG_OP),
        'old', NULL,
        'new', NULL,
        'context', {s}.change_context(TG_ARGV[5]::jsonb)
    );
BEGIN
    IF TG_OP = 'INSERT' THEN
        PERFORM {s}.enqueue(TG_ARGV[1], TG_ARGV[0],
            v_change || jsonb_build_object('id', gen_random_uuid(), 'new', to_jsonb(r)),
            p_max_attempts => TG_ARGV[2]::integer) FROM new_rows r;
    ELSIF TG_OP = 'DELETE' THEN
        PERFORM {s}.enqueue(TG_ARGV[1], TG_ARGV[0],
            v_change || jsonb_build_object('id', gen_random_uuid(), 'old', to_jsonb(r)),
            p_max_attempts => TG_ARGV[2]::integer) FROM old_rows r;
    ELSE
        PERFORM {s}.enqueue(TG_ARGV[1], TG_ARGV[0],
            v_change || jsonb_build_object('id', gen_random_uuid(), 'old', to_jsonb(OLD), 'new', to_jsonb(NEW)),
            p_max_attempts => TG_ARGV[2]::integer);
    END IF;
    RETURN NULL;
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

    -- A fresh start, with the newest version of the workflow
    DELETE FROM {s}.snoozes WHERE job_id = p_job_id;
    UPDATE {s}.workflow_runs SET version = NULL, replayed = true WHERE job_id = p_job_id;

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
        DELETE FROM {s}.snoozes WHERE job_id = v_id;
        UPDATE {s}.workflow_runs SET version = NULL, replayed = true WHERE job_id = v_id;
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
    DELETE FROM {s}.snoozes z
    WHERE NOT EXISTS (SELECT 1 FROM apalis.jobs j WHERE j.id = z.job_id);
    DELETE FROM {s}.traces t
    WHERE NOT EXISTS (SELECT 1 FROM apalis.jobs j WHERE j.id = t.job_id);
    DELETE FROM {s}.signals WHERE sent_at < now() - interval '7 days';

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
            let signal_fn: Option<String> = sqlx::query_scalar("SELECT to_regprocedure($1)::text")
                .bind(format!("{}.signal(text,jsonb)", quote_ident(schema)))
                .fetch_one(pool)
                .await?;
            let traces_tbl: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
                .bind(format!("{}.traces", quote_ident(schema)))
                .fetch_one(pool)
                .await?;
            let forget_fn: Option<String> = sqlx::query_scalar("SELECT to_regprocedure($1)::text")
                .bind(format!("{}.forget_users(interval)", quote_ident(schema)))
                .fetch_one(pool)
                .await?;
            if [
                &forget_fn,
                &exists,
                &queues_tbl,
                &flags_tbl,
                &logs_fn,
                &signal_fn,
                &traces_tbl,
            ]
            .iter()
            .any(|object| object.is_none())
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
    executor: impl PgExecutor<'_>,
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
        .fetch_one(executor)
        .await
}

/// Enqueues multiple jobs in a single SQL statement via `<schema>.enqueue_many`.
pub async fn enqueue_many_jobs(
    pool: &PgPool,
    schema: &str,
    jobs: &[NewJob<'_>],
    session: Option<&Session>,
) -> Result<Vec<String>, sqlx::Error> {
    // The jobs belong to the trace of the run that adds them; `OFFSET 0` sets it before it is read
    let sql = format!(
        "SELECT {}.enqueue_many($1)
         FROM (SELECT set_config('request.traceparent', $2, true), set_config('request.session', $3, true) OFFSET 0) t",
        quote_ident(schema)
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(sqlx::types::Json(jobs))
        .bind(telemetry::traceparent().unwrap_or_default())
        .bind(
            session
                .map(|s| serde_json::json!(s).to_string())
                .unwrap_or_default(),
        )
        .fetch_one(pool)
        .await
}

/// Says in a transaction of a run what its changes come from, as graphpg does for a request.
pub(crate) async fn set_origin(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    let Some(job_id) = telemetry::run_id() else {
        return Ok(());
    };
    sqlx::query(
        "SELECT set_config('request.id', $1, true), set_config('request.traceparent', $2, true)",
    )
    .bind(job_id)
    .bind(telemetry::traceparent().unwrap_or_default())
    .execute(conn)
    .await?;
    Ok(())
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

/// Puts a running job off, without counting it as a try: apalis gets one more in exchange.
///
/// A signal may come before the job is back in its queue. `signal` stores it with the wait and
/// then sets `run_at` itself, so with the job locked, either it is found here or it comes after.
pub async fn schedule_snooze_delay(
    pool: &PgPool,
    schema: &str,
    job_id: &str,
    delay: Duration,
) -> Result<(), sqlx::Error> {
    let schema = quote_ident(schema);
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT FROM apalis.jobs WHERE id = $1 FOR UPDATE")
        .bind(job_id)
        .execute(&mut *tx)
        .await?;
    let sql = format!(
        "WITH snoozed AS (
             INSERT INTO {schema}.snoozes AS z (job_id, count) VALUES ($1, 1)
             ON CONFLICT (job_id) DO UPDATE SET count = z.count + 1
         )
         UPDATE apalis.jobs SET
             max_attempts = max_attempts + 1,
             run_at = now() + make_interval(secs => CASE WHEN EXISTS (
                 SELECT FROM {schema}.workflow_waits w
                 JOIN {schema}.workflow_steps s ON s.job_id = w.job_id AND s.step = w.step
                 WHERE w.job_id = $1 AND w.signal_id IS NOT NULL AND s.status = 'waiting'
             ) THEN 0 ELSE $2 END)
         WHERE id = $1"
    );
    sqlx::query(AssertSqlSafe(sql))
        .bind(job_id)
        .bind(delay.as_secs_f64().max(0.001))
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// How often the job was put off since its last fresh start.
pub async fn snoozes(pool: &PgPool, schema: &str, job_id: &str) -> Result<usize, sqlx::Error> {
    let sql = format!(
        "SELECT count FROM {}.snoozes WHERE job_id = $1",
        quote_ident(schema)
    );
    let count: Option<i32> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(job_id)
        .fetch_optional(pool)
        .await?;
    Ok(count.and_then(|n| usize::try_from(n).ok()).unwrap_or(0))
}

/// Cancels a job that does not run right now, whatever its queue.
pub async fn cancel_job_by_id(
    pool: &PgPool,
    schema: &str,
    job_id: &str,
) -> Result<bool, sqlx::Error> {
    let sql = format!("SELECT {}.cancel_job($1)", quote_ident(schema));
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(job_id)
        .fetch_one(pool)
        .await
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

/// Marks a job as done in the transaction of its work. False if it is done already, by another
/// worker that took this one for dead: then the work must not count again.
pub async fn finish_job(tx: &mut PgConnection, id: &str) -> Result<bool, sqlx::Error> {
    // The work may have had the role of its target
    sqlx::query("RESET ROLE").execute(&mut *tx).await?;
    let done = sqlx::query(
        "UPDATE apalis.jobs
         SET status = 'Done', attempts = attempts + 1, done_at = now(), last_result = '{\"Ok\": null}'
         WHERE id = $1 AND status <> 'Done'",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    Ok(done.rows_affected() == 1)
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

/// Removes the claims of users from jobs that are too old to use them.
pub async fn forget_users(
    pool: &PgPool,
    schema: &str,
    max_age: Duration,
) -> Result<i32, sqlx::Error> {
    let sql = format!(
        "SELECT {}.forget_users(make_interval(secs => $1))",
        quote_ident(schema)
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(max_age.as_secs_f64())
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
