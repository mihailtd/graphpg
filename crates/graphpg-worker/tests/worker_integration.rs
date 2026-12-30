use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration as ChronoDuration, Utc};
use graphpg_worker::config::{
    BoardAuthConfig, BoardConfig, CatchUp, DatabaseConfig, HumanDuration, InstallMode,
    LogStoreConfig, Mode, OidcBoardAuth, QueueConfig, RequiredClaim, RetryConfig, Role,
    ScheduleConfig, TargetConfig, TrustedHeaderAuth, UnknownTargetPolicy, WorkerConfig,
    WorkerSection,
};
use graphpg_worker::db::{
    cancel_job, cleanup_jobs, cleanup_workers, enqueue_job, enqueue_job_with_flags,
    enqueue_job_with_mode, enqueue_many_jobs, record_schedule_slot, replay_job, replay_queue,
    reschedule_job, setup_database, JobKeyMode, NewJob,
};
use graphpg_worker::jobs::{Handlers, Job, JobError, Jobs, Run};
use graphpg_worker::logs;
use graphpg_worker::metrics::WorkerMetrics;
use graphpg_worker::server::{build_router, WorkerHealth};
use graphpg_worker::signing::verify_webhook;
use graphpg_worker::worker::{make_storage, run_with_handlers, run_with_logs, run_with_shutdown};
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgPool, Row};
use std::collections::{BTreeMap, HashMap};
use std::net::TcpListener as StdTcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;
use uuid::Uuid;

const DEFAULT_URL: &str = "postgres://postgres:postgres@localhost:5432/graphpg_test";

fn db_url() -> &'static str {
    static URL: OnceLock<String> = OnceLock::new();
    URL.get_or_init(|| {
        std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_string())
    })
}

fn free_addr() -> String {
    let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr").to_string()
}

async fn connect_and_setup() -> PgPool {
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(db_url())
        .await
        .expect("connect to PostgreSQL (set TEST_DATABASE_URL)");
    // Serialize apalis migrations across concurrent integration tests.
    let mut conn = pool.acquire().await.expect("acquire connection");
    sqlx::query("SELECT pg_advisory_lock(7461099)")
        .execute(&mut *conn)
        .await
        .expect("advisory lock");
    setup_database(&pool, "graphpg_worker", InstallMode::Auto)
        .await
        .expect("setup graphpg_worker");
    sqlx::query("SELECT pg_advisory_unlock(7461099)")
        .execute(&mut *conn)
        .await
        .expect("advisory unlock");
    pool
}

#[tokio::test]
async fn sql_facade_dedup_reschedule_and_cancel() {
    let pool = connect_and_setup().await;
    // Manual check succeeds once installed
    setup_database(&pool, "graphpg_worker", InstallMode::Manual)
        .await
        .expect("manual check passes");
    // Missing schema reports actionable error
    let err = setup_database(&pool, "missing_worker_schema", InstallMode::Manual)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("graphpg-worker sql"), "{err}");

    let queue = format!("q_facade_{}", Uuid::now_v7().simple());
    let key = format!("dedup-{}", Uuid::now_v7().simple());
    let future_at = Utc::now() + ChronoDuration::hours(1);

    let id1 = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "noop",
        &json!({"n": 1}),
        future_at,
        Some(&key),
        0,
        5,
    )
    .await
    .expect("first enqueue");

    let id2 = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "noop",
        &json!({"n": 2}),
        future_at,
        Some(&key),
        0,
        5,
    )
    .await
    .expect("duplicate idempotency_key returns existing job");
    assert_eq!(id1, id2);

    let new_run_at = Utc::now() + ChronoDuration::hours(2);
    assert!(
        reschedule_job(&pool, "graphpg_worker", &queue, &key, new_run_at)
            .await
            .expect("reschedule")
    );

    assert!(cancel_job(&pool, "graphpg_worker", &queue, &key)
        .await
        .expect("cancel"));
    // Second cancel returns false because job is already Killed
    assert!(!cancel_job(&pool, "graphpg_worker", &queue, &key)
        .await
        .expect("second cancel"));

    let row =
        sqlx::query("SELECT status, last_result->>'Err' AS err FROM apalis.jobs WHERE id = $1")
            .bind(&id1)
            .fetch_one(&pool)
            .await
            .expect("fetch cancelled job");
    assert_eq!(row.get::<String, _>("status"), "Killed");
    assert_eq!(row.get::<String, _>("err"), "cancelled");
}

/// The first setup on a new database, by a role that may create schemas in it but nothing in
/// `public` (#307), then a job through that install.
#[tokio::test]
async fn first_setup_needs_only_create_on_the_database() {
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(db_url())
        .await
        .expect("connect to PostgreSQL (set TEST_DATABASE_URL)");
    let name = format!("worker_setup_{}", Uuid::now_v7().simple());
    for sql in [
        format!("CREATE ROLE {name} LOGIN PASSWORD 'worker'"),
        format!("CREATE DATABASE {name} TEMPLATE template0"),
        format!("GRANT CREATE ON DATABASE {name} TO {name}"),
    ] {
        sqlx::query(AssertSqlSafe(sql))
            .execute(&admin)
            .await
            .expect("create the role and its database");
    }

    let options: PgConnectOptions = db_url().parse().expect("database URL");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options.username(&name).password("worker").database(&name))
        .await
        .expect("connect as the worker role");
    // In a task of its own: a failed assertion must not leave the database and the role behind
    let outcome = tokio::spawn(first_setup_and_job(pool.clone())).await;
    pool.close().await;

    for sql in [
        format!("DROP DATABASE {name} WITH (FORCE)"),
        format!("DROP ROLE {name}"),
    ] {
        sqlx::query(AssertSqlSafe(sql))
            .execute(&admin)
            .await
            .expect("drop the role and its database");
    }
    outcome.expect("setup and job");
}

async fn first_setup_and_job(pool: PgPool) {
    let can_create: bool = sqlx::query_scalar("SELECT has_schema_privilege('public', 'CREATE')")
        .fetch_one(&pool)
        .await
        .expect("privilege");
    assert!(!can_create, "the role must not be able to create in public");

    // Twice: the second start finds everything installed
    for _ in 0..2 {
        setup_database(&pool, "graphpg_worker", InstallMode::Auto)
            .await
            .expect("setup without CREATE on public");
    }

    // The worker's own connections keep the role's search path
    let path: String = sqlx::query_scalar("SELECT current_setting('search_path')")
        .fetch_one(&pool)
        .await
        .expect("search_path");
    assert_eq!(path, "\"$user\", public");

    let mut config = WorkerConfig::default();
    config.board.listen = free_addr();
    config
        .worker
        .queues
        .insert("q".to_string(), QueueConfig::default());
    config.worker.targets.insert(
        "noop".to_string(),
        TargetConfig::Sql {
            queue: "q".to_string(),
            role: None,
            statement: "SELECT 1".to_string(),
            statement_timeout: None,
            pass_payload: false,
        },
    );
    let id = enqueue_job(
        &pool,
        "graphpg_worker",
        "q",
        "noop",
        &json!({}),
        Utc::now(),
        None,
        0,
        1,
    )
    .await
    .expect("enqueue");

    let (stop, stopped) = oneshot::channel::<()>();
    let worker = tokio::spawn(run_with_shutdown(
        pool.clone(),
        config,
        Mode::Dev,
        None,
        async move {
            let _ = stopped.await;
        },
    ));
    let mut status = String::new();
    for _ in 0..100 {
        status = sqlx::query_scalar("SELECT status FROM apalis.jobs WHERE id = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .expect("job status");
        if status == "Done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = stop.send(());
    worker.await.expect("join").expect("worker stops cleanly");
    assert_eq!(status, "Done");
}

#[tokio::test]
async fn sql_target_executes_and_serves_board_and_metrics() {
    let pool = connect_and_setup().await;
    sqlx::raw_sql(AssertSqlSafe(
        "CREATE SCHEMA IF NOT EXISTS worker_test_sink;
         CREATE TABLE IF NOT EXISTS worker_test_sink.records (id text PRIMARY KEY, note text NOT NULL);",
    ))
    .execute(&pool)
    .await
    .expect("create sink table");

    let queue = format!("q_sql_{}", Uuid::now_v7().simple());
    let record_id = format!("rec_{}", Uuid::now_v7().simple());
    let listen_addr = free_addr();

    let mut queues = BTreeMap::new();
    queues.insert(
        queue.clone(),
        QueueConfig {
            concurrency: 2,
            timeout: HumanDuration(Duration::from_secs(10)),
            max_attempts: Some(3),
            batch_size: Some(5),
            ..Default::default()
        },
    );

    let mut targets = BTreeMap::new();
    targets.insert(
        "write_sink".to_string(),
        TargetConfig::Sql {
            queue: queue.clone(),
            role: None,
            statement:
                "INSERT INTO worker_test_sink.records (id, note) VALUES ($1->>'id', $1->>'note')"
                    .to_string(),
            statement_timeout: Some(HumanDuration(Duration::from_secs(5))),
            pass_payload: true,
        },
    );

    let config = WorkerConfig {
        database: DatabaseConfig { pool_size: 5 },
        worker: WorkerSection {
            schema: "graphpg_worker".to_string(),
            install: InstallMode::Auto,
            shutdown_grace: HumanDuration(Duration::from_secs(5)),
            heartbeat_interval: HumanDuration(Duration::from_secs(5)),
            missed_heartbeats: 3,
            batch_size: Some(5),
            poll_interval: HumanDuration(Duration::from_millis(100)),
            queues,
            targets,
            schedules: BTreeMap::new(),
            ..Default::default()
        },
        board: BoardConfig {
            enabled: Some(true),
            listen: listen_addr.clone(),
            auth: None,
            ..Default::default()
        },
        ..Default::default()
    };

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let pool_clone = pool.clone();
    let handle = tokio::spawn(async move {
        run_with_shutdown(pool_clone, config, Mode::Dev, None, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });

    // Wait for HTTP server readiness
    let client = reqwest::Client::new();
    let base_url = format!("http://{listen_addr}");
    for _ in 0..50 {
        if let Ok(resp) = client.get(format!("{base_url}/ready")).send().await {
            if resp.status().is_success() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let job_id = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "write_sink",
        &json!({"id": record_id, "note": "hello-from-sql-target"}),
        Utc::now(),
        Some(&format!("sink-{record_id}")),
        0,
        3,
    )
    .await
    .expect("enqueue sql job");

    // Wait for the job to complete
    let mut note_found = None;
    for _ in 0..80 {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT note FROM worker_test_sink.records WHERE id = $1")
                .bind(&record_id)
                .fetch_optional(&pool)
                .await
                .expect("poll sink table");
        if let Some((note,)) = row {
            note_found = Some(note);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(note_found.as_deref(), Some("hello-from-sql-target"));

    // Verify job transitioned to Done in apalis.jobs
    let mut job_status = String::new();
    for _ in 0..40 {
        job_status = sqlx::query_scalar("SELECT status FROM apalis.jobs WHERE id = $1")
            .bind(&job_id)
            .fetch_one(&pool)
            .await
            .expect("fetch job status");
        if job_status == "Done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(job_status, "Done");

    // Check Prometheus /metrics, apalis-board API, and ServeUI HTML
    let metrics_text = client
        .get(format!("{base_url}/metrics"))
        .send()
        .await
        .expect("GET /metrics")
        .text()
        .await
        .expect("metrics body");
    assert!(
        metrics_text.contains(&format!(
            "graphpg_worker_jobs_total{{queue=\"{queue}\",target=\"write_sink\",outcome=\"completed\"}} 1"
        )),
        "{metrics_text}"
    );
    assert!(
        metrics_text.contains("graphpg_worker_queue_depth"),
        "{metrics_text}"
    );

    let queues_resp = client
        .get(format!("{base_url}/api/v1/queues"))
        .send()
        .await
        .expect("GET /api/v1/queues");
    assert_eq!(queues_resp.status(), StatusCode::OK);

    let overview_resp = client
        .get(format!("{base_url}/api/v1/overview"))
        .send()
        .await
        .expect("GET /api/v1/overview");
    assert_eq!(overview_resp.status(), StatusCode::OK);

    let ui_resp = client
        .get(format!("{base_url}/"))
        .send()
        .await
        .expect("GET /");
    assert_eq!(ui_resp.status(), StatusCode::OK);
    let ui_html = ui_resp.text().await.expect("ui html");
    assert!(
        ui_html.contains("<html") || ui_html.contains("<!DOCTYPE"),
        "{ui_html}"
    );

    let _ = shutdown_tx.send(());
    handle
        .await
        .expect("join worker task")
        .expect("clean shutdown");
}

#[derive(Clone)]
struct HookState {
    secret: String,
    received: Arc<Mutex<Vec<Value>>>,
}

async fn webhook_ok(
    State(state): State<HookState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    let id = headers
        .get("webhook-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let ts: i64 = headers
        .get("webhook-timestamp")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let sig = headers
        .get("webhook-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !verify_webhook(&state.secret, id, ts, &body, sig) {
        return StatusCode::UNAUTHORIZED;
    }
    let val: Value = serde_json::from_slice(&body).expect("json body");
    state.received.lock().unwrap().push(val);
    StatusCode::OK
}

async fn webhook_bad() -> StatusCode {
    StatusCode::BAD_REQUEST
}

#[tokio::test]
async fn http_target_signs_standard_webhooks_and_aborts_on_4xx() {
    let pool = connect_and_setup().await;
    let secret = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw".to_string();
    let received = Arc::new(Mutex::new(Vec::new()));
    let hook_state = HookState {
        secret: secret.clone(),
        received: received.clone(),
    };

    let hook_app = Router::new()
        .route("/ok", post(webhook_ok))
        .route("/bad", post(webhook_bad))
        .with_state(hook_state);
    let hook_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind hook listener");
    let hook_addr = hook_listener.local_addr().expect("hook addr");
    let (hook_tx, hook_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(hook_listener, hook_app)
            .with_graceful_shutdown(async move {
                let _ = hook_rx.await;
            })
            .await;
    });

    let queue = format!("q_http_{}", Uuid::now_v7().simple());
    let listen_addr = free_addr();

    let mut queues = BTreeMap::new();
    queues.insert(
        queue.clone(),
        QueueConfig {
            concurrency: 2,
            timeout: HumanDuration(Duration::from_secs(5)),
            max_attempts: Some(5),
            batch_size: Some(5),
            ..Default::default()
        },
    );

    let mut targets = BTreeMap::new();
    targets.insert(
        "send_ok".to_string(),
        TargetConfig::Http {
            queue: queue.clone(),
            url: format!("http://{hook_addr}/ok"),
            secret: Some(secret),
            headers: BTreeMap::new(),
            timeout: Some(HumanDuration(Duration::from_secs(5))),
            retry_4xx: false,
        },
    );
    targets.insert(
        "send_bad".to_string(),
        TargetConfig::Http {
            queue: queue.clone(),
            url: format!("http://{hook_addr}/bad"),
            secret: None,
            headers: BTreeMap::new(),
            timeout: Some(HumanDuration(Duration::from_secs(5))),
            retry_4xx: false,
        },
    );

    let config = WorkerConfig {
        database: DatabaseConfig { pool_size: 5 },
        worker: WorkerSection {
            schema: "graphpg_worker".to_string(),
            install: InstallMode::Auto,
            shutdown_grace: HumanDuration(Duration::from_secs(5)),
            heartbeat_interval: HumanDuration(Duration::from_secs(5)),
            missed_heartbeats: 3,
            batch_size: Some(5),
            poll_interval: HumanDuration(Duration::from_millis(100)),
            queues,
            targets,
            schedules: BTreeMap::new(),
            ..Default::default()
        },
        board: BoardConfig {
            enabled: Some(false),
            listen: listen_addr.clone(),
            auth: None,
            ..Default::default()
        },
        ..Default::default()
    };

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let pool_clone = pool.clone();
    let handle = tokio::spawn(async move {
        run_with_shutdown(pool_clone, config, Mode::Prod, None, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });

    let client = reqwest::Client::new();
    for _ in 0..50 {
        if let Ok(resp) = client
            .get(format!("http://{listen_addr}/ready"))
            .send()
            .await
        {
            if resp.status().is_success() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let ok_id = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "send_ok",
        &json!({"encounter_id": "enc-1"}),
        Utc::now(),
        None,
        0,
        5,
    )
    .await
    .expect("enqueue ok webhook");

    let bad_id = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "send_bad",
        &json!({"encounter_id": "enc-2"}),
        Utc::now(),
        None,
        0,
        5,
    )
    .await
    .expect("enqueue bad webhook");

    let mut statuses: HashMap<String, (String, i32)> = HashMap::new();
    for _ in 0..80 {
        let rows = sqlx::query("SELECT id, status, attempts FROM apalis.jobs WHERE id = ANY($1)")
            .bind(vec![ok_id.clone(), bad_id.clone()])
            .fetch_all(&pool)
            .await
            .expect("poll job statuses");
        statuses.clear();
        for r in rows {
            statuses.insert(r.get("id"), (r.get("status"), r.get("attempts")));
        }
        if statuses.get(&ok_id).is_some_and(|(s, _)| s == "Done")
            && statuses.get(&bad_id).is_some_and(|(s, _)| s == "Killed")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert_eq!(statuses.get(&ok_id).map(|(s, _)| s.as_str()), Some("Done"));
    let (bad_status, bad_attempts) = statuses.get(&bad_id).expect("bad job row");
    assert_eq!(bad_status, "Killed");
    assert!(
        *bad_attempts <= 1,
        "400 should abort without retrying, got {bad_attempts}"
    );

    let hooks = received.lock().unwrap().clone();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["target"], "send_ok");
    assert_eq!(hooks[0]["payload"]["encounter_id"], "enc-1");

    let _ = shutdown_tx.send(());
    let _ = hook_tx.send(());
    handle
        .await
        .expect("join worker task")
        .expect("clean shutdown");
}

#[tokio::test]
async fn board_auth_protects_board_while_keeping_probes_open() {
    let pool = connect_and_setup().await;
    let config = WorkerConfig {
        board: BoardConfig {
            enabled: Some(true),
            listen: "127.0.0.1:0".to_string(),
            auth: Some(BoardAuthConfig {
                bearer_token: Some("ops-secret-token".to_string()),
                trusted_header: Some(TrustedHeaderAuth {
                    name: "x-forwarded-groups".to_string(),
                    allowed_values: vec!["platform_admin".to_string()],
                }),
                oidc: None,
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    };

    let storage = make_storage(&pool, "default", &QueueConfig::default(), &config);
    let app = build_router(
        pool,
        &config,
        Arc::new(WorkerMetrics::new()),
        vec![("default".to_string(), storage)],
        None,
        true,
        None,
        Arc::new(WorkerHealth::default()),
    );

    // Probes stay open
    let health = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);

    // Unauthenticated board API -> 401
    let unauth = app
        .clone()
        .oneshot(Request::get("/api/v1/queues").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Wrong group header -> 401
    let wrong_hdr = app
        .clone()
        .oneshot(
            Request::get("/api/v1/queues")
                .header("x-forwarded-groups", "clinic_user")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_hdr.status(), StatusCode::UNAUTHORIZED);

    // Valid Bearer token -> 200
    let ok_bearer = app
        .clone()
        .oneshot(
            Request::get("/api/v1/queues")
                .header("authorization", "Bearer ops-secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_bearer.status(), StatusCode::OK);

    // Valid SSO trusted header -> 200 (also serves ServeUI HTML on /)
    let ok_sso = app
        .oneshot(
            Request::get("/")
                .header("x-forwarded-groups", "platform_admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_sso.status(), StatusCode::OK);
    let body = ok_sso.into_body().collect().await.unwrap().to_bytes();
    assert!(!body.is_empty());
}

#[tokio::test]
async fn job_key_mode_replace_preserve_and_enqueue_many() {
    let pool = connect_and_setup().await;
    let queue = format!("q_modes_{}", Uuid::now_v7().simple());
    let key_replace = format!("rep-{}", Uuid::now_v7().simple());
    let key_preserve = format!("pres-{}", Uuid::now_v7().simple());

    let t1 = Utc::now() + ChronoDuration::hours(1);
    let t2 = Utc::now() + ChronoDuration::hours(3);

    // 1) replace updates payload + run_at
    let r1 = enqueue_job_with_mode(
        &pool,
        "graphpg_worker",
        &queue,
        "t",
        &json!({"v": 1}),
        t1,
        Some(&key_replace),
        0,
        5,
        JobKeyMode::Replace,
    )
    .await
    .unwrap();
    let r2 = enqueue_job_with_mode(
        &pool,
        "graphpg_worker",
        &queue,
        "t",
        &json!({"v": 2}),
        t2,
        Some(&key_replace),
        2,
        5,
        JobKeyMode::Replace,
    )
    .await
    .unwrap();
    assert_eq!(r1, r2);
    let row = sqlx::query(
        "SELECT convert_from(job, 'UTF8')::jsonb AS body, priority, EXTRACT(EPOCH FROM run_at)::bigint AS run_epoch
         FROM apalis.jobs WHERE id = $1",
    )
    .bind(&r1)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.get::<Value, _>("body")["payload"]["v"], 2);
    assert_eq!(row.get::<i32, _>("priority"), 2);
    assert!((row.get::<i64, _>("run_epoch") - t2.timestamp()).abs() <= 2);

    // 2) preserve_run_at updates payload while keeping original run_at
    let p1 = enqueue_job_with_mode(
        &pool,
        "graphpg_worker",
        &queue,
        "t",
        &json!({"v": 10}),
        t1,
        Some(&key_preserve),
        0,
        5,
        JobKeyMode::PreserveRunAt,
    )
    .await
    .unwrap();
    let p2 = enqueue_job_with_mode(
        &pool,
        "graphpg_worker",
        &queue,
        "t",
        &json!({"v": 20}),
        t2,
        Some(&key_preserve),
        0,
        5,
        JobKeyMode::PreserveRunAt,
    )
    .await
    .unwrap();
    assert_eq!(p1, p2);
    let row_p = sqlx::query(
        "SELECT convert_from(job, 'UTF8')::jsonb AS body, EXTRACT(EPOCH FROM run_at)::bigint AS run_epoch
         FROM apalis.jobs WHERE id = $1",
    )
    .bind(&p1)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row_p.get::<Value, _>("body")["payload"]["v"], 20);
    assert!((row_p.get::<i64, _>("run_epoch") - t1.timestamp()).abs() <= 2);

    // 3) enqueue_many inserts batch in order
    let ids = enqueue_many_jobs(
        &pool,
        "graphpg_worker",
        &[
            NewJob {
                queue: &queue,
                target: "t",
                payload: json!({"idx": 1}),
                run_at: t1,
                idempotency_key: None,
                priority: 0,
                max_attempts: 4,
                job_key_mode: JobKeyMode::Dedupe,
                flags: vec!["tenant:a".to_string()],
            },
            NewJob {
                queue: &queue,
                target: "t",
                payload: json!({"idx": 2}),
                run_at: t1,
                idempotency_key: Some(&key_preserve),
                priority: 0,
                max_attempts: 4,
                job_key_mode: JobKeyMode::Dedupe,
                flags: vec![],
            },
        ],
        None,
    )
    .await
    .unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[1], p1);
}

#[derive(Clone)]
struct FlakyState {
    calls: Arc<AtomicUsize>,
    succeed_after: Arc<AtomicUsize>,
}

async fn flaky_handler(State(state): State<FlakyState>) -> StatusCode {
    let n = state.calls.fetch_add(1, Ordering::SeqCst) + 1;
    let threshold = state.succeed_after.load(Ordering::SeqCst);
    if n >= threshold {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

#[tokio::test]
async fn retry_backoff_dead_letter_and_replay_via_api() {
    let pool = connect_and_setup().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let succeed_after = Arc::new(AtomicUsize::new(3));
    let state = FlakyState {
        calls: calls.clone(),
        succeed_after: succeed_after.clone(),
    };
    let hook_app = Router::new()
        .route("/flaky", post(flaky_handler))
        .with_state(state);
    let hook_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook_listener.local_addr().unwrap();
    let (hook_tx, hook_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(hook_listener, hook_app)
            .with_graceful_shutdown(async move {
                let _ = hook_rx.await;
            })
            .await;
    });

    let queue = format!("q_retry_{}", Uuid::now_v7().simple());
    let listen_addr = free_addr();
    let mut queues = BTreeMap::new();
    queues.insert(
        queue.clone(),
        QueueConfig {
            concurrency: 1,
            timeout: HumanDuration(Duration::from_secs(5)),
            max_attempts: None,
            retry: RetryConfig {
                max_attempts: 2,
                backoff: HumanDuration(Duration::from_millis(120)),
                max_backoff: HumanDuration(Duration::from_millis(300)),
                jitter: false,
            },
            rate_limit: None,
            batch_size: Some(5),
        },
    );
    let mut targets = BTreeMap::new();
    targets.insert(
        "flaky_target".to_string(),
        TargetConfig::Http {
            queue: queue.clone(),
            url: format!("http://{hook_addr}/flaky"),
            secret: None,
            headers: BTreeMap::new(),
            timeout: Some(HumanDuration(Duration::from_secs(5))),
            retry_4xx: false,
        },
    );

    let config = WorkerConfig {
        database: DatabaseConfig { pool_size: 5 },
        worker: WorkerSection {
            schema: "graphpg_worker".to_string(),
            install: InstallMode::Auto,
            shutdown_grace: HumanDuration(Duration::from_secs(5)),
            heartbeat_interval: HumanDuration(Duration::from_secs(5)),
            missed_heartbeats: 3,
            batch_size: Some(5),
            poll_interval: HumanDuration(Duration::from_millis(60)),
            queues,
            targets,
            ..Default::default()
        },
        board: BoardConfig {
            enabled: Some(true),
            listen: listen_addr.clone(),
            auth: None,
            ..Default::default()
        },
        ..Default::default()
    };

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let pool_clone = pool.clone();
    let handle = tokio::spawn(async move {
        run_with_shutdown(pool_clone, config, Mode::Dev, None, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });

    let client = reqwest::Client::new();
    let base_url = format!("http://{listen_addr}");
    for _ in 0..50 {
        if let Ok(r) = client.get(format!("{base_url}/ready")).send().await {
            if r.status().is_success() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let job_id = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "flaky_target",
        &json!({}),
        Utc::now(),
        None,
        0,
        2,
    )
    .await
    .unwrap();

    // Fails twice -> dead-lettered as Killed
    let mut status = String::new();
    for _ in 0..80 {
        status = sqlx::query_scalar("SELECT status FROM apalis.jobs WHERE id = $1")
            .bind(&job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        if status == "Killed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(status, "Killed");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Allow 3rd call to succeed and replay via HTTP API
    succeed_after.store(3, Ordering::SeqCst);
    let replay_resp = client
        .post(format!("{base_url}/api/v1/graphpg/jobs/{job_id}/replay"))
        .send()
        .await
        .unwrap();
    assert_eq!(replay_resp.status(), StatusCode::OK);

    for _ in 0..80 {
        status = sqlx::query_scalar("SELECT status FROM apalis.jobs WHERE id = $1")
            .bind(&job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        if status == "Done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(status, "Done");
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    let _ = shutdown_tx.send(());
    let _ = hook_tx.send(());
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn pause_and_resume_target_via_api() {
    let pool = connect_and_setup().await;
    sqlx::raw_sql(AssertSqlSafe(
        "CREATE SCHEMA IF NOT EXISTS worker_test_sink;
         CREATE TABLE IF NOT EXISTS worker_test_sink.records (id text PRIMARY KEY, note text NOT NULL);",
    ))
    .execute(&pool)
    .await
    .unwrap();

    let queue = format!("q_pause_{}", Uuid::now_v7().simple());
    let target_name = format!("pause_tgt_{}", Uuid::now_v7().simple());
    let rec_id = format!("prec_{}", Uuid::now_v7().simple());
    let listen_addr = free_addr();

    let mut queues = BTreeMap::new();
    queues.insert(
        queue.clone(),
        QueueConfig {
            concurrency: 1,
            timeout: HumanDuration(Duration::from_secs(5)),
            ..Default::default()
        },
    );
    let mut targets = BTreeMap::new();
    targets.insert(
        target_name.clone(),
        TargetConfig::Sql {
            queue: queue.clone(),
            role: None,
            statement:
                "INSERT INTO worker_test_sink.records (id, note) VALUES ($1->>'id', $1->>'note')"
                    .to_string(),
            statement_timeout: None,
            pass_payload: true,
        },
    );

    let config = WorkerConfig {
        database: DatabaseConfig { pool_size: 5 },
        worker: WorkerSection {
            schema: "graphpg_worker".to_string(),
            install: InstallMode::Auto,
            shutdown_grace: HumanDuration(Duration::from_secs(5)),
            heartbeat_interval: HumanDuration(Duration::from_secs(5)),
            missed_heartbeats: 3,
            batch_size: Some(5),
            poll_interval: HumanDuration(Duration::from_millis(80)),
            pause_recheck_interval: HumanDuration(Duration::from_millis(150)),
            queues,
            targets,
            ..Default::default()
        },
        board: BoardConfig {
            enabled: Some(true),
            listen: listen_addr.clone(),
            auth: None,
            ..Default::default()
        },
        ..Default::default()
    };

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let pool_clone = pool.clone();
    let handle = tokio::spawn(async move {
        run_with_shutdown(pool_clone, config, Mode::Dev, None, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });

    let client = reqwest::Client::new();
    let base_url = format!("http://{listen_addr}");
    for _ in 0..50 {
        if let Ok(r) = client.get(format!("{base_url}/ready")).send().await {
            if r.status().is_success() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Pause target before enqueueing
    let pause_resp = client
        .post(format!(
            "{base_url}/api/v1/graphpg/targets/{target_name}/pause"
        ))
        .json(&json!({"reason": "maintenance"}))
        .send()
        .await
        .unwrap();
    assert_eq!(pause_resp.status(), StatusCode::OK);

    let paused_list: Value = client
        .get(format!("{base_url}/api/v1/graphpg/targets/paused"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(paused_list["targets"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["target"] == target_name));

    let job_id = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        &target_name,
        &json!({"id": rec_id, "note": "after-resume"}),
        Utc::now(),
        None,
        0,
        2,
    )
    .await
    .unwrap();

    // Give worker multiple cycles while paused -> sink record must NOT exist and job must NOT be Done/Killed
    tokio::time::sleep(Duration::from_millis(450)).await;
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM worker_test_sink.records WHERE id = $1")
            .bind(&rec_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
    let mid_status: String = sqlx::query_scalar("SELECT status FROM apalis.jobs WHERE id = $1")
        .bind(&job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_ne!(mid_status, "Killed");
    assert_ne!(mid_status, "Done");

    // Resume target -> job completes
    let resume_resp = client
        .post(format!(
            "{base_url}/api/v1/graphpg/targets/{target_name}/resume"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resume_resp.status(), StatusCode::OK);

    let mut final_status = String::new();
    for _ in 0..80 {
        final_status = sqlx::query_scalar("SELECT status FROM apalis.jobs WHERE id = $1")
            .bind(&job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        if final_status == "Done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(final_status, "Done");

    let note: String =
        sqlx::query_scalar("SELECT note FROM worker_test_sink.records WHERE id = $1")
            .bind(&rec_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(note, "after-resume");

    let _ = shutdown_tx.send(());
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn cron_catch_up_and_retention_cleanup() {
    let pool = connect_and_setup().await;
    sqlx::raw_sql(AssertSqlSafe(
        "CREATE SCHEMA IF NOT EXISTS worker_test_sink;
         CREATE TABLE IF NOT EXISTS worker_test_sink.records (id text PRIMARY KEY, note text NOT NULL);",
    ))
    .execute(&pool)
    .await
    .unwrap();

    let queue = format!("q_cron_{}", Uuid::now_v7().simple());
    let sched_latest = format!("sched_latest_{}", Uuid::now_v7().simple());
    let sched_none = format!("sched_none_{}", Uuid::now_v7().simple());
    let rec_latest = format!("crec_l_{}", Uuid::now_v7().simple());
    let rec_none = format!("crec_n_{}", Uuid::now_v7().simple());

    // Record a past slot 3 minutes ago for both schedules
    let three_min_ago = Utc::now() - ChronoDuration::minutes(3);
    record_schedule_slot(&pool, "graphpg_worker", &sched_latest, three_min_ago)
        .await
        .unwrap();
    record_schedule_slot(&pool, "graphpg_worker", &sched_none, three_min_ago)
        .await
        .unwrap();

    let listen_addr = free_addr();
    let mut queues = BTreeMap::new();
    queues.insert(queue.clone(), QueueConfig::default());
    let mut targets = BTreeMap::new();
    targets.insert(
        "record_catchup".to_string(),
        TargetConfig::Sql {
            queue: queue.clone(),
            role: None,
            statement:
                "INSERT INTO worker_test_sink.records (id, note) VALUES ($1->>'id', $1->>'note') ON CONFLICT DO NOTHING"
                    .to_string(),
            statement_timeout: None,
            pass_payload: true,
        },
    );
    let mut schedules = BTreeMap::new();
    schedules.insert(
        sched_latest.clone(),
        ScheduleConfig {
            cron: "* * * * *".to_string(),
            timezone: "UTC".to_string(),
            target: "record_catchup".to_string(),
            payload: json!({"id": rec_latest, "note": "caught-up"}),
            catch_up: CatchUp::Latest,
        },
    );
    schedules.insert(
        sched_none.clone(),
        ScheduleConfig {
            cron: "* * * * *".to_string(),
            timezone: "UTC".to_string(),
            target: "record_catchup".to_string(),
            payload: json!({"id": rec_none, "note": "skipped"}),
            catch_up: CatchUp::None,
        },
    );

    let config = WorkerConfig {
        database: DatabaseConfig { pool_size: 5 },
        worker: WorkerSection {
            schema: "graphpg_worker".to_string(),
            install: InstallMode::Auto,
            shutdown_grace: HumanDuration(Duration::from_secs(5)),
            heartbeat_interval: HumanDuration(Duration::from_secs(5)),
            missed_heartbeats: 3,
            batch_size: Some(5),
            poll_interval: HumanDuration(Duration::from_millis(80)),
            queues,
            targets,
            schedules,
            ..Default::default()
        },
        board: BoardConfig {
            enabled: Some(false),
            listen: listen_addr,
            auth: None,
            ..Default::default()
        },
        ..Default::default()
    };

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let pool_clone = pool.clone();
    let handle = tokio::spawn(async move {
        run_with_shutdown(pool_clone, config, Mode::Prod, None, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });

    let mut caught_up = false;
    for _ in 0..80 {
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM worker_test_sink.records WHERE id = $1")
                .bind(&rec_latest)
                .fetch_one(&pool)
                .await
                .unwrap();
        if count == 1 {
            caught_up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(caught_up, "catch_up: latest should execute missed slot");

    let skipped_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM worker_test_sink.records WHERE id = $1")
            .bind(&rec_none)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(skipped_count, 0, "catch_up: none should skip missed slot");

    let _ = shutdown_tx.send(());
    handle.await.unwrap().unwrap();

    // Test cleanup_jobs purges expired Done rows without deleting fresh rows
    let old_id = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "record_catchup",
        &json!({}),
        Utc::now() - ChronoDuration::days(10),
        None,
        0,
        1,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE apalis.jobs SET status = 'Done', done_at = now() - interval '10 days' WHERE id = $1")
        .bind(&old_id)
        .execute(&pool)
        .await
        .unwrap();

    let fresh_id = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "record_catchup",
        &json!({}),
        Utc::now(),
        None,
        0,
        1,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE apalis.jobs SET status = 'Done', done_at = now() WHERE id = $1")
        .bind(&fresh_id)
        .execute(&pool)
        .await
        .unwrap();

    let deleted = cleanup_jobs(
        &pool,
        "graphpg_worker",
        Duration::from_secs(7 * 86_400),
        Duration::from_secs(30 * 86_400),
    )
    .await
    .unwrap();
    assert!(deleted >= 1);

    let old_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM apalis.jobs WHERE id = $1)")
            .bind(&old_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let fresh_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM apalis.jobs WHERE id = $1)")
            .bind(&fresh_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!old_exists);
    assert!(fresh_exists);
}

#[tokio::test]
async fn oidc_jwks_board_auth_with_zitadel_role_claim() {
    let pool = connect_and_setup().await;
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(&[7u8; 32]);
    let enc_key = EncodingKey::from_ed_der(&der);
    let mut jwk = jsonwebtoken::jwk::Jwk::from_encoding_key(&enc_key, Algorithm::EdDSA).unwrap();
    jwk.common.key_id = Some("k1".to_string());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let metadata = json!({
        "issuer": issuer,
        "jwks_uri": format!("{issuer}/oauth/v2/keys"),
    });
    let jwks_doc = json!({ "keys": [jwk] });
    let oidc_app = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get({
                let metadata = metadata.clone();
                move || {
                    let metadata = metadata.clone();
                    async move { Json(metadata) }
                }
            }),
        )
        .route(
            "/oauth/v2/keys",
            get({
                let jwks_doc = jwks_doc.clone();
                move || {
                    let jwks_doc = jwks_doc.clone();
                    async move { Json(jwks_doc) }
                }
            }),
        );
    let (oidc_tx, oidc_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, oidc_app)
            .with_graceful_shutdown(async move {
                let _ = oidc_rx.await;
            })
            .await;
    });

    let config = WorkerConfig {
        board: BoardConfig {
            enabled: Some(true),
            listen: "127.0.0.1:0".to_string(),
            auth: Some(BoardAuthConfig {
                bearer_token: None,
                trusted_header: None,
                oidc: Some(OidcBoardAuth {
                    issuer: issuer.clone(),
                    audience: vec!["graphpg-worker-board".to_string()],
                    jwks_uri: None,
                    leeway_seconds: 30,
                    required_claim: Some(RequiredClaim {
                        path: "urn:zitadel:iam:org:project:roles".to_string(),
                        contains: "platform_admin".to_string(),
                    }),
                }),
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    };

    let storage = make_storage(&pool, "default", &QueueConfig::default(), &config);
    let app = build_router(
        pool,
        &config,
        Arc::new(WorkerMetrics::new()),
        vec![("default".to_string(), storage)],
        None,
        true,
        None,
        Arc::new(WorkerHealth::default()),
    );

    let sign_jwt = |claims: Value| -> String {
        let mut hdr = Header::new(Algorithm::EdDSA);
        hdr.kid = Some("k1".to_string());
        jsonwebtoken::encode(&hdr, &claims, &enc_key).unwrap()
    };
    let exp = (Utc::now() + ChronoDuration::minutes(10)).timestamp();

    // Valid token with ZITADEL role map -> 200
    let admin_tok = sign_jwt(json!({
        "iss": issuer,
        "aud": "graphpg-worker-board",
        "sub": "user-1",
        "exp": exp,
        "urn:zitadel:iam:org:project:roles": {
            "platform_admin": { "org_1": "innovi" }
        }
    }));
    let ok = app
        .clone()
        .oneshot(
            Request::get("/api/v1/queues")
                .header("authorization", format!("Bearer {admin_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);

    // Valid token without required role -> 403
    let viewer_tok = sign_jwt(json!({
        "iss": issuer,
        "aud": "graphpg-worker-board",
        "sub": "user-2",
        "exp": exp,
        "urn:zitadel:iam:org:project:roles": { "clinic_user": {} }
    }));
    let forbidden = app
        .clone()
        .oneshot(
            Request::get("/api/v1/queues")
                .header("authorization", format!("Bearer {viewer_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    // Wrong audience -> 401
    let bad_aud_tok = sign_jwt(json!({
        "iss": issuer,
        "aud": "other-api",
        "sub": "user-1",
        "exp": exp,
        "urn:zitadel:iam:org:project:roles": { "platform_admin": {} }
    }));
    let unauth = app
        .oneshot(
            Request::get("/api/v1/queues")
                .header("authorization", format!("Bearer {bad_aud_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let _ = oidc_tx.send(());
}

#[tokio::test]
async fn flag_and_queue_dynamic_pause_and_resume() {
    let pool = connect_and_setup().await;
    sqlx::raw_sql(AssertSqlSafe(
        "CREATE SCHEMA IF NOT EXISTS worker_test_sink;
         CREATE TABLE IF NOT EXISTS worker_test_sink.records (id text PRIMARY KEY, note text NOT NULL);",
    ))
    .execute(&pool)
    .await
    .unwrap();

    let queue_a = format!("q_flag_a_{}", Uuid::now_v7().simple());
    let queue_b = format!("q_flag_b_{}", Uuid::now_v7().simple());
    let noisy_id = format!("frec_noisy_{}", Uuid::now_v7().simple());
    let healthy_id = format!("frec_ok_{}", Uuid::now_v7().simple());
    let queued_id = format!("qrec_{}", Uuid::now_v7().simple());
    let listen_addr = free_addr();

    let mut queues = BTreeMap::new();
    for q in [&queue_a, &queue_b] {
        queues.insert(
            q.clone(),
            QueueConfig {
                concurrency: 2,
                timeout: HumanDuration(Duration::from_secs(5)),
                ..Default::default()
            },
        );
    }

    let mut targets = BTreeMap::new();
    targets.insert(
        "sink_a".to_string(),
        TargetConfig::Sql {
            queue: queue_a.clone(),
            role: None,
            statement:
                "INSERT INTO worker_test_sink.records (id, note) VALUES ($1->>'id', $1->>'note')"
                    .to_string(),
            statement_timeout: None,
            pass_payload: true,
        },
    );
    targets.insert(
        "sink_b".to_string(),
        TargetConfig::Sql {
            queue: queue_b.clone(),
            role: None,
            statement:
                "INSERT INTO worker_test_sink.records (id, note) VALUES ($1->>'id', $1->>'note')"
                    .to_string(),
            statement_timeout: None,
            pass_payload: true,
        },
    );

    let config = WorkerConfig {
        database: DatabaseConfig { pool_size: 5 },
        worker: WorkerSection {
            schema: "graphpg_worker".to_string(),
            install: InstallMode::Auto,
            shutdown_grace: HumanDuration(Duration::from_secs(5)),
            heartbeat_interval: HumanDuration(Duration::from_secs(5)),
            missed_heartbeats: 3,
            batch_size: Some(10),
            poll_interval: HumanDuration(Duration::from_millis(80)),
            pause_recheck_interval: HumanDuration(Duration::from_millis(120)),
            queues,
            targets,
            ..Default::default()
        },
        board: BoardConfig {
            enabled: Some(true),
            listen: listen_addr.clone(),
            auth: None,
            ..Default::default()
        },
        ..Default::default()
    };

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let pool_clone = pool.clone();
    let handle = tokio::spawn(async move {
        run_with_shutdown(pool_clone, config, Mode::Dev, None, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });

    let client = reqwest::Client::new();
    let base_url = format!("http://{listen_addr}");
    for _ in 0..50 {
        if let Ok(r) = client.get(format!("{base_url}/ready")).send().await {
            if r.status().is_success() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let noisy_flag = format!("tenant:noisy-{}", Uuid::now_v7().simple());
    let healthy_flag = format!("tenant:ok-{}", Uuid::now_v7().simple());

    // 1) Pause flag `tenant:noisy` and pause `queue_b`
    let resp = client
        .post(format!(
            "{base_url}/api/v1/graphpg/flags/{noisy_flag}/pause"
        ))
        .json(&json!({"reason": "rate-limited"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let paused_flags: Value = client
        .get(format!("{base_url}/api/v1/graphpg/flags/paused"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(paused_flags["flags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["flag"] == noisy_flag));

    let resp = client
        .post(format!("{base_url}/api/v1/graphpg/queues/{queue_b}/pause"))
        .json(&json!({"reason": "backpressure"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let paused_queues: Value = client
        .get(format!("{base_url}/api/v1/graphpg/queues/paused"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(paused_queues["queues"]
        .as_array()
        .unwrap()
        .iter()
        .any(|q| q["queue"] == queue_b));

    let noisy_job_id = enqueue_job_with_flags(
        &pool,
        "graphpg_worker",
        &queue_a,
        "sink_a",
        &json!({"id": noisy_id, "note": "held-by-flag"}),
        Utc::now(),
        None,
        0,
        2,
        JobKeyMode::Dedupe,
        &[&noisy_flag],
    )
    .await
    .unwrap();

    let healthy_job_id = enqueue_job_with_flags(
        &pool,
        "graphpg_worker",
        &queue_a,
        "sink_a",
        &json!({"id": healthy_id, "note": "healthy-runs"}),
        Utc::now(),
        None,
        0,
        2,
        JobKeyMode::Dedupe,
        &[&healthy_flag],
    )
    .await
    .unwrap();

    let queue_paused_job_id = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue_b,
        "sink_b",
        &json!({"id": queued_id, "note": "held-by-queue"}),
        Utc::now(),
        None,
        0,
        2,
    )
    .await
    .unwrap();

    // Healthy job completes quickly while paused flag & paused queue jobs remain Pending (0 attempts)
    let mut healthy_done = false;
    for _ in 0..60 {
        let s: String = sqlx::query_scalar("SELECT status FROM apalis.jobs WHERE id = $1")
            .bind(&healthy_job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        if s == "Done" {
            healthy_done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(healthy_done);

    tokio::time::sleep(Duration::from_millis(250)).await;
    for (jid, rec_id) in [
        (&noisy_job_id, &noisy_id),
        (&queue_paused_job_id, &queued_id),
    ] {
        let mut status = String::new();
        let mut attempts = 0i32;
        let mut max_attempts = 0i32;
        for _ in 0..40 {
            let row =
                sqlx::query("SELECT status, attempts, max_attempts FROM apalis.jobs WHERE id = $1")
                    .bind(jid)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            status = row.get("status");
            attempts = row.get("attempts");
            max_attempts = row.get("max_attempts");
            if status == "Pending" || status == "Failed" {
                break;
            }
            assert_ne!(status, "Done", "paused job unexpectedly completed");
            assert_ne!(status, "Killed", "paused job unexpectedly died");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            status == "Pending" || status == "Failed",
            "expected Pending or Failed (retriable), got {status}"
        );
        assert!(
            attempts < max_attempts,
            "snoozed job should preserve retry headroom (attempts={attempts}, max_attempts={max_attempts})"
        );

        let rec_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM worker_test_sink.records WHERE id = $1")
                .bind(rec_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rec_count, 0);
    }

    // 2) Resume flag and queue -> both remaining jobs complete
    assert_eq!(
        client
            .post(format!(
                "{base_url}/api/v1/graphpg/flags/{noisy_flag}/resume"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .post(format!("{base_url}/api/v1/graphpg/queues/{queue_b}/resume"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    for (jid, rec_id, expected_note) in [
        (&noisy_job_id, &noisy_id, "held-by-flag"),
        (&queue_paused_job_id, &queued_id, "held-by-queue"),
    ] {
        let mut status = String::new();
        for _ in 0..80 {
            status = sqlx::query_scalar("SELECT status FROM apalis.jobs WHERE id = $1")
                .bind(jid)
                .fetch_one(&pool)
                .await
                .unwrap();
            if status == "Done" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(status, "Done");
        let note: String =
            sqlx::query_scalar("SELECT note FROM worker_test_sink.records WHERE id = $1")
                .bind(rec_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(note, expected_note);
    }

    let _ = shutdown_tx.send(());
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn unknown_target_snooze_and_abort() {
    let pool = connect_and_setup().await;
    let queue_snooze = format!("q_unk_snz_{}", Uuid::now_v7().simple());
    let queue_abort = format!("q_unk_abt_{}", Uuid::now_v7().simple());

    // 1) UnknownTargetPolicy::Snooze leaves future-deploy targets Pending without burning attempts
    let mut queues = BTreeMap::new();
    queues.insert(queue_snooze.clone(), QueueConfig::default());

    let snooze_config = WorkerConfig {
        database: DatabaseConfig { pool_size: 5 },
        worker: WorkerSection {
            schema: "graphpg_worker".to_string(),
            install: InstallMode::Auto,
            shutdown_grace: HumanDuration(Duration::from_secs(5)),
            heartbeat_interval: HumanDuration(Duration::from_secs(5)),
            missed_heartbeats: 3,
            batch_size: Some(5),
            poll_interval: HumanDuration(Duration::from_millis(60)),
            unknown_target: UnknownTargetPolicy::Snooze,
            unknown_target_snooze: HumanDuration(Duration::from_millis(120)),
            queues,
            ..Default::default()
        },
        board: BoardConfig {
            enabled: Some(false),
            listen: free_addr(),
            auth: None,
            ..Default::default()
        },
        ..Default::default()
    };

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let pool_clone = pool.clone();
    let handle = tokio::spawn(async move {
        run_with_shutdown(pool_clone, snooze_config, Mode::Prod, None, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });

    let enqueued_at = Utc::now();
    let snoozed_job = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue_snooze,
        "future_v2_target",
        &json!({"v": 2}),
        enqueued_at,
        None,
        0,
        2,
    )
    .await
    .unwrap();

    let mut status = String::new();
    let mut attempts = 0i32;
    let mut max_attempts = 0i32;
    let mut run_epoch = 0i64;
    for _ in 0..80 {
        if handle.is_finished() {
            let res = handle.await.unwrap();
            panic!("snooze worker terminated unexpectedly: {res:?}");
        }
        let row = sqlx::query(
            "SELECT status, attempts, max_attempts, EXTRACT(EPOCH FROM run_at)::bigint AS run_epoch FROM apalis.jobs WHERE id = $1",
        )
        .bind(&snoozed_job)
        .fetch_one(&pool)
        .await
        .unwrap();
        status = row.get("status");
        attempts = row.get("attempts");
        max_attempts = row.get("max_attempts");
        run_epoch = row.get("run_epoch");
        assert_ne!(status, "Killed", "snoozed job unexpectedly dead-lettered");
        if (status == "Pending" || status == "Failed") && attempts >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        status == "Pending" || status == "Failed",
        "expected Pending or Failed (retriable), got {status}"
    );
    assert_ne!(status, "Killed");
    assert!(
        attempts >= 1 && attempts < max_attempts,
        "snoozed job should preserve retry headroom (attempts={attempts}, max_attempts={max_attempts})"
    );
    assert!(run_epoch >= enqueued_at.timestamp());

    let _ = shutdown_tx.send(());
    handle.await.unwrap().unwrap();

    // 2) UnknownTargetPolicy::Abort dead-letters unknown targets immediately
    let mut abort_queues = BTreeMap::new();
    abort_queues.insert(queue_abort.clone(), QueueConfig::default());

    let abort_config = WorkerConfig {
        database: DatabaseConfig { pool_size: 5 },
        worker: WorkerSection {
            schema: "graphpg_worker".to_string(),
            install: InstallMode::Auto,
            shutdown_grace: HumanDuration(Duration::from_secs(5)),
            heartbeat_interval: HumanDuration(Duration::from_secs(5)),
            missed_heartbeats: 3,
            batch_size: Some(5),
            poll_interval: HumanDuration(Duration::from_millis(60)),
            unknown_target: UnknownTargetPolicy::Abort,
            queues: abort_queues,
            ..Default::default()
        },
        board: BoardConfig {
            enabled: Some(false),
            listen: free_addr(),
            auth: None,
            ..Default::default()
        },
        ..Default::default()
    };

    let (shutdown_tx2, shutdown_rx2) = oneshot::channel::<()>();
    let pool_clone2 = pool.clone();
    let handle2 = tokio::spawn(async move {
        run_with_shutdown(pool_clone2, abort_config, Mode::Prod, None, async move {
            let _ = shutdown_rx2.await;
        })
        .await
    });

    let aborted_job = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue_abort,
        "removed_target",
        &json!({}),
        Utc::now(),
        None,
        0,
        3,
    )
    .await
    .unwrap();

    let mut aborted_status = String::new();
    for _ in 0..100 {
        if handle2.is_finished() {
            let res = handle2.await.unwrap();
            panic!("abort worker terminated unexpectedly: {res:?}");
        }
        aborted_status = sqlx::query_scalar("SELECT status FROM apalis.jobs WHERE id = $1")
            .bind(&aborted_job)
            .fetch_one(&pool)
            .await
            .unwrap();
        if aborted_status == "Killed" || aborted_status == "Failed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        aborted_status == "Killed" || aborted_status == "Failed",
        "expected Killed or Failed, got {aborted_status}"
    );

    let _ = shutdown_tx2.send(());
    handle2.await.unwrap().unwrap();
}

/// A worker on `queue` alone, whose target `noop` runs `SELECT 1`.
fn noop_config(queue: &str) -> WorkerConfig {
    let mut config = WorkerConfig::default();
    config.board.listen = free_addr();
    config.worker.poll_interval = HumanDuration(Duration::from_millis(100));
    config
        .worker
        .queues
        .insert(queue.to_string(), QueueConfig::default());
    config.worker.targets.insert(
        "noop".to_string(),
        TargetConfig::Sql {
            queue: queue.to_string(),
            role: None,
            statement: "SELECT 1".to_string(),
            statement_timeout: None,
            pass_payload: false,
        },
    );
    config
}

struct RunningWorker {
    base_url: String,
    stop: oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<Result<(), graphpg_worker::worker::RuntimeError>>,
}

impl RunningWorker {
    fn start(pool: &PgPool, config: WorkerConfig) -> Self {
        let base_url = format!("http://{}", config.board.listen);
        let (stop, stopped) = oneshot::channel::<()>();
        let handle = tokio::spawn(run_with_shutdown(
            pool.clone(),
            config,
            Mode::Dev,
            None,
            async move {
                let _ = stopped.await;
            },
        ));
        Self {
            base_url,
            stop,
            handle,
        }
    }

    /// The status and body of `/ready` (`None` while the server does not answer).
    async fn ready(&self) -> Option<(StatusCode, String)> {
        let resp = reqwest::get(format!("{}/ready", self.base_url))
            .await
            .ok()?;
        Some((resp.status(), resp.text().await.ok()?))
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        self.handle
            .await
            .expect("join")
            .expect("worker stops cleanly");
    }
}

/// Waits until `queue` has `count` registered workers.
async fn wait_for_registrations(pool: &PgPool, queue: &str, count: i64) {
    let mut seen = 0;
    for _ in 0..100 {
        seen = sqlx::query_scalar("SELECT count(*) FROM apalis.workers WHERE worker_type = $1")
            .bind(queue)
            .fetch_one(pool)
            .await
            .expect("count workers");
        if seen == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{seen} workers registered on {queue}, expected {count}");
}

async fn run_noop_job(pool: &PgPool, queue: &str) {
    let id = enqueue_job(
        pool,
        "graphpg_worker",
        queue,
        "noop",
        &json!({}),
        Utc::now(),
        None,
        0,
        1,
    )
    .await
    .expect("enqueue");
    let mut status = String::new();
    for _ in 0..100 {
        status = sqlx::query_scalar("SELECT status FROM apalis.jobs WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .expect("job status");
        if status == "Done" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the job is {status}, expected Done");
}

#[tokio::test]
async fn restarted_and_concurrent_workers_process_jobs() {
    let pool = connect_and_setup().await;
    let queue = format!("q_restart_{}", Uuid::now_v7().simple());

    let first = RunningWorker::start(&pool, noop_config(&queue));
    wait_for_registrations(&pool, &queue, 1).await;
    run_noop_job(&pool, &queue).await;
    first.stop().await;

    // Right after the stop: the first worker's heartbeat is still recent
    let second = RunningWorker::start(&pool, noop_config(&queue));
    wait_for_registrations(&pool, &queue, 2).await;
    run_noop_job(&pool, &queue).await;

    // Another one next to it
    let third = RunningWorker::start(&pool, noop_config(&queue));
    wait_for_registrations(&pool, &queue, 3).await;
    for worker in [&second, &third] {
        let (status, body) = worker.ready().await.expect("/ready answers");
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    second.stop().await;
    run_noop_job(&pool, &queue).await;
    third.stop().await;
}

/// Polls `/ready` until it answers `expected`, and returns the body.
async fn wait_for_ready_status(worker: &RunningWorker, expected: StatusCode) -> String {
    let mut last = None;
    for _ in 0..200 {
        last = worker.ready().await;
        if let Some((status, body)) = &last {
            if *status == expected {
                return body.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("/ready answers {last:?}, expected {expected}");
}

#[tokio::test]
async fn failed_queue_worker_starts_again() {
    let pool = connect_and_setup().await;
    let queue = format!("q_failed_{}", Uuid::now_v7().simple());
    let mut config = noop_config(&queue);
    config.worker.heartbeat_interval = HumanDuration(Duration::from_secs(1));
    let worker = RunningWorker::start(&pool, config);
    wait_for_registrations(&pool, &queue, 1).await;
    wait_for_ready_status(&worker, StatusCode::OK).await;

    // Its registration is lost: the next heartbeat fails and ends the worker
    sqlx::query("DELETE FROM apalis.workers WHERE worker_type = $1")
        .bind(&queue)
        .execute(&pool)
        .await
        .expect("delete the registration");
    let body = wait_for_ready_status(&worker, StatusCode::SERVICE_UNAVAILABLE).await;
    assert!(body.contains(&queue), "{body}");

    wait_for_ready_status(&worker, StatusCode::OK).await;
    run_noop_job(&pool, &queue).await;
    worker.stop().await;
}

#[tokio::test]
async fn shutdown_does_not_wait_for_a_restart() {
    let pool = connect_and_setup().await;
    let queue = format!("q_refused_{}", Uuid::now_v7().simple());
    // The database refuses every registration on this queue
    sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE FUNCTION public.{queue}() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN RAISE EXCEPTION 'refused'; END $$;
         CREATE TRIGGER {queue} BEFORE INSERT ON apalis.workers FOR EACH ROW
             WHEN (NEW.worker_type = '{queue}') EXECUTE FUNCTION public.{queue}();"
    )))
    .execute(&pool)
    .await
    .expect("create the trigger");

    let worker = RunningWorker::start(&pool, noop_config(&queue));
    wait_for_ready_status(&worker, StatusCode::SERVICE_UNAVAILABLE).await;
    // Past the first restart, into the second delay (2s)
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let (status, body) = worker.ready().await.expect("/ready answers");
    let stopped = tokio::time::timeout(Duration::from_secs(1), worker.stop()).await;

    sqlx::raw_sql(AssertSqlSafe(format!(
        "DROP FUNCTION public.{queue}() CASCADE"
    )))
    .execute(&pool)
    .await
    .expect("drop the trigger");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    stopped.expect("stops during the delay");
}

#[tokio::test]
async fn replay_queue_skips_cancelled_jobs() {
    let pool = connect_and_setup().await;
    let queue = format!("q_replay_{}", Uuid::now_v7().simple());
    let mut ids = Vec::new();
    for key in ["cancelled", "dead", "dead-without-result"] {
        ids.push(
            enqueue_job(
                &pool,
                "graphpg_worker",
                &queue,
                "noop",
                &json!({}),
                Utc::now(),
                Some(key),
                0,
                1,
            )
            .await
            .expect("enqueue"),
        );
    }
    assert!(cancel_job(&pool, "graphpg_worker", &queue, "cancelled")
        .await
        .expect("cancel"));
    for (id, result) in [(&ids[1], Some(json!({"Err": "boom"}))), (&ids[2], None)] {
        sqlx::query("UPDATE apalis.jobs SET status = 'Killed', last_result = $2 WHERE id = $1")
            .bind(id)
            .bind(result)
            .execute(&pool)
            .await
            .expect("dead-letter");
    }

    assert_eq!(
        replay_queue(&pool, "graphpg_worker", &queue, 100)
            .await
            .expect("replay_queue"),
        2
    );
    let statuses: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM apalis.jobs WHERE id = ANY($1) ORDER BY array_position($1, id)",
    )
    .bind(&ids)
    .fetch_all(&pool)
    .await
    .expect("statuses");
    assert_eq!(statuses, ["Killed", "Pending", "Pending"]);

    // By id, a cancelled job can still be brought back
    assert!(replay_job(&pool, "graphpg_worker", &ids[0])
        .await
        .expect("replay"));
}

#[tokio::test]
async fn cleanup_workers_keeps_recent_referenced_and_foreign_registrations() {
    let pool = connect_and_setup().await;
    let queue = format!("q_workers_{}", Uuid::now_v7().simple());
    let old = format!("graphpg-worker-{queue}-old-0");
    let referenced = format!("graphpg-worker-{queue}-referenced-0");
    let recent = format!("graphpg-worker-{queue}-recent-0");
    let foreign = format!("another-app-{queue}");
    for (id, age_hours) in [(&old, 48), (&referenced, 48), (&recent, 1), (&foreign, 48)] {
        sqlx::query(
            "INSERT INTO apalis.workers (id, worker_type, storage_name, layers, last_seen)
             VALUES ($1, $2, 'PgStorage', '', now() - make_interval(hours => $3))",
        )
        .bind(id)
        .bind(&queue)
        .bind(age_hours)
        .execute(&pool)
        .await
        .expect("insert worker");
    }
    let job = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "noop",
        &json!({}),
        Utc::now(),
        None,
        0,
        1,
    )
    .await
    .expect("enqueue");
    sqlx::query("UPDATE apalis.jobs SET status = 'Done', lock_by = $2 WHERE id = $1")
        .bind(&job)
        .bind(&referenced)
        .execute(&pool)
        .await
        .expect("lock the job");

    cleanup_workers(&pool).await.expect("cleanup");
    let mut left: Vec<String> =
        sqlx::query_scalar("SELECT id FROM apalis.workers WHERE worker_type = $1")
            .bind(&queue)
            .fetch_all(&pool)
            .await
            .expect("workers");
    left.sort();
    let mut expected = vec![referenced, recent, foreign];
    expected.sort();
    assert_eq!(left, expected);
}

async fn get_json(url: String) -> Value {
    let resp = reqwest::get(&url).await.expect("GET");
    assert_eq!(resp.status(), StatusCode::OK, "{url}");
    resp.json().await.expect("JSON")
}

async fn wait_until_ready(worker: &RunningWorker) {
    wait_for_ready_status(worker, StatusCode::OK).await;
}

#[tokio::test]
async fn board_and_worker_roles_share_the_work() {
    let pool = connect_and_setup().await;
    let queue = format!("q_roles_{}", Uuid::now_v7().simple());
    let mut config = noop_config(&queue);
    config.worker.schedules.insert(
        queue.clone(),
        ScheduleConfig {
            cron: "* * * * * *".to_string(),
            timezone: "UTC".to_string(),
            target: "noop".to_string(),
            payload: json!({}),
            catch_up: CatchUp::None,
        },
    );
    config.worker.role = Role::Board;
    let board = RunningWorker::start(&pool, config.clone());
    wait_until_ready(&board).await;

    // The board alone: no worker, no schedule, and the job waits
    let id = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "noop",
        &json!({"n": 1}),
        Utc::now(),
        None,
        0,
        3,
    )
    .await
    .expect("enqueue");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let api = format!("{}/api/v1/graphpg", board.base_url);
    let page = get_json(format!("{api}/jobs?queue={queue}")).await;
    assert_eq!(page["jobs"].as_array().unwrap().len(), 1, "{page}");
    assert_eq!(page["jobs"][0]["status"], "Pending", "{page}");
    let overview = get_json(format!("{api}/overview")).await;
    assert_eq!(overview["role"], "board");
    assert_eq!(overview["runs_jobs"], false);
    let of_queue = |overview: &Value| {
        let queues = overview["queues"].as_array().unwrap().clone();
        queues.into_iter().find(|q| q["name"] == queue).unwrap()
    };
    assert_eq!(of_queue(&overview)["workers"], 0, "{overview}");

    // A worker beside it does the work and serves no board
    config.worker.role = Role::Worker;
    config.board.enabled = Some(true);
    config.board.listen = free_addr();
    let worker = RunningWorker::start(&pool, config);
    wait_until_ready(&worker).await;
    let resp = reqwest::get(format!("{}/", worker.base_url)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let mut job = Value::Null;
    let mut schedule = Value::Null;
    for _ in 0..100 {
        job = get_json(format!("{api}/jobs/{id}")).await;
        schedule = get_json(format!("{api}/schedules")).await[0].clone();
        if job["status"] == "Done" && schedule["last_job"]["status"] == "Done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(job["status"], "Done", "{job}");
    assert_eq!(job["payload"], json!({"n": 1}));
    assert_eq!(schedule["last_job"]["status"], "Done", "{schedule}");
    assert!(schedule["next_run"].is_string(), "{schedule}");
    let overview = get_json(format!("{api}/overview")).await;
    assert_eq!(of_queue(&overview)["workers"], 1, "{overview}");
    let workers = get_json(format!("{api}/workers")).await;
    assert!(workers
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["queue"] == queue && w["alive"] == true));

    worker.stop().await;
    board.stop().await;
}

#[tokio::test]
async fn board_api_pages_filters_and_shows_pauses() {
    let pool = connect_and_setup().await;
    let queue = format!("q_board_{}", Uuid::now_v7().simple());
    let mut config = noop_config(&queue);
    config.worker.role = Role::Board;
    let board = RunningWorker::start(&pool, config);
    wait_until_ready(&board).await;
    let api = format!("{}/api/v1/graphpg", board.base_url);

    let mut ids = Vec::new();
    for n in 0..5 {
        let key = format!("{queue}-{n}");
        let id = enqueue_job_with_flags(
            &pool,
            "graphpg_worker",
            &queue,
            "noop",
            &json!({"n": n}),
            Utc::now(),
            Some(&key),
            0,
            3,
            JobKeyMode::Dedupe,
            &["tenant:a"],
        )
        .await
        .expect("enqueue");
        ids.push(id);
    }
    // Another application's job, which is not JSON, must not break the page
    sqlx::query("UPDATE apalis.jobs SET job = '\\xff00'::bytea WHERE id = $1")
        .bind(&ids[0])
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        cancel_job(&pool, "graphpg_worker", &queue, &format!("{queue}-1"))
            .await
            .unwrap()
    );

    let mut seen = Vec::new();
    let mut before = String::new();
    loop {
        let page = get_json(format!("{api}/jobs?queue={queue}&limit=2&before={before}")).await;
        for job in page["jobs"].as_array().unwrap() {
            assert!(job.get("payload").is_none(), "{job}");
            seen.push(job.clone());
        }
        match page["next"].as_str() {
            Some(next) => before = next.to_string(),
            None => break,
        }
    }
    let mut listed: Vec<&str> = seen.iter().map(|j| j["id"].as_str().unwrap()).collect();
    assert!(listed.windows(2).all(|w| w[0] > w[1]), "{listed:?}");
    listed.sort_unstable();
    let mut expected: Vec<&str> = ids.iter().map(String::as_str).collect();
    expected.sort_unstable();
    assert_eq!(listed, expected, "every job once");
    let find = |id: &str| seen.iter().find(|j| j["id"] == id).unwrap();
    assert!(find(&ids[0])["target"].is_null());
    assert_eq!(find(&ids[1])["cancelled"], true);
    assert_eq!(find(&ids[2])["flags"], json!(["tenant:a"]));

    let killed = get_json(format!("{api}/jobs?queue={queue}&status=Killed")).await;
    assert_eq!(killed["jobs"].as_array().unwrap().len(), 1, "{killed}");
    let missing = reqwest::get(format!("{api}/jobs/nothing")).await.unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    reqwest::Client::new()
        .post(format!("{api}/queues/{queue}/pause"))
        .json(&json!({"reason": "maintenance"}))
        .send()
        .await
        .unwrap();
    let overview = get_json(format!("{api}/overview")).await;
    let paused = overview["queues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["name"] == queue)
        .unwrap();
    assert_eq!(paused["paused"]["reason"], "maintenance", "{paused}");
    assert_eq!(paused["jobs"]["Pending"], 4, "{paused}");
    reqwest::Client::new()
        .post(format!("{api}/queues/{queue}/resume"))
        .send()
        .await
        .unwrap();

    board.stop().await;
}

#[tokio::test]
async fn production_board_without_auth_does_not_start() {
    let pool = connect_and_setup().await;
    let mut config = noop_config("default");
    config.board.enabled = Some(true);
    let err = run_with_shutdown(pool, config, Mode::Prod, None, async {})
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("board.auth"), "{err}");
}

fn board_app(pool: PgPool, board: BoardConfig) -> Router {
    let config = WorkerConfig {
        board,
        ..Default::default()
    };
    let storage = make_storage(&pool, "default", &QueueConfig::default(), &config);
    build_router(
        pool,
        &config,
        Arc::new(WorkerMetrics::new()),
        vec![("default".to_string(), storage)],
        None,
        true,
        None,
        Arc::new(WorkerHealth::default()),
    )
}

/// `name=value` of each cookie an answer sets.
fn cookies(response: &axum::response::Response) -> Vec<String> {
    let set = response.headers().get_all("set-cookie").iter();
    set.map(|c| c.to_str().unwrap().split(';').next().unwrap().to_string())
        .collect()
}

async fn json_body(response: axum::response::Response) -> serde_json::Value {
    let body = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn board_password_login() {
    let pool = connect_and_setup().await;
    let auth = json!({ "password": { "username": "ops", "password": "s3cret: yes" } });
    let app = board_app(
        pool,
        serde_json::from_value(json!({ "auth": auth })).unwrap(),
    );
    let send = |request: Request<Body>| app.clone().oneshot(request);
    let get = |path: &str, headers: &[(&str, &str)]| {
        let mut request = Request::get(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        send(request.body(Body::empty()).unwrap())
    };
    let login = |password: &str| {
        let body = json!({ "username": "ops", "password": password }).to_string();
        let request = Request::post("/auth/login").header("content-type", "application/json");
        send(request.body(Body::from(body)).unwrap())
    };
    const API: &str = "/api/v1/graphpg/overview";

    // The page and what it needs to sign in are open, everything else is not
    assert_eq!(get("/", &[]).await.unwrap().status(), StatusCode::OK);
    let session = json_body(get("/auth/session", &[]).await.unwrap()).await;
    assert_eq!(session["signed_in"], false);
    assert_eq!(
        (&session["password"], &session["oauth"]),
        (&json!(true), &json!(false))
    );
    for path in [API, "/api/v1/queues", "/api/v1/events"] {
        let status = get(path, &[]).await.unwrap().status();
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }

    let wrong = login("wrong").await.unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    assert!(cookies(&wrong).is_empty());

    let right = login("s3cret: yes").await.unwrap();
    assert_eq!(right.status(), StatusCode::OK);
    let cookie = cookies(&right).remove(0);
    let signed_in = [("cookie", cookie.as_str())];
    assert_eq!(get(API, &signed_in).await.unwrap().status(), StatusCode::OK);
    let session = json_body(get("/auth/session", &signed_in).await.unwrap()).await;
    assert_eq!(
        (&session["signed_in"], &session["user"]),
        (&json!(true), &json!("ops"))
    );

    // Another site can make the browser send the cookie, but not the header of the page
    let pause = |header: Option<&str>| {
        let target = format!("t_{}", Uuid::now_v7().simple());
        let uri = format!("/api/v1/graphpg/targets/{target}/pause");
        let mut request = Request::post(uri).header("cookie", &cookie);
        if let Some(name) = header {
            request = request.header(name, "1");
        }
        send(request.body(Body::empty()).unwrap())
    };
    assert_eq!(pause(None).await.unwrap().status(), StatusCode::FORBIDDEN);
    let paused = pause(Some("x-graphpg-board")).await.unwrap();
    assert_eq!(paused.status(), StatusCode::OK);

    // Nor can it use the password that the browser sends by itself, or a board without a sign-in
    let open = board_app(connect_and_setup().await, BoardConfig::default());
    for app in [&app, &open] {
        for (headers, status) in [
            (
                vec![("sec-fetch-site", "cross-site")],
                StatusCode::FORBIDDEN,
            ),
            (vec![("sec-fetch-site", "same-site")], StatusCode::FORBIDDEN),
            (
                vec![("origin", "https://evil.example")],
                StatusCode::FORBIDDEN,
            ),
            (vec![("origin", "null")], StatusCode::FORBIDDEN),
            (vec![("sec-fetch-site", "same-origin")], StatusCode::OK),
            (
                vec![("origin", "http://board.example:3003")],
                StatusCode::OK,
            ),
            (vec![], StatusCode::OK),
        ] {
            let target = format!("t_{}", Uuid::now_v7().simple());
            let mut request = Request::post(format!("/api/v1/graphpg/targets/{target}/pause"))
                .header("host", "board.example:3003")
                .header("authorization", "Basic b3BzOnMzY3JldDogeWVz");
            for (name, value) in &headers {
                request = request.header(*name, *value);
            }
            let request = request.body(Body::empty()).unwrap();
            let answer = app.clone().oneshot(request).await.unwrap();
            assert_eq!(answer.status(), status, "{headers:?}");
        }
    }

    // Scripts can use HTTP Basic authentication ("ops:s3cret: yes", "ops:wrong")
    for (value, status) in [
        ("Basic b3BzOnMzY3JldDogeWVz", StatusCode::OK),
        ("Basic b3BzOndyb25n", StatusCode::UNAUTHORIZED),
    ] {
        let answer = get(API, &[("authorization", value)]).await.unwrap();
        assert_eq!(answer.status(), status, "{value}");
    }

    let logout = send(Request::post("/auth/logout").body(Body::empty()).unwrap());
    let logout = logout.await.unwrap();
    assert_eq!(cookies(&logout), ["graphpg_worker_session="]);
}

#[tokio::test]
async fn board_oauth_login() {
    #[derive(Clone)]
    struct Provider {
        issuer: String,
        key: EncodingKey,
        jwks: serde_json::Value,
        /// The query of the authorization request the "person" approved.
        request: Arc<std::sync::Mutex<HashMap<String, String>>>,
    }
    async fn metadata(State(p): State<Provider>) -> Json<serde_json::Value> {
        Json(json!({
            "issuer": p.issuer,
            "authorization_endpoint": format!("{}/authorize", p.issuer),
            "token_endpoint": format!("{}/token", p.issuer),
            "jwks_uri": format!("{}/keys", p.issuer),
        }))
    }
    async fn token(
        State(p): State<Provider>,
        headers: axum::http::HeaderMap,
        axum::Form(form): axum::Form<HashMap<String, String>>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        use base64::prelude::{Engine as _, BASE64_URL_SAFE_NO_PAD};
        use sha2::Digest;
        let request = p.request.lock().unwrap().clone();
        let digest = sha2::Sha256::digest(form["code_verifier"].as_bytes());
        let ok = form["code"] == "good"
            && form["redirect_uri"] == request["redirect_uri"]
            && BASE64_URL_SAFE_NO_PAD.encode(digest) == request["code_challenge"]
            // "board:p%3Aw": the secret is form-encoded first
            && headers["authorization"] == "Basic Ym9hcmQ6cCUzQXc=";
        if !ok {
            let error = json!({ "error": "invalid_grant" });
            return (StatusCode::BAD_REQUEST, Json(error)).into_response();
        }
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some("k1".into());
        let claims = json!({
            "iss": p.issuer, "aud": ["board", "project"], "sub": "42", "email": "ana@example.com",
            "nonce": request["nonce"], "exp": Utc::now().timestamp() + 60,
        });
        let id_token = jsonwebtoken::encode(&header, &claims, &p.key).unwrap();
        Json(json!({ "id_token": id_token, "token_type": "Bearer" })).into_response()
    }

    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(&[9u8; 32]);
    let key = EncodingKey::from_ed_der(&der);
    let mut jwk = jsonwebtoken::jwk::Jwk::from_encoding_key(&key, Algorithm::EdDSA).unwrap();
    jwk.common.key_id = Some("k1".into());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let provider = Provider {
        issuer: issuer.clone(),
        key,
        jwks: json!({ "keys": [jwk] }),
        request: Arc::default(),
    };
    let routes = Router::new()
        .route("/.well-known/openid-configuration", get(metadata))
        .route("/token", post(token))
        .route(
            "/keys",
            get(|State(p): State<Provider>| async move { Json(p.jwks) }),
        )
        .with_state(provider.clone());
    tokio::spawn(async move { axum::serve(listener, routes).await });

    let pool = connect_and_setup().await;
    let board = json!({
        "public_url": "https://apps.example.com/jobs/",
        "auth": { "oauth": { "issuer": issuer, "client_id": "board", "client_secret": "p:w" } },
    });
    let app = board_app(pool, serde_json::from_value(board).unwrap());
    let get = |uri: String, cookie: String| {
        let request = Request::get(uri).header("cookie", cookie);
        app.clone().oneshot(request.body(Body::empty()).unwrap())
    };
    let location =
        |r: &axum::response::Response| r.headers()["location"].to_str().unwrap().to_string();

    let start = get("/auth/oauth".into(), String::new()).await.unwrap();
    assert_eq!(start.status(), StatusCode::SEE_OTHER);
    let url = reqwest::Url::parse(&location(&start)).unwrap();
    assert!(url.as_str().starts_with(&format!("{issuer}/authorize?")));
    let sent: HashMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(
        sent["redirect_uri"],
        "https://apps.example.com/jobs/auth/callback"
    );
    assert_eq!(
        (&*sent["scope"], &*sent["code_challenge_method"]),
        ("openid profile email", "S256")
    );
    *provider.request.lock().unwrap() = sent.clone();
    let flow = cookies(&start).remove(0);

    let page = "https://apps.example.com/jobs/";
    let state = &sent["state"];
    for (query, cookie, code) in [
        (format!("code=good&state={state}"), "", "expired"),
        ("code=good&state=other".into(), &*flow, "expired"),
        ("code=good".into(), &*flow, "expired"),
        (
            format!("error=access_denied&state={state}"),
            &*flow,
            "denied",
        ),
        (format!("code=bad&state={state}"), &*flow, "failed"),
    ] {
        let answer = get(format!("/auth/callback?{query}"), cookie.into())
            .await
            .unwrap();
        assert_eq!(
            location(&answer),
            format!("{page}?signin={code}"),
            "{query}"
        );
        assert_eq!(cookies(&answer), ["graphpg_worker_oauth="], "{query}");
    }

    let done = get(
        format!("/auth/callback?code=good&state={state}"),
        flow.clone(),
    )
    .await
    .unwrap();
    assert_eq!(location(&done), page);
    let session = cookies(&done).pop().unwrap();
    assert!(session.starts_with("graphpg_worker_session="));
    let who = json_body(get("/auth/session".into(), session.clone()).await.unwrap()).await;
    assert_eq!(
        (&who["signed_in"], &who["user"]),
        (&json!(true), &json!("ana@example.com"))
    );
    let api = "/api/v1/graphpg/overview".to_string();
    assert_eq!(
        get(api.clone(), session).await.unwrap().status(),
        StatusCode::OK
    );
    // The cookie of a sign-in under way is not a session
    let flow_as_session = flow.replace("_oauth=", "_session=");
    let status = get(api, flow_as_session).await.unwrap().status();
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// Tests that change all partitions of the logs cannot run at the same time.
static LOGS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn log_partitions(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid
         WHERE i.inhparent = 'graphpg_worker.logs'::regclass ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .expect("partitions")
}

/// A process stores its logs, the board of another one shows them, and they do not leak payloads.
#[tokio::test]
async fn logs_of_a_worker_are_shared() {
    let _guard = LOGS.lock().await;
    let pool = connect_and_setup().await;
    let (layer, receiver) = logs::channel();
    let _subscriber = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
    // While there is only one subscriber, `tracing` asks that of the thread that first reaches a
    // log line. Tests on other threads have none, which would turn the line off here as well
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    let queue = format!("q_logs_{}", Uuid::now_v7().simple());
    let mut config = noop_config(&queue);
    config.worker.targets.insert(
        "broken".into(),
        TargetConfig::Sql {
            queue: queue.clone(),
            role: None,
            statement: "SELECT 1/0".into(),
            statement_timeout: None,
            pass_payload: false,
        },
    );
    let id = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "broken",
        &json!({"secret": "do-not-log"}),
        Utc::now(),
        None,
        0,
        1,
    )
    .await
    .expect("enqueue");
    let (stop, stopped) = oneshot::channel::<()>();
    let worker = run_with_logs(
        pool.clone(),
        config,
        Mode::Dev,
        None,
        Some(receiver),
        async move {
            let _ = stopped.await;
        },
    );
    let check = async {
        let query = logs::LogsQuery {
            job: Some(id.clone()),
            level: Some("warn".into()),
            ..Default::default()
        };
        let mut found = Vec::new();
        for _ in 0..100 {
            found = logs::list(&pool, "graphpg_worker", &query)
                .await
                .expect("logs")
                .logs;
            if !found.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let _ = stop.send(());
        found
    };
    let (outcome, found) = tokio::join!(worker, check);
    outcome.expect("worker stops cleanly");
    // apalis logs the failure as well
    assert!(
        found
            .iter()
            .any(|log| log.level == "ERROR" && log.message == "job aborted"),
        "{found:?}"
    );
    assert!(!found[0].instance.is_empty());
    assert!(!format!("{found:?}").contains("do-not-log"));

    // Pages and searches, over HTTP
    let marker = format!("marker-{}", Uuid::now_v7().simple());
    for n in 0..5 {
        sqlx::query(
            "INSERT INTO graphpg_worker.logs (at, level, target, message, instance)
             VALUES (now(), 'INFO', 'test', $1, 'other')",
        )
        .bind(format!("{marker} {n}"))
        .execute(&pool)
        .await
        .expect("insert");
    }
    let app = board_app(pool.clone(), BoardConfig::default());
    let mut messages = Vec::new();
    let mut before = String::new();
    loop {
        let uri = format!("/api/v1/graphpg/logs?search={marker}&limit=2&before={before}");
        let request = Request::get(uri).body(Body::empty()).unwrap();
        let page = json_body(app.clone().oneshot(request).await.unwrap()).await;
        for log in page["logs"].as_array().unwrap() {
            messages.push(log["message"].as_str().unwrap().to_string());
        }
        match page["next"].as_str() {
            Some(next) => before = next.to_string(),
            None => break,
        }
    }
    let expected: Vec<String> = (0..5).rev().map(|n| format!("{marker} {n}")).collect();
    assert_eq!(messages, expected);
}

/// A run that waits is no error: only `INFO` tells about it.
#[tokio::test]
async fn waiting_is_not_logged_as_a_failure() {
    let _guard = LOGS.lock().await;
    let pool = connect_and_setup().await;
    let (layer, receiver) = logs::channel();
    let _subscriber = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
    // As in `logs_of_a_worker_are_shared`
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

    let queue = unique("q_wait_logs");
    let yaml = format!(
        r#"
worker:
  poll_interval: 100ms
  queues: {{ {queue}: {{}} }}
  targets:
    sleeper: {{ kind: workflow, queue: {queue}, steps: [ {{ name: nap, kind: wait, signal: '"{queue}"', timeout: 1h }} ] }}
"#
    );
    let config = graphpg_worker::config::load_from_str(&yaml).expect("config");
    let id = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "sleeper",
        &json!({}),
        Utc::now(),
        None,
        0,
        1,
    )
    .await
    .expect("enqueue");
    let (stop, stopped) = oneshot::channel::<()>();
    let worker = run_with_logs(
        pool.clone(),
        config,
        Mode::Dev,
        None,
        Some(receiver),
        async move {
            let _ = stopped.await;
        },
    );
    let check = async {
        let query = logs::LogsQuery {
            job: Some(id.clone()),
            ..Default::default()
        };
        let mut found = Vec::new();
        for _ in 0..100 {
            found = logs::list(&pool, "graphpg_worker", &query)
                .await
                .expect("logs")
                .logs;
            if found.iter().any(|log| log.message == "job put off") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let _ = stop.send(());
        found
    };
    let (outcome, found) = tokio::join!(worker, check);
    outcome.expect("worker stops cleanly");
    assert!(
        found.iter().any(|log| log.message == "job put off"),
        "{found:?}"
    );
    assert!(
        !found
            .iter()
            .any(|log| ["WARN", "ERROR"].contains(&log.level.as_str())),
        "{found:?}"
    );
}

#[tokio::test]
async fn expired_and_too_many_logs_are_dropped() {
    let _guard = LOGS.lock().await;
    let pool = connect_and_setup().await;
    let config = LogStoreConfig::default();
    let maintain = |config: LogStoreConfig| {
        let pool = pool.clone();
        async move { logs::maintain_logs(&pool, "graphpg_worker", &config).await }
    };
    maintain(config.clone()).await.expect("maintain");
    assert!(log_partitions(&pool).await.len() >= 3);

    let name = |hours: i64| {
        let at = Utc::now() - ChronoDuration::hours(hours);
        (at, format!("logs_{}", at.format("%Y%m%d%H")))
    };
    let add = |hours: i64| {
        let pool = pool.clone();
        let (at, name) = name(hours);
        async move {
            let from = at.format("%Y-%m-%d %H:00:00+00");
            let sql = format!(
                "DROP TABLE IF EXISTS graphpg_worker.{name};
                 CREATE TABLE graphpg_worker.{name} PARTITION OF graphpg_worker.logs
                 FOR VALUES FROM ('{from}') TO ('{from}'::timestamptz + interval '1 hour');
                 INSERT INTO graphpg_worker.logs (at, level, target, message, instance)
                 SELECT '{from}'::timestamptz, 'INFO', 't', repeat(md5(n::text), 30), 'i'
                 FROM generate_series(1, 5000) n"
            );
            sqlx::raw_sql(AssertSqlSafe(sql))
                .execute(&pool)
                .await
                .expect("old partition");
        }
    };
    for hours in [200, 100, 50] {
        add(hours).await;
    }
    // Several processes at once: nothing fails
    for result in futures::future::join_all((0..4).map(|_| maintain(config.clone()))).await {
        result.expect("maintain");
    }
    let left = log_partitions(&pool).await;
    assert!(!left.contains(&name(200).1), "older than 7 days");
    assert!(left.contains(&name(100).1) && left.contains(&name(50).1));

    // Each has about 6 MB: only the newer one fits, besides what other tests logged by now
    let logged: i64 = sqlx::query_scalar(
        "SELECT sum(pg_total_relation_size(inhrelid))::bigint / 1024 / 1024 FROM pg_inherits
         WHERE inhparent = 'graphpg_worker.logs'::regclass
           AND inhrelid::regclass::text > 'graphpg_worker.' || $1",
    )
    .bind(name(50).1)
    .fetch_one(&pool)
    .await
    .expect("size of newer logs");
    let small = LogStoreConfig {
        max_size_mb: u32::try_from(logged).unwrap() + 10,
        ..config
    };
    maintain(small).await.expect("maintain");
    let left = log_partitions(&pool).await;
    assert!(left.contains(&name(50).1));
    assert!(!left.contains(&name(100).1), "over the size limit");
}

#[derive(Clone, Default)]
struct Graphql {
    calls: Arc<Mutex<Vec<Value>>>,
}

/// Is unavailable for the first mutation, then answers.
async fn graphql_handler(
    State(state): State<Graphql>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    assert_eq!(headers["x-role"], "importer");
    let mut calls = state.calls.lock().unwrap();
    calls.push(body.clone());
    if body["query"].as_str().unwrap().starts_with("query") {
        return (
            StatusCode::OK,
            Json(json!({"data": {"customer": {"id": 42}}})),
        );
    }
    if calls.len() == 2 {
        let error = json!({"errors": [{"message": "Ann is unavailable", "extensions": {"code": "DATABASE_UNAVAILABLE"}}]});
        return (StatusCode::SERVICE_UNAVAILABLE, Json(error));
    }
    (
        StatusCode::OK,
        Json(json!({"data": {"upsertOrder": {"id": 7}}})),
    )
}

#[tokio::test]
async fn workflow_continues_where_it_failed() {
    let pool = connect_and_setup().await;
    sqlx::raw_sql(AssertSqlSafe(
        "CREATE SCHEMA IF NOT EXISTS worker_test_sink;
         CREATE TABLE IF NOT EXISTS worker_test_sink.lines (run text NOT NULL, line jsonb NOT NULL);
         DELETE FROM graphpg_worker.workflow_runs WHERE workflow IN ('import', 'broken');",
    ))
    .execute(&pool)
    .await
    .expect("sink");
    let state = Graphql::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/graphql", post(graphql_handler))
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });

    let queue = format!("q_flow_{}", Uuid::now_v7().simple());
    let yaml = format!(
        r#"
worker:
  poll_interval: 100ms
  shutdown_grace: 5s
  queues:
    {queue}: {{ retry: {{ max_attempts: 3, backoff: 100ms, max_backoff: 200ms }} }}
  graphql:
    api: {{ url: 'http://{api}/graphql', headers: {{ x-role: importer }} }}
  targets:
    line:
      kind: sql
      queue: {queue}
      statement: INSERT INTO worker_test_sink.lines SELECT $1->>'run', $1->'line'
      pass_payload: true
    import:
      kind: workflow
      queue: {queue}
      description: Imports orders
      steps:
        - name: message
          kind: parse
          from: .payload.text
          format: {{ type: delimited, separators: ['|'], key_by_first: true }}
        - name: customer
          kind: graphql
          query: 'query ($name: String!) {{ customer(name: $name) {{ id }} }}'
          variables: '{{name: .steps.message.CUS[0][1]}}'
        - name: order
          kind: map
          expression: |
            .steps as $s | {{
              customerId: $s.customer.customer.id,
              lines: [$s.message.LIN[] | {{sku: .[1], quantity: (.[2] | tonumber)}}]
            }}
        - name: save
          kind: graphql
          query: 'mutation ($order: OrderInput!) {{ upsertOrder(input: $order) {{ id }} }}'
          variables: '{{order: .steps.order}}'
        - name: never
          kind: sql
          when: .steps.order.lines | length > 100
          statement: SELECT 1/0
        - name: count
          kind: sql
          statement: SELECT ($1->>'n')::int * 2 AS double
          params: '{{n: (.steps.order.lines | length)}}'
          rows: true
        - name: lines
          kind: enqueue
          target: line
          payloads: '.job.id as $run | [.steps.order.lines[] | {{run: $run, line: .}}]'
    broken:
      kind: workflow
      queue: {queue}
      keep_outputs: false
      steps:
        - {{ name: ok, kind: map, expression: .payload }}
        - {{ name: bad, kind: map, expression: '.payload.name.first', when: .payload.fail }}
telemetry: {{ logs: {{ store: {{ enabled: false }} }} }}
"#
    );
    let mut config = graphpg_worker::config::load_from_str(&yaml).expect("config");
    config.board = BoardConfig {
        enabled: Some(true),
        listen: free_addr(),
        ..Default::default()
    };
    let base = format!("http://{}/api/v1/graphpg", config.board.listen);
    let (stop, stopped) = oneshot::channel::<()>();
    let worker = tokio::spawn(run_with_shutdown(
        pool.clone(),
        config,
        Mode::Dev,
        None,
        async move {
            let _ = stopped.await;
        },
    ));
    let http = reqwest::Client::new();
    let run = |workflow: &'static str, body: Value| {
        let request = http
            .post(format!("{base}/workflows/{workflow}/run"))
            .json(&body);
        async move {
            for _ in 0..50 {
                if let Ok(response) = request.try_clone().unwrap().send().await {
                    return response.json::<Value>().await.expect("json");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("the worker did not start");
        }
    };
    let finished = |id: String| {
        let url = format!("{base}/jobs/{id}");
        async move {
            let mut job = Value::Null;
            for _ in 0..150 {
                job = get_json(url.clone()).await;
                if ["Done", "Killed"].contains(&job["status"].as_str().unwrap()) {
                    return job;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("not finished: {job}");
        }
    };

    let text = "CUS|Ann\rLIN|a-1|2\rLIN|b-2|5\r";
    let body = json!({"payload": {"text": text}, "key": "order-1"});
    let id = run("import", body.clone()).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(run("import", body).await["id"], json!(id), "same key");
    let job = finished(id.clone()).await;
    assert_eq!(job["status"], "Done", "{job}");
    let steps: Vec<(&str, &str, i64)> = job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap(),
                s["status"].as_str().unwrap(),
                s["attempts"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        steps,
        [
            ("message", "done", 1),
            ("customer", "done", 1),
            ("order", "done", 1),
            ("save", "done", 2),
            ("never", "skipped", 1),
            ("count", "done", 1),
            ("lines", "done", 1),
        ]
    );
    assert_eq!(job["steps"][5]["output"], json!([{"double": 4}]));
    assert_eq!(job["steps"][6]["output"], json!({"jobs": 2}));
    // The query ran once, though the run was tried twice
    let calls = state.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["variables"], json!({"name": "Ann"}));
    assert_eq!(
        calls[2]["variables"]["order"],
        json!({"customerId": 42, "lines": [{"sku": "a-1", "quantity": 2}, {"sku": "b-2", "quantity": 5}]})
    );
    let mut lines = 0i64;
    for _ in 0..100 {
        lines = sqlx::query_scalar("SELECT count(*) FROM worker_test_sink.lines WHERE run = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        if lines == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(lines, 2);

    // The details of an error can hold data: they are with the step, not in the job or the logs
    let failed = run("broken", json!({"payload": {"name": "Zoe", "fail": true}})).await;
    let failed = finished(failed["id"].as_str().unwrap().to_string()).await;
    assert_eq!(failed["status"], "Killed");
    assert!(failed["steps"][1]["error"]
        .as_str()
        .unwrap()
        .contains("Zoe"));
    let result = failed["result"].to_string();
    assert!(
        result.contains("step `bad`") && !result.contains("Zoe"),
        "{result}"
    );
    // Without `keep_outputs`, a run that succeeds leaves no results
    let ok = run("broken", json!({"payload": {"name": "Zoe"}})).await;
    let ok = finished(ok["id"].as_str().unwrap().to_string()).await;
    assert_eq!(ok["steps"][0]["output"], Value::Null);

    // The database has some of other tests
    let mut workflows = get_json(format!("{base}/workflows")).await;
    let all = workflows.as_array_mut().unwrap();
    all.retain(|workflow| workflow["source"] == "config");
    assert_eq!(workflows[0]["name"], "broken");
    assert_eq!(
        (&workflows[0]["runs"], &workflows[0]["failed"]),
        (&json!(2), &json!(1))
    );
    assert_eq!(workflows[1]["steps"][1]["detail"], "api");
    assert!(!workflows.to_string().contains("importer"), "no headers");
    let runs = get_json(format!("{base}/workflows/broken/runs")).await;
    assert_eq!(runs["runs"][1]["step"], "bad");
    let unknown = http
        .post(format!("{base}/workflows/line/run"))
        .json(&json!({}));
    assert_eq!(unknown.send().await.unwrap().status(), 404);

    let _ = stop.send(());
    worker.await.expect("join").expect("worker stops cleanly");
}

/// A worker with a board, for workflows that are made while it runs.
struct EditableWorker {
    pool: PgPool,
    base: String,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl EditableWorker {
    async fn start(worker: &str) -> Self {
        let pool = connect_and_setup().await;
        let yaml = format!(
            "worker:\n  poll_interval: 100ms\n  shutdown_grace: 5s\n{worker}\ntelemetry: {{ logs: {{ store: {{ enabled: false }} }} }}"
        );
        let mut config = graphpg_worker::config::load_from_str(&yaml).expect("config");
        config.board = BoardConfig {
            enabled: Some(true),
            listen: free_addr(),
            ..Default::default()
        };
        let base = format!("http://{}/api/v1/graphpg", config.board.listen);
        let (stop, stopped) = oneshot::channel::<()>();
        let worker = run_with_shutdown(pool.clone(), config, Mode::Dev, None, async move {
            let _ = stopped.await;
        });
        let task = tokio::spawn(async move { worker.await.expect("worker stops cleanly") });
        for _ in 0..100 {
            if reqwest::get(format!("{base}/editor")).await.is_ok() {
                return Self {
                    pool,
                    base,
                    stop,
                    task,
                };
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the worker did not start");
    }

    async fn send(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let response = reqwest::Client::new()
            .request(method, format!("{}/{path}", self.base))
            .json(&body)
            .send()
            .await
            .expect("an answer");
        let status = response.status().as_u16();
        (status, response.json().await.expect("json"))
    }

    async fn save(&self, name: &str, yaml: &str) -> i64 {
        let response = reqwest::Client::new()
            .put(format!("{}/workflows/{name}", self.base))
            .header("content-type", "application/yaml")
            .body(yaml.to_string())
            .send()
            .await
            .expect("an answer");
        let body: Value = response.json().await.expect("json");
        body["version"].as_i64().unwrap_or_else(|| panic!("{body}"))
    }

    async fn run(&self, name: &str, payload: Value) -> String {
        let body = json!({ "payload": payload });
        let (_, answer) = self
            .send("POST", &format!("workflows/{name}/run"), body)
            .await;
        answer["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"))
            .to_string()
    }

    /// The job once `ready`, which gets it as the API answers.
    async fn job(&self, id: &str, ready: impl Fn(&Value) -> bool) -> Value {
        let mut job = Value::Null;
        for _ in 0..200 {
            job = get_json(format!("{}/jobs/{id}", self.base)).await;
            if ready(&job) {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("it did not get there: {job}");
    }

    async fn finished(&self, id: &str) -> Value {
        self.job(id, |job| {
            job["status"] == "Done" || job["status"] == "Killed"
        })
        .await
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        self.task.await.expect("join");
    }
}

fn statuses(job: &Value) -> Vec<(String, String)> {
    let steps = job["steps"].as_array().unwrap_or_else(|| panic!("{job}"));
    let text = |value: &Value| value.as_str().unwrap().to_string();
    steps
        .iter()
        .map(|step| (text(&step["name"]), text(&step["status"])))
        .collect()
}

fn step<'a>(job: &'a Value, name: &str) -> &'a Value {
    let steps = job["steps"].as_array().unwrap();
    steps.iter().find(|step| step["name"] == name).unwrap()
}

fn unique(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::now_v7().simple())
}

#[tokio::test]
async fn workflows_branch_and_run_side_by_side() {
    let queue = unique("q_graph");
    let worker = EditableWorker::start(&format!("  queues: {{ {queue}: {{}} }}")).await;
    let name = unique("graph");
    worker
        .save(
            &name,
            &format!(
                r#"
queue: {queue}
inputs: [{{ name: total, type: number, required: true }}, {{ name: limit, type: number, default: 100 }}]
steps:
  - {{ name: check, kind: if, condition: .payload.total > .payload.limit }}
  - {{ name: large, kind: sql, needs: [check.yes], statement: SELECT 'large' AS size, rows: true }}
  - {{ name: after_large, kind: map, expression: '1' }}
  - {{ name: small, kind: sql, needs: [check.no], statement: SELECT 'small' AS size, rows: true }}
  - {{ name: skipped, kind: map, when: 'false', expression: '1' }}
  - {{ name: join, kind: map, needs: [after_large, skipped], expression: '[.steps.large, .steps.small, .steps.slow_a]' }}
  - {{ name: slow_a, kind: sql, needs: [], statement: SELECT pg_sleep(0.6) }}
  - {{ name: slow_b, kind: sql, needs: [], statement: SELECT pg_sleep(0.6) }}
"#
            ),
        )
        .await;

    // The payload is checked before there is a run
    let run = format!("workflows/{name}/run");
    for payload in [json!({}), json!({"total": "x"}), json!([1])] {
        let (status, answer) = worker
            .send("POST", &run, json!({ "payload": payload }))
            .await;
        assert_eq!(status, 422, "{answer}");
    }

    let id = worker.run(&name, json!({"total": 5})).await;
    let job = worker.finished(&id).await;
    assert_eq!(job["status"], "Done", "{job}");
    let time = |name: &str, field: &str| {
        let at = step(&job, name)[field].as_str().unwrap();
        chrono::DateTime::parse_from_rfc3339(at).unwrap()
    };
    assert!(
        time("slow_a", "started_at") < time("slow_b", "finished_at")
            && time("slow_b", "started_at") < time("slow_a", "finished_at"),
        "side by side: {job}"
    );
    let expected = |large: &str, small: &str, skipped: &str| {
        [
            ("check", "done"),
            ("large", large),
            ("after_large", large),
            ("small", small),
            ("skipped", skipped),
            ("join", "done"),
            ("slow_a", "done"),
            ("slow_b", "done"),
        ]
        .map(|(name, status)| (name.to_string(), status.to_string()))
    };
    assert_eq!(statuses(&job), expected("not_reached", "done", "skipped"));
    // Results of steps that do not come before it are not there, whatever was faster
    assert_eq!(
        step(&job, "join")["output"],
        json!([null, [{"size": "small"}], null])
    );

    let id = worker.run(&name, json!({"total": 500})).await;
    let job = worker.finished(&id).await;
    assert_eq!(
        statuses(&job),
        expected("done", "not_reached", "not_reached")
    );
    worker.stop().await;
}

/// A branch that is not reached, or a step that fails, while others are being stored.
#[tokio::test]
async fn branches_do_not_block_each_other() {
    let queue = unique("q_branches");
    let worker =
        EditableWorker::start(&format!("  queues: {{ {queue}: {{ concurrency: 8 }} }}")).await;
    let name = unique("branches");
    let mut steps = String::new();
    for n in 0..3 {
        steps += &format!(
            "  - {{ name: check{n}, kind: if, needs: [], condition: 'false' }}\n  \
             - {{ name: never{n}, kind: map, needs: [check{n}.yes], expression: '1' }}\n  \
             - {{ name: sql{n}, kind: sql, needs: [], statement: SELECT 1 }}\n"
        );
    }
    let fails =
        "  - { name: fails, kind: map, needs: [], when: .payload.fail, expression: error }\n";
    let definition = format!("queue: {queue}\nsteps:\n{steps}{fails}");
    worker.save(&name, &definition).await;
    let mut runs = Vec::new();
    for n in 0..150 {
        let fail = n % 3 == 0;
        runs.push((fail, worker.run(&name, json!({ "fail": fail })).await));
    }
    for (fail, id) in runs {
        let job = worker.finished(&id).await;
        assert_eq!(job["status"], if fail { "Killed" } else { "Done" }, "{job}");
    }
    worker.stop().await;
}

#[tokio::test]
async fn runs_wait_for_signals_and_times() {
    let queue = unique("q_wait");
    let worker = EditableWorker::start(&format!(
        "  queues: {{ {queue}: {{ retry: {{ max_attempts: 2, backoff: 50ms, max_backoff: 50ms }} }} }}"
    ))
    .await;
    let name = unique("wait");
    let definition = format!(
        r#"
queue: {queue}
steps:
  - {{ name: once, kind: sql, statement: SELECT 1 AS n, rows: true }}
  - {{ name: answer, kind: wait, signal: '"answer:" + .payload.order', timeout: 2s }}
  - {{ name: yes, kind: map, needs: [answer.received], expression: .steps.answer.payload }}
  - {{ name: late, kind: map, needs: [answer.timeout], expression: '"late"' }}
"#
    );
    worker.save(&name, &definition).await;
    let is_waiting = |job: &Value| job["waiting"] == true;
    let signal = |order: String, payload: Value| {
        let path = format!("signals/answer:{order}");
        let worker = &worker;
        async move {
            let body = json!({ "payload": payload });
            worker.send("POST", &path, body).await.1["runs"].clone()
        }
    };

    // Wakes the run, and only the one that waits for it
    let order = unique("order");
    let id = worker.run(&name, json!({ "order": order })).await;
    let other = worker.run(&name, json!({"order": unique("other")})).await;
    worker.job(&id, is_waiting).await;
    worker.job(&other, is_waiting).await;
    let overview = get_json(format!("{}/overview", worker.base)).await;
    let counts = overview["queues"].as_array().unwrap().iter();
    let counts = counts
        .into_iter()
        .find(|q| q["name"] == queue.as_str())
        .unwrap();
    assert_eq!(counts["jobs"], json!({ "Waiting": 2 }), "not retrying");
    for (status, count) in [("Waiting", 2), ("Failed", 0)] {
        let page = get_json(format!(
            "{}/jobs?queue={queue}&status={status}",
            worker.base
        ))
        .await;
        assert_eq!(page["jobs"].as_array().unwrap().len(), count, "{page}");
    }
    assert_eq!(signal(order.clone(), json!({"ok": true})).await, 1);
    let job = worker.finished(&id).await;
    assert_eq!(job["status"], "Done", "{job}");
    assert_eq!(step(&job, "yes")["output"], json!({"ok": true}));
    assert_eq!(step(&job, "late")["status"], "not_reached");
    assert_eq!(step(&job, "once")["attempts"], 1);
    assert_eq!(step(&job, "answer")["attempts"], 1, "{job}");
    assert_eq!(signal(order, json!({})).await, 0, "nobody waits any more");

    let job = worker.finished(&other).await;
    assert_eq!(step(&job, "late")["output"], "late");
    assert_eq!(step(&job, "yes")["status"], "not_reached");

    // Many at once, each signalled around the time it goes to sleep
    let mut runs = Vec::new();
    for n in 0..40u64 {
        let order = unique("race");
        let id = worker.run(&name, json!({ "order": order })).await;
        let pool = worker.pool.clone();
        let sent = tokio::spawn(async move {
            // The run must have started: earlier signals are not for it
            for _ in 0..500 {
                let started: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT FROM graphpg_worker.workflow_runs WHERE job_id = $1)",
                )
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
                if started {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            tokio::time::sleep(Duration::from_millis(n % 20)).await;
            sqlx::query("SELECT graphpg_worker.signal($1, '{\"n\": 1}')")
                .bind(format!("answer:{order}"))
                .execute(&pool)
                .await
                .unwrap();
            id
        });
        runs.push(sent);
    }
    for run in runs {
        let job = worker.finished(&run.await.unwrap()).await;
        assert_eq!(
            step(&job, "answer")["output"]["outcome"],
            "received",
            "{job}"
        );
    }

    // More waits than tries, and then a failure that is tried again
    let name = unique("delays");
    worker
        .save(
            &name,
            &format!(
                r#"
queue: {queue}
steps:
  - {{ name: a, kind: delay, for: 200ms }}
  - {{ name: b, kind: delay, for: 200ms }}
  - {{ name: c, kind: delay, for: 200ms }}
  - {{ name: past, kind: delay, until: '0' }}
  - {{ name: fails, kind: sql, statement: "DO $$ BEGIN RAISE EXCEPTION 'x' USING ERRCODE = '55000'; END $$" }}
"#
            ),
        )
        .await;
    let id = worker.run(&name, json!({})).await;
    let job = worker.finished(&id).await;
    assert_eq!(job["status"], "Killed");
    assert_eq!(step(&job, "fails")["attempts"], 2, "{job}");
    assert_eq!(step(&job, "c")["status"], "done");

    // Replayed, once corrected: only the last step is left
    let fixed = format!("queue: {queue}\nsteps: [{{ name: a, kind: delay, for: 200ms }}, {{ name: fails, kind: map, expression: '\"ok\"' }}]");
    worker.save(&name, &fixed).await;
    let replay = format!("jobs/{id}/replay");
    assert_eq!(worker.send("POST", &replay, json!({})).await.0, 200);
    let job = worker.finished(&id).await;
    assert_eq!(step(&job, "fails")["output"], "ok", "{job}");
    assert_eq!(step(&job, "a")["attempts"], 1);

    // One that waits can be cancelled
    let id = worker
        .run(
            &worker_long_wait(&worker, &queue).await,
            json!({"order": "never"}),
        )
        .await;
    worker.job(&id, is_waiting).await;
    let cancel = format!("jobs/{id}/cancel");
    assert_eq!(worker.send("POST", &cancel, json!({})).await.0, 200);
    let job = worker.finished(&id).await;
    assert_eq!(job["cancelled"], true);
    assert_eq!(worker.send("POST", &cancel, json!({})).await.0, 409);
    worker.stop().await;
}

async fn worker_long_wait(worker: &EditableWorker, queue: &str) -> String {
    let name = unique("long");
    let yaml = format!("queue: {queue}\nsteps: [{{ name: w, kind: delay, for: 30d }}]");
    worker.save(&name, &yaml).await;
    name
}

#[tokio::test]
async fn workflows_are_saved_as_versions() {
    let queue = unique("q_edit");
    let worker = EditableWorker::start(&format!(
        "  queues: {{ {queue}: {{}} }}\n  targets: {{ fixed: {{ kind: workflow, queue: {queue}, steps: [{{ name: a, kind: http, url: 'https://hooks.test/secret', headers: {{ x: secret }} }}] }} }}"
    ))
    .await;
    let name = unique("edited");
    let path = format!("workflows/{name}");
    let definition = |value: i32| {
        json!({ "queue": queue, "steps": [
            { "name": "wait", "kind": "delay", "for": "1s" },
            { "name": "a", "kind": "map", "expression": value.to_string() }
        ]})
    };
    let save = |value: i32, version: Value| {
        let body = json!({ "definition": definition(value), "version": version });
        worker.send("PUT", &path, body)
    };
    assert_eq!(save(1, json!(null)).await.1["version"], 1);
    assert_eq!(save(1, json!(null)).await.0, 422, "the name is taken");
    let old = worker.run(&name, json!({})).await;
    worker.job(&old, |job| job["waiting"] == true).await;

    assert_eq!(save(1, json!(1)).await.1["version"], 1, "nothing changed");
    assert_eq!(save(2, json!(1)).await.1["version"], 2);
    let (status, answer) = save(3, json!(1)).await;
    assert_eq!(
        (status, &answer["version"]),
        (409, &json!(2)),
        "someone else was faster"
    );

    // A run keeps the version it started with
    let new = worker.run(&name, json!({})).await;
    for (id, value) in [(&old, 1), (&new, 2)] {
        let job = worker.finished(id).await;
        assert_eq!(step(&job, "a")["output"], value, "{job}");
    }

    let detail = get_json(format!("{}/{path}?version=1", worker.base)).await;
    assert_eq!(detail["definition"]["steps"][1]["expression"], "1");
    assert_eq!(detail["versions"].as_array().unwrap().len(), 2);
    let yaml = reqwest::get(format!("{}/{path}/yaml", worker.base))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(yaml.starts_with("queue: "), "{yaml}");
    assert_eq!(
        worker.save(&name, &yaml).await,
        2,
        "the export is the same workflow"
    );

    // What is wrong is told by step and field, and not saved
    let wrong = json!({ "definition": { "queue": queue, "steps": [
        { "name": "a", "kind": "map", "expression": ".x |" }
    ]}, "version": 2 });
    let (status, answer) = worker.send("PUT", &path, wrong).await;
    assert_eq!(status, 422);
    assert_eq!(answer["problems"][0]["step"], "a");
    assert_eq!(answer["problems"][0]["field"], "expression");

    // Those of the configuration are shown without secrets, and stay as they are
    let fixed = get_json(format!("{}/workflows/fixed", worker.base)).await;
    assert_eq!(
        (&fixed["editable"], &fixed["source"]),
        (&json!(false), &json!("config"))
    );
    assert!(!fixed.to_string().contains("secret"), "{fixed}");
    let body = json!({ "definition": definition(1), "version": null });
    assert_eq!(worker.send("PUT", "workflows/fixed", body).await.0, 422);

    // Without a sign-in, a page that has its name point here changes nothing
    let rebound = reqwest::Client::new()
        .put(format!("{}/{path}", worker.base))
        .header("host", "evil.example")
        .json(&json!({ "definition": definition(9), "version": 2 }));
    assert_eq!(rebound.send().await.unwrap().status(), 403);

    let late = worker.run(&name, json!({})).await;
    worker.job(&late, |job| job["waiting"] == true).await;
    assert_eq!(worker.send("DELETE", &path, json!({})).await.0, 200);
    assert_eq!(worker.send("GET", &path, json!({})).await.0, 404);
    let job = worker.finished(&late).await;
    assert!(job["result"].to_string().contains("was deleted"), "{job}");
    assert_eq!(
        save(5, json!(null)).await.1["version"],
        3,
        "made again: versions go on"
    );
    worker.stop().await;
}

#[tokio::test]
async fn stored_workflows_run_on_schedules_once() {
    let queue = unique("q_plan");
    let queues = format!("  queues: {{ {queue}: {{}} }}");
    let (worker, second) = (
        EditableWorker::start(&queues).await,
        EditableWorker::start(&queues).await,
    );
    let name = unique("plan");
    let yaml = format!(
        "queue: {queue}\ninputs: [{{ name: day, required: true }}]\nschedule: {{ cron: '* * * * * *', payload: {{ day: today }} }}\nsteps: [{{ name: a, kind: map, expression: .payload.day }}]"
    );
    worker.save(&name, &yaml).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    worker
        .save(
            &name,
            &yaml.replace("schedule: { cron", "schedule: { catch_up: none, cron"),
        )
        .await;
    let runs = get_json(format!("{}/workflows/{name}/runs", worker.base)).await;
    let count = runs["runs"].as_array().unwrap().len();
    // Every look adds the latest one only
    assert!((1..=6).contains(&count), "{runs}");
    let keys: Vec<Option<String>> =
        sqlx::query_scalar("SELECT idempotency_key FROM apalis.jobs WHERE job_type = $1")
            .bind(&queue)
            .fetch_all(&worker.pool)
            .await
            .unwrap();
    assert!(keys
        .iter()
        .flatten()
        .all(|key| key.starts_with("cron:workflow:plan")));
    let schedules = get_json(format!("{}/schedules", worker.base)).await;
    let schedule = schedules
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["target"] == name.as_str());
    assert!(schedule.unwrap()["next_run"].is_string());
    assert_eq!(
        worker
            .send("DELETE", &format!("workflows/{name}"), json!({}))
            .await
            .0,
        200
    );
    worker.stop().await;
    second.stop().await;
}

type Files = Arc<Mutex<HashMap<String, (String, Vec<u8>)>>>;

/// What a storage with the S3 API does, without looking at the signature.
async fn storage(
    State(files): State<Files>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    assert!(uri.query().unwrap().contains("X-Amz-Signature="));
    let mut files = files.lock().unwrap();
    let key = uri.path().to_string();
    match method.as_str() {
        "PUT" => {
            let kind = headers["content-type"].to_str().unwrap().to_string();
            files.insert(key, (kind, body.to_vec()));
            StatusCode::OK.into_response()
        }
        "DELETE" => {
            files.remove(&key);
            StatusCode::NO_CONTENT.into_response()
        }
        _ if uri.query().unwrap().contains("list-type=2") => {
            let objects: String = files
                .iter()
                .map(|(key, (_, body))| {
                    let key = key.trim_start_matches("/docs/");
                    format!("<Contents><Key>{key}</Key><LastModified>2026-01-01T00:00:00Z</LastModified><ETag>\"e\"</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>", body.len())
                })
                .collect();
            format!("<?xml version=\"1.0\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated><EncodingType>url</EncodingType>{objects}</ListBucketResult>").into_response()
        }
        _ => match files.get(&key) {
            Some((kind, body)) => ([("content-type", kind.clone())], body.clone()).into_response(),
            None => (
                StatusCode::NOT_FOUND,
                "<Error><Code>NoSuchKey</Code></Error>",
            )
                .into_response(),
        },
    }
}

/// `storage` with the requests for large files: parts go to `<key>?<number>` until they are put
/// together, and `/broken/` keys take no second part.
async fn large_storage(
    State(files): State<Files>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let query = uri.query().unwrap_or_default().to_string();
    let param = |name: &str| {
        let mut all = query.split('&').filter_map(|p| p.split_once('='));
        all.find(|(key, _)| *key == name)
            .map(|(_, v)| v.to_string())
    };
    let key = uri.path().to_string();
    let part = |n: usize| format!("{key}?{n:05}");
    if method == "POST" && param("uploadId").is_none() {
        let kind = headers["content-type"].to_str().unwrap().to_string();
        let mut files = files.lock().unwrap();
        files.insert(part(0), (kind, Vec::new()));
        return "<InitiateMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Bucket>b</Bucket><Key>k</Key><UploadId>up</UploadId></InitiateMultipartUploadResult>".into_response();
    }
    if param("uploadId").is_some() {
        let mut files = files.lock().unwrap();
        let mine = |file: &String| file.starts_with(&format!("{key}?"));
        return match method.as_str() {
            "PUT" => {
                let n: usize = param("partNumber").unwrap().parse().unwrap();
                if key.contains("/broken/") && n == 2 {
                    return StatusCode::FORBIDDEN.into_response();
                }
                files.insert(part(n), (String::new(), body.to_vec()));
                [("etag", format!("\"{n}\""))].into_response()
            }
            "POST" => {
                let mut names: Vec<String> = files.keys().filter(|f| mine(f)).cloned().collect();
                names.sort();
                let kind = files[&names[0]].0.clone();
                let parts: Vec<Vec<u8>> = names
                    .iter()
                    .map(|name| files.remove(name).unwrap().1)
                    .collect();
                assert!(parts.len() > 2, "more than one part");
                files.insert(key, (kind, parts.concat()));
                "<CompleteMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Location>l</Location><Bucket>b</Bucket><Key>k</Key><ETag>e</ETag></CompleteMultipartUploadResult>".into_response()
            }
            _ => {
                files.retain(|file, _| !mine(file));
                StatusCode::NO_CONTENT.into_response()
            }
        };
    }
    let range = headers.get("range").map(|range| {
        let range = range.to_str().unwrap().trim_start_matches("bytes=");
        let (from, to) = range.split_once('-').unwrap();
        from.parse::<usize>().unwrap()..to.parse::<usize>().unwrap() + 1
    });
    if let Some(range) = range {
        let bytes = files.lock().unwrap()[&key].1[range].to_vec();
        return (StatusCode::PARTIAL_CONTENT, bytes).into_response();
    }
    storage(State(files), method, uri, headers, body).await
}

/// `sample` has a value of each type that is stored in a way of its own, and those that are easily
/// changed on the way: NULL, a large number, quotes, line ends and commas.
const SAMPLE: &str = r#"
CREATE TABLE sample (
    id bigint PRIMARY KEY, small smallint, yes boolean, ratio double precision, price numeric(30, 6),
    name varchar(20), "a ""b\'" text, day date, at timestamptz, clock timestamp, bytes bytea,
    data jsonb, tags text[], uid uuid, note text DEFAULT 'none');
INSERT INTO sample VALUES
    (9007199254740993, 1, true, 0.1, 123456789012345678901234.567891, 'Ann, "A"', E'two\nlines\r\n',
     '1912-02-29', '2026-12-30 10:00:00.123456+02', '1812-06-24 01:02:03.000004', '\x00ff5c',
     '{"a": [1, "x"], "b": null}', '{"a,b","c d",NULL}', '7d444840-9dc0-11d1-b245-5ffdce74fad2', 'x'),
    (2, NULL, false, 'NaN', 0, ' ă 🎉 ', '\', NULL, NULL, NULL, '', '"text"', '{}', NULL, 'y'),
    (3, NULL, NULL, '-Infinity', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
"#;

#[tokio::test]
async fn rows_are_exported_to_files_and_imported() {
    let files = Files::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let store = listener.local_addr().unwrap();
    let router = Router::new()
        .fallback(large_storage)
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(files.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    // Also works with a real one: TEST_S3="http://127.0.0.1:8333 bucket id secret"
    let real = std::env::var("TEST_S3").ok();
    let fake = format!("http://{store} docs id key");
    let to: Vec<&str> = real.as_deref().unwrap_or(&fake).split(' ').collect();

    let queue = unique("q_rows");
    let worker = EditableWorker::start(&format!(
        "  queues: {{ {queue}: {{ timeout: 60s, retry: {{ max_attempts: 1, backoff: 50ms }} }} }}
  s3: {{ docs: {{ endpoint: '{}', bucket: '{}', access_key_id: '{}', secret_access_key: '{}' }} }}",
        to[0], to[1], to[2], to[3]
    ))
    .await;
    let pool = &worker.pool;
    let schema = unique("rows");
    let sql = async |sql: &str| {
        let mut tx = pool.begin().await.unwrap();
        let set = format!("SET LOCAL search_path = {schema}");
        sqlx::raw_sql(sqlx::AssertSqlSafe(set))
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    };
    sql(&format!("CREATE SCHEMA {schema}; {SAMPLE}")).await;
    let count = async |sql: String| -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(pool)
            .await
            .unwrap()
    };
    let run = async |steps: String| {
        let name = unique("rows");
        worker
            .save(&name, &format!("queue: {queue}\nsteps:\n{steps}"))
            .await;
        let id = worker.run(&name, json!({ "from": 0 })).await;
        worker.finished(&id).await
    };

    for format in ["csv", "jsonl", "parquet"] {
        sql(&format!(
            "CREATE TABLE {format} (LIKE sample INCLUDING ALL)"
        ))
        .await;
        let job = run(format!(
            "  - {{ name: out, kind: s3, operation: export, key: '\"{schema}/all.{format}\"', params: .payload,
      query: \"SELECT * FROM {schema}.sample WHERE id > ($1->>'from')::int ORDER BY id DESC; \" }}
  - {{ name: in, kind: s3, operation: import, key: .steps.out.key, table: {schema}.{format} }}
  - {{ name: each, kind: s3, operation: import, key: .steps.out.key, params: '{{add: 1}}',
      statement: \"SELECT 1 / ($2->>'add')::int FROM jsonb_array_elements($1)\" }}"
        ))
        .await;
        assert_eq!(job["status"], "Done", "{format}: {job}");
        assert_eq!(step(&job, "out")["output"]["rows"], 3, "{job}");
        assert!(step(&job, "out")["output"]["size"].as_i64().unwrap() > 100);
        assert_eq!(step(&job, "in")["output"]["affected"], 3, "{job}");
        assert_eq!(step(&job, "each")["output"]["rows"], 3, "{job}");
        let different = format!(
            "SELECT count(*) FROM ((SELECT s::text FROM {schema}.sample s EXCEPT SELECT t::text FROM {schema}.{format} t)
             UNION ALL (SELECT t::text FROM {schema}.{format} t EXCEPT SELECT s::text FROM {schema}.sample s)) d"
        );
        assert_eq!(count(different).await, 0, "{format}");
    }

    // A file of several parts, and all of its rows
    for format in ["csv", "parquet"] {
        sql(&format!("CREATE TABLE large_{format} (id int, text text)")).await;
        let job = run(format!(
            "  - {{ name: out, kind: s3, operation: export, key: '\"{schema}/large.{format}\"',
      query: \"SELECT n AS id, (SELECT string_agg(md5((n * i)::text), '') FROM generate_series(1, 20) i) AS text FROM generate_series(1, 30000) n\" }}
  - {{ name: in, kind: s3, operation: import, key: .steps.out.key, table: {schema}.large_{format} }}"
        ))
        .await;
        assert_eq!(job["status"], "Done", "{format}: {job}");
        let whole = format!(
            "SELECT count(DISTINCT id) FROM {schema}.large_{format} WHERE length(text) = 640"
        );
        assert_eq!(count(whole).await, 30_000, "{format}");
    }

    // Nothing is left of what fails: neither rows nor a part of a file
    let put = async |file: &str, text: &str| {
        let name = unique("put");
        let step = format!(
            "{{ name: put, kind: s3, operation: put, key: '\"{schema}/{file}\"', content: .payload }}"
        );
        worker
            .save(&name, &format!("queue: {queue}\nsteps: [{step}]"))
            .await;
        let id = worker.run(&name, json!(text)).await;
        let job = worker.finished(&id).await;
        assert_eq!(job["status"], "Done", "{job}");
    };
    sql("CREATE TABLE strict (id int PRIMARY KEY, code varchar(3), n numeric DEFAULT 7)").await;
    let many: String = (1..=1500).map(|n| format!("{n},abc\n")).collect();
    put("long.csv", &format!("id,code\n{many}1501,abcd\n")).await;
    put("other.csv", "id,nothing\n1,x\n").await;
    put("uneven.csv", "id,code\n1\n").await;
    put("twice.csv", "id,id\n1,2\n").await;
    put("list.jsonl", "{\"id\": 1}\n[2]\n").await;
    put("no.parquet", "this is not a Parquet file").await;
    for (file, message) in [
        ("long.csv", "rows 1001 to 1501"),
        ("other.csv", "has no column `nothing`"),
        ("uneven.csv", "not valid CSV"),
        ("twice.csv", "a column twice"),
        ("list.jsonl", "line 2 of the file"),
        ("no.parquet", "not valid Parquet"),
        ("missing.csv", "does not exist"),
        ("missing.parquet", "does not exist"),
        ("file.zip", "set `format`"),
    ] {
        let job = run(format!(
            "  - {{ name: in, kind: s3, operation: import, key: '\"{schema}/{file}\"', table: {schema}.strict }}"
        ))
        .await;
        assert_eq!(job["status"], "Killed", "{file}: {job}");
        let error = step(&job, "in")["error"].to_string();
        assert!(error.contains(message), "{file}: {error}");
        assert_eq!(
            count(format!("SELECT count(*) FROM {schema}.strict")).await,
            0
        );
    }
    // A missing column gets its default, and an explicit null does not
    put(
        "some.jsonl",
        "{\"id\": 1}\n\n{\"id\": 2, \"n\": null}\n{\"n\": 12345678901234567890.5, \"id\": 3}",
    )
    .await;
    let job = run(format!(
        "  - {{ name: in, kind: s3, operation: import, key: '\"{schema}/some.jsonl\"', table: {schema}.strict }}"
    ))
    .await;
    assert_eq!(job["status"], "Done", "{job}");
    let right = "(id, n) IS NOT DISTINCT FROM (1, 7) OR (id = 2 AND n IS NULL) OR n = 12345678901234567890.5";
    assert_eq!(
        count(format!(
            "SELECT count(*) FROM {schema}.strict WHERE {right}"
        ))
        .await,
        3
    );

    let job = run(format!(
        "  - {{ name: out, kind: s3, operation: export, key: '\"{schema}/late.csv\"',
      query: \"SELECT 1 / (200000 - n), repeat('x', 100) FROM generate_series(1, 200000) n\" }}"
    ))
    .await;
    assert_eq!(job["status"], "Killed", "{job}");
    let job = run(format!(
        "  - {{ name: out, kind: s3, operation: export, key: '\"{schema}/write.csv\"',
      query: \"WITH d AS (DELETE FROM {schema}.strict RETURNING *) SELECT * FROM d\" }}"
    ))
    .await;
    assert_eq!(job["status"], "Killed", "{job}");
    if real.is_none() {
        let job = run(
            "  - { name: out, kind: s3, operation: export, key: '\"broken/a.csv\"',
      query: \"SELECT repeat('x', 1000) FROM generate_series(1, 20000)\" }"
                .into(),
        )
        .await;
        assert_eq!(job["status"], "Killed", "{job}");
        for _ in 0..100 {
            if !files.lock().unwrap().keys().any(|key| key.contains('?')) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let files = files.lock().unwrap();
        let left: Vec<&String> = files
            .keys()
            .filter(|key| key.contains('?') || key.contains("late") || key.contains("broken"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }
    worker.stop().await;
}

/// The storage gives keys for the token of the worker, which only allow what the step does.
#[tokio::test]
async fn buckets_are_reached_with_a_sign_in() {
    type Asked = Arc<Mutex<Vec<HashMap<String, String>>>>;
    let (files, asked) = (Files::default(), Asked::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let store = listener.local_addr().unwrap();
    let note = asked.clone();
    let router = Router::new()
        .route(
            "/token",
            post(|headers: HeaderMap, axum::Form(form): axum::Form<HashMap<String, String>>| async move {
                if form["grant_type"] == "client_credentials" {
                    return Json(json!({ "access_token": "jwt", "expires_in": 3600 })).into_response();
                }
                // Only the application may exchange, and only the token of the worker
                assert_eq!(headers["authorization"], "Basic YXBwOnNlY3JldA==");
                assert_eq!(form["grant_type"], "urn:ietf:params:oauth:grant-type:token-exchange");
                assert_eq!(form["actor_token"], "jwt");
                assert_eq!(form["subject_token_type"], "urn:zitadel:params:oauth:token-type:user_id");
                assert_eq!(form["scope"], "openid org");
                match form["subject_token"].as_str() {
                    "ann@example.com" => Json(json!({ "access_token": "of-ann" })).into_response(),
                    _ => (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_request", "error_description": "User.NotActive" }))).into_response(),
                }
            }),
        )
        .route(
            "/sts",
            post(move |axum::Form(form): axum::Form<HashMap<String, String>>| async move {
                note.lock().unwrap().push(form);
                "<R><Credentials><AccessKeyId>TEMP</AccessKeyId><SecretAccessKey>s</SecretAccessKey><SessionToken>session/1</SessionToken></Credentials></R>"
            }),
        )
        .fallback(large_storage)
        .with_state(files.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });

    let pool = connect_and_setup().await;
    let (schema, role) = (unique("tenant"), unique("tenant_user"));
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA {schema}; CREATE ROLE {role} NOLOGIN;
         CREATE TABLE {schema}.orders (id int, org text DEFAULT current_setting('request.jwt.claims', true)::jsonb ->> 'org');
         INSERT INTO {schema}.orders VALUES (1, 'acme'), (2, 'acme'), (3, 'other');
         ALTER TABLE {schema}.orders ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own ON {schema}.orders USING (org = current_setting('request.jwt.claims', true)::jsonb ->> 'org');
         CREATE TABLE {schema}.requests (id int);
         GRANT USAGE ON SCHEMA {schema} TO {role};
         GRANT SELECT, INSERT ON ALL TABLES IN SCHEMA {schema} TO {role};"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let queue = unique("q_tenant");
    let worker = EditableWorker::start(&format!(
        "  queues: {{ {queue}: {{ retry: {{ max_attempts: 1, backoff: 50ms }} }} }}
  s3:
    own:
      endpoint: 'http://{store}'
      user_bucket: \"SELECT 'files-' || (current_setting('request.jwt.claims')::jsonb ->> 'org')\"
      access: \"SELECT $1 LIKE 'exports/%'\"
      sign_in:
        url: 'http://{store}/sts'
        role_arn: 'arn:aws:iam::1:role/worker'
        oauth: {{ token_url: 'http://{store}/token', client_id: worker, client_secret: s }}
    exchanged:
      endpoint: 'http://{store}'
      user_bucket: \"SELECT 'files-acme'\"
      access: \"SELECT true\"
      sign_in:
        url: 'http://{store}/sts'
        oauth: {{ token_url: 'http://{store}/token', client_id: worker, client_secret: s }}
        as_user: {{ client_id: app, client_secret: secret, scope: openid org }}"
    ))
    .await;
    let name = unique("tenant");
    let yaml = |steps: &str| {
        format!("queue: {queue}\non_change: {{ table: {schema}.requests, operations: [insert] }}\nrun_as: user\nsteps:\n{steps}")
    };
    // As graphpg does for a mutation of the user
    let start_as = async |user: &str, claims: Value| -> Value {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "SELECT set_config('request.jwt.claims', $1, true), set_config('request.user', $3, true),
                    set_config('request.session', '[\"role\", \"request.jwt.claims\"]', true), set_config('role', $2, true)",
        )
        .bind(claims.to_string())
        .bind(&role)
        .bind(user)
        .execute(&mut *tx)
        .await
        .unwrap();
        let sql = format!("INSERT INTO {schema}.requests VALUES (1)");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let id: String = sqlx::query_scalar(
            "SELECT id FROM apalis.jobs WHERE job_type = $1 ORDER BY id DESC LIMIT 1",
        )
        .bind(&queue)
        .fetch_one(&pool)
        .await
        .unwrap();
        worker.finished(&id).await
    };
    let start = async |claims: Value| start_as("ann@example.com", claims).await;
    let steps = format!(
        "  - {{ name: out, kind: s3, connection: own, operation: export, key: '\"exports/a*b.csv\"', query: 'SELECT id FROM {schema}.orders ORDER BY id' }}
  - {{ name: in, kind: s3, connection: own, operation: import, key: .steps.out.key, table: {schema}.orders }}
  - {{ name: link, kind: s3, connection: own, operation: presign_put, key: '\"exports/new.csv\"', expires: 2h }}
  - {{ name: send, kind: http, run_as: system, method: PUT, link: .steps.link.url, body: '\"id\"', headers: {{ content-type: text/csv }} }}"
    );
    worker.save(&name, &yaml(&steps)).await;
    let job = start(json!({ "org": "acme" })).await;
    assert_eq!(job["status"], "Done", "{job}");
    {
        let files = files.lock().unwrap();
        let mut names: Vec<&String> = files.keys().collect();
        names.sort();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(
            names
                .iter()
                .all(|name| name.starts_with("/files-acme/exports/")),
            "{names:?}"
        );
        let csv = files
            .values()
            .find(|(_, body)| body.starts_with(b"id\n"))
            .unwrap();
        assert_eq!(csv.1, b"id\n1\n2\n", "only the rows of the user");
    }
    assert_eq!(step(&job, "link")["output"]["url"], "(not stored)");
    let theirs = format!("SELECT count(*) FROM {schema}.orders WHERE org = 'acme'");
    let theirs: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(theirs))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(theirs, 4);
    {
        let asked = asked.lock().unwrap();
        assert_eq!(asked[0]["WebIdentityToken"], "jwt");
        assert_eq!(asked[0]["RoleSessionName"], "ann@example.com");
        assert_eq!(asked[0]["RoleArn"], "arn:aws:iam::1:role/worker");
        let policy: Value = serde_json::from_str(&asked[0]["Policy"]).unwrap();
        assert_eq!(
            policy["Statement"],
            json!([{
                "Effect": "Allow",
                "Action": ["s3:PutObject", "s3:AbortMultipartUpload"],
                "Resource": ["arn:aws:s3:::files-acme/exports/a${*}b.csv"]
            }])
        );
        assert!(asked[1]["Policy"].contains("s3:GetObject"));
        // The link does not outlive the keys
        assert!(asked.iter().any(|form| form["DurationSeconds"] == "7200"));
    }

    // With `as_user`, the storage gets a token of the user, and never that of the worker instead
    let exchanged = "  - { name: out, kind: s3, connection: exchanged, operation: export, key: '\"exports/x.csv\"', query: SELECT 1 }";
    worker.save(&name, &yaml(exchanged)).await;
    let before = asked.lock().unwrap().len();
    let job = start(json!({ "org": "acme" })).await;
    assert_eq!(job["status"], "Done", "{job}");
    {
        let asked = asked.lock().unwrap();
        assert!(asked.len() > before);
        for form in &asked[before..] {
            assert_eq!(form["WebIdentityToken"], "of-ann");
            assert!(form["Policy"].contains("files-acme/exports/x.csv"));
        }
    }
    let before = asked.lock().unwrap().len();
    let job = start_as("locked@example.com", json!({ "org": "acme" })).await;
    assert_eq!(job["status"], "Killed", "{job}");
    let error = step(&job, "out")["error"].to_string();
    assert!(
        error.contains("as the user") && error.contains("User.NotActive"),
        "{error}"
    );
    assert_eq!(asked.lock().unwrap().len(), before);

    // Another file, no bucket, and one that would lead elsewhere
    let step_of = |key: &str| {
        format!(
            "  - {{ name: out, kind: s3, connection: own, operation: export, key: '\"{key}\"', query: 'SELECT 1' }}"
        )
    };
    let before = asked.lock().unwrap().len();
    for (key, claims, message) in [
        ("private/a.csv", json!({ "org": "acme" }), "no access"),
        ("exports/a.csv", json!({}), "no bucket"),
        (
            "exports/a.csv",
            json!({ "org": "a/../b" }),
            "not the name of a bucket",
        ),
    ] {
        worker.save(&name, &yaml(&step_of(key))).await;
        let job = start(claims).await;
        assert_eq!(job["status"], "Killed", "{job}");
        let error = step(&job, "out")["error"].to_string();
        assert!(error.contains(message), "{error}");
    }
    assert_eq!(
        asked.lock().unwrap().len(),
        before,
        "refused before the sign-in"
    );
    worker.stop().await;
}

#[tokio::test]
async fn steps_call_rust_functions() {
    #[derive(serde::Deserialize)]
    struct Order {
        price: f64,
        count: f64,
    }
    let pool = connect_and_setup().await;
    let queue = unique("q_fn");
    let config = |function: &str| {
        let mut config = graphpg_worker::config::load_from_str(&format!(
            "worker:
  poll_interval: 100ms
  queues: {{ {queue}: {{ retry: {{ max_attempts: 3, backoff: 50ms }} }} }}
  targets:
    order_{queue}:
      kind: workflow
      queue: {queue}
      steps:
        - {{ name: total, kind: rust, function: {function}, input: '{{price: .payload.price, count: 3}}' }}
        - {{ name: twice, kind: map, expression: .steps.total.total * 2 }}
        - {{ name: whole, kind: rust, function: echo }}
telemetry: {{ logs: {{ store: {{ enabled: false }} }} }}"
        ))
        .unwrap();
        config.board.listen = free_addr();
        config
    };
    let keys = Arc::new(Mutex::new(Vec::new()));
    let note = keys.clone();
    let handlers = Handlers::new()
        .step("total", move |order: Order, run: Run| {
            note.lock().unwrap().push(run.key());
            async move {
                if run.attempt == 1 {
                    return Err(JobError::retry("not yet"));
                }
                Ok(json!({ "total": order.price * order.count }))
            }
        })
        .step(
            "echo",
            |input: Value, _| async move { Ok::<_, JobError>(input) },
        );
    let run = |config: WorkerConfig, stop: oneshot::Receiver<()>| {
        run_with_handlers(
            pool.clone(),
            config,
            Mode::Dev,
            handlers.clone(),
            async move {
                let _ = stop.await;
            },
        )
    };
    let (_stop, stopped) = oneshot::channel();
    let err = run(config("missing"), stopped).await.unwrap_err();
    assert!(err.to_string().contains("calls `missing`"), "{err}");

    let (stop, stopped) = oneshot::channel();
    let worker = tokio::spawn(run(config("total"), stopped));
    let mut ids = Vec::new();
    for payload in [json!({ "price": 2.5 }), json!({ "price": "much" })] {
        let target = format!("order_{queue}");
        let id = enqueue_job(
            &pool,
            "graphpg_worker",
            &queue,
            &target,
            &payload,
            Utc::now(),
            None,
            0,
            3,
        );
        ids.push(id.await.unwrap());
    }
    for (id, status, attempts, error) in [
        (&ids[0], "Done", 2, ""),
        (&ids[1], "Killed", 1, "cannot read what it gets"),
    ] {
        let mut row = job_row(&pool, id).await;
        for _ in 0..200 {
            if ["Done", "Killed"].contains(&row.0.as_str()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            row = job_row(&pool, id).await;
        }
        assert_eq!((row.0.as_str(), row.1), (status, attempts), "{}", row.2);
        assert!(row.2.contains(error), "{}", row.2);
    }
    let outputs: Vec<Value> = sqlx::query_scalar(
        "SELECT output FROM graphpg_worker.workflow_steps WHERE job_id = $1 ORDER BY position",
    )
    .bind(&ids[0])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        outputs,
        [
            json!({ "total": 7.5 }),
            json!(15.0),
            json!({ "price": 2.5 })
        ]
    );
    assert_eq!(*keys.lock().unwrap(), vec![format!("{}:total", ids[0]); 2]);
    let _ = stop.send(());
    worker.await.unwrap().unwrap();
}

/// Takes emails over SMTP, refusing those to `refused@…`.
async fn mail_server(mails: Arc<Mutex<Vec<String>>>) -> std::net::SocketAddr {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mails = mails.clone();
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                stream.write_all(b"220 test\r\n").await.unwrap();
                let (mut line, mut data) = (String::new(), None::<String>);
                while stream.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let answer = if let Some(text) = &mut data {
                        if line == ".\r\n" {
                            mails.lock().unwrap().push(data.take().unwrap());
                            "250 ok\r\n"
                        } else {
                            text.push_str(&line);
                            ""
                        }
                    } else if line.starts_with("RCPT TO:<refused@") {
                        "550 no such user\r\n"
                    } else if line.starts_with("DATA") {
                        data = Some(String::new());
                        "354 go on\r\n"
                    } else if line.starts_with("QUIT") {
                        "221 bye\r\n"
                    } else {
                        "250 ok\r\n"
                    };
                    stream.write_all(answer.as_bytes()).await.unwrap();
                    line.clear();
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn workflows_work_with_files_and_send_emails() {
    let files = Files::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let store = listener.local_addr().unwrap();
    let router = Router::new()
        .route(
            "/api/tags",
            get(|headers: HeaderMap| async move {
                Json(json!({ "key": headers["x-key"].to_str().unwrap() }))
            }),
        )
        .fallback(storage)
        .with_state(files.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let mails = Arc::new(Mutex::new(Vec::new()));
    let smtp = mail_server(mails.clone()).await;

    let queue = unique("q_files");
    let worker = EditableWorker::start(&format!(
        "  queues: {{ {queue}: {{ retry: {{ max_attempts: 2, backoff: 50ms }} }} }}
  s3: {{ docs: {{ endpoint: 'http://{store}', bucket: docs, access_key_id: id, secret_access_key: key }} }}
  http: {{ api: {{ url: 'http://{store}/api', headers: {{ x-key: from-config }} }} }}
  smtp: {{ mail: {{ url: 'smtp://{smtp}', from: 'Shop <shop@example.com>' }} }}"
    ))
    .await;
    let name = unique("files");
    worker
        .save(
            &name,
            &format!(
                r#"
queue: {queue}
steps:
  - {{ name: put, kind: s3, operation: put, key: '"in/" + .payload.name', content: '"AP8=" ', as: base64, content_type: image/png }}
  - {{ name: list, kind: s3, operation: list, key: '"in/"' }}
  - {{ name: file, kind: s3, operation: get, key: '.steps.list.objects[0].key', as: base64 }}
  - {{ name: link, kind: s3, operation: presign, key: '"in/" + .payload.name' }}
  - {{ name: download, kind: http, method: GET, link: .steps.link.url, response: base64 }}
  - {{ name: tags, kind: http, connection: api, method: GET, url: tags }}
  - {{ name: same, kind: sql, statement: "SELECT $1->>'a' = $1->>'b' AS same", rows: true, params: '{{a: .steps.file.content, b: .steps.download.body}}' }}
  - {{ name: pause, kind: delay, for: 100ms }}
  - {{ name: size, kind: map, expression: .steps.file.size }}
  - {{ name: delete, kind: s3, operation: delete, key: '"in/" + .payload.name' }}
  - {{ name: later, kind: delay, for: 100ms }}
  - name: mail
    kind: email
    to: .payload.to
    subject: '{{{{ payload.name }}}} is here'
    html: '<p>{{{{ steps.same[0].same }}}} {{{{ payload.name }}}}</p>'
"#
            ),
        )
        .await;
    let payload = json!({"name": "a&b.png", "to": "Ann <ann@example.com>"});
    let id = worker.run(&name, payload).await;
    let job = worker.finished(&id).await;
    assert_eq!(job["status"], "Done", "{job}");
    assert_eq!(step(&job, "same")["output"], json!([{"same": true}]));
    assert_eq!(step(&job, "tags")["output"]["body"]["key"], "from-config");
    // Read again after the first delay, but not once it is deleted: nothing needs it then
    let file = &step(&job, "file");
    assert_eq!(file["attempts"], 2, "{job}");
    assert_eq!(
        file["output"],
        json!({"key": "in/a&b.png", "size": 2, "content_type": "image/png", "content": "(not stored)"})
    );
    assert_eq!(step(&job, "link")["output"]["url"], "(not stored)");
    assert!(files.lock().unwrap().is_empty());
    let sent = mails.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("Subject: a&b.png is here"), "{}", sent[0]);
    assert!(sent[0].contains("true a&amp;b.png"), "{}", sent[0]);
    assert!(sent[0].contains(&format!("<{id}.mail@example.com>")));

    // Replayed: what computes from the file, which is gone, keeps its result
    sqlx::query("UPDATE apalis.jobs SET status = 'Killed' WHERE id = $1")
        .bind(&id)
        .execute(&worker.pool)
        .await
        .unwrap();
    let replay = format!("jobs/{id}/replay");
    assert_eq!(worker.send("POST", &replay, json!({})).await.0, 200);
    let job = worker.finished(&id).await;
    assert_eq!(job["status"], "Done", "{job}");
    assert_eq!(mails.lock().unwrap().len(), 1, "sent once");

    // A refusal is not tried again
    let name = unique("refused");
    let yaml = format!("queue: {queue}\nsteps: [{{ name: mail, kind: email, to: '\"refused@example.com\"', subject: Hi, text: Hi }}]");
    worker.save(&name, &yaml).await;
    let id = worker.run(&name, json!({})).await;
    let job = worker.finished(&id).await;
    assert_eq!(
        (&job["status"], &job["attempts"]),
        (&json!("Killed"), &json!(1)),
        "{job}"
    );
    worker.stop().await;
}

/// The database says what tables there are; saving a workflow puts triggers on its table.
#[tokio::test]
async fn changes_of_rows_start_workflows() {
    let queue = unique("q_change");
    // Workers that share a schema have to agree on the context
    let own = unique("change_worker");
    let worker = EditableWorker::start(&format!(
        "  schema: {own}
  queues: {{ {queue}: {{}} }}
  changes:
    context: {{ who: jwt.sub, clinic: jwt.org.id, roles: 'jwt.https://example.com/roles', as: role, login: login, request: request_id, trace: trace_id, app: setting.till.app }}"
    ))
    .await;
    let (schema, name) = (unique("shop"), unique("changed"));
    let run_sql = async |sql: String| {
        let sql = sql.replace("shop.", &format!("{schema}."));
        let mut conn = worker.pool.acquire().await.unwrap();
        let result = sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *conn)
            .await;
        let _ = sqlx::query("RESET ROLE").execute(&mut *conn).await;
        result
    };
    let user = unique("shop_user");
    run_sql(format!(
        "CREATE SCHEMA {schema};
         CREATE TYPE shop.state AS ENUM ('new', 'paid');
         CREATE TABLE shop.orders (id bigint PRIMARY KEY, state shop.state NOT NULL, owner text, secret text DEFAULT 's')
             PARTITION BY RANGE (id);
         CREATE TABLE shop.orders_1 PARTITION OF shop.orders FOR VALUES FROM (0) TO (100);
         CREATE ROLE {user} NOLOGIN;
         GRANT USAGE ON SCHEMA {schema} TO {user};
         GRANT INSERT ON shop.orders TO {user};
         ALTER TABLE shop.orders ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own ON shop.orders TO {user} WITH CHECK (owner = 'me')"
    ))
    .await
    .expect("tables");

    // What the editor offers
    let options = get_json(format!("{}/editor", worker.base)).await;
    let tables = options["tables"].as_array().unwrap().iter();
    let tables: Vec<&Value> = tables.filter(|t| t["schema"] == schema.as_str()).collect();
    assert_eq!(tables.len(), 1, "no partitions: {tables:?}");
    let columns = tables[0]["columns"].as_array().unwrap();
    assert_eq!(columns[0]["type"], "bigint");
    assert_eq!(columns[0]["key"], true);
    assert_eq!(columns[1]["values"], json!(["new", "paid"]));

    let definition = |operations: &str, expression: &str| {
        format!(
            "queue: {queue}\non_change: {{ table: {schema}.orders, {operations} }}\nsteps: [ {{ name: a, kind: map, expression: '{expression}' }} ]"
        )
    };
    let problems = async |yaml: String| {
        let definition: Value = serde_yaml::from_str(&yaml).unwrap();
        let body = json!({ "definition": definition });
        let (_, answer) = worker.send("POST", "editor/check", body).await;
        answer.to_string()
    };
    let wrong = problems(definition(
        "columns: [nope]",
        ".payload.new.stat, .payload.email, .payload.context.user, .payload.context.who",
    ))
    .await;
    for part in [
        "has no column `nope`",
        "`payload.new.stat`",
        "`payload.email`",
        "`payload.context.user`",
    ] {
        assert!(wrong.contains(part), "{part}: {wrong}");
    }
    assert!(!wrong.contains("context.who"), "{wrong}");
    let wrong = problems("queue: x\non_change: { table: no_such_table }\nsteps: []".into()).await;
    assert!(wrong.contains("there is no table"), "{wrong}");

    let runs = async |count: usize| {
        let mut jobs = Vec::new();
        for _ in 0..100 {
            let page = get_json(format!("{}/jobs?queue={queue}", worker.base)).await;
            jobs = page["jobs"].as_array().unwrap().clone();
            if jobs.len() >= count && jobs.iter().all(|job| job["status"] == "Done") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(jobs.len(), count, "{jobs:?}");
        jobs[0]["id"].as_str().unwrap().to_string()
    };
    let read = "[.payload.op, .payload.table.name, .payload.old.state, .payload.new.state]";
    worker
        .save(
            &name,
            &definition("operations: [insert, update], columns: [state]", read),
        )
        .await;

    // A user with no rights on jobs, held to their rows by a policy; and a change undone
    let insert = |owner: &str, id: u32| {
        format!("SET LOCAL ROLE {user}; INSERT INTO shop.orders VALUES ({id}, 'new', '{owner}')")
    };
    // As graphpg does for a request
    let claims = r#"{"sub": "ada", "org": {"id": 7}, "https://example.com/roles": ["editor"]}"#;
    let request = format!(
        "SELECT set_config('request.jwt.claims', '{claims}', true), set_config('request.id', 'r1', true),
                set_config('request.traceparent', '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01', true),
                set_config('till.app', 'till', true);"
    );
    run_sql(request + &insert("me", 1))
        .await
        .expect("may write");
    assert!(run_sql(insert("other", 2)).await.is_err());
    run_sql("BEGIN; INSERT INTO shop.orders VALUES (3, 'new'); ROLLBACK".into())
        .await
        .unwrap();
    let job = worker.finished(&runs(1).await).await;
    assert_eq!(
        step(&job, "a")["output"],
        json!(["insert", "orders", null, "new"])
    );
    assert_eq!(job["payload"]["new"]["secret"], "s", "the whole row");
    let login = job["payload"]["context"]["login"].clone();
    assert!(login.is_string());
    assert_eq!(
        job["payload"]["context"],
        json!({
            "who": "ada", "clinic": 7, "roles": ["editor"], "as": user, "login": login, "request": "r1",
            "trace": "4bf92f3577b34da6a3ce929d0e0e4736", "app": "till"
        })
    );

    // Only `state` counts; also through a partition
    // Claims that are not JSON do not refuse the change
    run_sql(
        "SELECT set_config('request.jwt.claims', 'x', true);
         UPDATE shop.orders SET owner = 'x'; UPDATE shop.orders_1 SET state = 'paid'"
            .into(),
    )
    .await
    .unwrap();
    let job = worker.finished(&runs(2).await).await;
    assert_eq!(
        job["payload"]["context"],
        json!({
            "who": null, "clinic": null, "roles": null, "as": null, "login": login, "request": null,
            "trace": null, "app": null
        })
    );
    assert_eq!(
        step(&job, "a")["output"],
        json!(["update", "orders", "new", "paid"])
    );

    // Another version has other triggers, and a deleted workflow none
    worker
        .save(&name, &definition("operations: [delete]", read))
        .await;
    run_sql("UPDATE shop.orders SET state = 'new'; DELETE FROM shop.orders".into())
        .await
        .unwrap();
    let job = worker.finished(&runs(3).await).await;
    assert_eq!(
        step(&job, "a")["output"],
        json!(["delete", "orders", "new", null])
    );
    worker
        .send("DELETE", &format!("workflows/{name}"), json!({}))
        .await;
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_trigger WHERE tgrelid = to_regclass($1) AND NOT tgisinternal",
    )
    .bind(format!("{schema}.orders"))
    .fetch_one(&worker.pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
    run_sql(format!("DROP SCHEMA {schema} CASCADE; DROP ROLE {user}"))
        .await
        .unwrap();
    let pool = worker.pool.clone();
    worker.stop().await;
    sqlx::raw_sql(AssertSqlSafe(format!("DROP SCHEMA {own} CASCADE")))
        .execute(&pool)
        .await
        .unwrap();
}

/// A table made, or made again, while the worker runs gets the triggers of the workflows there are.
#[tokio::test]
async fn triggers_come_back_with_their_table() {
    let pool = connect_and_setup().await;
    let (table, queue) = (unique("made_later"), unique("q_later"));
    let schema = unique("later_worker");
    let yaml = format!(
        "worker:\n  schema: {schema}\n  queues: {{ {queue}: {{}} }}\n  targets:\n    later: {{ kind: workflow, queue: {queue}, on_change: {{ table: {table} }}, steps: [ {{ name: a, kind: map, expression: .payload.op }} ] }}"
    );
    let config = graphpg_worker::config::load_from_str(&yaml).expect("config");
    setup_database(&pool, &schema, config.worker.install)
        .await
        .expect("setup");
    let sync = |config: graphpg_worker::config::WorkerConfig, all| {
        let pool = pool.clone();
        async move {
            graphpg_worker::changes::sync(&pool, &config, all)
                .await
                .unwrap()
        }
    };
    let run = async |sql: String| {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
    };
    let count = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM pg_trigger WHERE tgrelid = to_regclass($1)")
            .bind(&table)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert!(sync(config.clone(), true).await["later"].contains("there is no table"));
    run(format!("CREATE TABLE {table} (id int)")).await;
    assert!(sync(config.clone(), false).await.is_empty());
    assert_eq!(count().await, 3);
    run(format!("DROP TABLE {table}; CREATE TABLE {table} (id int)")).await;
    assert!(sync(config.clone(), false).await.is_empty());
    assert_eq!(count().await, 3);
    // Gone from the configuration: dropped when a worker starts
    let mut without = config;
    without.worker.targets.clear();
    sync(without.clone(), false).await;
    assert_eq!(count().await, 3);
    sync(without, true).await;
    assert_eq!(count().await, 0);
    run(format!("DROP TABLE {table}; DROP SCHEMA {schema} CASCADE")).await;
}

/// What an OTLP collector, and the API that a step calls, were sent.
#[derive(Clone, Default)]
struct Collected {
    signals: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    called: Arc<Mutex<Option<String>>>,
}

impl Collected {
    fn has(&self, signal: &str, part: &[u8]) -> bool {
        let signals = self.signals.lock().unwrap();
        signals
            .get(signal)
            .is_some_and(|body| body.windows(part.len()).any(|bytes| bytes == part))
    }
}

/// The program itself, since its exporters are set up before the runtime: a run is a trace that
/// links to the request's, and what the run does carries it on.
#[tokio::test]
async fn runs_are_exported_as_traces_that_link_to_their_request() {
    const REQUEST: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let pool = connect_and_setup().await;
    let collected = Collected::default();
    let app = Router::new()
        .route(
            "/v1/{signal}",
            post(
                |State(seen): State<Collected>,
                 axum::extract::Path(signal): axum::extract::Path<String>,
                 body: axum::body::Bytes| async move {
                    let mut signals = seen.signals.lock().unwrap();
                    signals.entry(signal).or_default().extend_from_slice(&body);
                },
            ),
        )
        .route(
            "/call",
            get(
                |State(seen): State<Collected>, headers: HeaderMap| async move {
                    let trace = headers.get("traceparent").map(|v| v.to_str().unwrap());
                    *seen.called.lock().unwrap() = trace.map(str::to_string);
                    "{}"
                },
            ),
        )
        .with_state(collected.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (queue, schema, addr) = (unique("q_trace"), unique("trace_worker"), free_addr());
    let path = std::env::temp_dir().join(format!("{queue}.yaml"));
    let yaml = format!(
        r#"
worker:
  schema: {schema}
  poll_interval: 100ms
  queues: {{ {queue}: {{}} }}
  targets:
    traced:
      kind: workflow
      queue: {queue}
      steps:
        - {{ name: call_it, kind: http, method: GET, url: "{mock}/call" }}
        - {{ name: nap, kind: delay, for: 300ms }}
        - name: write_it
          kind: sql
          rows: true
          statement: SELECT current_setting('request.traceparent') AS trace, current_setting('request.id') AS id
        - {{ name: add_more, kind: enqueue, target: child, payloads: "[{{}}]" }}
    child: {{ kind: workflow, queue: {queue}, steps: [ {{ name: a, kind: map, expression: "1" }} ] }}
    broken: {{ kind: workflow, queue: {queue}, steps: [ {{ name: a, kind: map, expression: "error(1)" }} ] }}
board: {{ listen: "{addr}" }}
telemetry:
  logs: {{ level: info }}
  traces: {{ url: "https://traces.test/{{trace_id}}" }}
  otlp: {{ endpoint: "{mock}", interval: 200ms }}
"#
    );
    std::fs::write(&path, yaml).unwrap();
    let mut worker = tokio::process::Command::new(env!("CARGO_BIN_EXE_graphpg-worker"))
        .args(["--config", path.to_str().unwrap()])
        .env("DATABASE_URL", db_url())
        .env_remove("RUST_LOG")
        .env_remove("BOARD_USERNAME")
        .env_remove("BOARD_PASSWORD")
        .kill_on_drop(true)
        .spawn()
        .expect("the program starts");
    let api = format!("http://{addr}/api/v1/graphpg");
    let http = reqwest::Client::new();
    let mut ready = false;
    for _ in 0..100 {
        let answer = http.get(format!("http://{addr}/ready")).send().await;
        ready = answer.is_ok_and(|answer| answer.status().is_success());
        if ready {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "the worker is ready");

    // Added in a transaction of a request
    let id: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT \"{schema}\".enqueue($1, 'traced') FROM (SELECT set_config('request.traceparent', $2, true) OFFSET 0) t"
    )))
    .bind(&queue)
    .bind(REQUEST)
    .fetch_one(&pool)
    .await
    .unwrap();
    let ended = async |id: &str, status: &str| {
        let mut job = Value::Null;
        for _ in 0..100 {
            job = get_json(format!("{api}/jobs/{id}")).await;
            if job["status"] == status {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(job["status"], status, "{job}");
        job
    };
    let job = ended(&id, "Done").await;
    let trace = job["trace"]["id"].as_str().expect("a trace").to_string();
    let request = "4bf92f3577b34da6a3ce929d0e0e4736";
    assert_ne!(trace, request, "a trace of its own");
    assert_eq!(
        job["trace"]["url"],
        format!("https://traces.test/{trace}").as_str()
    );
    assert_eq!(job["origin_trace"]["id"], request);

    // The step after the wait is of another try, and still of the same trace
    let called = collected.called.lock().unwrap().clone().expect("a trace");
    assert_eq!(called[3..35], trace);
    let wrote = &step(&job, "write_it")["output"][0];
    assert_eq!(wrote["trace"].as_str().unwrap()[3..35], trace);
    assert_eq!(wrote["id"], id.as_str());
    // The job it added has its own trace, which links to this one
    let jobs = get_json(format!("{api}/jobs?queue={queue}")).await;
    let jobs = jobs["jobs"].as_array().unwrap().iter();
    let child = jobs
        .filter(|job| job["target"] == "child")
        .collect::<Vec<_>>();
    let child = ended(child[0]["id"].as_str().unwrap(), "Done").await;
    assert_eq!(child["origin_trace"]["id"], trace.as_str());
    assert_ne!(child["trace"]["id"], trace.as_str());

    // Its log lines have the trace
    let failed: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT \"{schema}\".enqueue($1, 'broken')"
    )))
    .bind(&queue)
    .fetch_one(&pool)
    .await
    .unwrap();
    let bytes = |id: &str| -> Vec<u8> {
        (0..id.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&id[at..at + 2], 16).unwrap())
            .collect()
    };
    let failed = ended(&failed, "Killed").await["trace"]["id"].clone();
    let failed = bytes(failed.as_str().expect("a trace"));
    let wanted: [(&str, Vec<u8>); 10] = [
        ("logs", b"job aborted".to_vec()),
        ("logs", failed),
        ("traces", b"run traced".to_vec()),
        ("traces", b"call_it".to_vec()),
        ("traces", b"write_it".to_vec()),
        ("traces", bytes(&trace)),
        ("traces", bytes(request)),
        ("metrics", b"graphpg_worker.jobs".to_vec()),
        ("metrics", b"graphpg_worker.queue.depth".to_vec()),
        ("traces", b"graphpg-worker".to_vec()),
    ];
    let mut missing = Vec::new();
    for _ in 0..100 {
        missing = wanted
            .iter()
            .filter(|(signal, part)| !collected.has(signal, part))
            .map(|(signal, part)| format!("{signal}: {}", String::from_utf8_lossy(part)))
            .collect();
        if missing.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(missing.is_empty(), "{missing:?}");
    worker.kill().await.unwrap();
    let _ = std::fs::remove_file(path);
    sqlx::raw_sql(AssertSqlSafe(format!("DROP SCHEMA \"{schema}\" CASCADE")))
        .execute(&pool)
        .await
        .unwrap();
}

/// Steps with `run_as: user` reach what Row-Level Security lets the user see, and nothing else.
#[tokio::test]
async fn steps_have_the_rights_of_the_user() {
    let files = Files::default();
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = seen.clone();
    let pool = connect_and_setup().await;
    let db = pool.clone();
    let router = Router::new()
        .route(
            "/graphql",
            post(move |headers: HeaderMap| async move {
                let text = |name: &str| {
                    let value = headers.get(name).map(|v| v.to_str().unwrap().to_string());
                    value.unwrap_or_default()
                };
                let request = (text("authorization"), text("x-graphpg-run"));
                // As graphpg does, which finds the user however early in the run it asks
                if !request.1.is_empty() {
                    let sql = "SELECT graphpg_worker.run_session($1) ->> 'user'";
                    let user: Option<String> = sqlx::query_scalar(sql)
                        .bind(&request.1)
                        .fetch_one(&db)
                        .await
                        .unwrap();
                    assert_eq!(user.as_deref(), Some("alice"));
                }
                requests.lock().unwrap().push(request);
                Json(json!({ "data": { "ok": true } }))
            }),
        )
        .route(
            "/token",
            post(|headers: HeaderMap, body: String| async move {
                assert!(headers["authorization"]
                    .to_str()
                    .unwrap()
                    .starts_with("Basic "));
                assert_eq!(body, "grant_type=client_credentials&scope=openid");
                Json(json!({ "access_token": "own-token", "expires_in": 3600 }))
            }),
        )
        .route("/pages/{user}/{file}", get(|| async { "a page" }))
        .fallback(storage)
        .with_state(files.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let mails = Arc::new(Mutex::new(Vec::new()));
    let smtp = mail_server(mails.clone()).await;

    let (schema, role) = (unique("own"), unique("app_user"));
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA {schema};
         CREATE ROLE {role} NOLOGIN;
         CREATE FUNCTION {schema}.me() RETURNS text LANGUAGE sql STABLE
             AS $$ SELECT current_setting('request.jwt.claims', true)::jsonb ->> 'sub' $$;
         CREATE TABLE {schema}.notes (id int PRIMARY KEY, owner text, body text);
         CREATE TABLE {schema}.files (key text, owner text);
         CREATE TABLE {schema}.people (email text, owner text);
         CREATE TABLE {schema}.requests (id int PRIMARY KEY, target text);
         CREATE TABLE {schema}.late (who text);
         CREATE FUNCTION {schema}.note_role() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN UPDATE {schema}.notes SET body = current_user || '' WHERE id = NEW.id; RETURN NULL; END $$;
         INSERT INTO {schema}.notes VALUES (1, 'alice', 'a'), (2, 'bob', 'b');
         INSERT INTO {schema}.files VALUES ('alice/1.txt', 'alice'), ('bob/2.txt', 'bob');
         INSERT INTO {schema}.people VALUES ('ann@example.com', 'alice'), ('ben@example.com', 'bob');
         ALTER TABLE {schema}.notes ENABLE ROW LEVEL SECURITY;
         ALTER TABLE {schema}.files ENABLE ROW LEVEL SECURITY;
         ALTER TABLE {schema}.people ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own ON {schema}.notes USING (owner = {schema}.me());
         CREATE POLICY own ON {schema}.files USING (owner = {schema}.me());
         CREATE POLICY own ON {schema}.people USING (owner = {schema}.me());
         GRANT USAGE ON SCHEMA {schema} TO {role};
         GRANT SELECT, INSERT, UPDATE, DELETE ON {schema}.notes, {schema}.files, {schema}.people, {schema}.requests TO {role};
         CREATE CONSTRAINT TRIGGER late AFTER INSERT ON {schema}.notes DEFERRABLE INITIALLY DEFERRED
             FOR EACH ROW EXECUTE FUNCTION {schema}.note_role();"
    )))
    .execute(&pool)
    .await
    .unwrap();
    {
        let mut files = files.lock().unwrap();
        for key in ["alice/1.txt", "bob/2.txt"] {
            files.insert(
                format!("/docs/{key}"),
                ("text/plain".into(), key.as_bytes().to_vec()),
            );
        }
    }

    let queue = unique("q_user");
    let worker = EditableWorker::start(&format!(
        "  queues: {{ {queue}: {{ retry: {{ max_attempts: 1, backoff: 50ms }} }} }}
  graphql: {{ api: {{ url: 'http://{addr}/graphql', oauth: {{ token_url: 'http://{addr}/token', client_id: worker, client_secret: s, scope: openid }} }} }}
  s3:
    docs: {{ endpoint: 'http://{addr}', bucket: docs, access_key_id: id, secret_access_key: key, access: 'SELECT EXISTS (SELECT 1 FROM {schema}.files WHERE key = $1)' }}
    open: {{ endpoint: 'http://{addr}', bucket: docs, access_key_id: id, secret_access_key: key }}
  http: {{ api: {{ url: 'http://{addr}/pages', access: \"SELECT $2 = 'GET' AND $1 LIKE '%/' || {schema}.me() || '/%'\" }} }}
  smtp: {{ mail: {{ url: 'smtp://{smtp}', from: shop@example.com, access: 'SELECT EXISTS (SELECT 1 FROM {schema}.people WHERE email = $1);' }} }}"
    ))
    .await;

    // Starts `name` as graphpg does for a mutation of `user`: with the role and the claims
    let start = async |name: &str, user: Option<&str>, target: &str| -> String {
        let mut tx = pool.begin().await.unwrap();
        if let Some(user) = user {
            let claims = json!({ "sub": user }).to_string();
            sqlx::query(
                "SELECT set_config('request.jwt.claims', $1, true), set_config('request.user', $2, true),
                        set_config('request.session', '[\"role\", \"request.jwt.claims\"]', true),
                        set_config('role', $3, true)",
            )
            .bind(claims)
            .bind(user)
            .bind(&role)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        let id = rand_id();
        let sql = format!("INSERT INTO {schema}.requests VALUES ($1, $2)");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(target)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        for _ in 0..100 {
            let found: Option<String> = sqlx::query_scalar(
                "SELECT id FROM apalis.jobs WHERE job_type = $1
                 AND convert_from(job, 'UTF8')::jsonb ->> 'target' = $2
                 AND (convert_from(job, 'UTF8')::jsonb #>> '{payload,new,id}')::int = $3",
            )
            .bind(&queue)
            .bind(name)
            .bind(id)
            .fetch_optional(&pool)
            .await
            .unwrap();
            if let Some(found) = found {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no run of {name}");
    };
    // A workflow of its own that starts on `requests`; the others stop doing so
    let save = async |steps: &str| -> String {
        let name = unique("as_user");
        let yaml = format!(
            "queue: {queue}\non_change: {{ table: {schema}.requests, operations: [insert] }}\nrun_as: user\nsteps:\n{steps}"
        );
        worker.save(&name, &yaml).await;
        name
    };

    let all = save(&format!(
        r#"
  - {{ name: notes, kind: sql, rows: true, statement: 'SELECT id, body, current_user::text AS role FROM {schema}.notes' }}
  - {{ name: every, kind: sql, rows: true, run_as: system, statement: 'SELECT id FROM {schema}.notes WHERE id < 3' }}
  - {{ name: foreign, kind: sql, statement: "UPDATE {schema}.notes SET body = 'x' WHERE id = 2" }}
  - {{ name: list, kind: s3, connection: docs, operation: list, key: '""' }}
  - {{ name: file, kind: s3, connection: docs, operation: get, key: '"alice/1.txt"' }}
  - {{ name: page, kind: http, connection: api, method: GET, url: alice/1.txt }}
  - {{ name: api, kind: graphql, query: '{{ ok }}' }}
  - {{ name: api_system, kind: graphql, run_as: system, query: '{{ ok }}' }}
  - {{ name: mail, kind: email, to: '"Ann <ann@example.com>"', subject: Hi, text: Hi }}
  - {{ name: add, kind: sql, statement: "INSERT INTO {schema}.notes VALUES (10, 'alice', 'new')" }}
"#
    ))
    .await;
    let id = start(&all, Some("alice"), "").await;
    let job = worker.finished(&id).await;
    assert_eq!(job["status"], "Done", "{job}");
    let output = |name: &str| step(&job, name)["output"].clone();
    assert_eq!(
        output("notes"),
        json!([{ "id": 1, "body": "a", "role": role }])
    );
    assert_eq!(output("every"), json!([{ "id": 1 }, { "id": 2 }]));
    assert_eq!(output("foreign"), json!({ "affected": 0 }));
    let objects = output("list")["objects"].clone();
    assert_eq!(objects.as_array().unwrap().len(), 1, "{objects}");
    assert_eq!(objects[0]["key"], "alice/1.txt");
    assert_eq!(output("file")["size"], 11);
    assert_eq!(output("page")["body"], "a page");
    assert_eq!(mails.lock().unwrap().len(), 1);
    assert_eq!(
        *seen.lock().unwrap(),
        [
            ("GraphpgRun own-token".to_string(), id.clone()),
            ("Bearer own-token".to_string(), String::new())
        ]
    );
    // A trigger that was put off to the commit had the rights of the user too
    let late = format!("SELECT body FROM {schema}.notes WHERE id = 10");
    let late: String = sqlx::query_scalar(sqlx::AssertSqlSafe(late))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(late, role);

    // The claims are for graphpg and only while the run runs, and not for the job page
    let session = "SELECT graphpg_worker.run_session($1)";
    let over: Option<Value> = sqlx::query_scalar(session)
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(over, None);
    assert!(!job.to_string().contains("request.jwt.claims"), "{job}");
    // Once the run is done, only who it was stays
    let stored = async |id: &str| -> Value {
        let sql =
            "SELECT convert_from(job, 'UTF8')::jsonb -> 'session' FROM apalis.jobs WHERE id = $1";
        sqlx::query_scalar(sql)
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let kept = stored(&id).await;
    assert_eq!(
        (&kept["user"], &kept["settings"]),
        (&json!("alice"), &json!([]))
    );
    let public: bool = sqlx::query_scalar(
        "SELECT has_function_privilege($1, 'graphpg_worker.run_session(text)', 'EXECUTE')",
    )
    .bind(&role)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!public);
    worker
        .send("DELETE", &format!("workflows/{all}"), json!({}))
        .await;

    // Nothing of someone else, whichever way
    let denied = [
        ("{ name: s, kind: s3, connection: docs, operation: get, key: '\"bob/2.txt\"' }", "no access"),
        ("{ name: s, kind: s3, connection: docs, operation: get, key: '\"alice/../bob/2.txt\"', run_as: system }", "`.` or `..`"),
        ("{ name: s, kind: s3, connection: docs, operation: put, key: '\"bob/2.txt\"', content: '\"x\"' }", "no access"),
        ("{ name: s, kind: s3, connection: docs, operation: delete, key: '\"bob/2.txt\"' }", "no access"),
        ("{ name: s, kind: s3, connection: docs, operation: presign, key: '\"bob/2.txt\"' }", "no access"),
        ("{ name: s, kind: email, to: '\"ann@example.com, ben@example.com\"', subject: Hi, text: Hi }", "no access"),
        ("{ name: s, kind: email, to: '\"ann@example.com\"', cc: '\"ben@example.com\"', subject: Hi, text: Hi }", "no access"),
        ("{ name: s, kind: http, connection: api, method: GET, url: bob/2.txt }", "no access"),
        ("{ name: s, kind: http, connection: api, method: PUT, url: alice/1.txt }", "no access"),
    ];
    for (step_yaml, why) in denied {
        let name = save(&format!("  - {step_yaml}")).await;
        let job = worker
            .finished(&start(&name, Some("alice"), "").await)
            .await;
        assert_eq!(job["status"], "Killed", "{step_yaml}: {job}");
        // It can be run again as the user, until the request is too long ago
        let id = job["id"].as_str().unwrap();
        assert_ne!(stored(id).await["settings"], json!([]));
        let forget = async |age: &str| {
            let sql = "SELECT graphpg_worker.forget_users($1::interval)";
            sqlx::query(sql).bind(age).execute(&pool).await.unwrap();
        };
        forget("1 day").await;
        assert_ne!(stored(id).await["settings"], json!([]));
        sqlx::query(
            "UPDATE apalis.jobs SET job = convert_to(jsonb_set(convert_from(job, 'UTF8')::jsonb,
                 '{session,at}', to_jsonb(now() - interval '2 days'))::text, 'UTF8') WHERE id = $1",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        forget("1 day").await;
        let kept = stored(id).await;
        assert_eq!(
            (&kept["user"], &kept["settings"]),
            (&json!("alice"), &json!([]))
        );
        let error = step(&job, "s")["error"].as_str().unwrap().to_string();
        assert!(error.contains(why), "{step_yaml}: {error}");
        worker
            .send("DELETE", &format!("workflows/{name}"), json!({}))
            .await;
    }
    assert_eq!(mails.lock().unwrap().len(), 1, "no further email");
    assert_eq!(files.lock().unwrap().len(), 2, "the files are as they were");

    // Without a user it does not run with other rights, whoever starts it
    let name = save(&format!(
        "  - {{ name: s, kind: sql, rows: true, statement: 'SELECT id FROM {schema}.notes' }}"
    ))
    .await;
    for id in [
        start(&name, None, "").await,
        worker.run(&name, json!({})).await,
    ] {
        let job = worker.finished(&id).await;
        assert_eq!(job["status"], "Killed", "{job}");
        let error = step(&job, "s")["error"].as_str().unwrap().to_string();
        assert!(error.contains("no signed-in user"), "{error}");
    }
    worker
        .send("DELETE", &format!("workflows/{name}"), json!({}))
        .await;

    // A job that a step adds belongs to the same user, if the step does
    let child = unique("child");
    let yaml = format!("queue: {queue}\nrun_as: user\nsteps: [{{ name: s, kind: sql, rows: true, statement: 'SELECT id FROM {schema}.notes ORDER BY id' }}]");
    worker.save(&child, &yaml).await;
    for (run_as, status) in [("user", "Done"), ("system", "Killed")] {
        let parent = save(&format!(
            "  - {{ name: s, kind: enqueue, run_as: {run_as}, target: {child}, payloads: '{{from: \"{run_as}\"}}' }}"
        ))
        .await;
        worker
            .finished(&start(&parent, Some("bob"), "").await)
            .await;
        let id: String = sqlx::query_scalar(
            "SELECT id FROM apalis.jobs WHERE job_type = $1
             AND convert_from(job, 'UTF8')::jsonb #>> '{payload,from}' = $2",
        )
        .bind(&queue)
        .bind(run_as)
        .fetch_one(&pool)
        .await
        .unwrap();
        let job = worker.finished(&id).await;
        assert_eq!(job["status"], status, "{job}");
        if status == "Done" {
            assert_eq!(step(&job, "s")["output"], json!([{ "id": 2 }]));
        }
        worker
            .send("DELETE", &format!("workflows/{parent}"), json!({}))
            .await;
    }

    // What cannot work is said when it is saved
    let problems = async |yaml: String| -> String {
        let body = reqwest::Client::new()
            .put(format!("{}/workflows/{}", worker.base, unique("bad")))
            .header("content-type", "application/yaml")
            .body(yaml)
            .send()
            .await
            .unwrap();
        assert_eq!(body.status(), 422);
        body.text().await.unwrap()
    };
    for (step, why) in [
        (
            "kind: s3, connection: open, operation: list, key: '\"\"'",
            "needs an `access` query",
        ),
        (
            "kind: http, method: GET, url: 'https://example.com'",
            "needs a `connection`",
        ),
        (
            "kind: sql, statement: SELECT 1, role: postgres",
            "is that of the user",
        ),
    ] {
        let yaml = format!("queue: {queue}\nrun_as: user\nsteps: [{{ name: s, {step} }}]");
        let answer = problems(yaml).await;
        assert!(answer.contains(why), "{answer}");
    }
    let yaml = format!("queue: {queue}\nrun_as: user\nschedule: {{ cron: '0 3 * * *' }}\nsteps: [{{ name: s, kind: sql, statement: SELECT 1 }}]");
    assert!(problems(yaml).await.contains("without a user"));

    worker.stop().await;
    let clean = format!("DROP SCHEMA {schema} CASCADE; DROP ROLE {role};");
    sqlx::raw_sql(sqlx::AssertSqlSafe(clean))
        .execute(&pool)
        .await
        .unwrap();
}

fn rand_id() -> i32 {
    (Uuid::now_v7().as_u128() & 0x3fff_ffff) as i32
}

/// Secrets and data stay with the server they were sent to.
#[tokio::test]
async fn requests_do_not_follow_to_another_server() {
    use axum::response::Redirect;
    let serve = async |app: Router| -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    };
    let seen: Arc<Mutex<Vec<HeaderMap>>> = Arc::default();
    let log = seen.clone();
    let any = move |headers: HeaderMap| async move {
        log.lock().unwrap().push(headers);
        Json("elsewhere")
    };
    let elsewhere = serve(Router::new().route("/", axum::routing::any(any))).await;
    let to = format!("{elsewhere}/?token=secret");
    let moved = move || async move { Redirect::temporary(&to) };
    let base = serve(
        Router::new()
            .route("/moved", axum::routing::any(moved))
            .route(
                "/same",
                axum::routing::any(|| async { Redirect::temporary("/here") }),
            )
            .route("/here", axum::routing::any(|| async { Json("here") })),
    )
    .await;

    let queue = unique("q_moved");
    let worker = EditableWorker::start(&format!(
        "  queues: {{ {queue}: {{ retry: {{ max_attempts: 1, backoff: 50ms }} }} }}
  targets:
    {queue}_same: {{ kind: http, queue: {queue}, url: '{base}/same' }}
    {queue}_moved: {{ kind: http, queue: {queue}, url: '{base}/moved', headers: {{ x-api-key: k }} }}
  http: {{ api: {{ url: '{base}', headers: {{ x-api-key: k }} }} }}"
    ))
    .await;
    for (target, status) in [("same", "Done"), ("moved", "Killed")] {
        let id: String = sqlx::query_scalar("SELECT graphpg_worker.enqueue($1, $2)")
            .bind(&queue)
            .bind(format!("{queue}_{target}"))
            .fetch_one(&worker.pool)
            .await
            .unwrap();
        let job = worker.finished(&id).await;
        assert_eq!(job["status"], status, "{job}");
        if status == "Killed" {
            let text = job.to_string();
            assert!(
                text.contains(&elsewhere) && !text.contains("secret"),
                "{text}"
            );
        }
    }
    for (step_yaml, body) in [
        (
            "connection: api, method: GET, url: same".to_string(),
            Some("here"),
        ),
        ("connection: api, method: GET, url: moved".to_string(), None),
        (
            format!("method: GET, url: '{base}/moved', headers: {{ x-api-key: k }}"),
            None,
        ),
        (
            format!("method: POST, url: '{base}/moved', body: '\"data\"'"),
            None,
        ),
        // Nothing in it is secret: such as a file that is kept elsewhere
        (
            format!("method: GET, url: '{base}/moved'"),
            Some("elsewhere"),
        ),
    ] {
        let name = unique("moved");
        let yaml = format!("queue: {queue}\nsteps: [{{ name: s, kind: http, {step_yaml} }}]");
        worker.save(&name, &yaml).await;
        let job = worker.finished(&worker.run(&name, json!({})).await).await;
        match body {
            Some(body) => assert_eq!(step(&job, "s")["output"]["body"], body, "{job}"),
            None => {
                let error = step(&job, "s")["error"].as_str().unwrap().to_string();
                assert!(
                    error.contains(&elsewhere) && !error.contains("secret"),
                    "{error}"
                );
            }
        }
        worker
            .send("DELETE", &format!("workflows/{name}"), json!({}))
            .await;
    }
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].contains_key("referer"));
    worker.stop().await;
}

async fn job_row(pool: &PgPool, id: &str) -> (String, i32, String) {
    let row = sqlx::query(
        "SELECT status, attempts, coalesce(last_result::text, '') AS result FROM apalis.jobs WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("job");
    (row.get("status"), row.get("attempts"), row.get("result"))
}

async fn enqueue(worker: &EditableWorker, queue: &str, target: &str, priority: i32) -> String {
    let (run_at, payload) = (Utc::now(), json!({}));
    let pool = &worker.pool;
    enqueue_job(
        pool,
        "graphpg_worker",
        queue,
        target,
        &payload,
        run_at,
        None,
        priority,
        10,
    )
    .await
    .expect("enqueue")
}

/// A job that takes longer than the timeout of its queue fails like any other: it is tried again
/// after the backoff, counts in the metrics, and is dead after the last try.
#[tokio::test]
async fn jobs_that_time_out_are_tried_again() {
    let (queue, target) = (unique("q_timeout"), unique("slow"));
    let worker = EditableWorker::start(&format!(
        "  queues: {{ {queue}: {{ timeout: 300ms, retry: {{ max_attempts: 2, backoff: 1s, jitter: false }} }} }}
  targets: {{ {target}: {{ kind: sql, queue: {queue}, statement: 'SELECT pg_sleep(20)' }} }}"
    ))
    .await;
    let id = enqueue(&worker, &queue, &target, 0).await;

    let first = worker.job(&id, |job| job["attempts"] == 1).await;
    assert_eq!(first["status"], "Failed", "{first}");
    let wait = first["run_at"].as_str().unwrap();
    let wait = chrono::DateTime::parse_from_rfc3339(wait).unwrap();
    assert!(wait.with_timezone(&Utc) > Utc::now(), "no backoff: {first}");

    let job = worker.finished(&id).await;
    assert_eq!(
        (&job["status"], &job["attempts"]),
        (&json!("Killed"), &json!(2)),
        "{job}"
    );
    let (_, _, result) = job_row(&worker.pool, &id).await;
    assert!(result.contains("300ms"), "{result}");

    let metrics = reqwest::get(worker.base.replace("/api/v1/graphpg", "/metrics"));
    let metrics = metrics.await.unwrap().text().await.unwrap();
    for outcome in ["retry", "dead"] {
        let line = format!("{{queue=\"{queue}\",target=\"{target}\",outcome=\"{outcome}\"}} 1");
        assert!(metrics.contains(&line), "no {outcome} in {metrics}");
    }
    // The statement does not go on without the job
    let mut running = 1i64;
    for _ in 0..40 {
        running = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE query = 'SELECT pg_sleep(20)' AND state = 'active'",
        )
        .fetch_one(&worker.pool)
        .await
        .unwrap();
        if running == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(running, 0);
    worker.stop().await;
}

/// A worker takes no more jobs than it has free slots for: the others stay for other workers, and
/// for more urgent jobs.
#[tokio::test]
async fn workers_leave_jobs_they_cannot_run_yet() {
    let (queue, target) = (unique("q_fair"), unique("nap"));
    let config = format!(
        "  queues: {{ {queue}: {{ concurrency: 2, batch_size: 50 }} }}
  targets: {{ {target}: {{ kind: sql, queue: {queue}, statement: 'SELECT pg_sleep(0.7)' }} }}"
    );
    let worker = EditableWorker::start(&config).await;
    sqlx::query("SELECT graphpg_worker.enqueue($1, $2) FROM generate_series(1, 8)")
        .bind(&queue)
        .bind(&target)
        .execute(&worker.pool)
        .await
        .unwrap();
    let taken =
        "SELECT count(*) FROM apalis.jobs WHERE job_type = $1 AND status IN ('Queued', 'Running')";
    let mut most = 0i64;
    for _ in 0..20 {
        let now: i64 = sqlx::query_scalar(taken)
            .bind(&queue)
            .fetch_one(&worker.pool)
            .await
            .unwrap();
        most = most.max(now);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(most, 2);

    // An urgent job is next, before those that were there first
    let urgent = enqueue(&worker, &queue, &target, 10).await;
    let job = worker.finished(&urgent).await;
    assert_eq!(job["status"], "Done", "{job}");
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM apalis.jobs WHERE job_type = $1 AND status = 'Pending'",
    )
    .bind(&queue)
    .fetch_one(&worker.pool)
    .await
    .unwrap();
    assert!(pending > 0, "the urgent job came last");

    // A second worker shares the work
    let second = EditableWorker::start(&config).await;
    let mut workers = 0i64;
    for _ in 0..100 {
        workers = sqlx::query_scalar(
            "SELECT count(DISTINCT lock_by) FROM apalis.jobs WHERE job_type = $1",
        )
        .bind(&queue)
        .fetch_one(&worker.pool)
        .await
        .unwrap();
        if workers == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(workers, 2);
    second.stop().await;
    worker.stop().await;
}

/// With `worker.encryption`, neither payloads nor results can be read in the database.
#[tokio::test]
async fn payloads_and_results_are_encrypted() {
    let (queue, name) = (unique("q_seal"), unique("secret"));
    let config = |keys: &str| {
        format!(
            "  encryption: {{ keys: [{keys}] }}
  queues: {{ {queue}: {{ retry: {{ max_attempts: 2, backoff: 50ms, max_backoff: 50ms }} }} }}"
        )
    };
    let (old, new) = (
        "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
        "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=",
    );
    let worker = EditableWorker::start(&config(old)).await;
    let steps = "steps:
  - { name: hello, kind: map, expression: '\"hello \" + .payload.name' }
  - { name: answer, kind: wait, signal: '\"seal:\" + .payload.id' }
  - { name: end, kind: map, expression: '.steps.hello + \" \" + .steps.answer.payload.word' }
  - { name: write, kind: sql, statement: \"SELECT $1->>'end' AS text\", params: '{ end: .steps.end }', rows: true }";
    worker
        .save(&name, &format!("queue: {queue}\n{steps}"))
        .await;

    // Of the API, and of SQL, which has no key: one that starts, and one that waits
    let payload = |id: &str| json!({ "id": format!("{queue}:{id}"), "name": "Ann-Secret" });
    let by_api = worker.run(&name, payload("api")).await;
    let add = |id: &str, after: &str| {
        let sql = "SELECT graphpg_worker.enqueue($1, $2, $3, now() + $4::interval)";
        sqlx::query_scalar::<_, String>(sql)
            .bind(queue.clone())
            .bind(name.clone())
            .bind(payload(id))
            .bind(after.to_string())
            .fetch_one(&worker.pool)
    };
    let by_sql = add("sql", "0").await.unwrap();
    for id in [&by_api, &by_sql] {
        worker.job(id, |job| job["waiting"] == true).await;
    }
    let readable = |id: String| {
        let sql = "SELECT concat(convert_from(j.job, 'UTF8'),
                (SELECT string_agg(s.output::text, ' ') FROM graphpg_worker.workflow_steps s WHERE s.job_id = j.id),
                (SELECT string_agg(w.payload::text, ' ') FROM graphpg_worker.workflow_waits w WHERE w.job_id = j.id))
             FROM apalis.jobs j WHERE id = $1";
        sqlx::query_scalar::<_, String>(sql)
            .bind(id)
            .fetch_one(&worker.pool)
    };
    for (id, signal) in [(&by_api, "api"), (&by_sql, "sql")] {
        let body = json!({ "payload": { "word": "Word-Secret" } });
        let path = format!("signals/{queue}:{signal}").replace("signals/", "signals/seal:");
        assert_eq!(worker.send("POST", &path, body).await.1["runs"], 1);
        let job = worker.finished(id).await;
        assert_eq!(job["status"], "Done", "{job}");
        assert_eq!(job["payload"], "(encrypted)", "{job}");
        assert_eq!(step(&job, "write")["output"], "(encrypted)", "{job}");
        let text = readable(id.clone()).await.unwrap();
        assert!(
            text.contains("$sealed") && !text.contains("Secret"),
            "{text}"
        );
        assert!(text.contains(&name), "the target stays readable: {text}");
    }
    worker.stop().await;

    // The next worker has a new key too: it seals what waits, and opens what is there
    let waiting = sqlx::query_scalar::<_, String>(
        "SELECT graphpg_worker.enqueue($1, $2, $3, now() + interval '1 hour')",
    )
    .bind(&queue)
    .bind(&name)
    .bind(payload("later"))
    .fetch_one(&connect_and_setup().await)
    .await
    .unwrap();
    let worker = EditableWorker::start(&config(&format!("{new}, {old}"))).await;
    worker
        .job(&waiting, |job| job["payload"] == "(encrypted)")
        .await;
    let output: Value = sqlx::query_scalar(
        "SELECT output FROM graphpg_worker.workflow_steps WHERE job_id = $1 AND step = 'end'",
    )
    .bind(&by_api)
    .fetch_one(&worker.pool)
    .await
    .unwrap();
    let config = |keys: &[&str]| graphpg_worker::config::EncryptionConfig {
        keys: keys.iter().map(|key| key.to_string()).collect(),
        seal: true,
    };
    let sealer = |keys: &[&str]| graphpg_worker::sealing::Sealer::new(Some(&config(keys))).unwrap();
    assert_eq!(
        sealer(&[new, old]).open(output.clone()).unwrap(),
        "hello Ann-Secret Word-Secret"
    );
    assert!(sealer(&[new]).open(output).is_err());
    worker.stop().await;
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Greet {
    name: String,
}

impl Job for Greet {
    const TARGET: &'static str = "greet";
}

/// Jobs can be functions of a program that has the worker as a library.
#[tokio::test]
async fn jobs_written_in_rust() {
    let pool = connect_and_setup().await;
    let queue = unique("q_rust");
    let mut config = graphpg_worker::config::load_from_str(&format!(
        "worker:
  poll_interval: 100ms
  encryption: {{ keys: [AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=] }}
  queues: {{ {queue}: {{ timeout: 1s, retry: {{ max_attempts: 3, backoff: 50ms }} }} }}
  targets: {{ greet: {{ kind: rust, queue: {queue} }} }}
telemetry: {{ logs: {{ store: {{ enabled: false }} }} }}"
    ))
    .unwrap();
    config.board.listen = free_addr();

    // Neither without the function nor without the target
    let run = |config: &WorkerConfig, handlers| {
        run_with_handlers(pool.clone(), config.clone(), Mode::Dev, handlers, async {})
    };
    let err = run(&config, Handlers::new()).await.unwrap_err();
    assert!(err.to_string().contains("no handler"), "{err}");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let note = seen.clone();
    let handlers = Handlers::new().handle(move |job: Greet, run: Run| {
        let note = note.clone();
        async move {
            note.lock().unwrap().push((job.name.clone(), run.attempt));
            match (job.name.as_str(), run.attempt) {
                ("flaky", 1) => Err("x".parse::<i32>().unwrap_err())?,
                ("bad", _) => return Err(JobError::abort("no such person")),
                ("crash", _) => panic!("it broke"),
                _ => {}
            }
            Ok(())
        }
    });
    let mut other = config.clone();
    other.worker.targets.clear();
    let err = run(&other, handlers.clone()).await.unwrap_err();
    assert!(err.to_string().contains("kind: rust"), "{err}");

    let jobs = Jobs::new(&config);
    let mut ids = Vec::new();
    for name in ["Ann", "flaky", "bad", "crash"] {
        let job = Greet { name: name.into() };
        ids.push(jobs.add(&job).enqueue(&pool).await.unwrap());
    }
    // Only with the transaction
    let mut tx = pool.begin().await.unwrap();
    let job = Greet {
        name: "nobody".into(),
    };
    let gone = jobs.add(&job).priority(5).enqueue(&mut *tx).await.unwrap();
    tx.rollback().await.unwrap();
    // Not what the function takes
    let empty = json!({});
    let wrong = enqueue_job(
        &pool,
        "graphpg_worker",
        &queue,
        "greet",
        &empty,
        Utc::now(),
        None,
        0,
        3,
    );
    ids.push(wrong.await.unwrap());

    let (stop, stopped) = oneshot::channel::<()>();
    let worker = tokio::spawn(run_with_handlers(
        pool.clone(),
        config,
        Mode::Dev,
        handlers,
        async move {
            let _ = stopped.await;
        },
    ));
    for (id, status, attempts, error) in [
        (&ids[0], "Done", 1, ""),
        (&ids[1], "Done", 2, ""),
        (&ids[2], "Killed", 1, "no such person"),
        (&ids[3], "Killed", 1, "it broke"),
        (&ids[4], "Killed", 1, "missing field"),
    ] {
        let mut row = job_row(&pool, id).await;
        for _ in 0..100 {
            if ["Done", "Killed"].contains(&row.0.as_str()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            row = job_row(&pool, id).await;
        }
        assert_eq!((row.0.as_str(), row.1), (status, attempts), "{}", row.2);
        assert!(row.2.contains(error), "{}", row.2);
    }
    let there: i64 = sqlx::query_scalar("SELECT count(*) FROM apalis.jobs WHERE id = $1")
        .bind(gone)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(there, 0);
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    let expected = [
        ("Ann", 1),
        ("bad", 1),
        ("crash", 1),
        ("flaky", 1),
        ("flaky", 2),
    ];
    assert_eq!(seen, expected.map(|(name, n)| (name.to_string(), n)));
    let _ = stop.send(());
    worker.await.unwrap().unwrap();
}

/// Results are stored in the background: none may be lost when the worker stops or PostgreSQL
/// fails, as the job would run again.
#[tokio::test]
async fn results_are_stored_whatever_happens() {
    let pool = connect_and_setup().await;
    let queue = unique("q_save");
    let mut config = graphpg_worker::config::load_from_str(&format!(
        "worker:
  poll_interval: 100ms
  queues: {{ {queue}: {{ concurrency: 20, retry: {{ max_attempts: 1 }} }} }}
  targets: {{ greet: {{ kind: rust, queue: {queue} }} }}
telemetry: {{ logs: {{ store: {{ enabled: false }} }} }}"
    ))
    .unwrap();
    let runs = Arc::new(Mutex::new(Vec::new()));
    let start = |mut config: WorkerConfig| {
        config.board.listen = free_addr();
        let runs = runs.clone();
        let handlers = Handlers::new().handle(move |job: Greet, run: Run| {
            runs.lock().unwrap().push(run.job_id);
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                match job.name.as_str() {
                    "nul" => Err(JobError::retry("a\0b")),
                    _ => Ok(()),
                }
            }
        });
        let (stop, stopped) = oneshot::channel::<()>();
        let pool = pool.clone();
        let worker = run_with_handlers(pool, config, Mode::Dev, handlers, async move {
            let _ = stopped.await;
        });
        (stop, tokio::spawn(worker))
    };
    let count = |status: &'static str| {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM apalis.jobs WHERE job_type = $1 AND status = $2",
        )
        .bind(queue.clone())
        .bind(status)
        .fetch_one(&pool)
    };
    let add = |jobs: i32, name: &str| {
        sqlx::query("SELECT graphpg_worker.enqueue($1, 'greet', $2) FROM generate_series(1, $3)")
            .bind(queue.clone())
            .bind(json!({ "name": name }))
            .bind(jobs)
            .execute(&pool)
    };

    // Stops in the middle
    add(400, "Ann").await.unwrap();
    let (stop, worker) = start(config.clone());
    while runs.lock().unwrap().len() < 100 {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let _ = stop.send(());
    worker.await.unwrap().unwrap();
    let ran = runs.lock().unwrap().len() as i64;
    let (done, pending) = (
        count("Done").await.unwrap(),
        count("Pending").await.unwrap(),
    );
    assert!(ran < 400, "it stopped too late to tell");
    assert_eq!((done, pending), (ran, 400 - ran));

    // PostgreSQL refuses to store results for a while
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION {queue}() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'not now' USING ERRCODE = '57P03'; END $$;
         CREATE TRIGGER {queue} BEFORE UPDATE ON apalis.jobs FOR EACH ROW
           WHEN (NEW.job_type = '{queue}' AND NEW.status = 'Done') EXECUTE FUNCTION {queue}();"
    )))
    .execute(&pool)
    .await
    .unwrap();
    config.worker.shutdown_grace = HumanDuration(Duration::from_secs(5));
    let (stop, worker) = start(config);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let refused = count("Done").await.unwrap();
    let sql = format!("DROP FUNCTION {queue} CASCADE");
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(refused, done);

    // Text that PostgreSQL cannot store does not stop the others
    add(1, "nul").await.unwrap();
    add(10, "Ann").await.unwrap();
    for _ in 0..200 {
        if count("Done").await.unwrap() == 410 && count("Killed").await.unwrap() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(count("Done").await.unwrap(), 410);
    assert_eq!(count("Killed").await.unwrap(), 1);
    let _ = stop.send(());
    worker.await.unwrap().unwrap();

    let mut runs = runs.lock().unwrap().clone();
    assert_eq!(runs.len(), 411);
    runs.sort();
    runs.dedup();
    assert_eq!(runs.len(), 411, "jobs ran twice");
}

/// The work of a SQL job and its end are one transaction: if the end cannot be stored, the work is
/// undone, so that trying again does not do it twice.
#[tokio::test]
async fn sql_jobs_do_their_work_once() {
    let (queue, target) = (unique("q_once"), unique("add"));
    let role = unique("clerk");
    let pool = connect_and_setup().await;
    // Also with a role that may not touch the jobs
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {target} (n int);
         CREATE ROLE {role}; GRANT INSERT ON {target} TO {role};
         CREATE FUNCTION {queue}() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'not now' USING ERRCODE = '57P03'; END $$;
         CREATE TRIGGER {queue} BEFORE UPDATE ON apalis.jobs FOR EACH ROW
           WHEN (NEW.job_type = '{queue}' AND NEW.status = 'Done') EXECUTE FUNCTION {queue}();"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let worker = EditableWorker::start(&format!(
        "  queues: {{ {queue}: {{ retry: {{ backoff: 300ms, jitter: false }} }} }}
  targets: {{ {target}: {{ kind: sql, queue: {queue}, role: {role}, statement: 'INSERT INTO {target} VALUES (1)' }} }}"
    ))
    .await;
    let id = enqueue(&worker, &queue, &target, 0).await;
    let job = worker.job(&id, |job| job["status"] == "Failed").await;
    assert!(job["result"].to_string().contains("not now"), "{job}");
    let sql = format!("DROP FUNCTION {queue} CASCADE");
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&pool)
        .await
        .unwrap();
    let job = worker.finished(&id).await;
    assert_eq!(job["status"], "Done", "{job}");
    let sql = format!("SELECT count(*) FROM {target}");
    let rows: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    worker.stop().await;
    let sql = format!("DROP TABLE {target}; DROP ROLE {role}");
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&pool)
        .await
        .unwrap();
}
