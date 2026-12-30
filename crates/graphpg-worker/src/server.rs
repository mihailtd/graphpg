//! Axum HTTP server for `/health`, `/ready`, `/metrics`, the board (UI and APIs).

use crate::api;
use crate::auth::{OidcError, OidcVerifier};
use crate::config::{BoardAuthConfig, WorkerConfig};
use crate::db;
use crate::editor::{self, Editor, SaveWorkflow};
use crate::executor::{JobEnvelope, PauseCache};
use crate::login::{CallbackQuery, Login, PasswordError};
use crate::logs;
use crate::metrics::WorkerMetrics;
use crate::sealing::Sealer;
use crate::store;
use apalis_board::axum::framework::{ApiBuilder, RegisterRoute};
use apalis_board::axum::sse::TracingBroadcaster;
use apalis_postgres::PostgresStorage;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{AppendHeaders, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The queue and cron workers that are down (waiting to start again), which `/ready` reports.
#[derive(Debug, Default)]
pub struct WorkerHealth {
    stopped: Mutex<BTreeSet<String>>,
}

impl WorkerHealth {
    pub fn mark_stopped(&self, worker: &str) {
        self.stopped
            .lock()
            .expect("worker health mutex poisoned")
            .insert(worker.to_string());
    }

    /// Returns whether the worker was marked as stopped.
    pub fn mark_running(&self, worker: &str) -> bool {
        self.stopped
            .lock()
            .expect("worker health mutex poisoned")
            .remove(worker)
    }

    pub fn stopped(&self) -> Vec<String> {
        self.stopped
            .lock()
            .expect("worker health mutex poisoned")
            .iter()
            .cloned()
            .collect()
    }
}

#[derive(Clone)]
struct ServerDeps {
    pool: PgPool,
    metrics: Arc<WorkerMetrics>,
    schema: String,
    config: Arc<WorkerConfig>,
    editor: Arc<Editor>,
    pause_cache: Option<Arc<PauseCache>>,
    health: Arc<WorkerHealth>,
    /// How long after its last heartbeat a worker counts as dead.
    dead_after: Duration,
}

/// Who sent the request, if they signed in with a name.
#[derive(Clone)]
struct BoardUser(Option<String>);

struct BoardAuthState {
    config: BoardAuthConfig,
    oidc: Option<Arc<OidcVerifier>>,
    login: Option<Login>,
}

/// Sent by the board's page with every request. Other sites cannot add it (browsers ask first, and
/// the answer is no), so they cannot act in the name of someone who is signed in.
const PAGE_HEADER: HeaderName = HeaderName::from_static("x-graphpg-board");
const NO_STORE: (HeaderName, HeaderValue) =
    (header::CACHE_CONTROL, HeaderValue::from_static("no-store"));

#[derive(Debug, Deserialize, Default)]
struct ReplayQueueQuery {
    limit: Option<i32>,
}

#[derive(Debug, Deserialize, Default)]
struct PauseBody {
    reason: Option<String>,
}

/// Builds the Axum router serving health probes, Prometheus metrics, and optionally the board.
#[allow(clippy::too_many_arguments)]
pub fn build_router(
    pool: PgPool,
    config: &WorkerConfig,
    metrics: Arc<WorkerMetrics>,
    storages: Vec<(String, PostgresStorage<JobEnvelope>)>,
    broadcaster: Option<Arc<Mutex<TracingBroadcaster>>>,
    board_enabled: bool,
    pause_cache: Option<Arc<PauseCache>>,
    worker_health: Arc<WorkerHealth>,
) -> Router {
    let deps = ServerDeps {
        pool,
        metrics,
        schema: config.worker.schema.clone(),
        config: Arc::new(config.clone()),
        editor: Arc::default(),
        pause_cache,
        health: worker_health,
        dead_after: dead_after(config),
    };

    let mut router = Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .with_state(deps.clone());

    if config.telemetry.metrics.enabled {
        let metrics_path = config.telemetry.metrics.path.clone();
        router = router.route(&metrics_path, get(metrics_handler).with_state(deps.clone()));
    }

    if board_enabled {
        let mut api = ApiBuilder::new(Router::new());
        for (queue, storage) in storages {
            api = api.register(&queue, storage);
        }
        let mut api_router = api.build();
        if let Some(broadcaster) = broadcaster {
            api_router = api_router.layer(Extension(broadcaster));
        }

        let ops_router = Router::new()
            .route("/overview", get(overview_handler))
            .route("/jobs", get(jobs_handler))
            .route("/jobs/{id}", get(job_handler))
            .route("/schedules", get(schedules_handler))
            .route("/workers", get(workers_handler))
            .route("/logs", get(logs_handler))
            .route("/workflows", get(workflows_handler))
            .route(
                "/workflows/{workflow}",
                get(workflow_handler)
                    .put(save_workflow_handler)
                    .delete(delete_workflow_handler),
            )
            .route("/workflows/{workflow}/yaml", get(workflow_yaml_handler))
            .route("/workflows/{workflow}/runs", get(workflow_runs_handler))
            .route("/workflows/{workflow}/run", post(run_workflow_handler))
            .route("/editor", get(editor_handler))
            .route("/editor/check", post(check_workflow_handler))
            .route("/editor/schema/{endpoint}", get(graphql_schema_handler))
            .route("/signals/{key}", post(signal_handler))
            .route("/jobs/{id}/replay", post(replay_job_handler))
            .route("/jobs/{id}/cancel", post(cancel_job_handler))
            .route("/queues/{queue}/replay", post(replay_queue_handler))
            .route("/targets/paused", get(list_paused_targets_handler))
            .route("/targets/{target}/pause", post(pause_target_handler))
            .route("/targets/{target}/resume", post(resume_target_handler))
            .route("/queues/paused", get(list_paused_queues_handler))
            .route("/queues/{queue}/pause", post(pause_queue_handler))
            .route("/queues/{queue}/resume", post(resume_queue_handler))
            .route("/flags/paused", get(list_paused_flags_handler))
            .route("/flags/{flag}/pause", post(pause_flag_handler))
            .route("/flags/{flag}/resume", post(resume_flag_handler))
            .with_state(deps);

        let mut board_router = Router::new()
            .nest("/api/v1/graphpg", ops_router)
            .nest("/api/v1", api_router);
        let mut page_router = Router::new().merge(graphpg_ui::worker_router());

        match config.board.auth.clone().filter(|a| a.is_configured()) {
            Some(auth) => {
                let oidc = auth.oidc.clone().map(|c| Arc::new(OidcVerifier::new(c)));
                let state = Arc::new(BoardAuthState {
                    config: auth,
                    oidc,
                    login: Login::new(&config.board),
                });
                let protect = middleware::from_fn_with_state(state.clone(), board_auth_middleware);
                board_router = board_router.layer(protect.clone());
                page_router = if state.login.is_some() {
                    // The page holds no data, and people need it to sign in
                    page_router.merge(login_router(state))
                } else {
                    page_router
                        .route("/auth/session", get(open_session_handler))
                        .layer(protect)
                };
            }
            None => page_router = page_router.route("/auth/session", get(open_session_handler)),
        }
        let public = config.board.public_url.as_deref().and_then(host_of);
        board_router = board_router
            .merge(page_router)
            .layer(middleware::from_fn_with_state(public, same_site_middleware));

        router = router.merge(board_router);
    }

    router
}

/// How long after its last heartbeat a worker counts as gone.
pub(crate) fn dead_after(config: &WorkerConfig) -> Duration {
    let missed = u32::try_from(config.worker.missed_heartbeats).unwrap_or(u32::MAX);
    config.worker.heartbeat_interval.0.saturating_mul(missed)
}

async fn health() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

async fn ready(State(deps): State<ServerDeps>) -> impl IntoResponse {
    let stopped = deps.health.stopped();
    if !stopped.is_empty() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "error": format!("workers stopped: {}", stopped.join(", ")),
            })),
        );
    }
    match sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(&deps.pool)
        .await
    {
        Ok(_) => (StatusCode::OK, Json(json!({ "status": "ready" }))),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready", "error": err.to_string() })),
        ),
    }
}

async fn metrics_handler(State(deps): State<ServerDeps>) -> Response {
    let body = deps
        .metrics
        .render_prometheus(&deps.pool, &deps.config.worker.schema, deps.dead_after)
        .await;
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )
        .body(Body::from(body))
        .expect("valid metrics response")
}

/// `body` as JSON, or a 500 with the database's error.
fn json_or_error<T: Serialize>(body: Result<T, sqlx::Error>) -> Response {
    match body {
        Ok(body) => Json(body).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn overview_handler(State(deps): State<ServerDeps>) -> Response {
    json_or_error(api::overview(&deps.pool, &deps.config, deps.dead_after).await)
}

async fn jobs_handler(
    Query(query): Query<api::JobsQuery>,
    State(deps): State<ServerDeps>,
) -> Response {
    json_or_error(api::jobs(&deps.pool, &deps.schema, &query).await)
}

async fn job_handler(Path(id): Path<String>, State(deps): State<ServerDeps>) -> Response {
    match api::job_by_id(&deps.pool, &deps.config, &id).await {
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "job not found" })),
        )
            .into_response(),
        job => json_or_error(job),
    }
}

async fn schedules_handler(State(deps): State<ServerDeps>) -> Response {
    json_or_error(api::schedules(&deps.pool, &deps.config).await)
}

async fn workers_handler(State(deps): State<ServerDeps>) -> Response {
    json_or_error(api::workers(&deps.pool, deps.dead_after).await)
}

async fn logs_handler(
    Query(query): Query<logs::LogsQuery>,
    State(deps): State<ServerDeps>,
) -> Response {
    json_or_error(logs::list(&deps.pool, &deps.schema, &query).await)
}

async fn workflows_handler(State(deps): State<ServerDeps>) -> Response {
    json_or_error(api::workflows(&deps.pool, &deps.config).await)
}

#[derive(Debug, Deserialize, Default)]
struct BeforeQuery {
    before: Option<String>,
}

async fn workflow_runs_handler(
    Path(workflow): Path<String>,
    Query(query): Query<BeforeQuery>,
    State(deps): State<ServerDeps>,
) -> Response {
    let before = query.before.as_deref();
    json_or_error(api::workflow_runs(&deps.pool, &deps.schema, &workflow, before).await)
}

/// `body` as JSON, or what is wrong with the request.
fn answer<T: Serialize>(body: Result<T, editor::Error>) -> Response {
    let error = match body {
        Ok(body) => return Json(body).into_response(),
        Err(error) => error,
    };
    let status = match &error {
        editor::Error::NotFound => StatusCode::NOT_FOUND,
        editor::Error::Forbidden(_) => StatusCode::FORBIDDEN,
        editor::Error::Invalid(_) | editor::Error::Problems(_) => StatusCode::UNPROCESSABLE_ENTITY,
        editor::Error::Conflict(_) => StatusCode::CONFLICT,
        editor::Error::Api(_) => StatusCode::BAD_GATEWAY,
        editor::Error::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let mut body = json!({ "error": error.to_string() });
    match error {
        editor::Error::Problems(problems) => body["problems"] = json!(problems),
        editor::Error::Conflict(version) => body["version"] = json!(version),
        _ => {}
    }
    (status, Json(body)).into_response()
}

async fn run_workflow_handler(
    Path(workflow): Path<String>,
    State(deps): State<ServerDeps>,
    Json(run): Json<api::RunWorkflow>,
) -> Response {
    let id = api::run_workflow(&deps.pool, &deps.config, &workflow, &run).await;
    answer(id.map(|id| json!({ "id": id })))
}

#[derive(Debug, Deserialize, Default)]
struct VersionQuery {
    version: Option<i32>,
}

async fn workflow_handler(
    Path(workflow): Path<String>,
    Query(query): Query<VersionQuery>,
    State(deps): State<ServerDeps>,
) -> Response {
    answer(editor::detail(&deps.pool, &deps.config, &workflow, query.version).await)
}

async fn workflow_yaml_handler(
    Path(workflow): Path<String>,
    Query(query): Query<VersionQuery>,
    State(deps): State<ServerDeps>,
) -> Response {
    let yaml = editor::yaml(&deps.pool, &deps.config, &workflow, query.version).await;
    match yaml {
        Ok(yaml) => (
            [(header::CONTENT_TYPE, "application/yaml; charset=utf-8")],
            yaml,
        )
            .into_response(),
        Err(err) => answer::<()>(Err(err)),
    }
}

/// Without a sign-in, a page on the internet could have its own name point to this computer and
/// so get past the browser's rules. Such a request names that host, and workflows can do a lot.
fn may_edit(deps: &ServerDeps, headers: &HeaderMap) -> Result<(), editor::Error> {
    let board = &deps.config.board;
    if board
        .auth
        .as_ref()
        .is_some_and(BoardAuthConfig::is_configured)
    {
        return Ok(());
    }
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .and_then(|host| reqwest::Url::parse(&format!("http://{host}")).ok());
    let host = host.as_ref().and_then(|url| url.host_str());
    let public = board
        .public_url
        .as_deref()
        .and_then(|url| reqwest::Url::parse(url).ok());
    let known = host.is_some_and(|host| {
        host == "localhost"
            || host.ends_with(".localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok()
            || public.as_ref().and_then(|url| url.host_str()) == Some(host)
    });
    if known {
        Ok(())
    } else {
        Err(editor::Error::Forbidden(
            "a board without a sign-in only takes changes at `localhost`, an IP address or `board.public_url`",
        ))
    }
}

/// Saves a workflow: `{definition, version}` of the editor, or a definition in YAML, which
/// replaces whatever there is.
async fn save_workflow_handler(
    Path(workflow): Path<String>,
    State(deps): State<ServerDeps>,
    user: Option<Extension<BoardUser>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(err) = may_edit(&deps, &headers) {
        return answer::<()>(Err(err));
    }
    let kind = headers
        .get(header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .unwrap_or_default();
    // Types that a form of another site cannot send
    let json = kind.starts_with("application/json");
    let yaml = kind.starts_with("application/yaml") || kind.starts_with("application/x-yaml");
    let save = if !json && !yaml {
        Err("send application/json or application/yaml".to_string())
    } else if editor::within_limit(&body) {
        if json {
            Json::from_bytes(&body)
                .map(|Json(save)| save)
                .map_err(|err| err.body_text())
        } else {
            SaveWorkflow::from_yaml(&body)
        }
    } else {
        Err("the definition is too large".to_string())
    };
    let user = user.and_then(|user| user.0 .0);
    let saved = match save {
        Ok(save) => {
            let user = user.as_deref();
            editor::save(&deps.pool, &deps.config, &workflow, save, user).await
        }
        Err(err) => Err(editor::Error::Invalid(err)),
    };
    if let Ok(version) = &saved {
        tracing::info!(%workflow, version, user = user.as_deref(), "a workflow was saved");
    }
    answer(saved.map(|version| json!({ "name": workflow, "version": version })))
}

async fn delete_workflow_handler(
    Path(workflow): Path<String>,
    Query(query): Query<VersionQuery>,
    State(deps): State<ServerDeps>,
    user: Option<Extension<BoardUser>>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = may_edit(&deps, &headers) {
        return answer::<()>(Err(err));
    }
    let deleted = editor::delete(&deps.pool, &deps.config, &workflow, query.version).await;
    if deleted.is_ok() {
        let user = user.and_then(|user| user.0 .0);
        tracing::info!(%workflow, user = user.as_deref(), "a workflow was deleted");
    }
    answer(deleted.map(|()| json!({ "deleted": true })))
}

async fn editor_handler(State(deps): State<ServerDeps>) -> Response {
    answer(editor::options(&deps.pool, &deps.config).await)
}

#[derive(Debug, Deserialize)]
struct CheckBody {
    name: Option<String>,
    definition: serde_json::Value,
}

async fn check_workflow_handler(
    State(deps): State<ServerDeps>,
    Json(body): Json<CheckBody>,
) -> Response {
    let name = body.name.as_deref().unwrap_or_default();
    let problems = editor::check(&deps.pool, &deps.config, name, &body.definition).await;
    answer(problems.map(|(_, problems)| json!({ "problems": problems })))
}

#[derive(Debug, Deserialize, Default)]
struct SchemaQuery {
    #[serde(default)]
    refresh: bool,
}

async fn graphql_schema_handler(
    Path(endpoint): Path<String>,
    Query(query): Query<SchemaQuery>,
    State(deps): State<ServerDeps>,
) -> Response {
    let schema = deps.editor.schema(&deps.config, &endpoint, query.refresh);
    answer(schema.await)
}

#[derive(Debug, Deserialize, Default)]
struct SignalBody {
    #[serde(default)]
    payload: serde_json::Value,
}

async fn signal_handler(
    Path(key): Path<String>,
    State(deps): State<ServerDeps>,
    Json(body): Json<SignalBody>,
) -> Response {
    let payload = Sealer::of(&deps.config).seal(&body.payload);
    let runs = store::signal(&deps.pool, &deps.schema, &key, &payload).await;
    json_or_error(runs.map(|runs| json!({ "runs": runs })))
}

async fn cancel_job_handler(Path(id): Path<String>, State(deps): State<ServerDeps>) -> Response {
    match db::cancel_job_by_id(&deps.pool, &deps.schema, &id).await {
        Ok(false) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "The job runs right now, or is over." })),
        )
            .into_response(),
        cancelled => json_or_error(cancelled.map(|cancelled| json!({ "cancelled": cancelled }))),
    }
}

async fn replay_job_handler(
    Path(id): Path<String>,
    State(deps): State<ServerDeps>,
) -> impl IntoResponse {
    match db::replay_job(&deps.pool, &deps.schema, &id).await {
        Ok(true) => (StatusCode::OK, Json(json!({ "replayed": true, "id": id }))),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "job not found or not in Killed/Failed state" })),
        ),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        ),
    }
}

async fn replay_queue_handler(
    Path(queue): Path<String>,
    Query(query): Query<ReplayQueueQuery>,
    State(deps): State<ServerDeps>,
) -> impl IntoResponse {
    let limit = query.limit.unwrap_or(100).clamp(1, 10_000);
    match db::replay_queue(&deps.pool, &deps.schema, &queue, limit).await {
        Ok(replayed) => (
            StatusCode::OK,
            Json(json!({ "queue": queue, "replayed": replayed })),
        ),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        ),
    }
}

async fn list_paused_targets_handler(State(deps): State<ServerDeps>) -> impl IntoResponse {
    match db::list_paused_targets(&deps.pool, &deps.schema).await {
        Ok(targets) => (StatusCode::OK, Json(json!({ "targets": targets }))),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        ),
    }
}

async fn pause_target_handler(
    Path(target): Path<String>,
    State(deps): State<ServerDeps>,
    body: Option<Json<PauseBody>>,
) -> impl IntoResponse {
    let reason = body.and_then(|b| b.0.reason);
    match db::pause_target(&deps.pool, &deps.schema, &target, reason.as_deref()).await {
        Ok(()) => {
            if let Some(cache) = &deps.pause_cache {
                cache.invalidate();
            }
            (
                StatusCode::OK,
                Json(json!({ "target": target, "paused": true })),
            )
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        ),
    }
}

async fn resume_target_handler(
    Path(target): Path<String>,
    State(deps): State<ServerDeps>,
) -> impl IntoResponse {
    match db::resume_target(&deps.pool, &deps.schema, &target).await {
        Ok(resumed) => {
            if let Some(cache) = &deps.pause_cache {
                cache.invalidate();
            }
            (
                StatusCode::OK,
                Json(json!({ "target": target, "resumed": resumed })),
            )
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        ),
    }
}

async fn list_paused_queues_handler(State(deps): State<ServerDeps>) -> impl IntoResponse {
    match db::list_paused_queues(&deps.pool, &deps.schema).await {
        Ok(queues) => (StatusCode::OK, Json(json!({ "queues": queues }))),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        ),
    }
}

async fn pause_queue_handler(
    Path(queue): Path<String>,
    State(deps): State<ServerDeps>,
    body: Option<Json<PauseBody>>,
) -> impl IntoResponse {
    let reason = body.and_then(|b| b.0.reason);
    match db::pause_queue(&deps.pool, &deps.schema, &queue, reason.as_deref()).await {
        Ok(()) => {
            if let Some(cache) = &deps.pause_cache {
                cache.invalidate();
            }
            (
                StatusCode::OK,
                Json(json!({ "queue": queue, "paused": true })),
            )
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        ),
    }
}

async fn resume_queue_handler(
    Path(queue): Path<String>,
    State(deps): State<ServerDeps>,
) -> impl IntoResponse {
    match db::resume_queue(&deps.pool, &deps.schema, &queue).await {
        Ok(resumed) => {
            if let Some(cache) = &deps.pause_cache {
                cache.invalidate();
            }
            (
                StatusCode::OK,
                Json(json!({ "queue": queue, "resumed": resumed })),
            )
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        ),
    }
}

async fn list_paused_flags_handler(State(deps): State<ServerDeps>) -> impl IntoResponse {
    match db::list_paused_flags(&deps.pool, &deps.schema).await {
        Ok(flags) => (StatusCode::OK, Json(json!({ "flags": flags }))),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        ),
    }
}

async fn pause_flag_handler(
    Path(flag): Path<String>,
    State(deps): State<ServerDeps>,
    body: Option<Json<PauseBody>>,
) -> impl IntoResponse {
    let reason = body.and_then(|b| b.0.reason);
    match db::pause_flag(&deps.pool, &deps.schema, &flag, reason.as_deref()).await {
        Ok(()) => {
            if let Some(cache) = &deps.pause_cache {
                cache.invalidate();
            }
            (
                StatusCode::OK,
                Json(json!({ "flag": flag, "paused": true })),
            )
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        ),
    }
}

async fn resume_flag_handler(
    Path(flag): Path<String>,
    State(deps): State<ServerDeps>,
) -> impl IntoResponse {
    match db::resume_flag(&deps.pool, &deps.schema, &flag).await {
        Ok(resumed) => {
            if let Some(cache) = &deps.pause_cache {
                cache.invalidate();
            }
            (
                StatusCode::OK,
                Json(json!({ "flag": flag, "resumed": resumed })),
            )
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": err.to_string() })),
        ),
    }
}

fn login_router(state: Arc<BoardAuthState>) -> Router {
    Router::new()
        .route("/auth/session", get(session_handler))
        .route("/auth/login", post(login_handler))
        .route("/auth/logout", post(logout_handler))
        .route("/auth/oauth", get(oauth_start_handler))
        .route("/auth/callback", get(oauth_callback_handler))
        .with_state(state)
}

/// For boards without a login of their own: whoever gets this answer may use the board.
async fn open_session_handler() -> impl IntoResponse {
    ([NO_STORE], Json(json!({ "signed_in": true })))
}

/// Whether the browser may use the board, and how to sign in.
async fn session_handler(
    State(auth): State<Arc<BoardAuthState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let login = auth.login.as_ref();
    let body = json!({
        "signed_in": authorize(&auth, &Method::GET, &headers).await.is_ok(),
        "user": login.and_then(|l| l.session_user(&headers)),
        "password": login.is_some_and(Login::has_password),
        "oauth": login.is_some_and(Login::has_oauth),
    });
    ([NO_STORE], Json(body))
}

#[derive(Deserialize)]
struct LoginBody {
    username: String,
    password: String,
}

async fn login_handler(
    State(auth): State<Arc<BoardAuthState>>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    let Some(login) = &auth.login else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match login.check_password(&body.username, &body.password).await {
        Ok(()) => {
            tracing::info!(user = %body.username, "signed in to the board");
            let cookie = login.start_session(&body.username, &headers);
            let headers = [NO_STORE, (header::SET_COOKIE, cookie)];
            (headers, Json(json!({ "signed_in": true }))).into_response()
        }
        Err(PasswordError::Wrong) => {
            // Without the name that was tried: people type their password there by accident
            tracing::warn!("a sign-in to the board had a wrong username or password");
            let body = json!({ "error": "Wrong username or password." });
            (StatusCode::UNAUTHORIZED, [NO_STORE], Json(body)).into_response()
        }
        Err(PasswordError::Busy) => {
            let body = json!({ "error": "Too many attempts. Try again in a few seconds." });
            (StatusCode::TOO_MANY_REQUESTS, [NO_STORE], Json(body)).into_response()
        }
    }
}

async fn logout_handler(State(auth): State<Arc<BoardAuthState>>, headers: HeaderMap) -> Response {
    let Some(login) = &auth.login else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let cookie = login.end_session(&headers);
    let headers = [NO_STORE, (header::SET_COOKIE, cookie)];
    (headers, Json(json!({ "signed_in": false }))).into_response()
}

async fn oauth_start_handler(
    State(auth): State<Arc<BoardAuthState>>,
    headers: HeaderMap,
) -> Response {
    let Some(login) = auth.login.as_ref().filter(|l| l.has_oauth()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match login.start_oauth(&headers).await {
        Ok((url, cookie)) => {
            let headers = [NO_STORE, (header::SET_COOKIE, cookie)];
            (headers, Redirect::to(&url)).into_response()
        }
        Err(err) => {
            tracing::warn!(error = ?err, "could not start a sign-in with the OAuth provider");
            let page = format!("{}?signin={}", login.page_url(), err.code());
            ([NO_STORE], Redirect::to(&page)).into_response()
        }
    }
}

async fn oauth_callback_handler(
    State(auth): State<Arc<BoardAuthState>>,
    Query(query): Query<CallbackQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(login) = auth.login.as_ref().filter(|l| l.has_oauth()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let done = (header::SET_COOKIE, login.end_oauth(&headers));
    match login.finish_oauth(&query, &headers).await {
        Ok(user) => {
            tracing::info!(%user, "signed in to the board with OAuth");
            let session = (header::SET_COOKIE, login.start_session(&user, &headers));
            let headers = AppendHeaders([NO_STORE, done, session]);
            (headers, Redirect::to(&login.page_url())).into_response()
        }
        Err(err) => {
            tracing::warn!(error = ?err, "a sign-in with the OAuth provider failed");
            let page = format!("{}?signin={}", login.page_url(), err.code());
            (AppendHeaders([NO_STORE, done]), Redirect::to(&page)).into_response()
        }
    }
}

/// The host and port of an address.
fn host_of(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// Refuses changes that a page of another site asks the browser for. The browser adds the session,
/// the password or the network's access by itself, whoever asks.
async fn same_site_middleware(
    State(public): State<Option<String>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let headers = req.headers();
    if req.method().is_safe() || headers.contains_key(PAGE_HEADER) || same_site(headers, public) {
        return next.run(req).await;
    }
    let message = format!(
        "this change was asked for by a page of another site; scripts can add the header {PAGE_HEADER}"
    );
    (StatusCode::FORBIDDEN, message).into_response()
}

fn same_site(headers: &HeaderMap, public: Option<String>) -> bool {
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    if let Some(site) = text("sec-fetch-site") {
        return ["same-origin", "none"].contains(&site);
    }
    // Older browsers, and those that use the board without encryption
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Some(origin) = origin.to_str().ok().and_then(host_of) else {
        return false;
    };
    let asked = [text("host"), text("x-forwarded-host"), public.as_deref()];
    let default = |host: &str| {
        let host = host.trim().to_ascii_lowercase();
        let short = host.strip_suffix(":443").or(host.strip_suffix(":80"));
        short.map(str::to_string).unwrap_or(host)
    };
    asked
        .into_iter()
        .flatten()
        .any(|host| default(host) == origin)
}

async fn board_auth_middleware(
    State(auth): State<Arc<BoardAuthState>>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    match authorize(&auth, req.method(), req.headers()).await {
        Ok(()) => {
            let login = auth.login.as_ref();
            let user = login.and_then(|login| login.session_user(req.headers()));
            req.extensions_mut().insert(BoardUser(user));
            next.run(req).await
        }
        Err(AuthFailure::Forbidden(msg)) => Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(Body::from(msg))
            .expect("valid 403 response"),
        Err(AuthFailure::Unavailable(msg)) => Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .body(Body::from(msg))
            .expect("valid 503 response"),
        Err(AuthFailure::Busy) => StatusCode::TOO_MANY_REQUESTS.into_response(),
        Err(AuthFailure::Unauthorized) => Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))
            .body(Body::from("Unauthorized"))
            .expect("valid 401 response"),
    }
}

enum AuthFailure {
    Busy,
    Unauthorized,
    Forbidden(String),
    Unavailable(String),
}

async fn authorize(
    auth: &BoardAuthState,
    method: &Method,
    headers: &HeaderMap,
) -> Result<(), AuthFailure> {
    if let Some(expected) = &auth.config.bearer_token {
        if let Some(token) = bearer_token(headers) {
            if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
                return Ok(());
            }
        }
    }

    if let Some(hdr) = &auth.config.trusted_header {
        if let Some(val) = headers.get(hdr.name.as_str()) {
            if let Ok(s) = val.to_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty()
                    && (hdr.allowed_values.is_empty()
                        || hdr.allowed_values.iter().any(|allowed| allowed == trimmed))
                {
                    return Ok(());
                }
            }
        }
    }

    if let Some(login) = &auth.login {
        if login.session_user(headers).is_some() {
            // The browser sends the cookie whoever asked for the request
            if method.is_safe() || headers.contains_key(PAGE_HEADER) {
                return Ok(());
            }
            return Err(AuthFailure::Forbidden(format!(
                "requests with a session need the header {PAGE_HEADER}"
            )));
        }
        match login.check_basic(headers).await {
            Some(Ok(())) => return Ok(()),
            Some(Err(PasswordError::Busy)) => return Err(AuthFailure::Busy),
            Some(Err(PasswordError::Wrong)) => return Err(AuthFailure::Unauthorized),
            None => {}
        }
    }

    if let Some(oidc) = &auth.oidc {
        if let Some(token) = bearer_token(headers) {
            return match oidc.verify_token(token).await {
                Ok(_) => Ok(()),
                Err(OidcError::Forbidden(msg)) => Err(AuthFailure::Forbidden(msg)),
                Err(OidcError::Unavailable(msg)) => Err(AuthFailure::Unavailable(msg)),
                Err(OidcError::Unauthenticated(_)) => Err(AuthFailure::Unauthorized),
            };
        }
    }

    Err(AuthFailure::Unauthorized)
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    raw.strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
