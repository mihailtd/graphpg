//! PostgreSQL Anonymizer's dynamic masking (docs/extensions.md): a request role labelled
//! `MASKED` gets masked values from every API, also on a connection and a cached plan that a
//! role which reads the real ones has used, and cannot find them out by filtering, sorting,
//! grouping or searching.
//!
//! Runs against `ANONYMIZER_DATABASE_URL` (the `postgresql_anonymizer` image, a service of the
//! CI's test job). Skipped without it.
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use graphpg::catalog::CatalogInspector;
use graphpg::config::models::{AuthConfig, RolesConfig};
use graphpg::config::Config;
use graphpg::schema::SchemaBuilder;
use graphpg::server::{create_pool, create_router, Authenticator, ServerState};
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::{Client, NoTls};
use tower::ServiceExt;

const SECRET: &str = "super-secret-key-for-masking-tests-1234567890";
const ISSUER: &str = "https://issuer.test/";

async fn connect(url: &str) -> Client {
    let (db, connection) = tokio_postgres::connect(url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    db
}

/// Requests with a token run as `mask_staff`, those without one as the masked `mask_guest`.
async fn app() -> Option<(axum::Router, String)> {
    let Ok(url) = std::env::var("ANONYMIZER_DATABASE_URL") else {
        eprintln!("SKIPPED: set ANONYMIZER_DATABASE_URL to a PostgreSQL with PostgreSQL Anonymizer (registry.gitlab.com/dalibo/postgresql_anonymizer:3.4.0)");
        return None;
    };
    // Settings of the database reach the connections opened after them
    connect(&url)
        .await
        .batch_execute(
            "DO $$ BEGIN
               EXECUTE format('ALTER DATABASE %I SET session_preload_libraries = anon', current_database());
               EXECUTE format('ALTER DATABASE %I SET anon.transparent_dynamic_masking = true', current_database());
             END $$;",
        )
        .await
        .unwrap();
    let db = connect(&url).await;
    db.batch_execute(
        "CREATE EXTENSION IF NOT EXISTS anon;
         CREATE EXTENSION IF NOT EXISTS pg_trgm;
         DROP SCHEMA IF EXISTS masked CASCADE;
         CREATE SCHEMA masked;
         SET search_path = masked, public;
         CREATE TABLE cities (id int PRIMARY KEY, name text NOT NULL);
         CREATE TABLE people (id int PRIMARY KEY, name text NOT NULL, phone text NOT NULL, city_id int NOT NULL REFERENCES cities);
         CREATE INDEX ON people (city_id);
         CREATE INDEX ON people USING gin (phone gin_trgm_ops);
         INSERT INTO cities VALUES (1, 'Paris'), (2, 'Rome');
         INSERT INTO people VALUES (1, 'Ada', '0612345678', 1), (2, 'Bob', '0798765432', 1), (3, 'Cy', '0655555578', 2);
         CREATE VIEW contacts AS SELECT id, phone FROM people;
         COMMENT ON VIEW contacts IS '@primaryKey id';
         DO $$ BEGIN CREATE ROLE mask_staff; EXCEPTION WHEN duplicate_object THEN NULL; END $$;
         DO $$ BEGIN CREATE ROLE mask_guest; EXCEPTION WHEN duplicate_object THEN NULL; END $$;
         GRANT USAGE ON SCHEMA masked TO mask_staff, mask_guest;
         GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA masked TO mask_staff, mask_guest;
         SECURITY LABEL FOR anon ON ROLE mask_guest IS 'MASKED';
         SECURITY LABEL FOR anon ON COLUMN masked.people.phone IS 'MASKED WITH FUNCTION anon.partial(phone, 2, $m$******$m$, 2)';",
    )
    .await
    .unwrap();
    let catalog = CatalogInspector::new(&db)
        .inspect_schema("masked")
        .await
        .unwrap();
    let schema = SchemaBuilder::build(&catalog).unwrap();
    let auth = AuthConfig {
        enabled: true,
        issuer: Some(ISSUER.to_string()),
        audience: vec!["graphpg".to_string()],
        roles: RolesConfig {
            authenticated: Some("mask_staff".to_string()),
            anonymous: Some("mask_guest".to_string()),
        },
        ..AuthConfig::default()
    };
    let authenticator = Authenticator::new(&auth, Some(SECRET)).await.unwrap();
    // One connection: both roles share it, with its cached plans
    let state = ServerState::new(
        create_pool(&url, 1).unwrap(),
        schema,
        catalog,
        "masked".to_string(),
        Default::default(),
    )
    .with_auth(authenticator)
    .with_config(Config {
        auth,
        ..Default::default()
    });
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 300;
    let token = jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &json!({ "iss": ISSUER, "aud": "graphpg", "sub": "ada", "exp": expires }),
        &EncodingKey::from_secret(SECRET.as_bytes()).unwrap(),
    )
    .unwrap();
    Some((create_router(Arc::new(state)), token))
}

async fn send(
    app: &axum::Router,
    uri: &str,
    body: Option<Value>,
    token: Option<&str>,
) -> (StatusCode, String) {
    let mut request = Request::builder()
        .uri(uri)
        .method(if body.is_some() { "POST" } else { "GET" })
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
    let res = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn graphql(app: &axum::Router, query: &str, token: Option<&str>) -> Value {
    let (_, body) = send(app, "/graphql", Some(json!({ "query": query })), token).await;
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn a_masked_role_reads_masked_values_everywhere() {
    let Some((app, token)) = app().await else {
        return;
    };
    let staff = Some(token.as_str());
    let real = ["0612345678", "0798765432", "0655555578"];
    let query = r#"{
        peopleConnection(orderBy: [PHONE_ASC]) {
          nodes { phone city { name } } edges { cursor }
          aggregates { min { phone } max { phone } distinctCount { phone } }
          groupedAggregates(groupBy: [PHONE]) { keys count }
        }
        citiesConnection(orderBy: [ID_ASC]) { nodes { peopleConnection(orderBy: [ID_ASC]) { nodes { phone } } } }
      }"#;
    // The same statement, in turn: more often than PostgreSQL needs to keep one plan for all
    for _ in 0..8 {
        let seen = graphql(&app, query, staff).await;
        assert!(seen.get("errors").is_none(), "{seen}");
        assert_eq!(
            seen["data"]["peopleConnection"]["nodes"][0]["phone"],
            real[0]
        );
        assert_eq!(
            seen["data"]["peopleConnection"]["aggregates"]["max"]["phone"],
            real[1]
        );

        let seen = graphql(&app, query, None).await;
        assert!(seen.get("errors").is_none(), "{seen}");
        let people = &seen["data"]["peopleConnection"];
        assert_eq!(people["nodes"][2]["phone"], "07******32");
        assert_eq!(
            people["groupedAggregates"],
            json!([{ "keys": ["06******78"], "count": 2 }, { "keys": ["07******32"], "count": 1 }])
        );
        assert_eq!(people["aggregates"]["distinctCount"]["phone"], json!(2));
        let text = seen.to_string();
        assert!(!real.iter().any(|p| text.contains(p)), "{text}");
    }

    // Conditions and searches compare the masked value
    let guess = r#"{
        exact: peopleConnection(filter: { phone: { equalTo: "0612345678" } }) { totalCount }
        prefix: peopleConnection(filter: { phone: { startsWith: "0612" } }) { totalCount }
        related: citiesConnection(filter: { people: { some: { phone: { equalTo: "0612345678" } } } }) { totalCount }
        search: peopleFuzzySearch(query: "0612345678") { totalCount }
      }"#;
    let count = |reply: &Value| -> Vec<i64> {
        ["exact", "prefix", "related", "search"]
            .iter()
            .map(|f| reply["data"][f]["totalCount"].as_i64().unwrap_or(-1))
            .collect()
    };
    let seen = graphql(&app, guess, staff).await;
    assert_eq!(count(&seen), [1, 1, 1, 1], "{seen}");
    let seen = graphql(&app, guess, None).await;
    assert_eq!(count(&seen), [0, 0, 0, 0], "{seen}");

    // REST and the export
    let (status, rows) = send(&app, "/rest/people?order=id", None, None).await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    assert!(
        rows.contains("06******78") && !real.iter().any(|p| rows.contains(p)),
        "{rows}"
    );
    let export = json!({ "query": "{ peopleConnection { nodes { phone } } }" });
    let (status, rows) = send(&app, "/export", Some(export), None).await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    assert!(
        rows.contains("06******78") && !real.iter().any(|p| rows.contains(p)),
        "{rows}"
    );

    // What the guide warns about: no estimates of a filter (the extension refuses EXPLAIN),
    // masked roles only read, and a view reads as its owner
    let estimate = r#"{ peopleConnection(filter: { cityId: { equalTo: 1 } }) { totalCount(estimate: true) } }"#;
    let seen = graphql(&app, estimate, None).await;
    assert_eq!(
        seen["errors"][0]["extensions"]["code"], "PERMISSION_DENIED",
        "{seen}"
    );
    let update = r#"mutation { updatePerson(input: { id: 1, patch: { name: "Eve" } }) { person { name } } }"#;
    let seen = graphql(&app, update, None).await;
    assert!(seen.get("errors").is_some(), "{seen}");
    let seen = graphql(&app, "{ contactsConnection { nodes { phone } } }", None).await;
    assert!(seen.to_string().contains(real[0]), "{seen}");
}
