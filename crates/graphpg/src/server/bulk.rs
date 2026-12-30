//! Bulk data in and out, streamed rather than built in memory:
//!
//! - `POST /export`: a GraphQL operation whose single root field is a connection, answered
//!   as its nodes one per line (NDJSON) or as CSV, read from a server-side portal in batches,
//!   so neither PostgreSQL nor the engine holds the whole result. A client that reads slowly
//!   does not keep a connection: the export gives it back, and goes on after the last row
//!   (by its cursor) once the client has caught up.
//! - `POST /import/{Type}`: `Create<Type>Input` rows, one JSON object per line (NDJSON),
//!   checked like mutation input and streamed into a binary `COPY` of a staging table, then
//!   inserted in one statement (converted to the columns' types as writes are) — in one
//!   transaction: every row is inserted, or none.
use super::documents::{Origin, VALIDATION_FAILED};
use super::http::ServerState;
use crate::catalog::models::CtiKind;
use crate::catalog::DatabaseCatalog;
use crate::compiler::{SqlCompiler, WriteContext, WriteVerb};
use crate::execution::ExecutionError;
use crate::plan::{OperationPlan, Step};
use crate::planner::{PlannerError, QueryPlanner};
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::channel::mpsc;
use futures::StreamExt;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_postgres::types::{ToSql, Type};

/// Rows fetched from the export's portal at a time.
const EXPORT_BATCH: i32 = 1000;
/// How long an export keeps its connection while the client does not read.
const EXPORT_PATIENCE: Duration = Duration::from_secs(1);
/// How long a client may not read, or send, before its export or import ends.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Bytes a second an import must send on average, beyond the first `CLIENT_TIMEOUT`.
const IMPORT_MIN_RATE: f64 = 1024.0;
/// Longest line of an import.
const IMPORT_MAX_LINE: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportFormat {
    Ndjson,
    Json,
    Csv,
}

#[derive(Debug, Deserialize)]
pub struct ExportRequest {
    pub query: String,
    #[serde(rename = "operationName")]
    pub operation_name: Option<String>,
    pub variables: Option<serde_json::Value>,
    /// `ndjson` (default), `json`, or `csv`.
    pub format: Option<String>,
}

fn json_error(
    status: StatusCode,
    message: impl Into<String>,
    extensions: Option<serde_json::Value>,
) -> Response {
    let mut error = serde_json::json!({ "message": message.into() });
    if let Some(ext) = extensions {
        error["extensions"] = ext;
    }
    (status, Json(serde_json::json!({ "errors": [error] }))).into_response()
}

/// `POST /export`.
pub async fn export_handler(
    State(state): State<Arc<ServerState>>,
    request_headers: HeaderMap,
    Json(req): Json<ExportRequest>,
) -> Response {
    // Rows are read as the request's role, under its Row-Level Security policies
    let auth_ctx = match state.authenticate(&request_headers).await {
        Ok(ctx) => ctx,
        Err(err) => return err.into_response(),
    };
    let format = match req.format.as_deref() {
        None | Some("ndjson") => ExportFormat::Ndjson,
        Some("json") => ExportFormat::Json,
        Some("csv") => ExportFormat::Csv,
        Some(other) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("unknown export format `{other}` (ndjson, json or csv)"),
                None,
            )
        }
    };
    let schema = state.current_schema();
    let catalog = state.current_catalog();
    let doc = match state.parse_document(&req.query, Origin::Client, state.introspection) {
        Ok(doc) => doc,
        Err(rejection) => {
            let code = (rejection.code != VALIDATION_FAILED)
                .then(|| serde_json::json!({ "code": rejection.code }));
            return json_error(rejection.status, rejection.message, code);
        }
    };
    let operation = match doc.operations.get(req.operation_name.as_deref()) {
        Ok(op) if op.operation_type.is_query() => op,
        Ok(_) => return json_error(StatusCode::BAD_REQUEST, "exports run queries", None),
        Err(err) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                err.to_graphql_error(&doc.sources).message,
                None,
            )
        }
    };
    if let Err(message) =
        super::http::check_variables(&schema, &doc, operation, req.variables.as_ref())
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            message,
            Some(serde_json::json!({ "code": "BAD_USER_INPUT" })),
        );
    }
    let planner = QueryPlanner::with_context(
        &catalog,
        &state.default_schema,
        Some(&doc),
        req.variables.as_ref(),
    );
    let plan = match planner.plan_operation(operation) {
        Ok(plan) => plan,
        Err(err) => return json_error(StatusCode::BAD_REQUEST, err.to_string(), None),
    };
    let root = plan
        .root_fields()
        .first()
        .and_then(|(_, id)| plan.get_step(*id));
    if let Some(Step::PgConnection { last, offset, .. }) = root {
        if last.is_some() || offset.is_some() {
            return json_error(
                StatusCode::BAD_REQUEST,
                "an export has no `last` or `offset`: use `first`, `after` and `before`",
                None,
            );
        }
    }
    let csv = format == ExportFormat::Csv;
    let source = if resumable(&plan, &catalog) {
        SqlCompiler::compile_rows_with_keys(&plan, !csv).map(|_| Source::Pages(plan))
    } else {
        let copy = (catalog.server_version >= 190000 && !csv)
            .then(|| SqlCompiler::compile_rows_copy(&plan, format == ExportFormat::Json))
            .flatten();
        copy.map(Source::Copy).or_else(|| {
            let query = if csv {
                SqlCompiler::compile_rows(&plan)
            } else {
                SqlCompiler::compile_rows_text(&plan)
            };
            query.map(Source::Once)
        })
    };
    let Some(source) = source else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "an export's operation selects exactly one connection field (its `nodes`)",
            None,
        );
    };

    let client = match state.read_pool(None).await {
        Ok((client, _)) => client,
        Err(message) => return json_error(StatusCode::SERVICE_UNAVAILABLE, message, None),
    };
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    tokio::spawn(async move {
        let mut out = Out { tx };
        let result = export(&state, client, auth_ctx.as_ref(), source, format, &mut out).await;
        let message = match result {
            Ok(()) | Err(ExportError::Gone) => return,
            Err(ExportError::Stalled) => {
                tracing::warn!("export ended: the client stopped reading");
                "the client stopped reading".to_string()
            }
            Err(ExportError::Database(err)) => {
                tracing::warn!(error = %err, "export failed while streaming");
                err.as_db_error()
                    .map(|d| d.message().to_string())
                    .unwrap_or_else(|| err.to_string())
            }
            Err(ExportError::Unavailable(err)) => {
                tracing::warn!(error = %err, "export failed while streaming");
                err
            }
        };
        // Rows already sent cannot be taken back: NDJSON gets a last error line, and the
        // stream then ends with an error so the transfer is visibly incomplete
        if format == ExportFormat::Ndjson && out.ready(CLIENT_TIMEOUT).await.is_ok() {
            let line = serde_json::json!({ "error": message });
            let _ = out.tx.start_send(Ok(Bytes::from(format!("{line}\n"))));
        }
        // A sender of its own has room for one more, however full the channel is
        let _ = out.tx.clone().try_send(Err(std::io::Error::other(message)));
    });

    let content_type = match format {
        ExportFormat::Csv => "text/csv; charset=utf-8",
        ExportFormat::Json => "application/json",
        ExportFormat::Ndjson => "application/x-ndjson",
    };
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    (StatusCode::OK, headers, Body::from_stream(rx)).into_response()
}

/// Where the rows of an export come from.
enum Source {
    /// Statements that each go on after the last row of the one before.
    Pages(OperationPlan),
    /// One statement, for rows without a unique order to go on from.
    Once(crate::compiler::CompiledQuery),
    /// One `COPY` (PostgreSQL 19), for the same.
    Copy(String),
}

enum ExportError {
    Database(tokio_postgres::Error),
    Unavailable(String),
    /// The client closed the connection.
    Gone,
    /// The client reads nothing.
    Stalled,
}

impl From<tokio_postgres::Error> for ExportError {
    fn from(err: tokio_postgres::Error) -> Self {
        ExportError::Database(err)
    }
}

/// Whether a cursor marks one row of `plan`'s connection: of a table or a view with a key. The
/// rows of a function would be computed again for each page.
fn resumable(plan: &OperationPlan, catalog: &DatabaseCatalog) -> bool {
    let [(_, id)] = plan.root_fields() else {
        return false;
    };
    match plan.get_step(*id) {
        Some(Step::PgConnection {
            schema,
            table,
            source: None,
            ..
        }) => {
            // The key of a table with `INHERITS` children is not unique among their rows
            let shared = catalog.cti.iter().any(|parent| {
                parent.kind == CtiKind::Inherits
                    && (&parent.schema, &parent.parent_table) == (schema, table)
            });
            let table = catalog.find_table(schema, table);
            !shared && table.is_some_and(|t| !t.primary_key.is_empty())
        }
        _ => false,
    }
}

/// The body of an export's answer.
struct Out {
    tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
}

impl Out {
    /// Waits until the client has read enough for another chunk.
    async fn ready(&mut self, patience: Duration) -> Result<(), ExportError> {
        let ready = futures::future::poll_fn(|cx| self.tx.poll_ready(cx));
        match tokio::time::timeout(patience, ready).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(ExportError::Gone),
            Err(_) => Err(ExportError::Stalled),
        }
    }

    async fn send(&mut self, chunk: Bytes) -> Result<(), ExportError> {
        self.ready(CLIENT_TIMEOUT).await?;
        self.tx.start_send(Ok(chunk)).map_err(|_| ExportError::Gone)
    }
}

/// Rows as text, in the format asked for.
struct Writer {
    format: ExportFormat,
    /// The columns of a CSV, from the first row.
    header: Option<Vec<String>>,
    /// Whether a row was written.
    any: bool,
}

impl Writer {
    fn rows(&mut self, rows: &[tokio_postgres::Row]) -> String {
        let mut chunk = String::new();
        for row in rows {
            match self.format {
                ExportFormat::Csv => {
                    let value: serde_json::Value = row.get(0);
                    let keys = self.header.get_or_insert_with(|| {
                        let keys: Vec<String> = value
                            .as_object()
                            .map(|o| o.keys().cloned().collect())
                            .unwrap_or_default();
                        chunk.push_str(&csv_line(keys.iter().map(|k| Some(k.clone()))));
                        keys
                    });
                    chunk.push_str(&csv_line(keys.iter().map(|k| csv_cell(value.get(k)))));
                }
                ExportFormat::Ndjson => {
                    chunk.push_str(row.get(0));
                    chunk.push('\n');
                }
                ExportFormat::Json => {
                    chunk.push(if self.any { ',' } else { '[' });
                    chunk.push_str(row.get(0));
                }
            }
            self.any = true;
        }
        chunk
    }

    fn end(&self) -> Option<&'static str> {
        match (self.format, self.any) {
            (ExportFormat::Json, true) => Some("]"),
            (ExportFormat::Json, false) => Some("[]"),
            _ => None,
        }
    }
}

/// Streams the rows of `source` to `out`, read as the request's role.
async fn export(
    state: &ServerState,
    client: deadpool_postgres::Object,
    auth: Option<&super::AuthSessionContext>,
    mut source: Source,
    format: ExportFormat,
    out: &mut Out,
) -> Result<(), ExportError> {
    let mut client = Some(client);
    let mut writer = Writer {
        format,
        header: None,
        any: false,
    };
    // Each round has a connection of its own; there is a second one only after the client was slow
    loop {
        let mut connection = match client.take() {
            Some(client) => client,
            None => {
                let read = state.read_pool(None).await;
                read.map_err(ExportError::Unavailable)?.0
            }
        };
        let transaction = connection.transaction().await?;
        if let Some(auth) = auth {
            auth.apply_on(&*transaction).await?;
        }
        let query = match &source {
            Source::Copy(sql) => {
                let rows = transaction.copy_out(sql).await?;
                let mut rows = std::pin::pin!(rows);
                while let Some(chunk) = rows.next().await {
                    let chunk = chunk?;
                    if !chunk.is_empty() {
                        writer.any = true;
                        out.send(chunk).await?;
                    }
                }
                if format == ExportFormat::Json && !writer.any {
                    out.send(Bytes::from_static(b"[]\n")).await?;
                }
                transaction.commit().await?;
                return Ok(());
            }
            Source::Once(query) => query.clone(),
            Source::Pages(plan) => {
                SqlCompiler::compile_rows_with_keys(plan, format != ExportFormat::Csv)
                    .expect("compiled before the export began")
            }
        };
        let statement = transaction.prepare(&query.sql).await?;
        let params: Vec<&(dyn ToSql + Sync)> = query
            .params
            .iter()
            .map(|p| p as &(dyn ToSql + Sync))
            .collect();
        let portal = transaction.bind(&statement, &params).await?;
        loop {
            let rows = transaction.query_portal(&portal, EXPORT_BATCH).await?;
            let chunk = Bytes::from(writer.rows(&rows));
            let Source::Pages(plan) = &mut source else {
                if !chunk.is_empty() {
                    out.send(chunk).await?;
                }
                if rows.len() < EXPORT_BATCH as usize {
                    transaction.commit().await?;
                    return finish(&writer, out).await;
                }
                continue;
            };
            if let Some(last) = rows.last() {
                let keys: Vec<Option<String>> = last.get(1);
                go_on_after(plan, SqlCompiler::cursor(&keys), rows.len());
            }
            if rows.len() < EXPORT_BATCH as usize {
                // Nothing more to read: the rest needs no connection
                transaction.commit().await?;
                drop(connection);
                if !chunk.is_empty() {
                    out.send(chunk).await?;
                }
                return finish(&writer, out).await;
            }
            match out.ready(EXPORT_PATIENCE).await {
                Ok(()) => out.send(chunk).await?,
                Err(ExportError::Stalled) => {
                    transaction.commit().await?;
                    drop(connection);
                    out.send(chunk).await?;
                    break;
                }
                Err(err) => return Err(err),
            }
        }
    }
}

async fn finish(writer: &Writer, out: &mut Out) -> Result<(), ExportError> {
    match writer.end() {
        Some(end) => out.send(Bytes::from_static(end.as_bytes())).await,
        None => Ok(()),
    }
}

/// Makes `plan` the rest of itself, once `read` rows up to the one at `cursor` were read.
fn go_on_after(plan: &mut OperationPlan, cursor: String, read: usize) {
    // Checked by `resumable`: the root is the only connection without a parent
    let root = plan.root_fields().first().map(|(_, id)| *id);
    if let Some(Step::PgConnection { after, first, .. }) = root.and_then(|id| plan.get_step_mut(id))
    {
        *after = Some(cursor);
        *first = first.map(|n| n.saturating_sub(read));
    }
}

/// A CSV record (RFC 4180): fields quoted when they hold separators, quotes or line breaks.
pub(crate) fn csv_line(fields: impl Iterator<Item = Option<String>>) -> String {
    let cells: Vec<String> = fields
        .map(|f| match f {
            None => String::new(),
            Some(text) if text.contains([',', '"', '\n', '\r']) => {
                format!("\"{}\"", text.replace('"', "\"\""))
            }
            Some(text) => text,
        })
        .collect();
    format!("{}\r\n", cells.join(","))
}

/// A node field as a CSV cell: text as it is, null as empty, objects and lists as JSON.
pub(crate) fn csv_cell(value: Option<&serde_json::Value>) -> Option<String> {
    match value? {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// `POST /import/{Type}`.
pub async fn import_handler(
    State(state): State<Arc<ServerState>>,
    Path(type_name): Path<String>,
    request_headers: HeaderMap,
    body: Body,
) -> Response {
    // Rows are inserted as the request's role, under its Row-Level Security policies
    let auth_ctx = match state.authenticate(&request_headers).await {
        Ok(ctx) => ctx,
        Err(err) => return err.into_response(),
    };
    let catalog = state.current_catalog();
    let Some(table_name) = catalog.table_for_type(&state.default_schema, &type_name) else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("no type `{type_name}`"),
            None,
        );
    };
    let Some(table) = catalog.find_table(&state.default_schema, table_name) else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("no type `{type_name}`"),
            None,
        );
    };
    if !table.operations.create {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("`{type_name}` rows cannot be created"),
            None,
        );
    }
    let mut client = match state.pool.get().await {
        Ok(client) => client,
        Err(err) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Database unavailable: {err}"),
                None,
            )
        }
    };
    match import(
        &state,
        &catalog,
        table,
        &mut client,
        auth_ctx.as_ref(),
        body,
    )
    .await
    {
        Ok(count) => (
            StatusCode::OK,
            Json(serde_json::json!({ "data": { "inserted": count } })),
        )
            .into_response(),
        Err(ImportError::Input(line, err)) => {
            let errors: Vec<serde_json::Value> = match &err {
                PlannerError::Input(errors) => errors
                    .iter()
                    .map(|e| serde_json::json!({ "message": e.message, "extensions": { "code": e.code, "field": e.path, "line": line } }))
                    .collect(),
                other => vec![serde_json::json!({ "message": other.to_string(), "extensions": { "code": "BAD_USER_INPUT", "line": line } })],
            };
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "errors": errors })),
            )
                .into_response()
        }
        Err(ImportError::Body(message)) => json_error(StatusCode::BAD_REQUEST, message, None),
        Err(ImportError::Database(err)) => {
            let err = ExecutionError::Write {
                error: err,
                context: Some(WriteContext {
                    schema: table.schema.clone(),
                    table: table.name.clone(),
                    verb: WriteVerb::Insert,
                    rows: Vec::new(),
                }),
            };
            match err.violation(&catalog) {
                Some(v) => json_error(
                    StatusCode::OK,
                    format!("{} (nothing was imported)", v.message),
                    Some(
                        serde_json::json!({ "code": v.code, "type": v.type_name, "constraint": v.constraint, "fields": v.fields }),
                    ),
                ),
                None => json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("{err} (nothing was imported)"),
                    None,
                ),
            }
        }
    }
}

enum ImportError {
    /// An invalid row, by line number (1-based).
    Input(usize, PlannerError),
    Body(String),
    Database(tokio_postgres::Error),
}

impl From<tokio_postgres::Error> for ImportError {
    fn from(err: tokio_postgres::Error) -> Self {
        ImportError::Database(err)
    }
}

/// How long an import may have waited for its client in all, once it has sent `received` bytes.
fn import_patience(received: usize) -> Duration {
    CLIENT_TIMEOUT + Duration::from_secs_f64(received as f64 / IMPORT_MIN_RATE)
}

/// Streams the rows of `body` into `table`; returns how many were inserted.
async fn import(
    state: &ServerState,
    catalog: &DatabaseCatalog,
    table: &crate::catalog::TableMetadata,
    client: &mut deadpool_postgres::Object,
    auth_ctx: Option<&super::AuthSessionContext>,
    body: Body,
) -> Result<u64, ImportError> {
    let planner = QueryPlanner::new(catalog, &state.default_schema);
    let transaction = client.transaction().await?;
    super::AuthSessionContext::for_write(auth_ctx)
        .apply_on(&*transaction)
        .await?;
    let mut stream = body.into_data_stream();
    let mut pending = Vec::<u8>::new();
    // The import holds a connection, so a client that keeps it waiting is cut off
    let mut received = 0usize;
    let mut waited = Duration::ZERO;
    let mut line_no = 0usize;
    // Set by the first row: its fields are every row's
    let mut columns: Option<Vec<crate::plan::ColumnValue>> = None;
    let mut writer: Option<std::pin::Pin<Box<tokio_postgres::binary_copy::BinaryCopyInWriter>>> =
        None;

    let handle_line = |line: &[u8],
                       line_no: usize|
     -> Result<Option<Vec<crate::plan::ColumnValue>>, ImportError> {
        let text = std::str::from_utf8(line)
            .map_err(|_| ImportError::Body(format!("line {line_no} is not UTF-8")))?
            .trim();
        if text.is_empty() {
            return Ok(None);
        }
        let row: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| ImportError::Body(format!("line {line_no} is not a JSON object: {e}")))?;
        let values = planner
            .import_values(table, &row, &format!("line {line_no}"))
            .map_err(|e| ImportError::Input(line_no, e))?;
        Ok(Some(values))
    };

    let mut finished = false;
    while !finished {
        let patience = import_patience(received).saturating_sub(waited);
        let asked = Instant::now();
        let next = tokio::time::timeout(patience, stream.next())
            .await
            .map_err(|_| {
                ImportError::Body(format!(
                    "the request body came too slowly after line {line_no} (nothing was imported)"
                ))
            })?;
        waited += asked.elapsed();
        let chunk = match next {
            Some(Ok(chunk)) => chunk,
            Some(Err(err)) => {
                return Err(ImportError::Body(format!(
                    "reading the request body failed: {err}"
                )))
            }
            None => {
                finished = true;
                Bytes::new()
            }
        };
        received += chunk.len();
        // `pending` has no line break yet: only the new bytes are searched
        let mut lines: Vec<Vec<u8>> = Vec::new();
        let mut rest = &chunk[..];
        while let Some(at) = rest.iter().position(|b| *b == b'\n') {
            pending.extend_from_slice(&rest[..=at]);
            lines.push(std::mem::take(&mut pending));
            rest = &rest[at + 1..];
        }
        pending.extend_from_slice(rest);
        if pending.len() > IMPORT_MAX_LINE {
            return Err(ImportError::Body(format!(
                "line {} is longer than {} MB: write one row per line",
                line_no + lines.len() + 1,
                IMPORT_MAX_LINE / 1024 / 1024
            )));
        }
        if finished && !pending.is_empty() {
            lines.push(std::mem::take(&mut pending));
        }
        for line in lines {
            line_no += 1;
            let Some(values) = handle_line(&line, line_no)? else {
                continue;
            };
            if columns.is_none() {
                // Stage every value as text; the insert converts them
                let staging: Vec<String> =
                    (0..values.len()).map(|j| format!("c{j} text")).collect();
                transaction
                    .batch_execute(&format!(
                        "CREATE TEMP TABLE _import ({}) ON COMMIT DROP",
                        staging.join(", ")
                    ))
                    .await?;
                let sink = transaction
                    .copy_in("COPY _import FROM STDIN (FORMAT binary)")
                    .await?;
                writer = Some(Box::pin(
                    tokio_postgres::binary_copy::BinaryCopyInWriter::new(
                        sink,
                        &vec![Type::TEXT; values.len()],
                    ),
                ));
                columns = Some(values.clone());
            }
            let expected = columns.as_ref().expect("set above");
            let mut cells: Vec<Option<String>> = Vec::with_capacity(expected.len());
            for spec in expected {
                cells.push(
                    values
                        .iter()
                        .find(|v| v.column == spec.column)
                        .and_then(|v| SqlCompiler::value_text(&v.value)),
                );
            }
            if values.len() != expected.len()
                || values
                    .iter()
                    .any(|v| !expected.iter().any(|e| e.column == v.column))
            {
                return Err(ImportError::Body(format!(
                    "line {line_no} must set the same fields as the first row"
                )));
            }
            let refs: Vec<&(dyn ToSql + Sync)> =
                cells.iter().map(|c| c as &(dyn ToSql + Sync)).collect();
            writer
                .as_mut()
                .expect("set above")
                .as_mut()
                .write(&refs)
                .await?;
        }
    }
    let (Some(columns), Some(mut writer)) = (columns, writer) else {
        return Ok(0);
    };
    writer.as_mut().finish().await?;
    let inserted = transaction
        .execute(
            &SqlCompiler::import_statement(&table.schema, &table.name, &columns, "_import"),
            &[],
        )
        .await?;
    transaction.commit().await?;
    Ok(inserted)
}
