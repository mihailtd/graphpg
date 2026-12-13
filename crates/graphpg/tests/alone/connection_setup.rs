//! A new connection's setup (the extension schemas appended to its `search_path`) is not bound
//! by `limits.statement_timeout`: a setup slowed down past the timeout (a busy server, a lock
//! on the catalog) would fail the request that opened the connection with
//! `DATABASE_UNAVAILABLE`. The connection keeps the timeout for the requests it runs.
//!
//! In `tests/alone`: it locks `pg_extension`, which other tests read.
use crate::common;
use graphpg::server::create_pool_with;
use std::time::Duration;
use tokio_postgres::NoTls;

#[tokio::test]
async fn connection_setup_is_not_bound_by_the_statement_timeout() {
    let _alone = common::alone().await;
    let (locker, connection) = tokio_postgres::connect(common::db_url(), NoTls)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    // The setup reads `pg_extension`: it waits for this lock, longer than the timeout
    locker
        .batch_execute("BEGIN; LOCK TABLE pg_catalog.pg_extension IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();

    let pool = create_pool_with(common::db_url(), 1, Some(Duration::from_millis(150))).unwrap();
    let opening = tokio::spawn(async move {
        let client = pool.get().await.map_err(|e| format!("{e:?}"))?;
        let row = client
            .query_one("SHOW statement_timeout", &[])
            .await
            .map_err(|e| e.to_string())?;
        Ok::<String, String>(row.get(0))
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    locker.batch_execute("COMMIT").await.unwrap();

    let timeout = opening
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("the connection's setup failed: {e}"));
    assert_eq!(timeout, "150ms", "requests keep the timeout");
}
