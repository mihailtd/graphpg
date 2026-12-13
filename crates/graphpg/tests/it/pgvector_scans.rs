//! Semantic search over an HNSW index with pgvector 1.0's defaults: iterative index scans
//! (`hnsw.iterative_scan = strict_order`) keep reading the index until `first + 1` rows pass
//! the conditions, so a selective `filter`, or a `first` above `hnsw.ef_search` (40), still
//! fills the page with no setting changed. Before 1.0 the scan stopped after `ef_search`
//! candidates and such pages came back short. `minScore` is applied past the limit (see
//! `SqlCompiler::with_min_score`) and keeps the rows a `WHERE` would.
//!
//! Skipped when the database has pgvector older than 1.0.
use crate::common;
use axum::body::Body;
use axum::http::Request;
use graphpg::catalog::CatalogInspector;
use graphpg::schema::SchemaBuilder;
use graphpg::server::{create_pool, create_router, DebugOptions, ServerState};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::OnceCell;
use tokio_postgres::NoTls;
use tower::ServiceExt;

const SCHEMA: &str = "pgvector_scans";
/// Rows of the fixture; `category = id % 100`, so a category holds 1% of them. Enough rows
/// that PostgreSQL reads the HNSW index for a filtered search too (on a few thousand it
/// filters with a sequential scan and sorts what passes).
const ROWS: i32 = 50_000;

async fn client() -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(common::db_url(), NoTls)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

/// The pgvector version, as `(major, minor)`.
async fn pgvector_version(client: &tokio_postgres::Client) -> Option<(u32, u32)> {
    let row = client
        .query_opt(
            "SELECT extversion FROM pg_extension WHERE extname = 'vector'",
            &[],
        )
        .await
        .unwrap()?;
    let version: String = row.get(0);
    let mut parts = version.split('.').map(|p| p.parse().unwrap_or(0));
    Some((parts.next()?, parts.next().unwrap_or(0)))
}

async fn app() -> Option<axum::Router> {
    let client = client().await;
    match pgvector_version(&client).await {
        Some(v) if v >= (1, 0) => {}
        v => {
            eprintln!("SKIPPED: needs pgvector 1.0 or later (found {v:?})");
            return None;
        }
    }
    static FIXTURE: OnceCell<()> = OnceCell::const_new();
    FIXTURE
        .get_or_init(|| async {
            client
                .batch_execute(&format!(
                    "DROP SCHEMA IF EXISTS {SCHEMA} CASCADE; CREATE SCHEMA {SCHEMA};
                     CREATE TABLE {SCHEMA}.docs (
                       id int PRIMARY KEY,
                       category int NOT NULL,
                       embedding public.vector(2) NOT NULL
                     );
                     INSERT INTO {SCHEMA}.docs
                     SELECT i, i % 100, format('[%s,%s]', cos(i * 0.7), sin(i * 0.7))::public.vector
                     FROM generate_series(1, {ROWS}) i;
                     CREATE INDEX docs_embedding ON {SCHEMA}.docs
                       USING hnsw (embedding public.vector_cosine_ops);
                     ANALYZE {SCHEMA}.docs;"
                ))
                .await
                .unwrap();
        })
        .await;
    let catalog = CatalogInspector::new(&client)
        .inspect_schema(SCHEMA)
        .await
        .unwrap();
    let schema = SchemaBuilder::build(&catalog).unwrap();
    Some(create_router(Arc::new(
        ServerState::new(
            create_pool(common::db_url(), 2).unwrap(),
            schema,
            catalog,
            SCHEMA.to_string(),
            DebugOptions::default(),
        )
        .with_introspection(true),
    )))
}

async fn graphql(app: &axum::Router, query: &str) -> Value {
    let request = Request::post("/graphql")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "query": query }).to_string()))
        .unwrap();
    let res = app.clone().oneshot(request).await.unwrap();
    let body: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(body.get("errors").is_none(), "{query}: {body}");
    body["data"].clone()
}

fn scores(hits: &Value) -> Vec<f64> {
    hits.as_array()
        .unwrap()
        .iter()
        .map(|h| h["score"].as_f64().unwrap())
        .collect()
}

#[tokio::test]
async fn hnsw_pages_fill_without_tuning() {
    let Some(app) = app().await else {
        return;
    };

    // The filtered search reads the HNSW index and filters what it returns (else the test
    // would prove nothing about the index). With `hnsw.iterative_scan = off`, pgvector's
    // behaviour before 1.0, this query returns no rows at all, and `first: 50` returns 40.
    let plan: Vec<String> = client()
        .await
        .query(
            &format!(
                "EXPLAIN SELECT id FROM {SCHEMA}.docs WHERE category = 7 \
                 ORDER BY embedding OPERATOR(public.<=>) '[1,0]'::public.vector LIMIT 21"
            ),
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert!(
        plan.iter()
            .any(|l| l.contains("Index Scan using docs_embedding")),
        "{plan:#?}"
    );

    let data = graphql(
        &app,
        "{
           filtered: docsSemanticSearch(vector: [1, 0], first: 20, filter: { category: { equalTo: 7 } }) {
             hasMore hits { score node { category } }
           }
           wide: docsSemanticSearch(vector: [1, 0], first: 50) { hasMore hits { score } }
           floor: docsSemanticSearch(vector: [1, 0], first: 50, minScore: 0.99, filter: { category: { equalTo: 7 } }) {
             hits { score node { category } }
           }
         }",
    )
    .await;

    // A filter passing 1% of the rows: a full page, every hit in the category, best first
    let filtered = &data["filtered"];
    assert_eq!(filtered["hits"].as_array().unwrap().len(), 20, "{filtered}");
    assert_eq!(filtered["hasMore"], true, "{filtered}");
    assert!(filtered["hits"]
        .as_array()
        .unwrap()
        .iter()
        .all(|h| h["node"]["category"] == 7));
    let s = scores(&filtered["hits"]);
    assert!(s.windows(2).all(|w| w[0] >= w[1]), "{s:?}");

    // `first` above `hnsw.ef_search` (40)
    assert_eq!(data["wide"]["hits"].as_array().unwrap().len(), 50);
    assert_eq!(data["wide"]["hasMore"], true);

    // `minScore` with a filter: the category's rows scoring 0.99 or more, as an exact scan
    // counts them
    let expected: i64 = client()
        .await
        .query_one(
            &format!(
                "SELECT count(*) FROM {SCHEMA}.docs WHERE category = 7 \
                 AND 1.0 - (embedding OPERATOR(public.<=>) '[1,0]'::public.vector) >= 0.99"
            ),
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(expected > 0 && expected < 50, "{expected}");
    let floor = scores(&data["floor"]["hits"]);
    assert_eq!(floor.len() as i64, expected, "{floor:?}");
    assert!(floor.iter().all(|s| *s >= 0.99), "{floor:?}");
}
