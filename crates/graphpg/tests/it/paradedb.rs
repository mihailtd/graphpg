//! ParadeDB (pg_search) BM25 search (docs/extensions.md): indexes made `USING paradedb` (its
//! access method since pg_search 0.25, with per-field tokenizers) and the older `USING bm25`
//! both give `<list>Bm25Search` and `/rest/{resource}/search/bm25`, and hybrid search with a
//! vector index. Searched with `pdb.parse` / `pdb.score` where the installed version has them.
//!
//! Runs against `PARADEDB_DATABASE_URL` (the `paradedb/paradedb` image, a service of the CI
//! test job). Skipped without it.
use axum::body::Body;
use axum::http::Request;
use graphpg::catalog::integrations::Integration;
use graphpg::catalog::{CatalogInspector, DatabaseCatalog, SearchIndexKind};
use graphpg::config::Config;
use graphpg::schema::SchemaBuilder;
use graphpg::server::{create_pool, create_router, DebugOptions, ServerState};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::NoTls;
use tower::ServiceExt;

async fn setup(schema: &str, yaml: &str) -> Option<(axum::Router, DatabaseCatalog)> {
    let Ok(url) = std::env::var("PARADEDB_DATABASE_URL") else {
        eprintln!("SKIPPED: set PARADEDB_DATABASE_URL to a PostgreSQL with pg_search (docker.io/paradedb/paradedb:0.28.5-pg18)");
        return None;
    };
    let (db, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    // Locked and unlocked in statements of their own: a batch is one transaction, and the other test
    // must not start before the extensions are committed
    db.batch_execute("SELECT pg_advisory_lock(7461028)")
        .await
        .unwrap();
    db.batch_execute(&format!(
        "CREATE EXTENSION IF NOT EXISTS pg_search;
         CREATE EXTENSION IF NOT EXISTS vector;
         DROP SCHEMA IF EXISTS {schema} CASCADE;
         CREATE SCHEMA {schema};
         SET search_path = {schema}, public;
         CREATE TABLE forums (id int PRIMARY KEY, name text NOT NULL);
         INSERT INTO forums VALUES (1, 'gear'), (2, 'tech');
         CREATE TABLE articles (
           id int PRIMARY KEY,
           forum_id int NOT NULL REFERENCES forums,
           title text NOT NULL,
           body text NOT NULL,
           embedding vector(3) NOT NULL
         );
         INSERT INTO articles VALUES
           (1, 1, 'Running shoes', 'great shoes for running', '[1,0,0]'),
           (2, 2, 'Keyboards', 'mechanical keyboards and switches', '[0,1,0]'),
           (3, 1, 'Shoe rack', 'holds shoes by the door', '[0.9,0.1,0]'),
           (4, 2, 'Trail shoes', 'shoes for running on trails', '[0,0,1]');
         -- The current form: USING paradedb, a tokenizer per field, no key_field
         CREATE INDEX articles_search ON articles
           USING paradedb (id, (title::pdb.simple('stemmer=english')), body);
         CREATE INDEX ON articles USING hnsw (embedding vector_cosine_ops);
         CREATE TABLE notes (id int PRIMARY KEY, text text NOT NULL);
         INSERT INTO notes VALUES (1, 'buy running shoes'), (2, 'call the bank');
         -- The older form
         SET client_min_messages = error;
         CREATE INDEX notes_search ON notes USING bm25 (id, text) WITH (key_field = 'id');
         RESET client_min_messages;
         RESET search_path;"
    ))
    .await
    .unwrap();
    db.batch_execute("SELECT pg_advisory_unlock(7461028)")
        .await
        .unwrap();
    let config = Config::from_yaml(yaml).unwrap();
    let catalog = CatalogInspector::new(&db)
        .inspect_schema_with_config(schema, &config)
        .await
        .unwrap();
    let sdl = SchemaBuilder::build(&catalog).unwrap();
    let app = create_router(Arc::new(
        ServerState::new(
            create_pool(&url, 2).unwrap(),
            sdl,
            catalog.clone(),
            schema.to_string(),
            DebugOptions::default(),
        )
        .with_config(config)
        .with_introspection(true),
    ));
    Some((app, catalog))
}

async fn call(app: &axum::Router, uri: &str, body: Value) -> Value {
    let request = Request::post(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.clone().oneshot(request).await.unwrap();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)))
}

async fn graphql(app: &axum::Router, query: &str) -> Value {
    call(app, "/graphql", json!({ "query": query })).await
}

fn hit_ids(hits: &Value) -> Vec<i64> {
    hits.as_array()
        .unwrap_or_else(|| panic!("{hits}"))
        .iter()
        .map(|h| h["node"]["databaseId"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn paradedb_and_bm25_indexes_are_searched_with_bm25() {
    let Some((app, catalog)) = setup("paradedb_app", "").await else {
        return;
    };

    // Detected as an integration, both indexes, with the current functions
    let paradedb = catalog
        .integration(Integration::ParadeDb)
        .expect("the paradedb integration is active");
    assert_eq!(paradedb.detail, "2 indexes", "{paradedb:?}");
    let kinds: Vec<(&str, &str, &SearchIndexKind)> = catalog
        .search_indexes
        .iter()
        .filter(|i| matches!(i.kind, SearchIndexKind::Bm25 { .. }))
        .map(|i| (i.index_name.as_str(), i.access_method.as_str(), &i.kind))
        .collect();
    let pdb = |text: &[&str]| SearchIndexKind::Bm25 {
        functions: "pdb".to_string(),
        text: text.iter().map(|t| t.to_string()).collect(),
    };
    assert_eq!(
        kinds,
        [
            ("articles_search", "paradedb", &pdb(&["title", "body"])),
            ("notes_search", "bm25", &pdb(&["text"]))
        ],
        "{kinds:?}"
    );

    // The USING paradedb index: the stemmed title field matches "shoe" for "shoes"
    let reply = graphql(
        &app,
        "{ articlesBm25Search(query: \"title:shoes\") { hits { score node { databaseId } } hasMore } }",
    )
    .await;
    assert!(reply.get("errors").is_none(), "{reply}");
    let found = &reply["data"]["articlesBm25Search"];
    let mut ids = hit_ids(&found["hits"]);
    ids.sort();
    assert_eq!(ids, [1, 3, 4], "{reply}");
    let scores: Vec<f64> = found["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["score"].as_f64().unwrap())
        .collect();
    assert!(scores.iter().all(|s| *s > 0.0), "{reply}");
    assert!(
        scores.windows(2).all(|w| w[0] >= w[1]),
        "best first: {reply}"
    );
    assert_eq!(found["hasMore"], false, "{reply}");

    // All fields, scoped with a filter, limited with first
    let reply = graphql(
        &app,
        "{ articlesBm25Search(query: \"running\", first: 1, filter: { forumId: { equalTo: 1 } }) {
             hits { node { databaseId } } hasMore } }",
    )
    .await;
    assert!(reply.get("errors").is_none(), "{reply}");
    assert_eq!(
        hit_ids(&reply["data"]["articlesBm25Search"]["hits"]),
        [1],
        "{reply}"
    );
    assert_eq!(
        reply["data"]["articlesBm25Search"]["hasMore"], false,
        "{reply}"
    );

    // The USING bm25 index
    let reply = graphql(
        &app,
        "{ notesBm25Search(query: \"shoes\") { hits { node { databaseId } } } }",
    )
    .await;
    assert!(reply.get("errors").is_none(), "{reply}");
    assert_eq!(
        hit_ids(&reply["data"]["notesBm25Search"]["hits"]),
        [1],
        "{reply}"
    );

    // Hybrid: the vector ranking and the BM25 one, fused
    let reply = graphql(
        &app,
        "{ articlesHybridSearch(query: \"keyboards\", vector: [0, 1, 0]) { hits { node { databaseId } } } }",
    )
    .await;
    assert!(reply.get("errors").is_none(), "{reply}");
    assert_eq!(
        hit_ids(&reply["data"]["articlesHybridSearch"]["hits"])[0],
        2,
        "{reply}"
    );

    // REST
    let reply = call(
        &app,
        "/rest/articles/search/bm25",
        json!({ "query": "body:trails" }),
    )
    .await;
    let rows: Vec<i64> = reply["hits"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
        .iter()
        .map(|h| h["row"]["id"].as_i64().unwrap())
        .collect();
    assert_eq!(rows, [4], "{reply}");
}

#[tokio::test]
async fn the_paradedb_integration_can_be_switched_off() {
    let Some((app, catalog)) = setup(
        "paradedb_off",
        "extensions:\n  integrations:\n    paradedb: off\n",
    )
    .await
    else {
        return;
    };
    assert!(catalog.integration(Integration::ParadeDb).is_none());
    assert!(!catalog
        .search_indexes
        .iter()
        .any(|i| matches!(i.kind, SearchIndexKind::Bm25 { .. })));
    let reply = graphql(&app, "{ articlesBm25Search(query: \"shoes\") { hasMore } }").await;
    assert!(reply.get("errors").is_some(), "{reply}");
}

/// Counts and groups of a search are answered by ParadeDB's index (`ParadeDB Aggregate Scan`),
/// under row-level security too, and equal what plain SQL counts.
#[tokio::test]
async fn matches_are_counted_highlighted_and_found_with_typos() {
    let Some((app, catalog)) = setup("paradedb_facets", "").await else {
        return;
    };
    let url = std::env::var("PARADEDB_DATABASE_URL").unwrap();
    let (db, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    db.batch_execute(
        "DROP INDEX paradedb_facets.articles_search;
         INSERT INTO paradedb_facets.articles SELECT g, 1 + g % 2, 'Item ' || g, (ARRAY['old shoes','new boots','red hats'])[1 + g % 3], '[1,1,1]' FROM generate_series(10, 3009) g;
         CREATE INDEX articles_search ON paradedb_facets.articles USING paradedb (id, (title::pdb.simple('stemmer=english')), body, forum_id);
         ANALYZE paradedb_facets.articles;
         DO $$ BEGIN CREATE ROLE facets_reader; EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$;
         GRANT USAGE ON SCHEMA paradedb_facets TO facets_reader;
         GRANT SELECT ON paradedb_facets.articles TO facets_reader;
         ALTER TABLE paradedb_facets.articles ENABLE ROW LEVEL SECURITY;
         CREATE POLICY one_forum ON paradedb_facets.articles TO facets_reader USING (forum_id = 1);",
    )
    .await
    .unwrap();

    let reply = graphql(
        &app,
        r#"{ articlesBm25Search(query: "shoes", first: 2) {
              hits { highlight(startSel: "[", stopSel: "]") node { body } } totalCount
              aggregates { max { id } }
              groupedAggregates(groupBy: [FORUM_ID]) { keys count } }
            wrong: articlesBm25Search(query: "shoos") { totalCount }
            typos: articlesBm25Search(query: "shoos", typos: 1) { totalCount hits { score } } }"#,
    )
    .await;
    assert!(reply.get("errors").is_none(), "{reply}");
    let found = &reply["data"]["articlesBm25Search"];
    let counted = db
        .query(
            "SELECT forum_id, count(*), max(id) FROM paradedb_facets.articles WHERE title ~* 'shoe' OR body ~* 'shoes' GROUP BY 1 ORDER BY 1",
            &[],
        )
        .await
        .unwrap();
    let (mut total, mut max, mut groups) = (0, 0, Vec::new());
    for row in counted {
        let (forum, n, id): (i32, i64, i32) = (row.get(0), row.get(1), row.get(2));
        total += n;
        max = max.max(id);
        groups.push(json!({ "keys": [forum], "count": n }));
    }
    assert_eq!(found["totalCount"], json!(total));
    assert_eq!(found["aggregates"]["max"]["id"], json!(max));
    assert_eq!(found["groupedAggregates"], json!(groups));
    assert_eq!(found["hits"].as_array().unwrap().len(), 2);
    let marked = found["hits"][0]["highlight"].as_str().unwrap();
    assert!(marked.to_lowercase().contains("[shoe"), "{found}");
    assert_eq!(reply["data"]["wrong"]["totalCount"], json!(0));
    assert_eq!(reply["data"]["typos"]["totalCount"], json!(total));

    let refused = graphql(
        &app,
        "{ articlesBm25Search(query: \"x\", typos: 9) { hasMore } }",
    )
    .await;
    assert!(refused.to_string().contains("must be 1 or 2"), "{refused}");
    let ranked = graphql(
        &app,
        "{ articlesSemanticSearch(vector: [1,0,0]) { totalCount } }",
    )
    .await;
    assert!(ranked.to_string().contains("ranks rows"), "{ranked}");

    let rest = call(
        &app,
        "/rest/articles/search/bm25",
        json!({ "query": "shoos", "typos": 1, "first": 1, "total": true, "facets": ["forumId"], "highlight": true }),
    )
    .await;
    assert_eq!(rest["total"], json!(total), "{rest}");
    assert_eq!(
        rest["facets"]["forumId"].as_array().unwrap().len(),
        2,
        "{rest}"
    );

    // The index answers the grouping by itself, and the policy holds in it
    let field = graphpg::planner::RequestField::new("articlesBm25Search")
        .with_argument("query", json!("shoes"))
        .with_children(vec![
            graphpg::planner::RequestField::new("totalCount"),
            graphpg::planner::RequestField::new("groupedAggregates")
                .with_argument("groupBy", json!(["FORUM_ID"]))
                .with_children(vec![
                    graphpg::planner::RequestField::new("keys"),
                    graphpg::planner::RequestField::new("count"),
                ]),
        ]);
    let plan = graphpg::planner::QueryPlanner::new(&catalog, "paradedb_facets")
        .plan_request(&graphpg::planner::RequestOperation::query(vec![field]))
        .unwrap();
    let query = graphpg::compiler::SqlCompiler::compile(&plan);
    db.batch_execute("SET ROLE facets_reader").await.unwrap();
    let explained: Vec<String> = db
        .query(&format!("EXPLAIN (COSTS OFF) {}", query.sql), &[&"shoes"])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    let scans = explained
        .iter()
        .filter(|l| l.contains("ParadeDB Aggregate Scan"))
        .count();
    assert_eq!(scans, 2, "{}\n{}", query.sql, explained.join("\n"));
    let seen: Value = db.query_one(&query.sql, &[&"shoes"]).await.unwrap().get(0);
    assert_eq!(
        seen["articlesBm25Search"]["groupedAggregates"],
        json!([groups[0]]),
        "{seen}"
    );
}
