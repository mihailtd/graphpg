//! Shared metrics (docs/metrics.md): aggregate expressions defined once, in a table's comment
//! (`@metric`) or in graphpg.yaml, served by GraphQL, REST, OpenAPI and MCP; and what search
//! results can be counted by (`totalCount`, `aggregates`, `groupedAggregates`).
use crate::common;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use graphpg::catalog::{CatalogInspector, DatabaseCatalog};
use graphpg::config::Config;
use graphpg::schema::SchemaBuilder;
use graphpg::server::{create_pool, create_router, ServerState};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::{Client, NoTls};
use tower::ServiceExt;

const YAML: &str = r#"
mcp: { enabled: true }
entities:
  visits:
    metrics:
      revenue: { sql: "sum(fee) FILTER (WHERE status = 'done')", description: "Fees of the visits that took place" }
"#;

fn fixture(schema: &str) -> String {
    format!(
        r#"
CREATE EXTENSION IF NOT EXISTS pg_trgm;
DROP SCHEMA IF EXISTS {schema} CASCADE;
CREATE SCHEMA {schema};
SET search_path = {schema}, public;
CREATE TABLE clinics (id int PRIMARY KEY, name text NOT NULL);
INSERT INTO clinics VALUES (1, 'North'), (2, 'South'), (3, 'Empty');
CREATE TABLE visits (
    id int PRIMARY KEY,
    clinic_id int NOT NULL REFERENCES clinics,
    status text NOT NULL,
    fee numeric NOT NULL,
    day date NOT NULL,
    note text NOT NULL,
    took interval
);
CREATE INDEX ON visits (clinic_id);
CREATE INDEX ON visits USING gin (to_tsvector('english', note));
CREATE INDEX ON visits USING gin (note gin_trgm_ops);
INSERT INTO visits VALUES
    (1, 1, 'done',    50, '2026-01-05', 'annual checkup',    '20 min'),
    (2, 1, 'no_show', 50, '2026-01-20', 'annual checkup',    NULL),
    (3, 1, 'done',    70, '2026-03-02', 'glucose follow up', '40 min'),
    (4, 2, 'done',    30, '2026-03-09', 'glucose checkup',   '30 min'),
    (5, 2, 'no_show', 30, '2026-03-10', 'vaccination',       NULL);
COMMENT ON TABLE visits IS 'Appointments.
@metric noShowRate: 100.0 * count(*) FILTER (WHERE status = ''no_show'') / nullif(count(*), 0) -- Share of missed visits, in percent
@metric visitCount: count(*)
@metric averageStay: avg(took) -- Time a visit takes
@metric anyMissed: bool_or(status = ''no_show'')
@metric revenue: sum(fee)
@metric notAnAggregate: fee * 2
@metric constant: 1
@metric manyRows: unnest(array_agg(fee))
@metric dividesByZero: 100.0 * count(*) / count(*)
@metric unknownColumn: sum(price)
@metric escapes: count(*)) FROM clinics; DROP TABLE clinics; --
@metric nothing';
CREATE TABLE visits_by_owner AS SELECT id, clinic_id, status FROM visits;
ALTER TABLE visits_by_owner ADD PRIMARY KEY (id);
COMMENT ON TABLE visits_by_owner IS '@metric missed: count(*) FILTER (WHERE status = ''no_show'')';
RESET search_path;
"#
    )
}

async fn connect() -> Client {
    let (client, connection) = tokio_postgres::connect(common::db_url(), NoTls)
        .await
        .expect("connect to the test database");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

/// A schema of its own for each test, so that they run side by side.
async fn app(schema: &str) -> (axum::Router, DatabaseCatalog, Client) {
    let client = connect().await;
    client
        .batch_execute("SELECT pg_advisory_lock(7461001)")
        .await
        .unwrap();
    client.batch_execute(&fixture(schema)).await.unwrap();
    client
        .batch_execute("SELECT pg_advisory_unlock(7461001)")
        .await
        .unwrap();
    let config = Config::from_yaml(YAML).unwrap();
    let catalog = CatalogInspector::new(&client)
        .inspect_schema_with_config(schema, &config)
        .await
        .expect("inspect");
    let sdl = SchemaBuilder::build(&catalog).expect("schema");
    let state = ServerState::new(
        create_pool(common::db_url(), 2).expect("pool"),
        sdl,
        catalog.clone(),
        schema.to_string(),
        Default::default(),
    )
    .with_config(config)
    .with_introspection(true)
    .with_openapi_spec(true);
    state.rebuild_mcp_index();
    (create_router(Arc::new(state)), catalog, client)
}

async fn send(app: &axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let res = app.clone().oneshot(request).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes).to_string()));
    (status, body)
}

async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::post(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, request).await
}

async fn get(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
    send(app, Request::get(uri).body(Body::empty()).unwrap()).await
}

async fn data(app: &axum::Router, query: &str) -> Value {
    let (_, reply) = post(app, "/graphql", json!({ "query": query })).await;
    assert!(reply.get("errors").is_none(), "{query}\n{reply}");
    reply["data"].clone()
}

#[tokio::test]
async fn metrics_come_from_comments_and_the_config_and_wrong_ones_are_left_out() {
    let (app, catalog, client) = app("metrics_defs").await;
    let visits = catalog.find_table("metrics_defs", "visits").unwrap();
    let names: Vec<&str> = visits.metrics.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "noShowRate",
            "visitCount",
            "averageStay",
            "anyMissed",
            "revenue"
        ]
    );
    // The hint lines are not part of the description; the config's definition wins
    assert_eq!(visits.description.as_deref(), Some("Appointments."));
    assert!(visits.metric("revenue").unwrap().sql.contains("FILTER"));

    // The meaning and the unit are in the schema
    let doc = data(
        &app,
        "{ __type(name: \"VisitMetricsAggregate\") { fields { name description type { name } } } }",
    )
    .await;
    let fields = doc["__type"]["fields"].as_array().unwrap();
    assert_eq!(
        fields[0],
        json!({ "name": "noShowRate", "description": "Share of missed visits, in percent", "type": { "name": "Float" } })
    );
    assert_eq!(fields[2]["type"]["name"], "Interval");
    assert_eq!(fields[3]["type"]["name"], "Boolean");

    // The same mistakes in graphpg.yaml are config errors, each with its place
    for (sql, reason) in [
        ("fee * 2", "aggregates nothing"),
        ("sum(price)", "price"),
        ("100 * count(*) / count(*)", "nullif"),
        ("sum(fee)) FROM visits; --", "unbalanced parentheses"),
        ("sum(sum(fee)) OVER ()", "window"),
    ] {
        let yaml =
            format!("entities: {{ visits: {{ metrics: {{ wrong: {{ sql: {sql:?} }} }} }} }}");
        let error = CatalogInspector::new(&client)
            .inspect_schema_with_config("metrics_defs", &Config::from_yaml(&yaml).unwrap())
            .await
            .expect_err(sql)
            .to_string();
        assert!(
            error.contains("entities.visits.metrics.wrong.sql") && error.contains(reason),
            "{sql}: {error}"
        );
    }

    // Read inside a transaction (the pruning role's): a refused metric does not abort it
    client.batch_execute("BEGIN").await.unwrap();
    let again = CatalogInspector::new(&client)
        .inspect_schema_with_config("metrics_defs", &Config::from_yaml(YAML).unwrap())
        .await
        .unwrap();
    client.batch_execute("COMMIT").await.unwrap();
    assert_eq!(
        again.find_table("metrics_defs", "visits").unwrap().metrics,
        visits.metrics
    );
}

#[tokio::test]
async fn graphql_serves_metrics_in_totals_groups_and_relations() {
    let (app, _, _) = app("metrics_graphql").await;
    let all = "metrics { noShowRate visitCount averageStay anyMissed revenue }";
    let d = data(
        &app,
        &format!(
            r#"{{
              visitsConnection {{
                totalCount
                aggregates {{ {all} sum {{ fee }} }}
                missed: aggregates(filter: {{ status: {{ equalTo: "no_show" }} }}) {{ metrics {{ visitCount revenue }} }}
              }}
              distinctFiltered: visitsConnection {{ aggregates(filter: {{ clinicId: {{ equalTo: 2 }} }}) {{ distinctCount {{ status }} }} }}
              onlyFiltered: visitsConnection {{ aggregates(filter: {{ clinicId: {{ equalTo: 2 }} }}) {{ metrics {{ n: visitCount }} }} }}
              nobody: visitsConnection(filter: {{ status: {{ equalTo: "?" }} }}) {{ aggregates {{ {all} }} }}
            }}"#
        ),
    )
    .await;
    let c = &d["visitsConnection"];
    assert_eq!(
        c["aggregates"]["metrics"],
        json!({ "noShowRate": 40.0, "visitCount": 5, "averageStay": "PT30M", "anyMissed": true, "revenue": 150 }),
        "{c}"
    );
    assert_eq!(c["aggregates"]["sum"]["fee"], json!(230));
    assert_eq!(
        c["missed"]["metrics"],
        json!({ "visitCount": 2, "revenue": null })
    );
    assert_eq!(
        d["onlyFiltered"]["aggregates"]["metrics"],
        json!({ "n": 2 })
    );
    assert_eq!(
        d["distinctFiltered"]["aggregates"]["distinctCount"],
        json!({ "status": 2 })
    );
    assert_eq!(
        d["nobody"]["aggregates"]["metrics"],
        json!({ "noShowRate": null, "visitCount": 0, "averageStay": null, "anyMissed": null, "revenue": null })
    );

    // Groups, conditions on them, and the months without visits
    let d = data(
        &app,
        r#"{
          visitsConnection {
            byClinic: groupedAggregates(groupBy: [CLINIC_ID]) { keys metrics { noShowRate revenue } }
            worst: groupedAggregates(groupBy: [CLINIC_ID], having: { metrics: { noShowRate: { greaterThan: 40 } } }) { keys }
            byMonth: groupedAggregates(groupBy: [DAY_TRUNCATED_TO_MONTH], fillGaps: true) { keys metrics { visitCount noShowRate } }
          }
          alone: visitsConnection {
            groupedAggregates(groupBy: [CLINIC_ID], having: { metrics: { revenue: { lessThan: 100 } } }) { keys count metrics { revenue } }
          }
          filled: visitsConnection {
            groupedAggregates(groupBy: [DAY_TRUNCATED_TO_MONTH], fillGaps: true) { count metrics { visitCount } }
          }
        }"#,
    )
    .await;
    let c = &d["visitsConnection"];
    let near = |v: &Value, n: f64| (v.as_f64().unwrap() - n).abs() < 1e-9;
    assert!(
        near(&c["byClinic"][0]["metrics"]["noShowRate"], 100.0 / 3.0),
        "{c}"
    );
    assert_eq!(
        c["byClinic"][1]["metrics"],
        json!({ "noShowRate": 50.0, "revenue": 30 })
    );
    assert_eq!(c["worst"], json!([{ "keys": [2] }]));
    assert_eq!(
        c["byMonth"][1],
        json!({ "keys": ["2026-02-01"], "metrics": { "visitCount": 0, "noShowRate": null } })
    );
    assert_eq!(
        d["alone"]["groupedAggregates"],
        json!([{ "keys": [2], "count": 1 + 1, "metrics": { "revenue": 30 } }])
    );
    assert_eq!(
        d["filled"]["groupedAggregates"],
        json!([
            { "count": 2, "metrics": { "visitCount": 2 } },
            { "count": 0, "metrics": { "visitCount": 0 } },
            { "count": 3, "metrics": { "visitCount": 3 } }
        ])
    );

    // Of the rows related to each row, with and without a filter
    let d = data(
        &app,
        r#"{ clinicsConnection(orderBy: [ID_ASC]) { nodes { visitsConnection {
              aggregates { metrics { visitCount } }
              done: aggregates(filter: { status: { equalTo: "done" } }) { metrics { visitCount revenue } }
              groupedAggregates(groupBy: [STATUS]) { keys metrics { visitCount } }
        } } } }"#,
    )
    .await;
    let counts: Vec<Value> = d["clinicsConnection"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let v = &c["visitsConnection"];
            json!([
                v["aggregates"]["metrics"]["visitCount"],
                v["done"]["metrics"]["visitCount"],
                v["done"]["metrics"]["revenue"],
                v["groupedAggregates"].as_array().unwrap().len()
            ])
        })
        .collect();
    assert_eq!(
        json!(counts),
        json!([[3, 2, 120, 2], [2, 1, 30, 2], [0, 0, null, 0]])
    );
}

#[tokio::test]
async fn rest_openapi_and_mcp_serve_the_same_metrics() {
    let (app, _, _) = app("metrics_rest").await;
    let (status, totals) = get(&app, "/rest/visits/aggregate?metrics=noShowRate,revenue").await;
    assert_eq!(status, StatusCode::OK, "{totals}");
    assert_eq!(
        totals,
        json!({ "count": 5, "metrics": { "noShowRate": 40.0, "revenue": 150 } })
    );
    let (status, groups) = get(
        &app,
        "/rest/visits/aggregate?metrics=revenue&group=clinicId&having[metrics][revenue][gt]=100",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{groups}");
    assert_eq!(
        groups,
        json!([{ "keys": { "clinicId": 1 }, "count": 3, "metrics": { "revenue": 120 } }])
    );
    let (status, problem) = get(&app, "/rest/visits/aggregate?metrics=profit").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert!(problem["detail"].as_str().unwrap().contains("noShowRate"));

    let (_, doc) = get(&app, "/openapi.json").await;
    let schemas = &doc["components"]["schemas"];
    assert_eq!(
        schemas["visitsAggregates"]["properties"]["metrics"]["properties"]["noShowRate"],
        json!({ "type": ["number", "null"], "description": "Share of missed visits, in percent" })
    );
    assert!(
        schemas["clinicsAggregates"]["properties"]
            .get("metrics")
            .is_none(),
        "a table without metrics has no such member"
    );

    // An agent finds the metric by what it means, and how to select it
    let request = Request::post("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(Body::from(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "search_schema", "arguments": { "query": "share of missed visits percent" } } })
            .to_string(),
        ))
        .unwrap();
    let (status, found) = send(&app, request).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    let text = found.to_string();
    assert!(
        text.contains("noShowRate") && text.contains("Query.visitsConnection"),
        "{found:#}"
    );
}

#[tokio::test]
async fn metrics_only_count_the_rows_a_role_may_see() {
    let (_, catalog, client) = app("metrics_rls").await;
    client
        .batch_execute(
            "DO $$ BEGIN CREATE ROLE metrics_reader; EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$;
             GRANT USAGE ON SCHEMA metrics_rls TO metrics_reader;
             GRANT SELECT ON metrics_rls.visits_by_owner TO metrics_reader;
             ALTER TABLE metrics_rls.visits_by_owner ENABLE ROW LEVEL SECURITY;
             CREATE POLICY own ON metrics_rls.visits_by_owner USING (clinic_id = 2);",
        )
        .await
        .unwrap();
    let request =
        graphpg::planner::RequestOperation::query(vec![graphpg::planner::RequestField::new(
            "visitsByOwnerConnection",
        )
        .with_children(vec![graphpg::planner::RequestField::new("aggregates")
            .with_children(vec![graphpg::planner::RequestField::new("metrics")
                .with_children(vec![graphpg::planner::RequestField::new(
                    "missed",
                )])])])]);
    let table = catalog
        .find_table("metrics_rls", "visits_by_owner")
        .unwrap();
    assert_eq!(table.connection_field, "visitsByOwnerConnection");
    let plan = graphpg::planner::QueryPlanner::new(&catalog, "metrics_rls")
        .plan_request(&request)
        .unwrap();
    let query = graphpg::compiler::SqlCompiler::compile(&plan);
    client
        .batch_execute("BEGIN; SET LOCAL ROLE metrics_reader")
        .await
        .unwrap();
    let row = client.query_one(&query.sql, &[]).await.unwrap();
    client.batch_execute("ROLLBACK").await.unwrap();
    let data: Value = row.get(0);
    assert_eq!(
        data["visitsByOwnerConnection"]["aggregates"]["metrics"]["missed"],
        json!(1),
        "two were missed, one of them in the reader's clinic: {data}"
    );
}

#[tokio::test]
async fn searches_count_and_group_every_match() {
    let (app, _, _) = app("metrics_search").await;
    // One hit is returned; three rows match
    let d = data(
        &app,
        r#"{ visitsFullTextSearch(query: "checkup", first: 1) {
              hits { node { databaseId } } hasMore totalCount
              aggregates { sum { fee } metrics { noShowRate } }
              done: aggregates(filter: { status: { equalTo: "done" } }) { distinctCount { clinicId } metrics { visitCount } }
              byStatus: groupedAggregates(groupBy: [STATUS]) { keys count }
              byClinic: groupedAggregates(groupBy: [CLINIC_ID], having: { count: { greaterThan: 1 } }) { keys count }
            }
            counted: visitsFullTextSearch(query: "checkup", filter: { clinicId: { equalTo: 1 } }) { totalCount byStatus: groupedAggregates(groupBy: [STATUS]) { keys count } }
            alike: visitsFuzzySearch(query: "glucos") { totalCount }
            none: visitsFullTextSearch(query: "zebra") { hits { score } totalCount groupedAggregates(groupBy: [STATUS]) { count } } }"#,
    )
    .await;
    let s = &d["visitsFullTextSearch"];
    assert_eq!(s["hits"].as_array().unwrap().len(), 1);
    assert_eq!((&s["hasMore"], &s["totalCount"]), (&json!(true), &json!(3)));
    assert_eq!(s["aggregates"]["sum"]["fee"], json!(130));
    assert!(
        (s["aggregates"]["metrics"]["noShowRate"].as_f64().unwrap() - 100.0 / 3.0).abs() < 1e-9
    );
    assert_eq!(
        s["done"],
        json!({ "distinctCount": { "clinicId": 2 }, "metrics": { "visitCount": 2 } })
    );
    assert_eq!(
        s["byStatus"],
        json!([{ "keys": ["done"], "count": 2 }, { "keys": ["no_show"], "count": 1 }])
    );
    assert_eq!(s["byClinic"], json!([{ "keys": [1], "count": 2 }]));
    assert_eq!(d["counted"]["totalCount"], json!(2));
    assert_eq!(d["alike"]["totalCount"], json!(2));
    assert_eq!(
        d["none"],
        json!({ "hits": [], "totalCount": 0, "groupedAggregates": [] })
    );

    let (status, found) = post(
        &app,
        "/rest/visits/search/full-text",
        json!({ "query": "checkup", "first": 1, "fields": ["id"], "total": true, "facets": ["status", "day:month"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found["total"], json!(3));
    assert_eq!(
        found["facets"],
        json!({
            "status": [{ "value": "done", "count": 2 }, { "value": "no_show", "count": 1 }],
            "day:month": [{ "value": "2026-01-01", "count": 2 }, { "value": "2026-03-01", "count": 1 }]
        })
    );
    let (status, problem) = post(
        &app,
        "/rest/visits/search/full-text",
        json!({ "query": "checkup", "facets": ["colour"] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
}

/// Rows a hypertable's columnstore holds are grouped by plain `GROUP BY`s, one for each
/// grouping, and by the totals' own query: with the same answers as from its chunks' rows.
#[tokio::test]
async fn a_columnstore_answers_groupings_and_totals_like_rows_do() {
    let client = connect().await;
    if client
        .batch_execute("CREATE EXTENSION IF NOT EXISTS timescaledb")
        .await
        .is_err()
    {
        eprintln!("SKIPPED: the test database has no TimescaleDB");
        return;
    }
    client
        .batch_execute(
            "DROP SCHEMA IF EXISTS metrics_columns CASCADE; CREATE SCHEMA metrics_columns;
             CREATE TABLE metrics_columns.readings (at timestamptz NOT NULL, device int NOT NULL, kind text NOT NULL, value float8 NOT NULL);
             COMMENT ON TABLE metrics_columns.readings IS '@metric spread: max(value) - min(value)';
             SELECT create_hypertable('metrics_columns.readings', 'at', chunk_time_interval => interval '1 day');
             INSERT INTO metrics_columns.readings SELECT timestamptz '2026-01-01' + g * interval '1 minute', g % 4, (ARRAY['a','b'])[1 + g % 2], g % 10 FROM generate_series(0, 4999) g;",
        )
        .await
        .unwrap();
    let query = r#"{ readingsConnection(filter: { device: { lessThan: 3 } }) {
        totalCount aggregates { sum { value } metrics { spread } }
        byKind: groupedAggregates(groupBy: [KIND]) { keys count avg { value } metrics { spread } }
        byDay: groupedAggregates(groupBy: [AT_TRUNCATED_TO_DAY], timeZone: "UTC", fillGaps: true) { keys count }
        nodes { device }
    } }"#;
    let mut answers = Vec::new();
    for columnstore in [false, true] {
        if columnstore {
            client
                .batch_execute(
                    "ALTER TABLE metrics_columns.readings SET (timescaledb.compress, timescaledb.compress_segmentby = 'kind');
                     SELECT compress_chunk(c) FROM show_chunks('metrics_columns.readings') c;",
                )
                .await
                .unwrap();
        }
        let catalog = CatalogInspector::new(&client)
            .inspect_schema("metrics_columns")
            .await
            .unwrap();
        assert!(
            matches!(
                catalog.find_table("metrics_columns", "readings").unwrap().timescale,
                Some(graphpg::catalog::models::Timescale::Hypertable { columnstore: on, .. }) if on == columnstore
            ),
            "columnstore: {columnstore}"
        );
        let sdl = SchemaBuilder::build(&catalog).unwrap();
        let state = ServerState::new(
            create_pool(common::db_url(), 2).unwrap(),
            sdl,
            catalog,
            "metrics_columns".to_string(),
            Default::default(),
        );
        let mut answer = data(&create_router(Arc::new(state)), query).await;
        // Without a key or `orderBy` the page's rows are any
        let rows = answer["readingsConnection"]["nodes"].take();
        assert_eq!(rows.as_array().unwrap().len(), 100);
        answers.push(answer);
    }
    assert_eq!(answers[0]["readingsConnection"]["totalCount"], json!(3750));
    assert_eq!(answers[0], answers[1]);
}
