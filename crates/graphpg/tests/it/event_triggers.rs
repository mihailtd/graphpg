//! Event triggers (`events:`): changes captured in their transaction, delivered as signed
//! webhooks, retried and dead-lettered; schedules enqueued once per slot.
use crate::common;
use axum::http::{HeaderMap, StatusCode};
use graphpg::catalog::CatalogInspector;
use graphpg::config::Config;
use graphpg::events::worker::{sign, Outcome, Worker};
use graphpg::events::{install, scheduler};
use graphpg::schema::SchemaBuilder;
use graphpg::server::{create_pool, DebugOptions, ServerState};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio_postgres::NoTls;

/// A webhook receiver: records requests, answers `fail_first` of them with 500.
#[derive(Clone, Default)]
struct Receiver {
    seen: Arc<Mutex<Vec<(HeaderMap, Value, String)>>>,
    fail_first: Arc<AtomicUsize>,
}

impl Receiver {
    async fn start(fail_first: usize) -> (Self, String) {
        let receiver = Self::default();
        receiver.fail_first.store(fail_first, Ordering::SeqCst);
        let r = receiver.clone();
        let app = axum::Router::new().route(
            "/hook",
            axum::routing::post(move |headers: HeaderMap, body: String| {
                let r = r.clone();
                async move {
                    let json = serde_json::from_str(&body).unwrap_or(Value::Null);
                    r.seen.lock().unwrap().push((headers, json, body));
                    if r.fail_first
                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                        .is_ok()
                    {
                        StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (receiver, url)
    }

    fn bodies(&self) -> Vec<Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, b, _)| b.clone())
            .collect()
    }
}

async fn client() -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(common::db_url(), NoTls)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

/// A schema of its own (`schema`, its events in `<schema>_events`), the `orders` table, and
/// a state configured with `events` (YAML under `events:`, `{url}` replaced).
async fn setup(schema: &str, events: &str, url: &str) -> (Arc<ServerState>, Config) {
    let db = client().await;
    db.batch_execute(&format!(
        "DROP SCHEMA IF EXISTS {schema} CASCADE; DROP SCHEMA IF EXISTS {schema}_events CASCADE;
         CREATE SCHEMA {schema};
         CREATE TABLE {schema}.orders (id bigint PRIMARY KEY, status text NOT NULL, total numeric(10, 2) NOT NULL, note text);"
    ))
    .await
    .unwrap();
    let yaml = format!(
        "database:\n  schemas: [{schema}]\nentities:\n  orders:\n    columns:\n      note: {{ field_name: comment }}\nevents:\n  schema: {schema}_events\n{}",
        events.replace("{url}", url)
    );
    let config = Config::from_yaml(&yaml).unwrap_or_else(|e| panic!("{e}\n{yaml}"));
    let catalog = CatalogInspector::new(&db)
        .inspect_schema_with_config(schema, &config)
        .await
        .unwrap();
    let schema_built = SchemaBuilder::build(&catalog).unwrap();
    let state = Arc::new(
        ServerState::new(
            create_pool(common::db_url(), 4).unwrap(),
            schema_built,
            catalog,
            schema.to_string(),
            DebugOptions::default(),
        )
        .with_config(config.clone()),
    );
    let (mut install_client, connection) = tokio_postgres::connect(common::db_url(), NoTls)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    install::install(
        &mut install_client,
        &config.events,
        &state.current_catalog(),
        &config.database.schemas,
        schema,
    )
    .await
    .unwrap();
    (state, config)
}

/// Delivers until nothing is due.
async fn drain(worker: &Worker) {
    while worker.run_batch().await.unwrap() > 0 {}
}

async fn statuses(schema: &str) -> Vec<(String, String, i32)> {
    client()
        .await
        .query(
            &format!("SELECT trigger_name, status, attempts FROM {schema}_events.event ORDER BY created_at, id"),
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
}

const ORDERS: &str = "  triggers:\n    order_changed:\n      table: orders\n      url: '{url}'\n      secret: whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw\n      headers: { x-team: billing }\n";

#[tokio::test]
async fn changes_are_captured_in_their_transaction_and_delivered_signed() {
    let (receiver, url) = Receiver::start(0).await;
    let (state, config) = setup("evt_deliver", ORDERS, &url).await;
    let db = client().await;
    db.batch_execute(
        "INSERT INTO evt_deliver.orders VALUES (1, 'new', 9.99, 'gift'), (2, 'new', 20, NULL);
         UPDATE evt_deliver.orders SET status = 'paid' WHERE id = 1;
         UPDATE evt_deliver.orders SET status = status WHERE id = 2;  -- no change: no event
         DELETE FROM evt_deliver.orders WHERE id = 2;",
    )
    .await
    .unwrap();
    // A change rolled back raises nothing (its own round trip: in one multi-statement query,
    // `BEGIN` would join the implicit transaction of the statements before it)
    db.batch_execute("BEGIN; INSERT INTO evt_deliver.orders VALUES (3, 'new', 1, NULL); ROLLBACK;")
        .await
        .unwrap();

    let worker = Worker::new(state, config.events.clone());
    drain(&worker).await;
    let bodies = receiver.bodies();
    let ops: Vec<&str> = bodies.iter().map(|b| b["op"].as_str().unwrap()).collect();
    assert_eq!(
        ops.iter().filter(|o| **o == "insert").count(),
        2,
        "{bodies:#?}"
    );
    assert_eq!(
        ops.iter().filter(|o| **o == "update").count(),
        1,
        "{bodies:#?}"
    );
    assert_eq!(
        ops.iter().filter(|o| **o == "delete").count(),
        1,
        "{bodies:#?}"
    );
    assert_eq!(
        bodies.len(),
        4,
        "a rolled-back insert and a no-op update raise nothing"
    );

    // The documented payload: rows shaped as the REST API shapes them
    let update = bodies.iter().find(|b| b["op"] == "update").unwrap();
    assert_eq!(
        update["table"],
        json!({ "schema": "evt_deliver", "name": "orders" })
    );
    assert_eq!(update["old"]["status"], "new");
    assert_eq!(update["new"]["status"], "paid");
    assert_eq!(update["new"]["comment"], "gift", "the config's field name");
    assert!(update["new"].get("note").is_none());
    assert_eq!(update["new"]["total"], "9.99", "numeric as in REST");
    assert_eq!(update["new"]["id"], "1", "bigint as in REST");
    let delete = bodies.iter().find(|b| b["op"] == "delete").unwrap();
    assert_eq!(delete["new"], Value::Null);
    assert_eq!(delete["old"]["id"], "2");

    // Standard Webhooks headers, verifiable with the secret
    for (headers, body, raw) in receiver.seen.lock().unwrap().iter() {
        let id = headers["webhook-id"].to_str().unwrap();
        assert_eq!(id, body["id"].as_str().unwrap());
        let ts: i64 = headers["webhook-timestamp"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            headers["webhook-signature"].to_str().unwrap(),
            sign("whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw", id, ts, raw)
        );
        assert_eq!(headers["x-team"], "billing");
    }
    assert!(statuses("evt_deliver")
        .await
        .iter()
        .all(|(_, s, a)| s == "delivered" && *a == 1));
}

#[tokio::test]
async fn updates_filtered_by_columns() {
    let (receiver, url) = Receiver::start(0).await;
    let events = "  triggers:\n    status_changed:\n      table: orders\n      operations: [update]\n      columns: [status]\n      url: '{url}'\n";
    let (state, config) = setup("evt_columns", events, &url).await;
    let db = client().await;
    db.batch_execute(
        "INSERT INTO evt_columns.orders VALUES (1, 'new', 1, NULL);
         UPDATE evt_columns.orders SET note = 'x' WHERE id = 1;
         UPDATE evt_columns.orders SET status = 'paid' WHERE id = 1;",
    )
    .await
    .unwrap();
    drain(&Worker::new(state, config.events.clone())).await;
    let bodies = receiver.bodies();
    assert_eq!(bodies.len(), 1, "{bodies:#?}");
    assert_eq!(bodies[0]["new"]["status"], "paid");
}

#[tokio::test]
async fn failures_are_retried_then_dead_and_unknown_triggers_left_alone() {
    let (receiver, url) = Receiver::start(usize::MAX).await;
    let events = "  triggers:\n    order_changed:\n      table: orders\n      operations: [insert]\n      url: '{url}'\n      retry: { max_attempts: 2, backoff: 1ms, max_backoff: 1ms }\n";
    let (state, config) = setup("evt_retry", events, &url).await;
    let db = client().await;
    db.batch_execute(
        "INSERT INTO evt_retry.orders VALUES (1, 'new', 1, NULL);
         INSERT INTO evt_retry_events.event (trigger_name, op, payload) VALUES ('ghost', 'schedule', '{}');",
    )
    .await
    .unwrap();
    let worker = Worker::new(state, config.events.clone());
    for _ in 0..5 {
        drain(&worker).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(receiver.bodies().len(), 2, "two attempts, then none");
    let rows = statuses("evt_retry").await;
    assert!(
        rows.contains(&("order_changed".to_string(), "dead".to_string(), 2)),
        "{rows:?}"
    );
    // A trigger no configuration names is left pending, its attempt not counted
    assert!(
        rows.contains(&("ghost".to_string(), "pending".to_string(), 0)),
        "{rows:?}"
    );
    let error: String = db
        .query_one(
            "SELECT last_error FROM evt_retry_events.event WHERE status = 'dead'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(error.contains("HTTP 500"), "{error}");
}

#[tokio::test]
async fn concurrent_workers_deliver_each_event_once() {
    let (receiver, url) = Receiver::start(0).await;
    let events = "  triggers:\n    order_changed:\n      table: orders\n      operations: [insert]\n      url: '{url}'\n  delivery: { batch: 3 }\n";
    let (state, config) = setup("evt_concurrent", events, &url).await;
    client()
        .await
        .batch_execute("INSERT INTO evt_concurrent.orders SELECT i, 'new', i, NULL FROM generate_series(1, 30) i")
        .await
        .unwrap();
    let (a, b) = (
        Worker::new(state.clone(), config.events.clone()),
        Worker::new(state, config.events.clone()),
    );
    tokio::join!(drain(&a), drain(&b));
    let mut ids: Vec<String> = receiver
        .bodies()
        .iter()
        .map(|b| b["new"]["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    let before = ids.len();
    ids.dedup();
    assert_eq!((before, ids.len()), (30, 30));
}

#[tokio::test]
async fn schedule_slots_are_enqueued_once_and_one_offs_wait_for_their_time() {
    let (receiver, url) = Receiver::start(0).await;
    let events = "  schedules:\n    nightly:\n      cron: '0 3 * * *'\n      payload: { kind: report }\n      url: '{url}'\n    reminder:\n      url: '{url}'\n";
    let (state, config) = setup("evt_schedule", events, &url).await;
    let slot = chrono::Utc::now() - chrono::Duration::minutes(1);
    // Two instances reaching the same slot
    let (first, second) = tokio::join!(
        scheduler::enqueue(&state, &config.events, "nightly", slot),
        scheduler::enqueue(&state, &config.events, "nightly", slot),
    );
    assert_eq!(
        [first.unwrap(), second.unwrap()]
            .iter()
            .filter(|x| **x)
            .count(),
        1
    );

    let db = client().await;
    db.batch_execute(
        "SELECT evt_schedule_events.schedule('reminder', now() + interval '1 hour', '{\"user\": 42}');
         SELECT evt_schedule_events.schedule('reminder', now() - interval '1 second', '{\"user\": 7}');",
    )
    .await
    .unwrap();
    let worker = Worker::new(state, config.events.clone());
    drain(&worker).await;
    let bodies = receiver.bodies();
    assert_eq!(
        bodies.len(),
        2,
        "the due slot and the due one-off, not the later one: {bodies:#?}"
    );
    let nightly = bodies.iter().find(|b| b["schedule"] == "nightly").unwrap();
    assert_eq!(nightly["payload"], json!({ "kind": "report" }));
    assert!(nightly["scheduledFor"].is_string());
    let reminder = bodies.iter().find(|b| b["schedule"] == "reminder").unwrap();
    assert_eq!(reminder["payload"], json!({ "user": 7 }));
}

#[tokio::test]
async fn manual_install_is_checked_and_stale_triggers_dropped() {
    let (_, url) = Receiver::start(0).await;
    let (state, config) = setup("evt_install", ORDERS, &url).await;
    let db = client().await;
    assert_eq!(
        triggers(&db).await,
        [
            "graphpg_event_order_changed_delete",
            "graphpg_event_order_changed_insert",
            "graphpg_event_order_changed_update"
        ]
    );
    // Nothing missing
    let catalog = state.current_catalog();
    assert!(install::check(&db, &config.events, &catalog, "evt_install")
        .await
        .unwrap()
        .is_empty());

    // The configuration names another trigger: the old ones go, the new one is missing
    let mut events = config.events.clone();
    let trigger = events.triggers.remove("order_changed").unwrap();
    events.triggers.insert("order_paid".to_string(), trigger);
    let missing = install::check(&db, &events, &catalog, "evt_install")
        .await
        .unwrap();
    assert_eq!(missing.len(), 3, "{missing:?}");
    let sql = install::install_sql(&events, &catalog, "evt_install").unwrap();
    assert!(sql.contains("graphpg_event_order_paid_insert"), "{sql}");
    let (mut c, connection) = tokio_postgres::connect(common::db_url(), NoTls)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    install::install(
        &mut c,
        &events,
        &catalog,
        &["evt_install".to_string()],
        "evt_install",
    )
    .await
    .unwrap();
    assert!(triggers(&db)
        .await
        .iter()
        .all(|t| t.starts_with("graphpg_event_order_paid_")));
}

async fn triggers(db: &tokio_postgres::Client) -> Vec<String> {
    db.query(
        "SELECT tgname::text FROM pg_trigger WHERE tgrelid = 'evt_install.orders'::regclass AND NOT tgisinternal ORDER BY 1",
        &[],
    )
    .await
    .unwrap()
    .iter()
    .map(|r| r.get::<_, String>(0))
    .collect()
}

#[test]
fn bad_configuration_is_reported() {
    let err = Config::from_yaml(
        "events:\n  triggers:\n    Bad-Name:\n      table: t\n      url: ftp://x\n      operations: [insert]\n      columns: [a]\n  schedules:\n    s:\n      cron: '61 * * * *'\n      url: http://x\n",
    )
    .unwrap_err()
    .to_string();
    for needle in [
        "lowercase identifier",
        "http(s) URL",
        "only updates are filtered",
        "events.schedules.s.cron",
    ] {
        assert!(err.contains(needle), "{needle} in {err}");
    }
}

#[allow(dead_code)]
fn _outcome_is_public(o: Outcome) -> Outcome {
    o
}

/// An API user, held to their rows by Row-Level Security, writes; a workflow gets the event.
#[tokio::test]
async fn an_event_adds_a_job_once_and_its_writer_needs_no_rights_on_events() {
    let events = "  triggers:\n    order_changed:\n      table: orders\n      operations: [insert]\n      retry: { max_attempts: 3, backoff: 1ms, max_backoff: 1ms }\n      worker: { queue: orders, target: order_approval, schema: evt_job_worker }\n";
    let (state, config) = setup("evt_job", events, "").await;
    let db = client().await;
    // `enqueue` as `graphpg-worker` installs it, on a table of the test's own
    db.batch_execute(
        "DROP SCHEMA IF EXISTS evt_job_worker CASCADE;
         DO $$ BEGIN CREATE ROLE evt_job_user NOLOGIN; EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$;
         GRANT USAGE ON SCHEMA evt_job TO evt_job_user;
         GRANT INSERT ON evt_job.orders TO evt_job_user;
         ALTER TABLE evt_job.orders ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own ON evt_job.orders TO evt_job_user WITH CHECK (note = 'mine');",
    )
    .await
    .unwrap();
    let write = |sql: &'static str| {
        let db = &db;
        async move {
            db.batch_execute("SET ROLE evt_job_user; SET request.traceparent = '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01'")
                .await
                .unwrap();
            let result = db.batch_execute(sql).await;
            db.batch_execute("RESET ROLE").await.unwrap();
            result
        }
    };
    write("INSERT INTO evt_job.orders VALUES (1, 'new', 5, 'mine')")
        .await
        .expect("a writer without rights on the event table");
    assert!(
        write("INSERT INTO evt_job.orders VALUES (2, 'new', 5, 'not mine')")
            .await
            .is_err(),
        "the policy refuses the row"
    );
    assert!(
        write("INSERT INTO evt_job_events.event (trigger_name, op) VALUES ('order_changed', 'insert')")
            .await
            .is_err(),
        "events cannot be made up"
    );

    // Tried again while the worker is not installed
    let worker = Worker::new(state, config.events.clone());
    assert_eq!(worker.run_batch().await.unwrap(), 1);
    let rows = statuses("evt_job").await;
    assert_eq!(rows, [("order_changed".into(), "pending".into(), 1)]);

    db.batch_execute(
        "CREATE SCHEMA evt_job_worker;
         CREATE TABLE evt_job_worker.jobs (queue text, target text, payload jsonb, key text UNIQUE, trace text);
         CREATE FUNCTION evt_job_worker.enqueue(
             p_queue text, p_target text, p_payload jsonb DEFAULT '{}', p_run_at timestamptz DEFAULT now(),
             p_idempotency_key text DEFAULT NULL, p_priority integer DEFAULT 0, p_max_attempts integer DEFAULT 10,
             p_job_key_mode text DEFAULT 'dedupe', p_flags text[] DEFAULT ARRAY[]::text[]) RETURNS text
         LANGUAGE sql AS $$
             INSERT INTO evt_job_worker.jobs VALUES (p_queue, p_target, p_payload, p_idempotency_key, current_setting('request.traceparent', true))
             ON CONFLICT DO NOTHING RETURNING key $$;
         UPDATE evt_job_events.event SET deliver_at = now()",
    )
    .await
    .unwrap();
    drain(&worker).await;
    // Delivered, but the instance ended before it recorded that
    db.batch_execute("UPDATE evt_job_events.event SET status = 'pending', deliver_at = now()")
        .await
        .unwrap();
    drain(&worker).await;
    let jobs = db
        .query(
            "SELECT queue, target, payload, trace FROM evt_job_worker.jobs",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].get::<_, String>(0), "orders");
    assert_eq!(jobs[0].get::<_, String>(1), "order_approval");
    let payload: Value = jobs[0].get(2);
    assert_eq!(payload["op"], "insert");
    assert_eq!(payload["new"]["id"], "1");
    assert_eq!(payload["new"]["comment"], "mine", "shaped as in REST");
    assert_eq!(payload["context"]["role"], "evt_job_user");
    assert_eq!(
        jobs[0].get::<_, String>(3),
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        "the job continues the trace"
    );
    assert!(statuses("evt_job").await.iter().all(|r| r.1 == "delivered"));
}

#[test]
fn a_trigger_calls_a_webhook_or_adds_a_job() {
    let problems = |target: &str| {
        let yaml = format!("events:\n  triggers:\n    t:\n      table: orders\n{target}");
        Config::from_yaml(&yaml).err().map(|e| e.to_string())
    };
    let worker = "      worker: { queue: q, target: t }\n";
    let url = "      url: https://example.com\n";
    assert_eq!(problems(worker), None);
    assert_eq!(problems(url), None);
    assert!(problems("").unwrap().contains("set `url`, or `worker`"));
    assert!(problems(&format!("{worker}{url}"))
        .unwrap()
        .contains("not together with `worker`"));
}

/// The event says who made the change and in which request, over every API that writes; of a
/// change made outside of graphpg it knows the login and the transaction.
#[tokio::test]
async fn an_event_says_who_made_the_change_and_in_which_request() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;
    const SECRET: &str = "super-secret-key-for-event-context-1234567890";
    const TRACE: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    let (receiver, url) = Receiver::start(0).await;
    let (state, config) = setup("evt_context", ORDERS, &url).await;
    let db = client().await;
    db.batch_execute(
        "DO $$ BEGIN CREATE ROLE evt_context_user; EXCEPTION WHEN duplicate_object THEN NULL; END $$;
         GRANT USAGE ON SCHEMA evt_context TO evt_context_user;
         GRANT ALL ON evt_context.orders TO evt_context_user;",
    )
    .await
    .unwrap();
    // The claims under a name of their own: the event has the user all the same
    let auth: graphpg::config::models::AuthConfig = serde_json::from_value(json!({
        "enabled": true, "issuer": "https://issuer.test/", "audience": ["test"],
        "roles": { "authenticated": "evt_context_user" },
        "session_variables": { "claims_setting": "app.claims" }
    }))
    .unwrap();
    let auth = graphpg::server::Authenticator::new(&auth, Some(SECRET))
        .await
        .unwrap();
    let state = Arc::try_unwrap(state)
        .unwrap_or_else(|_| panic!("the state is shared"))
        .with_auth(auth);
    let state = Arc::new(state);
    let app = graphpg::server::create_router(state.clone());
    let exp = chrono::Utc::now().timestamp() + 300;
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &json!({ "iss": "https://issuer.test/", "aud": "test", "exp": exp, "sub": "ada" }),
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()).unwrap(),
    )
    .unwrap();

    let send = |id: &'static str, uri: &'static str, kind: &'static str, body: String| {
        let request = Request::post(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", kind)
            .header("x-request-id", id)
            .header("traceparent", TRACE)
            .body(Body::from(body))
            .unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&bytes).to_string();
            assert!(status.is_success() && !text.contains("errors"), "{text}");
        }
    };
    let query = "mutation { createOrder(input: { id: \"2\", status: \"new\", total: \"1\" }) { order { id } } }";
    send(
        "by-rest",
        "/rest/orders",
        "application/json",
        json!({ "id": "1", "status": "new", "total": "1" }).to_string(),
    )
    .await;
    send(
        "by-graphql",
        "/graphql",
        "application/json",
        json!({ "query": query }).to_string(),
    )
    .await;
    db.execute("DELETE FROM evt_context.orders WHERE id = 1", &[])
        .await
        .unwrap();

    drain(&Worker::new(state, config.events.clone())).await;
    let bodies = receiver.bodies();
    assert_eq!(bodies.len(), 3, "{bodies:#?}");
    let context = |id: &str, op: &str| {
        let row = if op == "delete" { "old" } else { "new" };
        let found = bodies.iter().find(|b| b["op"] == op && b[row]["id"] == id);
        found.unwrap()["context"].clone()
    };
    for (id, request) in [("1", "by-rest"), ("2", "by-graphql")] {
        let context = context(id, "insert");
        assert_eq!(context["user"], "ada");
        assert_eq!(context["role"], "evt_context_user");
        assert_eq!(context["login"], "postgres");
        assert_eq!(context["requestId"], request);
        assert_eq!(context["traceId"], TRACE[3..35]);
        assert!(context["transactionId"].is_string());
    }
    let outside = context("1", "delete");
    for unknown in ["user", "role", "requestId", "traceId"] {
        assert_eq!(outside[unknown], Value::Null, "{unknown}");
    }
    assert_eq!(outside["login"], "postgres");
    // The receiver continues the trace
    let seen = receiver.seen.lock().unwrap();
    let traced = seen.iter().filter(|(h, ..)| {
        h.get("traceparent")
            .is_some_and(|value| value.as_bytes() == TRACE.as_bytes())
    });
    assert_eq!(traced.count(), 2);
}

#[tokio::test]
async fn events_do_not_follow_to_another_server() {
    use axum::response::Redirect;
    let (receiver, hook) = Receiver::start(0).await;
    let (same, other) = (hook.clone(), hook.clone());
    let app = axum::Router::new()
        .route("/hook", axum::routing::post(|| async { "ok" }))
        .route(
            "/same",
            axum::routing::post(|| async { Redirect::temporary("/hook") }),
        )
        .route(
            "/get",
            axum::routing::post(|| async { Redirect::to("/hook") }),
        )
        .route(
            "/other",
            axum::routing::post(move || async move {
                Redirect::temporary(&format!("{other}?token=secret"))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (path, status) in [
        ("same", "delivered"),
        ("get", "pending"),
        ("other", "pending"),
    ] {
        let schema = format!("evt_moved_{path}");
        let url = format!("{base}/{path}");
        let (state, config) = setup(&schema, ORDERS, &url).await;
        let db = client().await;
        db.batch_execute(&format!(
            "INSERT INTO {schema}.orders VALUES (1, 'new', 1, NULL)"
        ))
        .await
        .unwrap();
        Worker::new(state, config.events.clone())
            .run_batch()
            .await
            .unwrap();
        assert_eq!(statuses(&schema).await[0].1, status, "{path}");
        let error: Option<String> = db
            .query_one(
                &format!("SELECT last_error FROM {schema}_events.event"),
                &[],
            )
            .await
            .unwrap()
            .get(0);
        match path {
            "other" => {
                let error = error.unwrap();
                assert!(
                    error.contains(&same) && !error.contains("secret"),
                    "{error}"
                );
            }
            "get" => assert!(error.unwrap().contains("does not follow")),
            _ => assert_eq!(error, None),
        }
    }
    assert!(
        receiver.bodies().is_empty(),
        "nothing went to the other server"
    );
}
