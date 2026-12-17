//! Assembles the HTTP router from modular route definitions per feature:
//! GraphQL, developer UIs, and health checks, with layered middleware.
use super::bulk::{export_handler, import_handler};
use super::http::{
    graphql_get_handler, graphql_handler, graphql_sdl_handler, graphql_subgraph_handler,
    health_handler, live_handler, openapi_spec_handler, ready_handler, rest_handler,
};
use super::rest::rest_schemas;
use super::rest::{
    rest_aggregate_get_handler, rest_aggregate_post_handler, rest_bulk_upsert_handler,
    rest_collection_delete_handler, rest_collection_update_handler, rest_column_get_handler,
    rest_column_put_handler, rest_create_handler, rest_delete_handler, rest_global_search_handler,
    rest_item_handler, rest_list_handler, rest_node_handler, rest_rpc_handler, rest_search_handler,
    rest_search_method_handler, rest_update_handler, rest_upsert_handler, SchemaScope,
    GLOBAL_SEARCH_RESOURCE, NODE_RESOURCE, REST_PREFIX, RPC_RESOURCE,
};
use super::ServerState;
use crate::config::models::{CorsConfig, HeaderPreset, HeadersConfig};
use crate::config::Config;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderName, HeaderValue, Method};
use axum::routing::{get, options, post, MethodRouter};
use axum::Extension;
use axum::Router;
use std::sync::Arc;
use std::time::Duration;
use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer, ExposeHeaders};

/// Mounts the GraphQL API routes: `/graphql` (`POST`, and `GET` for queries), plus `/export`
/// and `/import/{type_name}`.
pub fn graphql_routes() -> Router<Arc<ServerState>> {
    graphql_routes_with(false)
}

/// [`graphql_routes`], `GET /graphql` also upgrading to a WebSocket for subscriptions when
/// `subscriptions` is on.
pub fn graphql_routes_with(subscriptions: bool) -> Router<Arc<ServerState>> {
    let graphql = if subscriptions {
        post(graphql_handler).get(super::http::graphql_get_or_upgrade)
    } else {
        post(graphql_handler).get(graphql_get_handler)
    };
    Router::new()
        .route("/graphql", graphql)
        .route("/export", post(export_handler))
        // An import streams NDJSON of any size: the body limit does not apply
        .route(
            "/import/{type_name}",
            post(import_handler).layer(DefaultBodyLimit::disable()),
        )
}

/// Mounts the GraphQL SDL routes: `graphql.sdl_path`, and `graphql.subgraph_path` with federation.
pub fn sdl_routes(state: &ServerState) -> Router<Arc<ServerState>> {
    let mut router = Router::new();
    let settings = state.settings();
    let Some(config) = settings.config.as_ref().filter(|c| c.graphql.sdl) else {
        return router;
    };
    router = router.route(&config.graphql.sdl_path, get(graphql_sdl_handler));
    if config.graphql.federation.enabled {
        router = router.route(&config.graphql.subgraph_path, get(graphql_subgraph_handler));
    }
    router
}

/// Mounts the REST API routes, under `/rest` and under `/rest/{schema}` for each of `schemas`
/// (the schemas the server serves: the path names one of them or the route does not exist):
/// - `/rest`: API root description
/// - `/rest/{resource}`: List (GET) and Create (POST)
/// - `/rest/{resource}/search`: Advanced filter query (POST)
/// - `/rest/{resource}/search/{method}`: Fuzzy, semantic, full-text ... search (POST)
/// - `/rest/{resource}/aggregate`: Aggregates and grouped aggregates (GET, POST)
/// - `/rest/rpc/{function}`: Functions (GET for read-only ones, POST)
/// - `/rest/search`: Search across every searchable resource (GET, POST)
/// - `/rest/{resource}/{key}`: Single item Read (GET), Update (PATCH), Upsert (PUT), Delete (DELETE)
/// - `/rest/{resource}/{key}/{column}`: The bytes of a `bytea` column (GET, PUT)
///
/// `/rest/{schema}/…` has every route above but the root and `/search`, with the resources and
/// functions of that schema alone. A static schema segment wins over `{resource}`, so a table
/// named like a schema is reached through its schema's path.
///
/// Every route answers `OPTIONS` with its methods; `HEAD` answers like `GET` without a body.
pub fn rest_routes(schemas: &[String]) -> Router<Arc<ServerState>> {
    let mut router = routes_under(REST_PREFIX, true);
    for schema in schemas {
        router = router.merge(
            routes_under(&format!("{REST_PREFIX}/{schema}"), false)
                .layer(Extension(SchemaScope(schema.clone()))),
        );
    }
    router
}

/// The schemas with a path of their own: the default one and those with tables or functions,
/// as long as the name can stand in a path (and is not `rpc` or `search`).
pub fn served_schemas(state: &ServerState) -> Vec<String> {
    let catalog = state.current_catalog();
    let schemas = rest_schemas(&catalog, &state.default_schema);
    for schema in catalog
        .tables
        .iter()
        .map(|t| &t.schema)
        .chain(catalog.functions.iter().map(|f| &f.schema))
        .filter(|schema| !schemas.contains(schema))
    {
        tracing::warn!(%schema, "the schema has no `/rest/{{schema}}` path: its name cannot be a path segment");
    }
    for schema in &schemas {
        if catalog.tables.iter().any(|t| t.name == *schema) {
            tracing::warn!(%schema, "a table is named like a schema: `/rest/{schema}/…` is the schema's, reach the table at `/rest/<schema>/{schema}`");
        }
    }
    schemas
}

/// The routes of one REST root: `/rest`, or `/rest/{schema}`.
fn routes_under(prefix: &str, root: bool) -> Router<Arc<ServerState>> {
    let resource = format!("{prefix}/{{resource}}");
    let mut router = Router::new();
    if root {
        router = router
            .route(
                prefix,
                get(rest_handler).options(allowed("GET, HEAD, OPTIONS", &[])),
            )
            .route(
                &format!("{prefix}/{NODE_RESOURCE}/{{id}}"),
                get(rest_node_handler).options(allowed("GET, HEAD, OPTIONS", &[])),
            )
            .route(
                &format!("{prefix}/{GLOBAL_SEARCH_RESOURCE}"),
                get(rest_global_search_handler)
                    .post(rest_global_search_handler)
                    .options(allowed("GET, HEAD, POST, OPTIONS", &[])),
            );
    }
    router
        .route(
            &resource,
            get(rest_list_handler)
                .post(rest_create_handler)
                .put(rest_bulk_upsert_handler)
                .patch(rest_collection_update_handler)
                .delete(rest_collection_delete_handler)
                .options(allowed(
                    "GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS",
                    &[
                        ("accept-post", WRITE_MEDIA_WITH_CSV),
                        ("accept-patch", COLLECTION_PATCH_MEDIA),
                    ],
                )),
        )
        .route(
            &format!("{resource}/search"),
            post(rest_search_handler).options(allowed("POST, OPTIONS", &[])),
        )
        .route(
            &format!("{resource}/search/{{method}}"),
            post(rest_search_method_handler).options(allowed("POST, OPTIONS", &[])),
        )
        .route(
            &format!("{resource}/aggregate"),
            get(rest_aggregate_get_handler)
                .post(rest_aggregate_post_handler)
                .options(allowed("GET, HEAD, POST, OPTIONS", &[])),
        )
        .route(
            &format!("{prefix}/{RPC_RESOURCE}/{{function}}"),
            get(rest_rpc_handler)
                .post(rest_rpc_handler)
                .options(allowed("GET, HEAD, POST, OPTIONS", &[])),
        )
        .route(
            &format!("{resource}/{{key}}"),
            get(rest_item_handler)
                .patch(rest_update_handler)
                .put(rest_upsert_handler)
                .delete(rest_delete_handler)
                .options(allowed(
                    "GET, HEAD, PATCH, PUT, DELETE, OPTIONS",
                    &[("accept-patch", ROW_PATCH_MEDIA)],
                )),
        )
        .route(
            &format!("{resource}/{{key}}/{{column}}"),
            get(rest_column_get_handler)
                .put(rest_column_put_handler)
                .options(allowed("GET, HEAD, PUT, OPTIONS", &[])),
        )
}

/// Request media types of a patch of one row: JSON (also as an RFC 7396 merge patch), an
/// RFC 6902 JSON Patch, and `multipart/form-data` for files.
const ROW_PATCH_MEDIA: &str =
    "application/json, application/merge-patch+json, application/json-patch+json, multipart/form-data";
/// Request media types of a patch of the rows a filter matches.
const COLLECTION_PATCH_MEDIA: &str = "application/json, application/merge-patch+json";
/// Request media types of a write: JSON, and `multipart/form-data` for files.
#[allow(dead_code)]
const WRITE_MEDIA: &str = "application/json, multipart/form-data";
/// Request media types of a create: those of a write, and CSV rows.
const WRITE_MEDIA_WITH_CSV: &str = "application/json, text/csv, multipart/form-data";

/// The answer to `OPTIONS`: `204` with the methods in `Allow`, and the media types a write
/// takes in `Accept-Post` / `Accept-Patch` (RFC 7694). CORS preflights are answered earlier,
/// by the CORS layer.
fn allowed(
    allow: &'static str,
    media: &'static [(&'static str, &'static str)],
) -> MethodRouter<Arc<ServerState>> {
    options(move || async move {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(axum::http::header::ALLOW, HeaderValue::from_static(allow));
        for (name, value) in media {
            headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        (axum::http::StatusCode::NO_CONTENT, headers)
    })
}

/// Mounts the OpenAPI document route: `state.openapi_path`.
pub fn openapi_routes(state: &ServerState) -> Router<Arc<ServerState>> {
    let mut router = Router::new();
    if state.serves_openapi_document() {
        router = router.route(&state.openapi_path, get(openapi_spec_handler));
    }
    router
}

/// Mounts developer tools: the GraphiQL IDE at `/graphiql` and the Scalar reference at `/scalar`.
pub fn ui_routes(state: &ServerState) -> Router<Arc<ServerState>> {
    let mut router = Router::new();
    if state.graphiql {
        router = router.merge(graphpg_ui::graphiql_router());
    }
    // The reference shows the OpenAPI document: with the API off there is nothing to show
    if state.scalar && state.openapi_enabled {
        router = router.merge(graphpg_ui::scalar_router_for(&state.openapi_path));
    }
    router
}

/// Mounts health check and operational probe routes: `/health`, `/live`, and `/ready`.
pub fn health_routes() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/health", get(health_handler))
        .route("/live", get(live_handler))
        .route("/ready", get(ready_handler))
}

/// Mounts the development endpoints `dev.debug` turns on: `/debug/statements`. The loader
/// rejects them outside the `dev:` block, so production never serves them.
pub fn debug_routes(state: &ServerState) -> Router<Arc<ServerState>> {
    let mut router = Router::new();
    let on = state.mode == crate::config::Mode::Dev
        && state
            .settings()
            .config
            .as_ref()
            .is_some_and(|c| c.debug.statements);
    if on {
        router = router.route("/debug/statements", get(super::debug::statements_handler));
    }
    // Debug values too large for a header (debug.sql and debug.explain are dev-only)
    if state.debug.sql || state.debug.explain {
        router = router.route("/debug/sql/{id}", get(super::debug::oversized_handler));
    }
    router
}

/// Mounts the built-in Streamable HTTP MCP endpoint (`mcp.path`) when `mcp.enabled` is true.
pub fn mcp_routes(state: &ServerState) -> Router<Arc<ServerState>> {
    let settings = state.settings();
    let Some(mcp) = settings
        .config
        .as_ref()
        .map(|c| &c.mcp)
        .filter(|m| m.enabled)
    else {
        return Router::new();
    };
    Router::new().route(
        &mcp.path,
        post(super::mcp::mcp_post_handler)
            .get(super::mcp::mcp_get_handler)
            .delete(super::mcp::mcp_delete_handler),
    )
}

/// Mounts the Prometheus endpoint at `telemetry.metrics.path`, unless it is off or has a
/// listener of its own (`telemetry.metrics.listen`).
pub fn metrics_routes(state: &ServerState) -> Router<Arc<ServerState>> {
    let mut router = Router::new();
    let settings = state.settings();
    if let Some(metrics) = settings
        .config
        .as_ref()
        .map(|c| &c.telemetry.metrics)
        .filter(|m| m.enabled && m.listen.is_none())
    {
        router = router.route(&metrics.path, get(crate::telemetry::http::metrics_handler));
    }
    router
}

/// Applies global middleware layers configured by [`Config`].
pub fn apply_layers(router: Router, config: &Config) -> Router {
    apply_layers_with_mode(router, config, false)
}

/// Applies global middleware layers configured by [`Config`] and the runtime mode.
pub fn apply_layers_with_mode(router: Router, config: &Config, is_dev: bool) -> Router {
    let headers = Arc::new(config.headers.clone());
    // Innermost: it runs after routing (for the route template) and inside the request id
    let router = router.layer(axum::middleware::from_fn(crate::telemetry::http::track));
    let router = router.layer(axum::middleware::from_fn(
        move |mut request: axum::extract::Request, next: axum::middleware::Next| {
            let headers = headers.clone();
            async move {
                let start = std::time::Instant::now();
                let req_id_header = HeaderName::from_static("x-request-id");
                let request_id = request
                    .headers()
                    .get(&req_id_header)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

                if let Ok(val) = HeaderValue::from_str(&request_id) {
                    request.headers_mut().insert(req_id_header.clone(), val);
                }

                // The bundled UIs load scripts and styles the strict policy would block
                let ui = is_ui_path(request.uri().path());
                let mut response = next.run(request).await;

                if let Ok(val) = HeaderValue::from_str(&request_id) {
                    response.headers_mut().insert(req_id_header, val);
                }
                if is_dev {
                    let elapsed = start.elapsed();
                    let dur_ms = elapsed.as_secs_f64() * 1000.0;
                    if let Ok(st_val) = HeaderValue::from_str(&format!("total;dur={dur_ms:.2}")) {
                        response
                            .headers_mut()
                            .insert(HeaderName::from_static("server-timing"), st_val);
                    }
                }
                apply_security_headers(&headers, ui, response.headers_mut());
                response
            }
        },
    ));
    match cors_layer(&config.server.cors) {
        Some(cors) => router.layer(cors),
        None => router,
    }
}

/// Response headers graphpg sends that are not CORS-safelisted: without them in
/// `Access-Control-Expose-Headers` a page's scripts cannot read them.
const DEFAULT_EXPOSE_HEADERS: &[&str] = &[
    "x-request-id",
    "etag",
    "location",
    "link",
    "content-range",
    "accept-ranges",
    "preference-applied",
    "x-total-count",
    "x-total-count-estimate",
    "x-affected-count",
    "x-next-cursor",
    "x-previous-cursor",
    "x-wal-position",
    "ratelimit-limit",
    "ratelimit-remaining",
    "ratelimit-reset",
    "retry-after",
    "server-timing",
    "x-debug-sql",
    "x-debug-explain",
];

/// The CORS layer for `server.cors`, or none when no origin is allowed.
fn cors_layer(cors: &CorsConfig) -> Option<CorsLayer> {
    if !cors.enabled() {
        return None;
    }
    let any = cors.origins.iter().any(|o| o == "*");
    let origins = if any {
        AllowOrigin::any()
    } else {
        AllowOrigin::list(
            cors.origins
                .iter()
                .filter_map(|o| HeaderValue::from_str(o).ok()),
        )
    };
    let methods: Vec<Method> = if cors.methods.is_empty() {
        ["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "HEAD"]
            .iter()
            .map(|m| Method::from_bytes(m.as_bytes()).expect("valid method"))
            .collect()
    } else {
        cors.methods
            .iter()
            .filter_map(|m| Method::from_bytes(m.to_ascii_uppercase().as_bytes()).ok())
            .collect()
    };
    let headers: Vec<HeaderName> = if cors.headers.is_empty() {
        [
            "authorization",
            "content-type",
            "accept",
            "prefer",
            "x-request-id",
            "if-none-match",
            "if-match",
            "range",
            "x-min-wal-position",
            "mcp-session-id",
            "mcp-protocol-version",
        ]
        .iter()
        .map(|h| HeaderName::from_static(h))
        .collect()
    } else {
        cors.headers
            .iter()
            .filter_map(|h| HeaderName::from_bytes(h.as_bytes()).ok())
            .collect()
    };
    let exposed: Vec<HeaderName> = if cors.expose_headers.is_empty() {
        DEFAULT_EXPOSE_HEADERS
            .iter()
            .map(|h| HeaderName::from_static(h))
            .collect()
    } else {
        cors.expose_headers
            .iter()
            .filter_map(|h| HeaderName::from_bytes(h.as_bytes()).ok())
            .collect()
    };
    let mut layer = CorsLayer::new()
        .allow_origin(origins)
        .allow_methods(AllowMethods::list(methods))
        .allow_headers(AllowHeaders::list(headers))
        .expose_headers(ExposeHeaders::list(exposed))
        .allow_credentials(cors.credentials);
    if let Some(secs) = cors.max_age {
        layer = layer.max_age(Duration::from_secs(secs));
    }
    Some(layer)
}

fn is_ui_path(path: &str) -> bool {
    ["/graphiql", "/scalar"]
        .iter()
        .any(|ui| path == *ui || path.starts_with(&format!("{ui}/")))
}

/// Assembles the complete Axum [`Router`] for the server.
pub fn create_router(state: Arc<ServerState>) -> Router {
    let mut router = Router::new();
    // `limits.request_body_bytes` for every request body
    let body_limit = match state.settings().limits.request_body_bytes {
        Some(bytes) => DefaultBodyLimit::max(bytes),
        None => DefaultBodyLimit::disable(),
    };

    // `limits.rate_limit` on the APIs; off, there is no layer at all
    let limited = state.rate_limiter.is_some();

    if state.graphql_enabled {
        let mut graphql = graphql_routes_with(state.subscriptions.is_some()).layer(body_limit);
        if limited {
            graphql = graphql.layer(axum::middleware::from_fn_with_state(
                state.clone(),
                super::rate_limit::limit_graphql,
            ));
        }
        router = router.merge(graphql);
        router = router.merge(sdl_routes(&state));
    }

    let mut mcp = mcp_routes(&state).layer(body_limit);
    if limited {
        mcp = mcp.layer(axum::middleware::from_fn_with_state(
            state.clone(),
            super::rate_limit::limit_graphql,
        ));
    }
    router = router.merge(mcp);

    if state.openapi_enabled {
        let mut rest = rest_routes(&served_schemas(&state)).layer(body_limit);
        if limited {
            rest = rest.layer(axum::middleware::from_fn_with_state(
                state.clone(),
                super::rate_limit::limit_rest,
            ));
        }
        router = router.merge(rest);
        router = router.merge(openapi_routes(&state));
    }

    router = router.merge(health_routes());
    router = router.merge(ui_routes(&state));
    router = router.merge(metrics_routes(&state));
    router = router.merge(debug_routes(&state));

    let config = state.settings().config.clone().unwrap_or_default();
    let is_dev = state.mode == crate::config::Mode::Dev;
    let router = router.with_state(state);
    apply_layers_with_mode(router, &config, is_dev)
}

/// Sets the headers of `config.preset`, then the overrides. Headers a handler already set stay.
fn apply_security_headers(config: &HeadersConfig, ui: bool, out: &mut axum::http::HeaderMap) {
    let preset: &[(&str, &str)] = match config.preset {
        HeaderPreset::Off => &[],
        HeaderPreset::Relaxed => &[
            ("x-content-type-options", "nosniff"),
            ("referrer-policy", "no-referrer"),
        ],
        HeaderPreset::Strict => &[
            ("x-content-type-options", "nosniff"),
            ("referrer-policy", "no-referrer"),
            (
                "strict-transport-security",
                "max-age=31536000; includeSubDomains",
            ),
            ("x-frame-options", "DENY"),
            (
                "content-security-policy",
                "default-src 'none'; frame-ancestors 'none'",
            ),
            ("cross-origin-opener-policy", "same-origin"),
        ],
    };
    for (name, value) in preset {
        if ui && matches!(*name, "content-security-policy" | "x-frame-options") {
            continue;
        }
        if !out.contains_key(*name) {
            out.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
    }
    for (name, value) in &config.set {
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        if value.is_empty() {
            out.remove(&name);
        } else if let Ok(value) = HeaderValue::from_str(value) {
            out.insert(name, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_sets_and_overrides_replace_or_remove() {
        let mut config = HeadersConfig::default();
        config
            .set
            .insert("x-frame-options".into(), "SAMEORIGIN".into());
        config
            .set
            .insert("strict-transport-security".into(), String::new());
        let mut out = axum::http::HeaderMap::new();
        apply_security_headers(&config, false, &mut out);
        assert_eq!(out["x-frame-options"], "SAMEORIGIN");
        assert!(!out.contains_key("strict-transport-security"));
        assert_eq!(out["x-content-type-options"], "nosniff");
    }

    async fn cors_answer(
        cors: CorsConfig,
        request: axum::http::Request<axum::body::Body>,
    ) -> axum::http::HeaderMap {
        use tower::ServiceExt;
        let mut config = Config::default();
        config.server.cors = cors;
        let app = apply_layers(
            Router::new().route("/graphql", get(|| async { "ok" })),
            &config,
        );
        app.oneshot(request).await.unwrap().headers().clone()
    }

    #[tokio::test]
    async fn cors_exposes_the_headers_graphpg_sends() {
        let cors = CorsConfig {
            origins: vec!["https://app.example.com".into()],
            ..Default::default()
        };
        let request = axum::http::Request::get("/graphql")
            .header("origin", "https://app.example.com")
            .body(axum::body::Body::empty())
            .unwrap();
        let headers = cors_answer(cors.clone(), request).await;
        let exposed = headers["access-control-expose-headers"].to_str().unwrap();
        for name in [
            "ratelimit-remaining",
            "retry-after",
            "etag",
            "x-wal-position",
            "x-total-count",
        ] {
            assert!(exposed.contains(name), "{name} not in {exposed}");
        }

        // A browser may send the WAL position back for read-your-writes
        let preflight = axum::http::Request::builder()
            .method("OPTIONS")
            .uri("/graphql")
            .header("origin", "https://app.example.com")
            .header("access-control-request-method", "GET")
            .header("access-control-request-headers", "x-min-wal-position")
            .body(axum::body::Body::empty())
            .unwrap();
        let headers = cors_answer(cors.clone(), preflight).await;
        assert!(headers["access-control-allow-headers"]
            .to_str()
            .unwrap()
            .contains("x-min-wal-position"));

        // A list of its own replaces the default
        let narrow = CorsConfig {
            expose_headers: vec!["x-request-id".into()],
            ..cors
        };
        let request = axum::http::Request::get("/graphql")
            .header("origin", "https://app.example.com")
            .body(axum::body::Body::empty())
            .unwrap();
        let headers = cors_answer(narrow, request).await;
        assert_eq!(headers["access-control-expose-headers"], "x-request-id");
    }

    #[test]
    fn off_sets_nothing() {
        let config = HeadersConfig {
            preset: HeaderPreset::Off,
            ..Default::default()
        };
        let mut out = axum::http::HeaderMap::new();
        apply_security_headers(&config, false, &mut out);
        assert!(out.is_empty());
    }
}
