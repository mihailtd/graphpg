//! Parquet files through pg_duckdb (docs/foreign-data.md): loaded into a materialized view, or
//! into a regular table with `INSERT ... SELECT` (pg_duckdb 1.2), they are served and joined
//! like a table; a plain view over `read_parquet`, or a DuckDB foreign table (pg_duckdb 1.2.3),
//! cannot be served itself (DuckDB runs the whole statement, and does not parse graphpg's
//! SQL/JSON).
//!
//! Runs against `DUCKDB_DATABASE_URL` (the `pgduckdb/pgduckdb:18` image, a service of the CI
//! test job). Skipped without it.
use axum::body::Body;
use axum::http::Request;
use graphpg::catalog::CatalogInspector;
use graphpg::config::Config;
use graphpg::schema::SchemaBuilder;
use graphpg::server::{create_pool, create_router, DebugOptions, ServerState};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::NoTls;
use tower::ServiceExt;

const CONFIG: &str = "
entities:
  sales:
    primary_key: [id]
    foreign_keys:
      sales_customer:
        columns: [customer_id]
        references: { table: customers }
        field_name: customer
        reverse_field_name: sales
  sales_live:
    primary_key: [id]
  sales_file:
    primary_key: [id]
  regions_file:
    omit: true
";

async fn app() -> Option<(axum::Router, Vec<String>)> {
    let Ok(url) = std::env::var("DUCKDB_DATABASE_URL") else {
        eprintln!("SKIPPED: set DUCKDB_DATABASE_URL to a PostgreSQL with pg_duckdb (docker.io/pgduckdb/pgduckdb:18-v1.2.3)");
        return None;
    };
    let (db, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    db.batch_execute(
        "SELECT pg_advisory_lock(7461027);
         CREATE EXTENSION IF NOT EXISTS pg_duckdb;
         DROP SCHEMA IF EXISTS parquet_app CASCADE;
         CREATE SCHEMA parquet_app;
         SET search_path = parquet_app, public;
         CREATE TABLE customers (id int PRIMARY KEY, name text NOT NULL);
         INSERT INTO customers VALUES (1, 'Acme'), (2, 'Globex');",
    )
    .await
    .unwrap();
    // The file, written by DuckDB
    db.batch_execute(
        "SELECT * FROM duckdb.raw_query($$
           COPY (SELECT * FROM (VALUES (1, 1, 10.5), (2, 1, 20.0), (3, 2, 7.25)) t(id, customer_id, total))
           TO '/tmp/graphpg_sales.parquet' (FORMAT parquet)
         $$);
         CREATE MATERIALIZED VIEW sales AS
           SELECT r['id']::int AS id, r['customer_id']::int AS customer_id, r['total']::float8 AS total
           FROM read_parquet('/tmp/graphpg_sales.parquet') r;
         CREATE UNIQUE INDEX ON sales (id);
         REFRESH MATERIALIZED VIEW CONCURRENTLY sales;
         CREATE TABLE orders (
           id int PRIMARY KEY,
           customer_id int NOT NULL REFERENCES customers,
           total numeric(12,2) NOT NULL
         );
         INSERT INTO orders (id, customer_id, total)
           SELECT r['id']::int, r['customer_id']::int, r['total']::numeric(12,2)
           FROM read_parquet('/tmp/graphpg_sales.parquet') r;
         CREATE VIEW sales_live AS
           SELECT r['id']::int AS id, r['total']::float8 AS total
           FROM read_parquet('/tmp/graphpg_sales.parquet') r;
         CREATE FOREIGN TABLE sales_file () SERVER duckdb
           OPTIONS (location '/tmp/graphpg_sales.parquet');
         COPY (SELECT * FROM (VALUES (1, 'North'), (2, 'South')) t(id, name))
           TO '/tmp/graphpg_regions.csv' (FORMAT csv, HEADER true);
         CREATE FOREIGN TABLE regions_file () SERVER duckdb
           OPTIONS (location '/tmp/graphpg_regions.csv');
         CREATE MATERIALIZED VIEW regions AS SELECT * FROM regions_file;
         CREATE UNIQUE INDEX ON regions (id);
         REFRESH MATERIALIZED VIEW CONCURRENTLY regions;
         CREATE TABLE loaded (id int PRIMARY KEY, total numeric(12,2) NOT NULL);
         INSERT INTO loaded SELECT id, total FROM sales_file;
         CREATE TABLE order_summaries (customer_id int PRIMARY KEY, orders bigint NOT NULL, median_total float8);
         SET duckdb.force_execution = on;
         INSERT INTO order_summaries (customer_id, orders, median_total)
           SELECT customer_id, count(*), percentile_cont(0.5) WITHIN GROUP (ORDER BY total) FROM orders GROUP BY customer_id
           ON CONFLICT (customer_id) DO UPDATE SET orders = excluded.orders, median_total = excluded.median_total;
         RESET duckdb.force_execution;
         RESET search_path;
         SELECT pg_advisory_unlock(7461027);",
    )
    .await
    .unwrap();
    let config = Config::from_yaml(CONFIG).unwrap();
    let inspector = CatalogInspector::new(&db);
    let catalog = inspector
        .inspect_schema_with_config("parquet_app", &config)
        .await
        .unwrap();
    let advice = inspector
        .advise_foreign_tables(&["parquet_app"], &catalog, &config.auth)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.message)
        .collect();
    let schema = SchemaBuilder::build(&catalog).unwrap();
    let router = create_router(Arc::new(
        ServerState::new(
            create_pool(&url, 2).unwrap(),
            schema,
            catalog,
            "parquet_app".to_string(),
            DebugOptions::default(),
        )
        .with_config(config)
        .with_introspection(true),
    ));
    Some((router, advice))
}

async fn graphql(app: &axum::Router, query: &str) -> Value {
    let request = Request::post("/graphql")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "query": query }).to_string()))
        .unwrap();
    let res = app.clone().oneshot(request).await.unwrap();
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[tokio::test]
async fn files_read_by_duckdb_are_served_once_loaded() {
    let Some((app, advice)) = app().await else {
        return;
    };
    let reply = graphql(
        &app,
        "{ customer(id: 1) { name sales { databaseId total } }
           sale(id: 3) { total customer { name } }
           salesConnection { aggregates { sum { total } } } }",
    )
    .await;
    assert!(reply.get("errors").is_none(), "{reply}");
    let data = &reply["data"];
    let mut totals: Vec<f64> = data["customer"]["sales"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
        .iter()
        .map(|s| s["total"].as_f64().unwrap())
        .collect();
    totals.sort_by(f64::total_cmp);
    assert_eq!(totals, [10.5, 20.0], "{reply}");
    assert_eq!(data["sale"]["customer"]["name"], "Globex", "{reply}");
    assert_eq!(
        data["salesConnection"]["aggregates"]["sum"]["total"], 37.75,
        "{reply}"
    );

    // Loaded into a table: its keys, foreign key and NOT NULL columns come from the catalog
    let reply = graphql(
        &app,
        "{ ordersConnection(orderBy: [ID_ASC]) { totalCount nodes { total customer { name } } } }",
    )
    .await;
    assert!(reply.get("errors").is_none(), "{reply}");
    assert_eq!(
        reply["data"]["ordersConnection"],
        json!({ "totalCount": 3, "nodes": [
            { "total": "10.50", "customer": { "name": "Acme" } },
            { "total": "20.00", "customer": { "name": "Acme" } },
            { "total": "7.25", "customer": { "name": "Globex" } },
        ] }),
        "{reply}"
    );

    // A plain view over the file: DuckDB runs the statement and rejects its SQL/JSON (the
    // guide says so; if this starts passing, the guide can relax)
    let reply = graphql(&app, "{ salesLive { total } }").await;
    assert_eq!(
        reply["errors"][0]["extensions"]["code"], "INTERNAL_SERVER_ERROR",
        "{reply}"
    );

    // DuckDB foreign tables (pg_duckdb 1.2.3): their columns are read from the file, and they
    // load like the read functions
    let reply = graphql(
        &app,
        "{ regionsConnection(orderBy: [ID_ASC]) { nodes { databaseId name } }
           loadedConnection { aggregates { sum { total } } } }",
    )
    .await;
    assert!(reply.get("errors").is_none(), "{reply}");
    assert_eq!(
        reply["data"]["regionsConnection"]["nodes"],
        json!([{ "databaseId": "1", "name": "North" }, { "databaseId": "2", "name": "South" }]),
        "{reply}"
    );
    assert_eq!(
        reply["data"]["loadedConnection"]["aggregates"]["sum"]["total"], 37.75,
        "{reply}"
    );

    // What DuckDB computed from PostgreSQL's own tables
    let reply = graphql(
        &app,
        "{ orderSummariesConnection(orderBy: [CUSTOMER_ID_ASC]) { nodes { customerId orders medianTotal } } }",
    )
    .await;
    assert_eq!(
        reply["data"]["orderSummariesConnection"]["nodes"],
        json!([
            { "customerId": 1, "orders": "2", "medianTotal": 15.25 },
            { "customerId": 2, "orders": "1", "medianTotal": 7.25 },
        ]),
        "{reply}"
    );

    // Served directly they fail like the view, and `graphpg advise` says so (and nothing else:
    // they need no user mapping, no ANALYZE). A hidden one gets no advice.
    let reply = graphql(&app, "{ salesFile { total } }").await;
    assert_eq!(
        reply["errors"][0]["extensions"]["code"], "INTERNAL_SERVER_ERROR",
        "{reply}"
    );
    assert_eq!(advice.len(), 1, "{advice:#?}");
    assert!(
        advice[0].contains("parquet_app.sales_file") && advice[0].contains("omit: true"),
        "{advice:#?}"
    );
}
