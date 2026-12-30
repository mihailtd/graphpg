//! Rows between PostgreSQL and files of a storage, without having all of them in memory.

use crate::config::FileFormat;
use crate::db::quote_ident;
use crate::s3::{check, Store, SIGNED_FOR, TIMEOUT};
use crate::session::Session;
use crate::workflow::{send, start, StepError, MAX_FILE};
use arrow_array::builder::{
    ArrayBuilder, BinaryBuilder, BooleanBuilder, Date32Builder, Float64Builder, Int32Builder,
    Int64Builder, StringBuilder, TimestampMicrosecondBuilder,
};
use arrow_array::cast::AsArray;
use arrow_array::types::{Float16Type, Float32Type, Float64Type};
use arrow_array::{Array, ArrayRef, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Fields, Schema, TimeUnit};
use bytes::{Buf, Bytes};
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt, TryStreamExt};
use parquet::arrow::arrow_reader::ArrowReaderOptions;
use parquet::arrow::async_reader::{AsyncFileReader, ParquetRecordBatchStreamBuilder};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::errors::ParquetError;
use parquet::file::metadata::{ParquetMetaData, ParquetMetaDataReader};
use parquet::file::properties::WriterProperties;
use rusty_s3::actions::CreateMultipartUpload;
use rusty_s3::S3Action;
use serde::de::IgnoredAny;
use serde_json::{json, Value};
use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::postgres::{PgArgumentBuffer, PgRow, PgTypeInfo};
use sqlx::{
    AssertSqlSafe, Column as _, Connection, Encode, Executor, PgConnection, PgPool, Postgres, Row,
    SqlSafeStr, Statement, Type, TypeInfo,
};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// S3 takes no smaller parts than 5 MB, and up to 10,000 of them.
const PART: usize = 8 * 1024 * 1024;
/// Parts grow by `PART` after this many, for files of up to about 400 GB.
const PARTS: usize = 1000;
/// Waits between the tries of one request.
const WAITS: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(3)];
/// Rows of a file that go to PostgreSQL together.
const ROWS: usize = 1000;
const ROWS_SIZE: usize = 4 * 1024 * 1024;
/// Rows of a Parquet file that are encoded together, and how large its row groups get.
const ENCODED: usize = 1000;
const ROW_GROUP: usize = 32 * 1024 * 1024;
/// A row group is read at once.
const MAX_ROW_GROUP: u64 = 256 * 1024 * 1024;

pub(crate) struct Export<'a> {
    pub key: &'a str,
    pub query: &'a str,
    pub params: Option<Value>,
    pub format: FileFormat,
    pub content_type: Option<&'a str>,
}

/// Stores the rows of a query, with the rights of `user` if there is one.
///
/// The file appears once it is complete: a try that fails leaves the one before as it was.
pub(crate) async fn export(
    pool: &PgPool,
    user: Option<&Session>,
    store: &Store,
    export: Export<'_>,
) -> Result<Value, StepError> {
    let mut connection = pool.acquire().await?;
    // One that is given back in the middle would have to receive all other rows first
    connection.close_on_drop();
    let mut tx = connection.begin().await?;
    tx.execute("SET TRANSACTION READ ONLY").await?;
    if let Some(user) = user {
        user.apply(&mut tx).await?;
    }
    let query = export.query.trim().trim_end_matches(';');
    let params = export.params.map(sqlx::types::Json);
    let (sql, mut encoder) = match export.format {
        FileFormat::Jsonl => (
            format!("SELECT row_to_json(r)::text FROM ({query}\n) AS r"),
            Encoder::Lines(Vec::new()),
        ),
        FileFormat::Csv | FileFormat::Parquet => {
            let types: Vec<PgTypeInfo> = params
                .iter()
                .map(|_| <sqlx::types::Json<Value> as Type<Postgres>>::type_info())
                .collect();
            let sql = AssertSqlSafe(query.to_string()).into_sql_str();
            let statement = (&mut *tx).prepare_with(sql, &types).await?;
            let columns: Vec<(String, Kind)> = statement
                .columns()
                .iter()
                .map(|column| {
                    let kind = match export.format {
                        FileFormat::Parquet => Kind::of(column.type_info().name()),
                        _ => Kind::Text,
                    };
                    (column.name().to_string(), kind)
                })
                .collect();
            if columns.is_empty() {
                return Err(StepError::abort("`query` has no columns", ""));
            }
            // By position: a query can have the same name twice
            let names: Vec<String> = (0..columns.len()).map(|n| format!("c{n}")).collect();
            let values: Vec<String> = columns
                .iter()
                .zip(&names)
                .map(|((_, kind), name)| kind.sql(name))
                .collect();
            let sql = format!(
                "SELECT {} FROM ({query}\n) AS r({})",
                values.join(", "),
                names.join(", ")
            );
            let encoder = match export.format {
                FileFormat::Parquet => Encoder::Parquet(Box::new(Columns::new(columns)?)),
                _ => Encoder::csv(&columns),
            };
            (sql, encoder)
        }
    };
    let kind = export.content_type.unwrap_or(match export.format {
        FileFormat::Csv => "text/csv; charset=utf-8",
        FileFormat::Jsonl => "application/x-ndjson",
        FileFormat::Parquet => "application/vnd.apache.parquet",
    });
    let mut upload = Upload::new(store, export.key, kind);
    let mut count: u64 = 0;
    {
        let mut query = sqlx::query(AssertSqlSafe(sql)).persistent(false);
        if let Some(params) = params {
            query = query.bind(params);
        }
        let mut rows = query.fetch(&mut *tx);
        while let Some(row) = rows.try_next().await? {
            encoder.add(&row)?;
            count += 1;
            encoder.take(&mut upload.buffer);
            upload.send_full().await?;
        }
    }
    encoder.finish(&mut upload.buffer)?;
    let size = upload.finish().await?;
    tx.rollback().await?;
    Ok(json!({ "key": export.key, "rows": count, "size": size }))
}

/// How a column is stored in Parquet.
#[derive(Clone, Copy)]
enum Kind {
    Bool,
    Int,
    BigInt,
    Float,
    Date,
    Timestamp,
    TimestampTz,
    Bytes,
    /// Also numbers with decimals, which have no fixed scale.
    Text,
}

impl Kind {
    fn of(name: &str) -> Self {
        match name {
            "BOOL" => Self::Bool,
            "INT2" | "INT4" => Self::Int,
            "INT8" => Self::BigInt,
            "FLOAT4" | "FLOAT8" => Self::Float,
            "DATE" => Self::Date,
            "TIMESTAMP" => Self::Timestamp,
            "TIMESTAMPTZ" => Self::TimestampTz,
            "BYTEA" => Self::Bytes,
            _ => Self::Text,
        }
    }

    fn sql(self, column: &str) -> String {
        match self {
            Self::Bool | Self::BigInt | Self::Bytes => format!("r.{column}"),
            Self::Int => format!("r.{column}::int4"),
            Self::Float => format!("r.{column}::float8"),
            // Counted from 1970, as in the file. `infinity` is an error of PostgreSQL
            Self::Date => format!("(r.{column} - date '1970-01-01')::int4"),
            Self::Timestamp | Self::TimestampTz => {
                format!("(extract(epoch FROM r.{column}) * 1000000)::int8")
            }
            Self::Text => format!("r.{column}::text"),
        }
    }

    fn data_type(self) -> DataType {
        match self {
            Self::Bool => DataType::Boolean,
            Self::Int => DataType::Int32,
            Self::BigInt => DataType::Int64,
            Self::Float => DataType::Float64,
            Self::Date => DataType::Date32,
            Self::Timestamp => DataType::Timestamp(TimeUnit::Microsecond, None),
            Self::TimestampTz => DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            Self::Bytes => DataType::Binary,
            Self::Text => DataType::Utf8,
        }
    }
}

enum Encoder {
    Lines(Vec<u8>),
    Csv(Vec<u8>),
    Parquet(Box<Columns>),
}

impl Encoder {
    fn csv(columns: &[(String, Kind)]) -> Self {
        let mut line = Vec::new();
        for (n, (name, _)) in columns.iter().enumerate() {
            csv_field(&mut line, n, Some(name));
        }
        line.push(b'\n');
        Self::Csv(line)
    }

    fn add(&mut self, row: &PgRow) -> Result<(), StepError> {
        match self {
            Self::Lines(out) => {
                // PostgreSQL writes some values, such as arrays, over several lines
                let line: &str = row.try_get(0)?;
                out.extend(line.bytes().map(|b| if b == b'\n' { b' ' } else { b }));
                out.push(b'\n');
            }
            Self::Csv(out) => {
                for n in 0..row.len() {
                    csv_field(out, n, row.try_get(n)?);
                }
                out.push(b'\n');
            }
            Self::Parquet(columns) => columns.add(row)?,
        }
        Ok(())
    }

    /// Moves what is encoded to `to`.
    fn take(&mut self, to: &mut Vec<u8>) {
        match self {
            Self::Lines(out) | Self::Csv(out) => to.append(out),
            Self::Parquet(columns) => columns.file.take(to),
        }
    }

    fn finish(mut self, to: &mut Vec<u8>) -> Result<(), StepError> {
        self.take(to);
        if let Self::Parquet(mut columns) = self {
            columns.write()?;
            columns.writer.close().map_err(not_encoded)?;
            columns.file.take(to);
        }
        Ok(())
    }
}

/// As `COPY` does it: nothing is NULL, and `""` an empty text.
fn csv_field(out: &mut Vec<u8>, n: usize, value: Option<&str>) {
    if n > 0 {
        out.push(b',');
    }
    let Some(value) = value else { return };
    if value.is_empty() || value.contains(['"', ',', '\n', '\r']) || value.trim() != value {
        out.push(b'"');
        out.extend(value.replace('"', "\"\"").bytes());
        out.push(b'"');
    } else {
        out.extend(value.bytes());
    }
}

fn not_encoded(err: impl ToString) -> StepError {
    StepError::abort("the rows cannot be stored as Parquet", err)
}

/// What the Parquet writer has written, to be taken away while it goes on.
#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl Written {
    fn take(&self, to: &mut Vec<u8>) {
        to.append(&mut self.0.lock().expect("lock poisoned"));
    }
}

impl Write for Written {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("lock poisoned").extend(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum Builder {
    Bool(BooleanBuilder),
    Int(Int32Builder),
    BigInt(Int64Builder),
    Float(Float64Builder),
    Date(Date32Builder),
    Timestamp(TimestampMicrosecondBuilder),
    Bytes(BinaryBuilder),
    Text(StringBuilder),
}

struct Columns {
    schema: Arc<Schema>,
    builders: Vec<Builder>,
    rows: usize,
    size: usize,
    file: Written,
    writer: ArrowWriter<Written>,
}

impl Columns {
    fn new(columns: Vec<(String, Kind)>) -> Result<Self, StepError> {
        let builders = columns
            .iter()
            .map(|(_, kind)| match kind {
                Kind::Bool => Builder::Bool(BooleanBuilder::new()),
                Kind::Int => Builder::Int(Int32Builder::new()),
                Kind::BigInt => Builder::BigInt(Int64Builder::new()),
                Kind::Float => Builder::Float(Float64Builder::new()),
                Kind::Date => Builder::Date(Date32Builder::new()),
                Kind::Timestamp | Kind::TimestampTz => Builder::Timestamp(
                    TimestampMicrosecondBuilder::new().with_data_type(kind.data_type()),
                ),
                Kind::Bytes => Builder::Bytes(BinaryBuilder::new()),
                Kind::Text => Builder::Text(StringBuilder::new()),
            })
            .collect();
        let fields: Vec<Field> = columns
            .into_iter()
            .map(|(name, kind)| Field::new(name, kind.data_type(), true))
            .collect();
        let schema = Arc::new(Schema::new(fields));
        let properties = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .build();
        let file = Written::default();
        let writer = ArrowWriter::try_new(file.clone(), schema.clone(), Some(properties))
            .map_err(not_encoded)?;
        Ok(Self {
            schema,
            builders,
            rows: 0,
            size: 0,
            file,
            writer,
        })
    }

    fn add(&mut self, row: &PgRow) -> Result<(), StepError> {
        for (n, builder) in self.builders.iter_mut().enumerate() {
            match builder {
                Builder::Bool(b) => b.append_option(row.try_get(n)?),
                Builder::Int(b) => b.append_option(row.try_get(n)?),
                Builder::BigInt(b) => b.append_option(row.try_get(n)?),
                Builder::Float(b) => b.append_option(row.try_get(n)?),
                Builder::Date(b) => b.append_option(row.try_get(n)?),
                Builder::Timestamp(b) => b.append_option(row.try_get(n)?),
                Builder::Bytes(b) => {
                    let value: Option<&[u8]> = row.try_get(n)?;
                    self.size += value.map_or(0, <[u8]>::len);
                    b.append_option(value);
                }
                Builder::Text(b) => {
                    let value: Option<&str> = row.try_get(n)?;
                    self.size += value.map_or(0, str::len);
                    b.append_option(value);
                }
            }
        }
        self.rows += 1;
        if self.rows == ENCODED || self.size > ROWS_SIZE {
            self.write()?;
        }
        Ok(())
    }

    fn write(&mut self) -> Result<(), StepError> {
        if self.rows == 0 {
            return Ok(());
        }
        (self.rows, self.size) = (0, 0);
        let columns: Vec<ArrayRef> = self
            .builders
            .iter_mut()
            .map(|builder| match builder {
                Builder::Bool(b) => ArrayBuilder::finish(b),
                Builder::Int(b) => ArrayBuilder::finish(b),
                Builder::BigInt(b) => ArrayBuilder::finish(b),
                Builder::Float(b) => ArrayBuilder::finish(b),
                Builder::Date(b) => ArrayBuilder::finish(b),
                Builder::Timestamp(b) => ArrayBuilder::finish(b),
                Builder::Bytes(b) => ArrayBuilder::finish(b),
                Builder::Text(b) => ArrayBuilder::finish(b),
            })
            .collect();
        let batch = RecordBatch::try_new(self.schema.clone(), columns).map_err(not_encoded)?;
        self.writer.write(&batch).map_err(not_encoded)?;
        if self.writer.in_progress_size() > ROW_GROUP {
            self.writer.flush().map_err(not_encoded)?;
        }
        Ok(())
    }
}

/// Tries a request again that may work the next time.
async fn tries<T, F: Future<Output = Result<T, StepError>>>(
    request: impl Fn() -> F,
) -> Result<T, StepError> {
    for wait in WAITS {
        match request().await {
            Err(err) if err.retry => tokio::time::sleep(wait).await,
            result => return result,
        }
    }
    request().await
}

/// A file that is sent in parts. When it is dropped before `finish`, also because the job timed
/// out, the storage is told to forget the parts.
struct Upload {
    store: Store,
    key: String,
    kind: String,
    buffer: Vec<u8>,
    size: usize,
    id: Option<String>,
    etags: Vec<String>,
}

impl Upload {
    fn new(store: &Store, key: &str, kind: &str) -> Self {
        Self {
            store: store.clone(),
            key: key.to_string(),
            kind: kind.to_string(),
            buffer: Vec::new(),
            size: 0,
            id: None,
            etags: Vec::new(),
        }
    }

    async fn send_full(&mut self) -> Result<(), StepError> {
        let size = PART * (1 + self.etags.len() / PARTS);
        while self.buffer.len() >= size {
            let rest = self.buffer.split_off(size);
            let part = std::mem::replace(&mut self.buffer, rest);
            self.send(part.into()).await?;
        }
        Ok(())
    }

    async fn send(&mut self, part: Bytes) -> Result<(), StepError> {
        let Store {
            http,
            bucket,
            credentials,
        } = &self.store;
        let id = match &self.id {
            Some(id) => id,
            None => {
                let answer = tries(async || {
                    let action = bucket.create_multipart_upload(Some(credentials), &self.key);
                    let request = http
                        .post(action.sign(SIGNED_FOR))
                        .timeout(TIMEOUT)
                        .header("content-type", &self.kind);
                    let (status, _, body) = send(request, MAX_FILE).await?;
                    check(status, &body)?;
                    CreateMultipartUpload::parse_response(&String::from_utf8_lossy(&body))
                        .map_err(|err| StepError::abort("the answer is not from an S3 API", err))
                })
                .await?;
                self.id.insert(answer.upload_id().to_string())
            }
        };
        let number = u16::try_from(self.etags.len() + 1)
            .ok()
            .filter(|number| *number <= 10_000)
            .ok_or_else(|| StepError::abort("the file is too large", ""))?;
        let etag = tries(async || {
            let action = bucket.upload_part(Some(credentials), &self.key, number, id);
            let request = http
                .put(action.sign(SIGNED_FOR))
                .timeout(TIMEOUT)
                .body(part.clone());
            let (status, headers, body) = send(request, MAX_FILE).await?;
            check(status, &body)?;
            headers
                .get("etag")
                .and_then(|etag| etag.to_str().ok())
                .map(str::to_string)
                .ok_or_else(|| StepError::abort("the storage gave no ETag for a part", ""))
        })
        .await?;
        self.etags.push(etag);
        self.size += part.len();
        Ok(())
    }

    async fn finish(mut self) -> Result<usize, StepError> {
        let rest = Bytes::from(std::mem::take(&mut self.buffer));
        if self.id.is_some() && !rest.is_empty() {
            self.send(rest.clone()).await?;
        }
        let Store {
            http,
            bucket,
            credentials,
        } = &self.store;
        let Some(id) = &self.id else {
            // Small enough for one request
            tries(async || {
                let url = bucket.put_object(Some(credentials), &self.key);
                let request = http
                    .put(url.sign(SIGNED_FOR))
                    .timeout(TIMEOUT)
                    .header("content-type", &self.kind)
                    .body(rest.clone());
                let (status, _, body) = send(request, MAX_FILE).await?;
                check(status, &body)
            })
            .await?;
            return Ok(rest.len());
        };
        let etags = self.etags.iter().map(String::as_str);
        let action = bucket.complete_multipart_upload(Some(credentials), &self.key, id, etags);
        // The storage can take a while to put the parts together
        let url = action.sign(SIGNED_FOR);
        let request = http.post(url).timeout(TIMEOUT * 3).body(action.body());
        let (status, _, body) = send(request, MAX_FILE).await?;
        check(status, &body)?;
        // It may find out that it failed after it has answered with 200
        let body = String::from_utf8_lossy(&body);
        if body.contains("<Error>") {
            return Err(StepError::retry(
                "the storage could not make the file",
                body,
            ));
        }
        self.id = None;
        Ok(self.size)
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let (Some(id), Ok(runtime)) = (self.id.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        let (store, key) = (self.store.clone(), std::mem::take(&mut self.key));
        runtime.spawn(async move {
            let action = store
                .bucket
                .abort_multipart_upload(Some(&store.credentials), &key, &id);
            let request = store.http.delete(action.sign(SIGNED_FOR)).timeout(TIMEOUT);
            let result = match send(request, MAX_FILE).await {
                Ok((status, _, body)) => check(status, &body),
                Err(err) => Err(err),
            };
            if let Err(err) = result {
                tracing::warn!(key, error = %err, "the parts of a failed export are left in the storage");
            }
        });
    }
}

/// Where the rows of a file go.
pub(crate) enum Destination<'a> {
    Table(&'a str),
    Statement(&'a str, Option<Value>),
}

/// Rows with the same columns, as the JSON text of a list. Numbers keep all of their digits.
struct Batch {
    columns: Vec<String>,
    rows: usize,
    json: String,
}

/// A JSON text for a `jsonb` parameter.
struct Raw(String);

impl Type<Postgres> for Raw {
    fn type_info() -> PgTypeInfo {
        <sqlx::types::Json<Value> as Type<Postgres>>::type_info()
    }
}

impl Encode<'_, Postgres> for Raw {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        // The version of the format
        buf.push(1);
        buf.extend(self.0.as_bytes());
        Ok(IsNull::No)
    }
}

/// Gives the rows of a file to the transaction, which has the rights they need.
pub(crate) async fn import(
    tx: &mut PgConnection,
    store: &Store,
    key: &str,
    format: FileFormat,
    into: Destination<'_>,
) -> Result<Value, StepError> {
    let mut target = Target::new(tx, into, format).await?;
    if format == FileFormat::Parquet {
        let (nested, mut batches) = parquet_rows(store, key).await?;
        target.nested = nested;
        while let Some(batch) = batches.next().await {
            target.add(tx, batch?).await?;
        }
    } else {
        let url = store.bucket.get_object(Some(&store.credentials), key);
        let request = store.http.get(url.sign(SIGNED_FOR));
        let mut response = within(start(request)).await?;
        let status = response.status();
        if !status.is_success() {
            let body = within(async { response.bytes().await.map_err(interrupted) }).await?;
            check(status, &body)?;
            return Err(StepError::retry(
                "the storage did not send the file",
                status,
            ));
        }
        let (chunks, from) = mpsc::channel(4);
        let (batches, mut parsed) = mpsc::channel(1);
        // Ends with either channel, so also when this is dropped
        tokio::task::spawn_blocking(move || {
            let result = match format {
                FileFormat::Csv => csv_rows(Chunks::new(from), &batches),
                _ => json_rows(Chunks::new(from), &batches),
            };
            if let Err(err) = result {
                let _ = batches.blocking_send(Err(err));
            }
        });
        let download = async {
            while let Some(chunk) =
                within(async { response.chunk().await.map_err(interrupted) }).await?
            {
                if chunks.send(chunk).await.is_err() {
                    break;
                }
            }
            drop(chunks);
            Ok::<_, StepError>(())
        };
        let store_rows = async {
            while let Some(batch) = parsed.recv().await {
                target.add(tx, batch?).await?;
            }
            Ok::<_, StepError>(())
        };
        // A download that breaks off is an error before its last rows count as the end of the file
        let mut download = std::pin::pin!(download);
        let mut store_rows = std::pin::pin!(store_rows);
        tokio::select! {
            biased;
            result = &mut download => { result?; store_rows.await?; }
            result = &mut store_rows => { result?; download.await?; }
        }
    }
    Ok(json!({ "key": key, "rows": target.rows, "affected": target.affected }))
}

fn interrupted(err: reqwest::Error) -> StepError {
    StepError::retry("the download was interrupted", err.without_url())
}

/// A large file may take long, but not without anything happening.
async fn within<T>(work: impl Future<Output = Result<T, StepError>>) -> Result<T, StepError> {
    tokio::time::timeout(TIMEOUT, work)
        .await
        .unwrap_or_else(|_| Err(StepError::retry("the storage does not answer", "")))
}

struct Target<'a> {
    into: Destination<'a>,
    format: FileFormat,
    /// The quoted name of the table, and the types of its columns.
    table: String,
    types: BTreeMap<String, String>,
    /// The columns of a Parquet file with lists or objects.
    nested: BTreeSet<String>,
    /// For the columns of the last batch.
    last: Option<(Vec<String>, String)>,
    rows: usize,
    affected: u64,
}

impl<'a> Target<'a> {
    async fn new(
        tx: &mut PgConnection,
        into: Destination<'a>,
        format: FileFormat,
    ) -> Result<Self, StepError> {
        let (mut table, mut types) = (String::new(), BTreeMap::new());
        if let Destination::Table(name) = &into {
            // `-1`: a cast to `varchar(3)` would cut the text, where storing it is an error
            let columns: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT a.attrelid::regclass::text, a.attname::text, format_type(a.atttypid, -1)
                 FROM pg_attribute a
                 WHERE a.attrelid = to_regclass($1) AND a.attnum > 0 AND NOT a.attisdropped",
            )
            .bind(name)
            .fetch_all(&mut *tx)
            .await?;
            for (quoted, column, of) in columns {
                table = quoted;
                types.insert(column, of);
            }
            if types.is_empty() {
                return Err(StepError::abort("the table does not exist", name));
            }
        }
        Ok(Self {
            into,
            format,
            table,
            types,
            nested: BTreeSet::new(),
            last: None,
            rows: 0,
            affected: 0,
        })
    }

    fn sql(&self, columns: &[String]) -> Result<String, StepError> {
        if let Destination::Statement(statement, _) = &self.into {
            return Ok((*statement).to_string());
        }
        let table = &self.table;
        let (mut names, mut values) = (Vec::new(), Vec::new());
        for column in columns {
            let Some(of) = self.types.get(column) else {
                let message = format!("{table} has no column `{column}`, which the file has");
                return Err(StepError::abort(message, ""));
            };
            let name = quote_ident(column);
            let key = format!("E'{}'", column.replace('\\', "\\\\").replace('\'', "''"));
            values.push(if self.format == FileFormat::Jsonl {
                format!("r.{name}")
            } else if self.nested.contains(column) {
                format!(
                    "(jsonb_populate_record(NULL::{table}, jsonb_build_object({key}, r.value->{key}))).{name}"
                )
            } else {
                // What is text in the file is read as the type of the column, also JSON and arrays
                format!("(r.value->>{key})::{of}")
            });
            names.push(name);
        }
        if names.is_empty() {
            return Err(StepError::abort("a row of the file has no columns", ""));
        }
        let (names, values) = (names.join(", "), values.join(", "));
        let from = if self.format == FileFormat::Jsonl {
            format!("jsonb_populate_recordset(NULL::{table}, $1) AS r")
        } else {
            "jsonb_array_elements($1) AS r(value)".to_string()
        };
        Ok(format!(
            "INSERT INTO {table} ({names}) SELECT {values} FROM {from}"
        ))
    }

    async fn add(&mut self, tx: &mut PgConnection, batch: Batch) -> Result<(), StepError> {
        let sql = match self.last.take() {
            Some((columns, sql)) if columns == batch.columns => sql,
            _ => self.sql(&batch.columns)?,
        };
        let mut query = sqlx::query(AssertSqlSafe(sql.clone())).bind(Raw(batch.json));
        if let Destination::Statement(_, Some(params)) = &self.into {
            query = query.bind(sqlx::types::Json(params));
        }
        let first = self.rows + 1;
        let done = query.execute(&mut *tx).await.map_err(|err| {
            let mut err = StepError::from(err);
            err.details = format!(
                "{} (rows {first} to {})",
                err.details,
                self.rows + batch.rows
            );
            err
        })?;
        self.rows += batch.rows;
        self.affected += done.rows_affected();
        self.last = Some((batch.columns, sql));
        Ok(())
    }
}

type Batches = mpsc::Sender<Result<Batch, StepError>>;

/// The download, for code that waits for what it reads.
struct Chunks {
    from: mpsc::Receiver<Bytes>,
    now: Bytes,
    /// What was read since the last row, so that a file without line ends does not fill the memory.
    read: Rc<Cell<usize>>,
}

impl Chunks {
    fn new(from: mpsc::Receiver<Bytes>) -> Self {
        Self {
            from,
            now: Bytes::new(),
            read: Rc::default(),
        }
    }
}

impl Read for Chunks {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        while self.now.is_empty() {
            match self.from.blocking_recv() {
                Some(chunk) => self.now = chunk,
                None => return Ok(0),
            }
        }
        let size = to.len().min(self.now.len());
        self.now.copy_to_slice(&mut to[..size]);
        self.read.set(self.read.get() + size);
        if self.read.get() > MAX_FILE {
            let limit = MAX_FILE / 1024 / 1024;
            return Err(io::Error::other(format!("a row is larger than {limit} MB")));
        }
        Ok(size)
    }
}

/// Rows that are not sent yet.
#[derive(Default)]
struct Rows {
    columns: Vec<String>,
    count: usize,
    json: String,
}

impl Rows {
    fn add(&mut self, row: &str) {
        self.json.push(if self.count == 0 { '[' } else { ',' });
        self.json.push_str(row);
        self.count += 1;
    }

    fn is_full(&self) -> bool {
        self.count >= ROWS || self.json.len() >= ROWS_SIZE
    }

    /// False when nobody waits for them.
    fn send(&mut self, to: &Batches) -> bool {
        if self.count == 0 {
            return true;
        }
        let mut json = std::mem::take(&mut self.json);
        json.push(']');
        let batch = Batch {
            columns: self.columns.clone(),
            rows: std::mem::take(&mut self.count),
            json,
        };
        to.blocking_send(Ok(batch)).is_ok()
    }
}

fn quoted(text: &str) -> String {
    Value::from(text).to_string()
}

fn no_twins(columns: &[String]) -> Result<(), StepError> {
    let mut sorted: Vec<&String> = columns.iter().collect();
    sorted.sort();
    match sorted.windows(2).find(|pair| pair[0] == pair[1]) {
        Some(pair) => Err(StepError::abort("the file has a column twice", pair[0])),
        None => Ok(()),
    }
}

fn csv_rows(from: Chunks, to: &Batches) -> Result<(), StepError> {
    let invalid = |err: csv::Error| StepError::abort("the file is not valid CSV", err);
    let read = from.read.clone();
    let mut reader = csv::Reader::from_reader(from);
    let columns: Vec<String> = reader
        .headers()
        .map_err(invalid)?
        .iter()
        .enumerate()
        .map(|(n, name)| match n {
            0 => name.trim_start_matches('\u{feff}').to_string(),
            _ => name.to_string(),
        })
        .collect();
    no_twins(&columns)?;
    let names: Vec<String> = columns.iter().map(|name| quoted(name)).collect();
    let mut rows = Rows {
        columns,
        ..Rows::default()
    };
    let mut record = csv::StringRecord::new();
    while reader.read_record(&mut record).map_err(invalid)? {
        read.set(0);
        let fields: Vec<String> = names
            .iter()
            .zip(&record)
            .map(|(name, value)| match value {
                "" => format!("{name}:null"),
                value => format!("{name}:{}", quoted(value)),
            })
            .collect();
        rows.add(&format!("{{{}}}", fields.join(",")));
        if rows.is_full() && !rows.send(to) {
            return Ok(());
        }
    }
    rows.send(to);
    Ok(())
}

fn json_rows(from: Chunks, to: &Batches) -> Result<(), StepError> {
    let read = from.read.clone();
    let mut reader = BufReader::new(from);
    let (mut rows, mut line, mut number) = (Rows::default(), String::new(), 0);
    loop {
        line.clear();
        let size = reader
            .read_line(&mut line)
            .map_err(|err| StepError::abort("the file is not valid JSON lines", err))?;
        if size == 0 {
            break;
        }
        read.set(0);
        number += 1;
        let row = line.trim_start_matches('\u{feff}').trim();
        if row.is_empty() {
            continue;
        }
        let keys: BTreeMap<String, IgnoredAny> = serde_json::from_str(row).map_err(|err| {
            StepError::abort(
                format!("line {number} of the file is not a JSON object"),
                err,
            )
        })?;
        // A column that is missing gets its default, so such rows are a statement of their own
        if !rows.columns.iter().eq(keys.keys()) {
            if !rows.send(to) {
                return Ok(());
            }
            rows.columns = keys.into_keys().collect();
        }
        rows.add(row);
        if rows.is_full() && !rows.send(to) {
            return Ok(());
        }
    }
    rows.send(to);
    Ok(())
}

/// Reads the parts of a Parquet file that are needed, which begins at its end.
struct Parts {
    store: Store,
    key: String,
    size: u64,
    etag: Option<String>,
}

impl Parts {
    async fn open(store: &Store, key: &str) -> Result<Self, StepError> {
        let action = store.bucket.head_object(Some(&store.credentials), key);
        let request = store.http.head(action.sign(SIGNED_FOR)).timeout(TIMEOUT);
        let (status, headers, _) = send(request, MAX_FILE).await?;
        check(status, b"")?;
        let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        let size = header("content-length")
            .and_then(|size| size.parse().ok())
            .ok_or_else(|| {
                StepError::abort("the storage does not tell the size of the file", "")
            })?;
        Ok(Self {
            store: store.clone(),
            key: key.to_string(),
            size,
            etag: header("etag").map(str::to_string),
        })
    }

    async fn get(&self, range: Range<u64>) -> Result<Bytes, StepError> {
        let size = range.end.saturating_sub(range.start);
        if size == 0 {
            return Ok(Bytes::new());
        }
        if size > MAX_ROW_GROUP || range.end > self.size {
            return Err(StepError::abort(
                "the Parquet file is damaged or has too large parts",
                "",
            ));
        }
        tries(async || {
            let action = self
                .store
                .bucket
                .get_object(Some(&self.store.credentials), &self.key);
            let mut request = self
                .store
                .http
                .get(action.sign(SIGNED_FOR))
                .timeout(TIMEOUT)
                .header("range", format!("bytes={}-{}", range.start, range.end - 1));
            if let Some(etag) = &self.etag {
                // Not half of one file and half of the next
                request = request.header("if-match", etag);
            }
            let (status, _, body) = send(request, size as usize).await?;
            check(status, &body)?;
            if body.len() as u64 != size {
                return Err(StepError::abort(
                    "the storage does not send parts of files",
                    "",
                ));
            }
            Ok(Bytes::from(body))
        })
        .await
    }
}

impl AsyncFileReader for Parts {
    fn get_bytes(&mut self, range: Range<u64>) -> BoxFuture<'_, parquet::errors::Result<Bytes>> {
        async move {
            let bytes = self.get(range).await;
            bytes.map_err(|err| ParquetError::External(Box::new(err)))
        }
        .boxed()
    }

    fn get_metadata<'a>(
        &'a mut self,
        _: Option<&'a ArrowReaderOptions>,
    ) -> BoxFuture<'a, parquet::errors::Result<Arc<ParquetMetaData>>> {
        async move {
            let size = self.size;
            let metadata = ParquetMetaDataReader::new();
            Ok(Arc::new(metadata.load_and_finish(self, size).await?))
        }
        .boxed()
    }
}

/// Our own errors come back out of the library.
fn not_parquet(err: ParquetError) -> StepError {
    match err {
        ParquetError::External(err) => match err.downcast::<StepError>() {
            Ok(err) => *err,
            Err(err) => StepError::abort("the file is not valid Parquet", err),
        },
        err => StepError::abort("the file is not valid Parquet", err),
    }
}

async fn parquet_rows(
    store: &Store,
    key: &str,
) -> Result<
    (
        BTreeSet<String>,
        impl futures::Stream<Item = Result<Batch, StepError>> + Unpin,
    ),
    StepError,
> {
    let parts = Parts::open(store, key).await?;
    let builder = ParquetRecordBatchStreamBuilder::new(parts)
        .await
        .map_err(not_parquet)?;
    let columns: Vec<String> = builder
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect();
    no_twins(&columns)?;
    let nested = builder
        .schema()
        .fields()
        .iter()
        .filter(|field| field.data_type().is_nested())
        .map(|field| field.name().clone())
        .collect();
    if let Some(field) = builder
        .schema()
        .fields()
        .iter()
        .find(|field| !is_bytes(field.data_type()) && has_bytes(field.data_type()))
    {
        let message = "a column of the file has bytes in a list or an object";
        return Err(StepError::abort(message, field.name()));
    }
    let (mut size, mut count) = (0, 0);
    for group in builder.metadata().row_groups() {
        let of = u64::try_from(group.total_byte_size()).unwrap_or(u64::MAX);
        if of > MAX_ROW_GROUP {
            let limit = MAX_ROW_GROUP / 1024 / 1024;
            let message = format!("the file has row groups that are larger than {limit} MB");
            return Err(StepError::abort(message, ""));
        }
        size += of;
        count += u64::try_from(group.num_rows()).unwrap_or_default();
    }
    let each = (size / count.max(1)).max(1);
    let rows = (ROWS_SIZE as u64 / each).clamp(1, ROWS as u64) as usize;
    let stream = builder.with_batch_size(rows).build().map_err(not_parquet)?;
    let batches = stream.map(move |batch| {
        let batch = batch.map_err(not_parquet)?;
        let invalid = |err: arrow_schema::ArrowError| {
            StepError::abort("the file has values that JSON does not have", err)
        };
        let batch = readable(&batch).map_err(invalid)?;
        let mut writer = arrow_json::WriterBuilder::new()
            .with_explicit_nulls(true)
            .build::<_, arrow_json::writer::JsonArray>(Vec::new());
        writer.write(&batch).map_err(invalid)?;
        writer.finish().map_err(invalid)?;
        let json = String::from_utf8(writer.into_inner())
            .map_err(|err| StepError::abort("the file has text that is not UTF-8", err))?;
        Ok(Batch {
            columns: columns.clone(),
            rows: batch.num_rows(),
            json,
        })
    });
    Ok((nested, batches))
}

fn is_bytes(of: &DataType) -> bool {
    matches!(
        of,
        DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::FixedSizeBinary(_)
    )
}

fn has_bytes(of: &DataType) -> bool {
    let any = |fields: &Fields| fields.iter().any(|field| has_bytes(field.data_type()));
    match of {
        DataType::List(field)
        | DataType::LargeList(field)
        | DataType::ListView(field)
        | DataType::LargeListView(field)
        | DataType::FixedSizeList(field, _)
        | DataType::Map(field, _) => has_bytes(field.data_type()),
        DataType::Struct(fields) => any(fields),
        DataType::Dictionary(_, of) => has_bytes(of),
        of => is_bytes(of),
    }
}

/// With texts that PostgreSQL reads, for what JSON has no value for: bytes, NaN and infinity.
fn readable(batch: &RecordBatch) -> Result<RecordBatch, arrow_schema::ArrowError> {
    let (mut fields, mut columns) = (Vec::new(), Vec::new());
    for (field, column) in batch.schema().fields().iter().zip(batch.columns()) {
        let finite = match column.data_type() {
            DataType::Float16 => {
                let mut values = column.as_primitive::<Float16Type>().iter().flatten();
                values.all(|value| value.is_finite())
            }
            DataType::Float32 => {
                let mut values = column.as_primitive::<Float32Type>().iter().flatten();
                values.all(f32::is_finite)
            }
            DataType::Float64 => {
                let mut values = column.as_primitive::<Float64Type>().iter().flatten();
                values.all(f64::is_finite)
            }
            _ => true,
        };
        let column: ArrayRef = if is_bytes(column.data_type()) {
            let bytes = arrow_cast::cast(column, &DataType::LargeBinary)?;
            let texts = bytes.as_binary::<i64>().iter().map(|value| {
                value.map(|value| {
                    value.iter().fold(String::from("\\x"), |mut text, byte| {
                        text.push_str(&format!("{byte:02x}"));
                        text
                    })
                })
            });
            Arc::new(texts.collect::<StringArray>())
        } else if finite {
            column.clone()
        } else {
            arrow_cast::cast(column, &DataType::Utf8)?
        };
        fields.push(Field::new(field.name(), column.data_type().clone(), true));
        columns.push(column);
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
}
