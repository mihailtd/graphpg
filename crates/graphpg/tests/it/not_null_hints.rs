//! Values PostgreSQL cannot declare `NOT NULL` (#282): composite type attributes, view
//! columns and function results. `@notNull` in their comment makes them non-null (and, for
//! an array, its elements too), a `NOT NULL` domain does for an attribute what it does for a
//! column, and a view's declared key is non-null.
//!
//! Uses a `not_null_hints` schema created on demand (recreated when `FIXTURE_VERSION` changes).
use crate::common;
use axum::body::Body;
use axum::http::{header, Request};
use graphpg::catalog::CatalogInspector;
use graphpg::config::Config;
use graphpg::execution::ExecutionEngine;
use graphpg::planner::QueryPlanner;
use graphpg::schema::SchemaBuilder;
use graphpg::server::{create_pool, create_router, DebugOptions, ServerState};
use graphpg::DatabaseCatalog;
use http_body_util::BodyExt;
use serde_json::json;
use std::sync::Arc;
use tokio_postgres::NoTls;
use tower::ServiceExt;

const SCHEMA: &str = "not_null_hints";
const FIXTURE_VERSION: &str = "not_null_hints v3";

const FIXTURE_SQL: &str = r#"
CREATE SCHEMA not_null_hints;
SET LOCAL search_path = not_null_hints;

CREATE DOMAIN amount AS numeric NOT NULL CHECK (VALUE >= 0);

-- Composite types: a hint on an attribute, a NOT NULL domain, a hint on an array of composites
CREATE TYPE order_line AS (title text, quantity numeric, note text);
COMMENT ON COLUMN order_line.title IS E'What was sold.\n@notNull';
COMMENT ON COLUMN order_line.note IS '@name remark';
CREATE TYPE order_result AS (id int, total amount, lines order_line[], tags text[], memo text);
COMMENT ON COLUMN order_result.lines IS '@notNull';

CREATE TABLE orders (id int PRIMARY KEY, payload jsonb NOT NULL DEFAULT '[]', labels text[]);
INSERT INTO orders VALUES (1, '[{"title": "a"}, {"title": "b", "note": "n"}]', '{x,y}');

-- A view with a declared key and a hinted column
CREATE VIEW order_items AS
    SELECT o.id AS order_id, l.ord::int AS position, l.value->>'title' AS title, l.value->>'note' AS note
    FROM orders o, jsonb_array_elements(o.payload) WITH ORDINALITY l(value, ord);
COMMENT ON VIEW order_items IS E'Lines of orders.\n@primaryKey order_id, position';
COMMENT ON COLUMN order_items.title IS '@notNull';

-- A simple view: its key is its base table's; a hinted array column
CREATE VIEW order_labels AS SELECT id, labels FROM orders;
COMMENT ON COLUMN order_labels.labels IS '@notNull';

-- A materialized view keyed by a unique index, which allows nulls
CREATE MATERIALIZED VIEW order_codes AS SELECT id, NULLIF(id, 1)::text AS code FROM orders;
CREATE UNIQUE INDEX order_codes_code ON order_codes (code);

-- Functions: one row, a set of values, an array, and one without the hint
CREATE FUNCTION save_order(n int, l order_line) RETURNS order_result LANGUAGE sql VOLATILE
    AS $$ SELECT ROW(n, n, ARRAY[l], ARRAY['a', NULL], NULL)::not_null_hints.order_result $$;
COMMENT ON FUNCTION save_order(int, order_line) IS E'Saves an order.\n@notNull';
CREATE FUNCTION order_numbers(n int) RETURNS SETOF int LANGUAGE sql STABLE
    AS $$ SELECT generate_series(1, n) $$;
COMMENT ON FUNCTION order_numbers(int) IS '@notNull';
CREATE FUNCTION order_tags(n int) RETURNS text[] LANGUAGE sql STABLE
    AS $$ SELECT array_fill('t'::text, ARRAY[n]) $$;
COMMENT ON FUNCTION order_tags(int) IS '@notNull';
CREATE FUNCTION find_order(n int) RETURNS order_result LANGUAGE sql STABLE
    AS $$ SELECT NULL::not_null_hints.order_result $$;
"#;

async fn connect() -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(common::db_url(), NoTls)
        .await
        .expect("Failed to connect to PostgreSQL");
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            eprintln!("connection error: {}", e);
        }
    });
    client
}

/// Creates the fixture schema once (serialised by an advisory lock, since tests run
/// concurrently), recreating it when the fixture changed.
async fn ensure_fixture(client: &tokio_postgres::Client) {
    client
        .execute("SELECT pg_advisory_lock(424282)", &[])
        .await
        .unwrap();
    let version: Option<String> = client
        .query_opt(
            "SELECT obj_description(oid, 'pg_namespace') FROM pg_namespace WHERE nspname = $1",
            &[&SCHEMA],
        )
        .await
        .unwrap()
        .and_then(|row| row.get(0));
    if version.as_deref() != Some(FIXTURE_VERSION) {
        client
            .batch_execute(&format!(
                "BEGIN; DROP SCHEMA IF EXISTS {SCHEMA} CASCADE; {FIXTURE_SQL} COMMENT ON SCHEMA {SCHEMA} IS '{FIXTURE_VERSION}'; COMMIT;"
            ))
            .await
            .expect("fixture setup failed");
    }
    client
        .execute("SELECT pg_advisory_unlock(424282)", &[])
        .await
        .unwrap();
}

struct Env {
    client: tokio_postgres::Client,
    schema: apollo_compiler::validation::Valid<apollo_compiler::Schema>,
    catalog: DatabaseCatalog,
    sdl: String,
}

async fn setup_with(config: &str) -> Env {
    let client = connect().await;
    ensure_fixture(&client).await;
    let config = Config::from_yaml(config).expect("config parses");
    let catalog = CatalogInspector::new(&client)
        .inspect_schema_with_config(SCHEMA, &config)
        .await
        .expect("inspection failed");
    let sdl = SchemaBuilder::generate_sdl(&catalog);
    let schema =
        SchemaBuilder::build(&catalog).unwrap_or_else(|e| panic!("invalid schema: {e}\n{sdl}"));
    Env {
        client,
        schema,
        catalog,
        sdl,
    }
}

async fn setup() -> Env {
    setup_with("").await
}

impl Env {
    async fn try_run(&self, query: &str) -> Result<serde_json::Value, String> {
        let doc = apollo_compiler::ExecutableDocument::parse_and_validate(
            &self.schema,
            query,
            "q.graphql",
        )
        .map_err(|e| format!("validation: {e}"))?;
        let plan = QueryPlanner::new(&self.catalog, SCHEMA)
            .plan(&doc)
            .map_err(|e| format!("planning: {e}"))?;
        let result = ExecutionEngine::execute(&self.client, &plan)
            .await
            .map_err(|e| format!("execution: {e}"))?;
        Ok(result["data"].clone())
    }

    /// SDL block of type/input `name`.
    fn type_sdl(&self, keyword: &str, name: &str) -> String {
        let start = self
            .sdl
            .find(&format!("{keyword} {name} "))
            .unwrap_or_else(|| panic!("no {keyword} {name} in SDL:\n{}", self.sdl));
        let end = self.sdl[start..]
            .find("\n}")
            .map(|e| start + e)
            .unwrap_or(self.sdl.len());
        self.sdl[start..end].to_string()
    }
}

/// The first JSON Schema object in `value` with a property `name`.
fn object_with_property<'a>(
    value: &'a serde_json::Value,
    name: &str,
) -> Option<&'a serde_json::Value> {
    match value {
        serde_json::Value::Object(map) => {
            if map.get("properties").is_some_and(|p| p.get(name).is_some()) {
                return Some(value);
            }
            map.values().find_map(|v| object_with_property(v, name))
        }
        serde_json::Value::Array(items) => items.iter().find_map(|v| object_with_property(v, name)),
        _ => None,
    }
}

#[tokio::test]
async fn composite_attributes_are_non_null_when_hinted_or_a_not_null_domain() {
    let env = setup().await;
    let line = env.type_sdl("type", "OrderLine");
    // `@notNull` on the attribute; the rest of its comment is still its description
    assert!(
        line.contains("\"\"\"What was sold.\"\"\"\n  title: String!"),
        "{line}"
    );
    assert!(!env.sdl.contains("@notNull"), "a hint leaked into the SDL");
    assert!(line.contains("  quantity: Decimal\n"), "{line}");
    // `@name` names an attribute too
    assert!(line.contains("  remark: String"), "{line}");
    let input = env.type_sdl("input", "OrderLineInput");
    assert!(input.contains("  title: String!"), "{input}");

    let result = env.type_sdl("type", "OrderResult");
    // A NOT NULL domain, as for a column
    assert!(result.contains("  total: Decimal!"), "{result}");
    // `@notNull` on an array: the array and its elements
    assert!(result.contains("  lines: [OrderLine!]!"), "{result}");
    // Without a hint: nullable, elements too
    assert!(result.contains("  tags: [String]\n"), "{result}");
    assert!(result.contains("  memo: String"), "{result}");
    let input = env.type_sdl("input", "OrderResultInput");
    assert!(input.contains("  total: Decimal!"), "{input}");
    assert!(input.contains("  lines: [OrderLineInput!]!"), "{input}");
}

#[tokio::test]
async fn view_keys_and_hinted_view_columns_are_non_null() {
    let env = setup().await;
    // A declared key (`@primaryKey`) and a hinted column; the other column stays nullable
    let item = env.type_sdl("type", "OrderItem");
    for field in ["orderId: Int!", "position: Int!", "title: String!"] {
        assert!(item.contains(field), "{field} in {item}");
    }
    assert!(item.contains("  note: String"), "{item}");
    assert!(env
        .sdl
        .contains("orderItem(orderId: Int!, position: Int!): OrderItem"));

    // A simple view's key comes from its base table's primary key; a hinted array column
    let label = env.type_sdl("type", "OrderLabel");
    assert!(label.contains("  databaseId: Int!"), "{label}");
    assert!(label.contains("  labels: [String!]!"), "{label}");
    // A hinted column without a default is required on create; the key is filled by the
    // base table, so it is not
    let create = env.type_sdl("input", "CreateOrderLabelInput");
    assert!(create.contains("  id: Int\n"), "{create}");
    assert!(create.contains("  labels: [String!]!"), "{create}");

    // A materialized view's unique index allows nulls: its column stays nullable
    let code = env.type_sdl("type", "OrderCode");
    assert!(code.contains("  code: String\n"), "{code}");

    let data = env
        .try_run("{ orderItem(orderId: 1, position: 2) { orderId position title note } }")
        .await
        .unwrap();
    assert_eq!(
        data["orderItem"],
        json!({ "orderId": 1, "position": 2, "title": "b", "note": "n" })
    );
}

#[tokio::test]
async fn function_results_are_non_null_when_hinted() {
    let env = setup().await;
    assert!(
        env.sdl
            .contains("saveOrder(n: Int!, l: OrderLineInput!): OrderResult!"),
        "{}",
        env.sdl
    );
    assert!(env.sdl.contains("orderNumbers(n: Int!): [Int!]!"));
    assert!(env.sdl.contains("orderTags(n: Int!): [String!]!"));
    // Without the hint a function may return null
    assert!(env.sdl.contains("findOrder(n: Int!): OrderResult\n"));

    let data = env
        .try_run("{ orderNumbers(n: 3) orderTags(n: 2) findOrder(n: 1) { id } }")
        .await
        .unwrap();
    assert_eq!(data["orderNumbers"], json!([1, 2, 3]));
    assert_eq!(data["orderTags"], json!(["t", "t"]));
    assert_eq!(data["findOrder"], json!(null));

    env.client.batch_execute("BEGIN").await.unwrap();
    let data = env
        .try_run(
            r#"mutation { saveOrder(n: 7, l: { title: "x", quantity: "2", remark: "r" }) {
                id total lines { title quantity remark } tags memo } }"#,
        )
        .await;
    env.client.batch_execute("ROLLBACK").await.unwrap();
    assert_eq!(
        data.unwrap()["saveOrder"],
        json!({
            "id": 7,
            "total": "7",
            "lines": [{ "title": "x", "quantity": "2", "remark": "r" }],
            "tags": ["a", null],
            "memo": null
        })
    );
}

#[tokio::test]
async fn hinted_input_fields_are_required() {
    let env = setup().await;
    // In the query
    let err = env
        .try_run(r#"mutation { saveOrder(n: 1, l: { quantity: "2" }) { id } }"#)
        .await
        .unwrap_err();
    assert!(err.contains("title"), "{err}");
    let err = env
        .try_run(r#"mutation { saveOrder(n: 1, l: { title: null }) { id } }"#)
        .await
        .unwrap_err();
    assert!(err.contains("title"), "{err}");

    // In variables, over HTTP
    let pool = create_pool(common::db_url(), 2).unwrap();
    let state = Arc::new(ServerState::new(
        pool,
        env.schema.clone(),
        env.catalog.clone(),
        SCHEMA.to_string(),
        DebugOptions::default(),
    ));
    let body = json!({
        "query": "mutation($l: OrderLineInput!) { saveOrder(n: 1, l: $l) { id } }",
        "variables": { "l": { "quantity": "2" } }
    });
    let request = Request::builder()
        .method("POST")
        .uri("/graphql")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let response = create_router(state).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(json["data"]["saveOrder"].is_null(), "{json}");
    let message = json["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(message.contains("title"), "{status} {json}");
}

#[tokio::test]
async fn openapi_lists_non_null_attributes_as_required() {
    let env = setup().await;
    let doc =
        graphpg::openapi::OpenApiGenerator::generate_for(&env.catalog, &Config::default(), SCHEMA);
    let result = object_with_property(&doc, "total").expect("the OrderResult schema");
    assert_eq!(result["required"], json!(["total", "lines"]), "{result}");
    let line = object_with_property(&doc, "remark").expect("the OrderLine schema");
    assert_eq!(line["required"], json!(["title"]), "{line}");
}
