//! Axum HTTP server for `/health`, `/ready`, `/metrics`, `apalis-board`, and operational APIs.

use crate::auth::{OidcError, OidcVerifier};
use crate::config::{BoardAuthConfig, WorkerConfig};
use crate::db;
use crate::executor::{JobEnvelope, PauseCache};
use crate::metrics::WorkerMetrics;
use apalis_board::axum::framework::{ApiBuilder, RegisterRoute};
use apalis_board::axum::sse::TracingBroadcaster;
use apalis_board::axum::ui::ServeUI;
use apalis_postgres::PostgresStorage;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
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
    pause_cache: Option<Arc<PauseCache>>,
    health: Arc<WorkerHealth>,
    /// How long after its last heartbeat a worker counts as dead.
    dead_after: Duration,
}

#[derive(Clone)]
struct BoardAuthState {
    config: BoardAuthConfig,
    oidc: Option<Arc<OidcVerifier>>,
}

#[derive(Debug, Deserialize, Default)]
struct ReplayQueueQuery {
    limit: Option<i32>,
}

#[derive(Debug, Deserialize, Default)]
struct PauseBody {
    reason: Option<String>,
}

/// Builds the Axum router serving health probes, Prometheus metrics, and optionally `apalis-board` + ops APIs.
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
        pause_cache,
        health: worker_health,
        dead_after: config
            .worker
            .heartbeat_interval
            .0
            .saturating_mul(u32::try_from(config.worker.missed_heartbeats).unwrap_or(u32::MAX)),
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
            .route("/jobs/{id}/replay", post(replay_job_handler))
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
            .nest("/api/v1", api_router)
            .fallback_service(ServeUI::new());

        if let Some(auth) = config.board.auth.clone() {
            if auth.bearer_token.is_some() || auth.trusted_header.is_some() || auth.oidc.is_some() {
                let oidc = auth.oidc.clone().map(|c| Arc::new(OidcVerifier::new(c)));
                let auth_state = Arc::new(BoardAuthState { config: auth, oidc });
                board_router = board_router.layer(middleware::from_fn_with_state(
                    auth_state,
                    board_auth_middleware,
                ));
            }
        }

        router = router.merge(board_router);
    }

    router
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
        .render_prometheus(&deps.pool, deps.dead_after)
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

async fn board_auth_middleware(
    State(auth): State<Arc<BoardAuthState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    match authorize(&auth, req.headers()).await {
        Ok(()) => next.run(req).await,
        Err(AuthFailure::Forbidden(msg)) => Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(Body::from(msg))
            .expect("valid 403 response"),
        Err(AuthFailure::Unavailable(msg)) => Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .body(Body::from(msg))
            .expect("valid 503 response"),
        Err(AuthFailure::Unauthorized) => Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))
            .body(Body::from("Unauthorized"))
            .expect("valid 401 response"),
    }
}

enum AuthFailure {
    Unauthorized,
    Forbidden(String),
    Unavailable(String),
}

async fn authorize(auth: &BoardAuthState, headers: &HeaderMap) -> Result<(), AuthFailure> {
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
