-- The audit database: one row for each change, of any table.
CREATE TABLE changes (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  run_id text NOT NULL UNIQUE,           -- a run that is tried again adds nothing twice
  changed_at timestamptz NOT NULL,
  operation text NOT NULL,
  table_name text NOT NULL,
  row_id text,
  old_row jsonb,
  new_row jsonb,
  user_id text,                          -- of the token
  user_role text,
  db_login text NOT NULL,                -- set by PostgreSQL: also there without a token
  request_id text,
  trace_id text,
  transaction_id text
);
CREATE INDEX ON changes (table_name, row_id, changed_at);
CREATE INDEX ON changes (user_id, changed_at);
CREATE INDEX ON changes (changed_at);

-- Adds the change that the payload of a run describes. False: it is there already
CREATE FUNCTION record_change(run_id text, change jsonb) RETURNS boolean
LANGUAGE sql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
AS $$
  WITH added AS (
    INSERT INTO public.changes (run_id, changed_at, operation, table_name, row_id, old_row, new_row,
                                user_id, user_role, db_login, request_id, trace_id, transaction_id)
    SELECT $1, (change ->> 'createdAt')::timestamptz, change ->> 'op',
           concat_ws('.', change #>> '{table,schema}', change #>> '{table,name}'),
           coalesce(change #>> '{new,id}', change #>> '{old,id}'),
           nullif(change -> 'old', 'null'), nullif(change -> 'new', 'null'),
           who ->> 'user', who ->> 'role', who ->> 'login', who ->> 'requestId', who ->> 'traceId', who ->> 'transactionId'
    FROM (SELECT change -> 'context' AS who) context
    ON CONFLICT DO NOTHING
    RETURNING 1
  )
  SELECT EXISTS (SELECT 1 FROM added)
$$;
COMMENT ON FUNCTION record_change IS 'Adds a change, once for each run.';

-- What the API logs in as: it can read changes and add them with the function, never change or delete one
CREATE ROLE recorder LOGIN PASSWORD 'recorder';
GRANT SELECT ON changes TO recorder;
REVOKE EXECUTE ON FUNCTION record_change FROM PUBLIC;
GRANT EXECUTE ON FUNCTION record_change TO recorder;

-- Moves whole months into Parquet files, s3://audit/changes/month=2026-11/<first id>.parquet
SELECT duckdb.create_simple_secret(
  type := 'S3', key_id := 'audit', secret := 'audit-secret', region := 'us-east-1',
  endpoint := 's3:8333', url_style := 'path', use_ssl := 'false');

CREATE FUNCTION archive_changes(keep_months int DEFAULT 1) RETURNS int
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
SET timezone = 'UTC'
SET duckdb.unsafe_allow_execution_inside_functions = on
AS $$
DECLARE
  part record;
  deleted int;
  moved int := 0;
BEGIN
  -- No change is added between the copy and the delete
  LOCK TABLE public.changes IN SHARE ROW EXCLUSIVE MODE;
  FOR part IN
    SELECT date_trunc('month', changed_at) AS month, min(id) AS first
    FROM public.changes
    WHERE changed_at < date_trunc('month', now()) - make_interval(months => greatest(keep_months, 0))
    GROUP BY 1 ORDER BY 1
  LOOP
    -- When this fails later, the rows stay and the next try writes the same file again
    EXECUTE format(
      'COPY (SELECT id, run_id, changed_at, operation, table_name, row_id, old_row::text AS old_row,
                    new_row::text AS new_row, user_id, user_role, db_login, request_id, trace_id, transaction_id
             FROM public.changes WHERE changed_at >= %L AND changed_at < %L ORDER BY id)
       TO %L (FORMAT parquet)',
      part.month, part.month + interval '1 month',
      format('s3://audit/changes/month=%s/%s.parquet', to_char(part.month, 'YYYY-MM'), part.first));
    DELETE FROM public.changes
    WHERE changed_at >= part.month AND changed_at < part.month + interval '1 month';
    GET DIAGNOSTICS deleted = ROW_COUNT;
    moved := moved + deleted;
  END LOOP;
  RETURN moved;
END
$$;
COMMENT ON FUNCTION archive_changes IS 'Moves the changes of whole months to Parquet files, and says how many.';
REVOKE EXECUTE ON FUNCTION archive_changes FROM PUBLIC;
GRANT EXECUTE ON FUNCTION archive_changes TO recorder;
