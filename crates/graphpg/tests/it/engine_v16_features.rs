//! Tests for engine v1.6 features:
//! - `database.pre_request` transactional SQL hook across GraphQL & REST
//! - Persisted query manifest pre-warming + startup limit warnings
//! - Native built-in `/mcp` Streamable HTTP endpoint (JSON-RPC, JSON Schema, auth/RLS, mutations toggle)
//! - Join-collapse protection (`MAX_SCOPE_JOINS = 7`) on wide schemas
//! - OTel `telemetry.traces.record_sql` config parsing
use crate::common;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use graphpg::catalog::CatalogInspector;
use graphpg::compiler::SqlCompiler;
use graphpg::config::models::{
    AuthConfig, DatabaseConfig, McpConfig, PersistedQueriesConfig, RolesConfig,
};
use graphpg::config::Config;
use graphpg::planner::QueryPlanner;
use graphpg::schema::SchemaBuilder;
use graphpg::server::{
    create_pool, create_router, Authenticator, DebugOptions, PersistedQueries, ServerState,
};
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio_postgres::NoTls;
use tower::ServiceExt;

const ISSUER: &str = "https://auth.example.test";
const AUDIENCE: &str = "graphpg-test-api";
const JWT_SECRET: &str = "0123456789abcdef0123456789abcdef";

async fn connect() -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(common::db_url(), NoTls)
        .await
        .expect("connect to test postgres");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = auth {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let body = match body {
        Some(v) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&v).unwrap())
        }
        None => Body::empty(),
    };
    let res = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let parsed = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
    (status, parsed)
}

#[test]
fn config_validates_pre_request_mcp_and_record_sql() {
    assert!(Config::from_yaml("database:\n  pre_request: app.setup_req\n").is_ok());
    assert!(Config::from_yaml("database:\n  pre_request: simple_fn\n").is_ok());
    assert!(Config::from_yaml("database:\n  pre_request: \"bad(); DROP TABLE x\"\n").is_err());
    assert!(Config::from_yaml("database:\n  pre_request: a.b.c\n").is_err());

    assert!(Config::from_yaml("mcp:\n  enabled: true\n").is_ok());
    let err = Config::from_yaml("mcp:\n  enabled: true\n  path: /graphql\n")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("conflicts with a built-in server route"),
        "{err}"
    );

    let traces_cfg = Config::from_yaml("telemetry:\n  traces:\n    record_sql: true\n").unwrap();
    assert!(traces_cfg.telemetry.traces.record_sql);

    assert_eq!(
        DatabaseConfig::parse_pre_request_sql("app.set_ctx").unwrap(),
        "SELECT \"app\".\"set_ctx\"()"
    );
}

#[tokio::test]
async fn pre_request_sets_context_for_rls_and_aborts_on_raise() {
    let client = connect().await;
    client
        .batch_execute(
            r#"
            DROP SCHEMA IF EXISTS v16_pre_req CASCADE;
            CREATE SCHEMA v16_pre_req;

            DO $$ BEGIN
                CREATE ROLE v16_pre_req_user NOLOGIN NOSUPERUSER NOBYPASSRLS;
            EXCEPTION WHEN duplicate_object THEN NULL;
            END $$;
            GRANT USAGE ON SCHEMA v16_pre_req TO v16_pre_req_user;

            CREATE TABLE v16_pre_req.notes (
                id int PRIMARY KEY,
                tenant_id text NOT NULL,
                body text NOT NULL
            );
            INSERT INTO v16_pre_req.notes (id, tenant_id, body) VALUES
                (1, 't1', 'tenant one secret'),
                (2, 't2', 'tenant two secret');

            ALTER TABLE v16_pre_req.notes ENABLE ROW LEVEL SECURITY;
            CREATE POLICY notes_tenant_isolation ON v16_pre_req.notes
                FOR ALL TO v16_pre_req_user
                USING (tenant_id = current_setting('app.tenant_id', true))
                WITH CHECK (tenant_id = current_setting('app.tenant_id', true));
            GRANT SELECT, INSERT, UPDATE, DELETE ON v16_pre_req.notes TO v16_pre_req_user;

            CREATE FUNCTION v16_pre_req.current_tenant() RETURNS text
                LANGUAGE sql STABLE AS $$ SELECT current_setting('app.tenant_id', true) $$;
            GRANT EXECUTE ON FUNCTION v16_pre_req.current_tenant() TO v16_pre_req_user;

            CREATE FUNCTION v16_pre_req.apply_context() RETURNS void
                LANGUAGE plpgsql AS $$
                BEGIN
                    PERFORM set_config('app.tenant_id', 't1', true);
                END;
                $$;
            GRANT EXECUTE ON FUNCTION v16_pre_req.apply_context() TO v16_pre_req_user;

            CREATE FUNCTION v16_pre_req.reject_request() RETURNS void
                LANGUAGE plpgsql AS $$
                BEGIN
                    RAISE EXCEPTION 'Token revoked' USING ERRCODE = 'PT403';
                END;
                $$;
            GRANT EXECUTE ON FUNCTION v16_pre_req.reject_request() TO v16_pre_req_user;
            "#,
        )
        .await
        .unwrap();

    let catalog = CatalogInspector::new(&client)
        .inspect_schema("v16_pre_req")
        .await
        .unwrap();
    let schema = SchemaBuilder::build(&catalog).unwrap();

    // 1) Without JWT auth, `database.pre_request` still opens a tx and runs `apply_context()`
    let unauth_state = ServerState::new(
        create_pool(common::db_url(), 4).unwrap(),
        schema.clone(),
        catalog.clone(),
        "v16_pre_req".to_string(),
        DebugOptions::default(),
    )
    .with_pre_request(Some("v16_pre_req.apply_context"));
    let unauth_app = create_router(Arc::new(unauth_state));

    let (status, body) = send(
        &unauth_app,
        "POST",
        "/graphql",
        None,
        Some(json!({ "query": "{ currentTenant }" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["currentTenant"], "t1");

    let (status, rest_body) =
        send(&unauth_app, "GET", "/rest/rpc/current_tenant", None, None).await;
    assert_eq!(status, StatusCode::OK, "{rest_body}");
    assert_eq!(rest_body, json!("t1"));

    // 2) With JWT auth + RLS role, `apply_context()` enforces tenant='t1' in policies
    let auth_cfg = AuthConfig {
        enabled: true,
        issuer: Some(ISSUER.to_string()),
        audience: vec![AUDIENCE.to_string()],
        roles: RolesConfig {
            authenticated: Some("v16_pre_req_user".to_string()),
            anonymous: None,
        },
        ..AuthConfig::default()
    };
    let authenticator = Authenticator::new(&auth_cfg, Some(JWT_SECRET))
        .await
        .unwrap();
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 300;
    let tok = jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &json!({ "iss": ISSUER, "aud": AUDIENCE, "sub": "u1", "exp": exp }),
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()).unwrap(),
    )
    .unwrap();

    let rls_state = ServerState::new(
        create_pool(common::db_url(), 4).unwrap(),
        schema.clone(),
        catalog.clone(),
        "v16_pre_req".to_string(),
        DebugOptions::default(),
    )
    .with_auth(authenticator.clone())
    .with_pre_request(Some("v16_pre_req.apply_context"));
    let rls_app = create_router(Arc::new(rls_state));

    let (status, body) = send(
        &rls_app,
        "POST",
        "/graphql",
        Some(&tok),
        Some(json!({ "query": "{ notes { id tenantId body } }" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let notes = body["data"]["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["tenantId"], "t1");

    // 3) `PT403` raised in `pre_request` aborts both GraphQL and REST cleanly
    let reject_state = ServerState::new(
        create_pool(common::db_url(), 4).unwrap(),
        schema,
        catalog,
        "v16_pre_req".to_string(),
        DebugOptions::default(),
    )
    .with_auth(authenticator)
    .with_pre_request(Some("v16_pre_req.reject_request"));
    let reject_app = create_router(Arc::new(reject_state));

    let (status, body) = send(
        &reject_app,
        "POST",
        "/graphql",
        Some(&tok),
        Some(json!({ "query": "{ notes { id } }" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["errors"][0]["extensions"]["code"], "PT403", "{body}");

    let (status, rest_err) = send(&reject_app, "GET", "/rest/notes", Some(&tok), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{rest_err}");
}

#[tokio::test]
async fn persisted_queries_warm_cache_and_report_limit_warnings() {
    common::ensure_forum_fixture().await;
    let client = connect().await;
    let catalog = CatalogInspector::new(&client)
        .inspect_schema("app_public")
        .await
        .unwrap();
    let schema = SchemaBuilder::build(&catalog).unwrap();

    let pq_cfg = PersistedQueriesConfig {
        enabled: true,
        automatic: false,
        manifest: None,
        allow_list: true,
    };
    let fast_q = "query ListForums { forums { name } }";
    let deep_q = "query DeepForum { forums { messages { author { username } } } }";
    let manifest = json!({
        "list_forums": fast_q,
        "deep_forum": deep_q,
    })
    .to_string();
    let persisted = PersistedQueries::with_manifest(&pq_cfg, Some(&manifest)).unwrap();

    let mut cfg = Config::default();
    cfg.limits.depth = Some(1);
    cfg.graphql.persisted_queries = pq_cfg;

    let state = ServerState::new(
        create_pool(common::db_url(), 4).unwrap(),
        schema,
        catalog,
        "app_public".to_string(),
        DebugOptions::default(),
    )
    .with_persisted_queries(Some(Arc::new(persisted)))
    .with_config(cfg);

    let report = state.warm_persisted().unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(report.documents_warmed, 2);
    assert_eq!(report.operations_warmed, 1);
    assert_eq!(report.limit_warnings.len(), 1);
    assert!(
        report.limit_warnings[0].contains("deep_forum"),
        "{:?}",
        report.limit_warnings
    );

    // Pre-warmed BEFORE any HTTP request
    assert!(state.cache.document(fast_q).is_some());
    assert!(state
        .cache
        .operation(fast_q, Some("ListForums"), None)
        .is_some());
}

#[tokio::test]
async fn mcp_auto_bm25_search_and_execute_query_with_rls_and_readonly() {
    common::ensure_forum_fixture().await;
    let client = connect().await;
    let catalog = CatalogInspector::new(&client)
        .inspect_schema("app_public")
        .await
        .unwrap();
    let schema = SchemaBuilder::build(&catalog).unwrap();

    let auth_cfg = AuthConfig {
        enabled: true,
        issuer: Some(ISSUER.to_string()),
        audience: vec![AUDIENCE.to_string()],
        ..AuthConfig::default()
    };
    let authenticator = Authenticator::new(&auth_cfg, Some(JWT_SECRET))
        .await
        .unwrap();
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 300;
    let tok = jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &json!({ "iss": ISSUER, "aud": AUDIENCE, "sub": "agent-1", "exp": exp }),
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()).unwrap(),
    )
    .unwrap();

    // Purely automatic MCP: no persisted_queries manifest needed.
    let cfg = Config {
        mcp: McpConfig {
            enabled: true,
            path: "/mcp".to_string(),
            server_name: "graphpg-auto-mcp".to_string(),
            mutations: false,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(cfg.mcp.problems().is_empty());

    let state = ServerState::new(
        create_pool(common::db_url(), 4).unwrap(),
        schema.clone(),
        catalog.clone(),
        "app_public".to_string(),
        DebugOptions::default(),
    )
    .with_auth(authenticator.clone())
    .with_config(cfg.clone());
    let idx = state.rebuild_mcp_index();
    assert!(idx.doc_count() > 0);
    let app = create_router(Arc::new(state));

    // Unauthenticated rejected when anonymous role is not configured
    let (status, _) = send(
        &app,
        "POST",
        "/mcp",
        None,
        Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // GET /mcp -> 405, DELETE /mcp -> 204
    let (status, _) = send(&app, "GET", "/mcp", Some(&tok), None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _) = send(&app, "DELETE", "/mcp", Some(&tok), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // initialize negotiates protocolVersion + initialized notification + ping
    let (status, init) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-06-18" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(init["result"]["serverInfo"]["name"], "graphpg-auto-mcp");
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        init["result"]["capabilities"]["prompts"]["listChanged"],
        false
    );
    let instr = init["result"]["instructions"].as_str().unwrap();
    assert!(instr.contains("search_schema"), "{instr}");
    assert!(instr.contains("execute_query"), "{instr}");
    assert!(instr.contains("equalTo"), "{instr}");
    assert!(instr.contains("read-only"), "{instr}");

    // prompts/list + prompts/get expose generic `graphpg_usage` guidance
    let (status, plist) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({ "jsonrpc": "2.0", "id": 100, "method": "prompts/list" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(plist["result"]["prompts"][0]["name"], "graphpg_usage");
    let (status, pget) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({ "jsonrpc": "2.0", "id": 101, "method": "prompts/get", "params": { "name": "graphpg_usage" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pget["result"]["messages"][0]["content"]["text"], instr);

    let (status, _) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let (status, ping) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ping["result"], json!({}));

    // tools/list returns built-in search_schema and read-only execute_query
    let (status, list) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["search_schema", "execute_query"]);
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    assert_eq!(tools[1]["annotations"]["readOnlyHint"], true);

    // search_schema BM25 finds root queries and renders compact SDL
    let (status, search_forums) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "search_schema", "arguments": { "query": "forums list", "limit": 5 } }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(search_forums["result"]["isError"], false);
    let matches = search_forums["result"]["structuredContent"]["matches"]
        .as_array()
        .unwrap();
    assert!(
        matches
            .iter()
            .any(|m| m["path"] == "Query.forumsConnection"),
        "{matches:?}"
    );

    let (_, search_users) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "search_schema", "arguments": { "query": "users username" } }
        })),
    )
    .await;
    let user_matches = search_users["result"]["structuredContent"]["matches"]
        .as_array()
        .unwrap();
    assert!(
        user_matches
            .iter()
            .any(|m| m["path"] == "Query.usersConnection"),
        "{user_matches:?}"
    );

    // execute_query runs valid read query (even if /graphql has an allow-list!)
    let (status, call) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "execute_query",
                "arguments": {
                    "query": "query ($first: Int) { forumsConnection(first: $first) { nodes { name } } }",
                    "variables": { "first": 2 }
                }
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(call["result"]["isError"], false, "{call}");
    assert!(call["result"]["structuredContent"]["forumsConnection"]["nodes"].is_array());

    // execute_query rejects mutations when `mcp.mutations == false`
    let (status, mut_rejected) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "execute_query",
                "arguments": {
                    "query": "mutation { createForum(input: { name: \"Blocked\" }) { forum { name } } }"
                }
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mut_rejected["result"]["isError"], true);
    assert!(mut_rejected["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("disabled"));

    // Validation errors return isError: true so the agent can self-correct
    let (_, bad_q) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "execute_query",
                "arguments": { "query": "{ nonexistentField { id } }" }
            }
        })),
    )
    .await;
    assert_eq!(bad_q["result"]["isError"], true);

    // Unknown tool returns JSON-RPC -32602
    let (_, unknown_call) = send(
        &app,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": "no_such_tool", "arguments": {} }
        })),
    )
    .await;
    assert_eq!(unknown_call["error"]["code"], -32602);

    // With `mcp.mutations = true`, execute_query permits mutations and readOnlyHint = false (isolated schema)
    drop((schema, catalog));
    client
        .batch_execute(
            r#"
            DROP SCHEMA IF EXISTS v16_mcp_mut_iso CASCADE;
            CREATE SCHEMA v16_mcp_mut_iso;
            CREATE TABLE v16_mcp_mut_iso.items (
                id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                name text NOT NULL
            );
            "#,
        )
        .await
        .unwrap();
    let iso_catalog = CatalogInspector::new(&client)
        .inspect_schemas(&["v16_mcp_mut_iso"])
        .await
        .unwrap();
    let iso_schema = SchemaBuilder::build(&iso_catalog).unwrap();
    let mut cfg_mut = cfg;
    cfg_mut.mcp.mutations = true;
    cfg_mut.mcp.instructions = Some("Domain hint: query active items first.".to_string());
    let state_mut = ServerState::new(
        create_pool(common::db_url(), 4).unwrap(),
        iso_schema,
        iso_catalog,
        "v16_mcp_mut_iso".to_string(),
        DebugOptions::default(),
    )
    .with_auth(authenticator)
    .with_config(cfg_mut);
    let app_mut = create_router(Arc::new(state_mut));
    let (_, init_mut) = send(
        &app_mut,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({ "jsonrpc": "2.0", "id": 99, "method": "initialize" })),
    )
    .await;
    let mut_instr = init_mut["result"]["instructions"].as_str().unwrap();
    assert!(mut_instr.contains("Mutations are enabled"), "{mut_instr}");
    assert!(
        mut_instr.contains("Domain hint: query active items first."),
        "{mut_instr}"
    );
    let (_, list_mut) = send(
        &app_mut,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/list" })),
    )
    .await;
    assert_eq!(
        list_mut["result"]["tools"][1]["annotations"]["readOnlyHint"],
        false
    );
    let (_, mut_allowed) = send(
        &app_mut,
        "POST",
        "/mcp",
        Some(&tok),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "execute_query",
                "arguments": {
                    "query": "mutation { createItem(input: { name: \"MCP Created Item\" }) { item { name } } }"
                }
            }
        })),
    )
    .await;
    assert_eq!(mut_allowed["result"]["isError"], false, "{mut_allowed}");
    assert_eq!(
        mut_allowed["result"]["structuredContent"]["createItem"]["item"]["name"],
        "MCP Created Item"
    );
}

#[tokio::test]
async fn join_collapse_cap_limits_outer_joins_on_wide_relations() {
    let client = connect().await;
    client
        .batch_execute(
            r#"
            DROP SCHEMA IF EXISTS v16_wide_joins CASCADE;
            CREATE SCHEMA v16_wide_joins;

            CREATE TABLE v16_wide_joins.ref_1 (id int PRIMARY KEY, label text NOT NULL);
            CREATE TABLE v16_wide_joins.ref_2 (id int PRIMARY KEY, label text NOT NULL);
            CREATE TABLE v16_wide_joins.ref_3 (id int PRIMARY KEY, label text NOT NULL);
            CREATE TABLE v16_wide_joins.ref_4 (id int PRIMARY KEY, label text NOT NULL);
            CREATE TABLE v16_wide_joins.ref_5 (id int PRIMARY KEY, label text NOT NULL);
            CREATE TABLE v16_wide_joins.ref_6 (id int PRIMARY KEY, label text NOT NULL);
            CREATE TABLE v16_wide_joins.ref_7 (id int PRIMARY KEY, label text NOT NULL);
            CREATE TABLE v16_wide_joins.ref_8 (id int PRIMARY KEY, label text NOT NULL);
            CREATE TABLE v16_wide_joins.ref_9 (id int PRIMARY KEY, label text NOT NULL);
            CREATE TABLE v16_wide_joins.ref_10 (id int PRIMARY KEY, label text NOT NULL);

            INSERT INTO v16_wide_joins.ref_1 VALUES (1, 'l1');
            INSERT INTO v16_wide_joins.ref_2 VALUES (1, 'l2');
            INSERT INTO v16_wide_joins.ref_3 VALUES (1, 'l3');
            INSERT INTO v16_wide_joins.ref_4 VALUES (1, 'l4');
            INSERT INTO v16_wide_joins.ref_5 VALUES (1, 'l5');
            INSERT INTO v16_wide_joins.ref_6 VALUES (1, 'l6');
            INSERT INTO v16_wide_joins.ref_7 VALUES (1, 'l7');
            INSERT INTO v16_wide_joins.ref_8 VALUES (1, 'l8');
            INSERT INTO v16_wide_joins.ref_9 VALUES (1, 'l9');
            INSERT INTO v16_wide_joins.ref_10 VALUES (1, 'l10');

            CREATE TABLE v16_wide_joins.patient_card (
                id int PRIMARY KEY,
                r1_id int REFERENCES v16_wide_joins.ref_1(id),
                r2_id int REFERENCES v16_wide_joins.ref_2(id),
                r3_id int REFERENCES v16_wide_joins.ref_3(id),
                r4_id int REFERENCES v16_wide_joins.ref_4(id),
                r5_id int REFERENCES v16_wide_joins.ref_5(id),
                r6_id int REFERENCES v16_wide_joins.ref_6(id),
                r7_id int REFERENCES v16_wide_joins.ref_7(id),
                r8_id int REFERENCES v16_wide_joins.ref_8(id),
                r9_id int REFERENCES v16_wide_joins.ref_9(id),
                r10_id int REFERENCES v16_wide_joins.ref_10(id)
            );
            INSERT INTO v16_wide_joins.patient_card
                VALUES (1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1);
            "#,
        )
        .await
        .unwrap();

    let mut cfg = Config::default();
    cfg.database.schemas = vec!["v16_wide_joins".to_string()];

    let catalog = CatalogInspector::new(&client)
        .inspect_schemas_with_config(&["v16_wide_joins"], &cfg)
        .await
        .unwrap();
    let schema = SchemaBuilder::build(&catalog).unwrap();

    let query = "{ patientCard { id r1 { label } r2 { label } r3 { label } r4 { label } r5 { label } r6 { label } r7 { label } r8 { label } r9 { label } r10 { label } } }";
    let doc =
        apollo_compiler::ExecutableDocument::parse_and_validate(&schema, query, "wide.graphql")
            .unwrap_or_else(|e| {
                let sdl = SchemaBuilder::generate_sdl(&catalog);
                let q = sdl.find("type Query {").unwrap_or(0);
                panic!("{e}\n{}", &sdl[q..sdl.len().min(q + 1500)]);
            });
    let op = doc.operations.get(None).unwrap();
    let plan = QueryPlanner::with_context(&catalog, "v16_wide_joins", Some(&doc), None)
        .plan_operation(op)
        .unwrap();
    let compiled = SqlCompiler::compile_operation(&plan);
    let sql = match &compiled {
        graphpg::compiler::CompiledOperation::Query(q) => &q.sql,
        _ => panic!("expected query"),
    };
    let left_join_count = sql.matches("LEFT JOIN ").count();
    assert!(
        left_join_count <= 7,
        "expected <= 7 LEFT JOINs in compiled SQL, got {left_join_count}:\n{sql}"
    );

    let mut vars: HashMap<String, Value> = HashMap::new();
    let _ = &mut vars;

    let state = ServerState::new(
        create_pool(common::db_url(), 4).unwrap(),
        schema,
        catalog,
        "v16_wide_joins".to_string(),
        DebugOptions::default(),
    )
    .with_config(cfg);
    let app = create_router(Arc::new(state));
    let (status, body) = send(
        &app,
        "POST",
        "/graphql",
        None,
        Some(json!({ "query": query })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let card = &body["data"]["patientCard"][0];
    for i in 1..=10 {
        let key = format!("r{i}");
        assert_eq!(card[&key]["label"], format!("l{i}"), "{card}");
    }
}

#[tokio::test]
async fn mcp_auto_discovers_sql_functions_with_mcp_comment_hint() {
    let client = connect().await;
    client
        .batch_execute(
            r#"
            DROP SCHEMA IF EXISTS v16_mcp_fns CASCADE;
            CREATE SCHEMA v16_mcp_fns;

            CREATE TABLE v16_mcp_fns.notes (
                id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                body text NOT NULL
            );

            CREATE FUNCTION v16_mcp_fns.greet_patient(patient_name text)
            RETURNS text
            LANGUAGE sql
            STABLE
            AS $$ SELECT 'Hello, ' || patient_name || '!' $$;

            COMMENT ON FUNCTION v16_mcp_fns.greet_patient(text)
            IS '@mcp Look up a personalized greeting for a patient name';

            CREATE FUNCTION v16_mcp_fns.record_note(note_body text)
            RETURNS v16_mcp_fns.notes
            LANGUAGE sql
            VOLATILE
            AS $$ INSERT INTO v16_mcp_fns.notes (body) VALUES (note_body) RETURNING * $$;

            COMMENT ON FUNCTION v16_mcp_fns.record_note(text)
            IS '@mcp Record a note in the database';

            CREATE FUNCTION v16_mcp_fns.plain_helper(x int)
            RETURNS int
            LANGUAGE sql
            STABLE
            AS $$ SELECT x + 1 $$;
            "#,
        )
        .await
        .unwrap();

    let catalog = CatalogInspector::new(&client)
        .inspect_schemas(&["v16_mcp_fns"])
        .await
        .unwrap();
    let schema = SchemaBuilder::build(&catalog).unwrap();

    // Read-only mode: exposes search_schema, execute_query, and ONLY the STABLE @mcp function
    let cfg = Config {
        mcp: McpConfig {
            enabled: true,
            path: "/mcp".to_string(),
            server_name: "fn-mcp".to_string(),
            mutations: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let state = ServerState::new(
        create_pool(common::db_url(), 4).unwrap(),
        schema.clone(),
        catalog.clone(),
        "v16_mcp_fns".to_string(),
        DebugOptions::default(),
    )
    .with_config(cfg.clone());
    let idx = state.rebuild_mcp_index();
    assert_eq!(idx.function_tool_count(), 1);
    let app = create_router(Arc::new(state));

    let (status, list) = send(
        &app,
        "POST",
        "/mcp",
        None,
        Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec!["search_schema", "execute_query", "greetPatient"]
    );
    assert_eq!(
        tools[2]["description"],
        "Look up a personalized greeting for a patient name"
    );
    assert_eq!(tools[2]["annotations"]["readOnlyHint"], true);

    let (status, call) = send(
        &app,
        "POST",
        "/mcp",
        None,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "greetPatient", "arguments": { "patientName": "Ana" } }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(call["result"]["isError"], false, "{call}");
    assert_eq!(
        call["result"]["structuredContent"]["greetPatient"],
        "Hello, Ana!"
    );

    // With `mcp.mutations = true`, VOLATILE @mcp function appears too with readOnlyHint = false
    let mut cfg_mut = cfg;
    cfg_mut.mcp.mutations = true;
    let state_mut = ServerState::new(
        create_pool(common::db_url(), 4).unwrap(),
        schema,
        catalog,
        "v16_mcp_fns".to_string(),
        DebugOptions::default(),
    )
    .with_config(cfg_mut);
    let idx_mut = state_mut.rebuild_mcp_index();
    assert_eq!(idx_mut.function_tool_count(), 2);
    let app_mut = create_router(Arc::new(state_mut));

    let (_, list_mut) = send(
        &app_mut,
        "POST",
        "/mcp",
        None,
        Some(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" })),
    )
    .await;
    let mut_tools = list_mut["result"]["tools"].as_array().unwrap();
    let record_tool = mut_tools
        .iter()
        .find(|t| t["name"] == "recordNote")
        .expect("VOLATILE @mcp function should be exposed");
    assert_eq!(record_tool["annotations"]["readOnlyHint"], false);
    assert_eq!(record_tool["description"], "Record a note in the database");

    let (_, call_mut) = send(
        &app_mut,
        "POST",
        "/mcp",
        None,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "recordNote", "arguments": { "noteBody": "Follow up in 2 weeks" } }
        })),
    )
    .await;
    assert_eq!(call_mut["result"]["isError"], false, "{call_mut}");
    assert_eq!(
        call_mut["result"]["structuredContent"]["recordNote"]["body"],
        "Follow up in 2 weeks"
    );
}

/// A match of `search_schema` shows every column a query can select, however wide the table, and
/// leaves out what a query rarely needs until the search names it (#319).
#[tokio::test]
async fn a_schema_match_shows_the_rows_columns_first() {
    let (client, connection) = tokio_postgres::connect(common::db_url(), tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let columns: Vec<String> = (1..=30).map(|n| format!("measurement_{n:02}")).collect();
    client
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS v18_mcp_wide CASCADE;
             CREATE SCHEMA v18_mcp_wide;
             CREATE VIEW v18_mcp_wide.wide_reports AS SELECT {};",
            columns
                .iter()
                .map(|c| format!("1::int AS {c}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .await
        .unwrap();
    let catalog = CatalogInspector::new(&client)
        .inspect_schema("v18_mcp_wide")
        .await
        .unwrap();
    let schema = SchemaBuilder::build(&catalog).unwrap();
    let index = |max_sdl_chars| {
        let config = McpConfig {
            enabled: true,
            max_sdl_chars,
            ..Default::default()
        };
        assert!(config.problems().is_empty());
        graphpg::server::mcp::McpIndex::build(&schema, &catalog, &config)
    };
    let sdl = |query: &str, max: usize| {
        let matches = index(max).search(query, 1);
        assert_eq!(
            matches[0]["path"], "Query.wideReportsConnection",
            "{matches:?}"
        );
        matches[0]["sdl"].as_str().unwrap().to_string()
    };

    let shown = sdl("wideReportsConnection", 4500);
    assert!(shown.chars().count() <= 4500, "{shown}");
    let row = shown.find("\ntype WideReport {").expect(&shown);
    let filter = shown.find("\ninput WideReportFilter {").expect(&shown);
    assert!(row < filter, "{shown}");
    for n in 1..=30 {
        assert!(
            shown.contains(&format!("\n  measurement{n:02}: Int")),
            "{shown}"
        );
    }
    // Sort orders by column, in lines rather than one per value
    assert!(
        shown.contains("<COLUMN>_ASC | <COLUMN>_DESC, for: PRIMARY_KEY, MEASUREMENT01, "),
        "{shown}"
    );
    assert!(shown.contains("MEASUREMENT30"), "{shown}");
    assert!(!shown.contains("MEASUREMENT01_ASC"), "{shown}");
    // Named, not shown
    assert!(!shown.contains("input WideReportCondition {"), "{shown}");
    assert!(!shown.contains("type WideReportEdge {"), "{shown}");
    let note = shown.lines().last().unwrap();
    assert!(note.starts_with("# Not shown"), "{shown}");
    assert!(
        note.contains("WideReportCondition") && note.contains("WideReportEdge"),
        "{note}"
    );

    // Shown when the search asks for them
    assert!(sdl("wideReportsConnection edges", 4500).contains("type WideReportEdge {"));
    assert!(sdl("wideReportsConnection WideReportCondition", 9000)
        .contains("input WideReportCondition {"));
    let aggregates = sdl("wideReportsConnection grouped aggregates", 9000);
    assert!(
        aggregates.contains("GroupedAggregate") || aggregates.contains("AggregateGroup"),
        "{aggregates}"
    );

    // The setting is the limit; the columns are the last thing to go
    let short = sdl("wideReportsConnection", 2000);
    assert!(short.chars().count() <= 2000, "{short}");
    assert!(short.contains("measurement30: Int"), "{short}");
    assert!(!McpConfig {
        enabled: true,
        max_sdl_chars: 10,
        ..Default::default()
    }
    .problems()
    .is_empty());

    client
        .batch_execute("DROP SCHEMA v18_mcp_wide CASCADE")
        .await
        .unwrap();
}
