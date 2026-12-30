//! Workflows that run when rows change (`on_change` in their definition).
//!
//! The database says what there is: its catalog has the tables and columns that the editor offers
//! and that definitions are checked against. Each workflow gets triggers on its table, which add
//! the run in the transaction of the change: rolled back, there is none.
//!
//! The name of a trigger has a hash of what it does. One that exists is thus right as it is, and
//! starting a worker takes no lock on the tables; a change makes a new trigger and drops the old.

use crate::config::{ChangeTrigger, Operation, Problem, WorkerConfig, WorkflowDefinition};
use crate::db::quote_ident;
use crate::store;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Row};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio::sync::watch;

const INTERVAL: Duration = Duration::from_secs(30);
/// The fields of the payload that a change makes.
const PAYLOAD: [&str; 7] = ["id", "createdAt", "table", "op", "old", "new", "context"];

#[derive(Debug, Clone, Serialize)]
pub struct Column {
    pub name: String,
    /// As PostgreSQL writes it: `numeric(10,2)`, `text[]`.
    #[serde(rename = "type")]
    pub kind: String,
    pub nullable: bool,
    /// Whether it is part of the primary key.
    pub key: bool,
    /// The values of an enum.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Table {
    pub schema: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    pub columns: Vec<Column>,
}

/// The tables that this role can put triggers on. It has to own them, to drop the triggers again.
///
/// The editor offers all of them; elsewhere it is enough to look for those that `workflows` name.
pub async fn tables(
    pool: &PgPool,
    schema: &str,
    workflows: Option<&[&WorkflowDefinition]>,
) -> Result<Vec<Table>, sqlx::Error> {
    let names: Option<Vec<String>> = workflows.map(|workflows| {
        let changes = workflows.iter().filter_map(|w| w.on_change.as_ref());
        changes
            .map(|change| match change.table.split_once('.') {
                Some((_, name)) => name.to_string(),
                None => change.table.clone(),
            })
            .collect()
    });
    let rows = sqlx::query(
        "SELECT n.nspname::text AS schema, c.relname::text AS name,
                obj_description(c.oid, 'pg_class') AS comment,
                a.attname::text AS column, format_type(a.atttypid, a.atttypmod) AS type,
                NOT a.attnotnull AS nullable,
                coalesce(a.attnum = ANY(i.indkey), false) AS key,
                ARRAY(SELECT e.enumlabel::text FROM pg_enum e WHERE e.enumtypid = a.atttypid
                      ORDER BY e.enumsortorder) AS labels
         FROM pg_class c
         JOIN pg_namespace n ON n.oid = c.relnamespace
         JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
         LEFT JOIN pg_index i ON i.indrelid = c.oid AND i.indisprimary
         WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition
           AND n.nspname !~ '^pg_' AND n.nspname <> ALL ($1)
           AND ($2::text[] IS NULL OR c.relname = ANY ($2))
           AND pg_has_role(c.relowner, 'USAGE')
           -- Not what belongs to an extension
           AND NOT EXISTS (SELECT FROM pg_depend d WHERE d.classid = 'pg_class'::regclass
                           AND d.objid = c.oid AND d.deptype = 'e')
         ORDER BY n.nspname, c.relname, a.attnum",
    )
    .bind(["information_schema", "apalis", "graphpg_events", schema].map(str::to_string))
    .bind(names)
    .fetch_all(pool)
    .await?;
    let mut tables: Vec<Table> = Vec::new();
    for row in rows {
        let (schema, name): (String, String) = (row.get("schema"), row.get("name"));
        if tables
            .last()
            .is_none_or(|table| table.schema != schema || table.name != name)
        {
            tables.push(Table {
                schema,
                name,
                comment: row.get("comment"),
                columns: Vec::new(),
            });
        }
        let table = tables.last_mut().expect("added above");
        table.columns.push(Column {
            name: row.get("column"),
            kind: row.get("type"),
            nullable: row.get("nullable"),
            key: row.get("key"),
            values: row.get("labels"),
        });
    }
    Ok(tables)
}

/// The table called `name`: `schema.table`, or `table` when only one is called so.
fn resolve<'a>(tables: &'a [Table], name: &str) -> Result<&'a Table, String> {
    let mut found = tables.iter().filter(|table| match name.split_once('.') {
        Some((schema, name)) => table.schema == schema && table.name == name,
        None => table.name == name,
    });
    match (found.next(), found.next()) {
        (Some(table), None) => Ok(table),
        (Some(_), Some(_)) => Err(format!(
            "there are several tables `{name}`: write `schema.{name}`"
        )),
        (None, _) => Err(format!(
            "there is no table `{name}` that the role of the worker owns"
        )),
    }
}

/// What does not fit the database: the table, its columns, and the fields that steps read.
pub fn problems(
    workflow: &WorkflowDefinition,
    tables: &[Table],
    context: &BTreeMap<String, String>,
) -> Vec<Problem> {
    let Some(change) = &workflow.on_change else {
        return Vec::new();
    };
    let problem = |step: Option<&str>, field: &str, message: String| Problem {
        step: step.map(str::to_string),
        field: Some(field.to_string()),
        message,
    };
    let table = match resolve(tables, &change.table) {
        Ok(table) => table,
        Err(err) => return vec![problem(None, "on_change.table", err)],
    };
    let has = |name: &str| table.columns.iter().any(|column| column.name == name);
    let mut problems: Vec<Problem> = change
        .columns
        .iter()
        .filter(|column| !has(column))
        .map(|column| {
            let message = format!("`{}` has no column `{column}`", table.name);
            problem(None, "on_change.columns", message)
        })
        .collect();
    for step in &workflow.steps {
        let when = step.when.as_deref().map(|code| ("when", code));
        let code = step.action.expressions().into_iter();
        for (field, code) in code.chain(step.action.templates()).chain(when) {
            for path in payload_paths(code) {
                let message = match path.as_slice() {
                    [row @ ("old" | "new"), column, ..] if !has(column) => {
                        format!(
                            "`payload.{row}.{column}`: `{}` has no such column",
                            table.name
                        )
                    }
                    ["context", name, ..] if !context.contains_key(*name) => {
                        format!("`payload.context.{name}`: worker.changes.context has no such name")
                    }
                    [first, ..] if !PAYLOAD.contains(first) => format!(
                        "`payload.{first}`: a change has {}",
                        PAYLOAD.map(|field| format!("`{field}`")).join(", ")
                    ),
                    _ => continue,
                };
                let found = problem(Some(&step.name), field, message);
                if !problems.contains(&found) {
                    problems.push(found);
                }
            }
        }
    }
    problems
}

/// The fields read from the payload in jq or a template: `["new", "status"]` for
/// `.payload.new.status`. Those reached in other ways, such as `.[$name]`, are not found.
fn payload_paths(code: &str) -> Vec<Vec<&str>> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut paths = Vec::new();
    for (at, _) in code.match_indices("payload") {
        let before = &code[..at];
        let own = match before.strip_suffix('.') {
            // `.steps.a.payload` is that of a step
            Some(before) => {
                !before.ends_with(|c: char| word(c) || [']', ')', '?', '"'].contains(&c))
            }
            None => !before.ends_with(|c: char| word(c) || ['$', '"', '-', '/'].contains(&c)),
        };
        if !own {
            continue;
        }
        let mut path = Vec::new();
        let mut rest = &code[at + "payload".len()..];
        while let Some(after) = rest.strip_prefix('?').unwrap_or(rest).strip_prefix('.') {
            let end = after.find(|c: char| !word(c)).unwrap_or(after.len());
            if end == 0 {
                break;
            }
            path.push(&after[..end]);
            rest = &after[end..];
        }
        // A function of the template language, or `payload_id`
        if !path.is_empty() && !rest.starts_with('(') {
            paths.push(path);
        }
    }
    paths
}

/// A trigger that adds the runs of a workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub name: String,
    pub sql: String,
}

fn literal(text: &str) -> String {
    let quoted = text.replace('\'', "''");
    if quoted.contains('\\') {
        format!(" E'{}'", quoted.replace('\\', "\\\\"))
    } else {
        format!("'{quoted}'")
    }
}

/// The triggers of a workflow, one for each operation.
fn triggers(
    worker_schema: &str,
    workflow: &str,
    queue: &str,
    max_attempts: i32,
    change: &ChangeTrigger,
    (schema, table): (&str, &str),
    context: &BTreeMap<String, String>,
) -> Vec<Trigger> {
    let context = serde_json::to_string(context).expect("names and texts are JSON");
    let args: Vec<String> = [
        workflow,
        queue,
        &max_attempts.to_string(),
        schema,
        table,
        &context,
    ]
    .into_iter()
    .map(literal)
    .collect();
    let on = format!("{}.{}", quote_ident(schema), quote_ident(table));
    let run = format!(
        "EXECUTE FUNCTION {}.capture_change({})",
        quote_ident(worker_schema),
        args.join(", ")
    );
    let operations: BTreeSet<Operation> = change.operations.iter().copied().collect();
    operations
        .into_iter()
        .map(|operation| {
            let rest = match operation {
                Operation::Insert => format!(
                    "AFTER INSERT ON {on} REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT {run}"
                ),
                Operation::Update => {
                    let when = if change.columns.is_empty() {
                        "OLD.* IS DISTINCT FROM NEW.*".to_string()
                    } else {
                        let columns = change.columns.iter().map(|column| quote_ident(column));
                        let changed = columns
                            .map(|column| format!("OLD.{column} IS DISTINCT FROM NEW.{column}"));
                        changed.collect::<Vec<_>>().join(" OR ")
                    };
                    format!("AFTER UPDATE ON {on} FOR EACH ROW WHEN ({when}) {run}")
                }
                Operation::Delete => format!(
                    "AFTER DELETE ON {on} REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT {run}"
                ),
            };
            let hash = Sha256::digest(&rest);
            let hash: String = hash[..8].iter().map(|byte| format!("{byte:02x}")).collect();
            let name = format!("graphpg_worker_{hash}");
            let sql = format!("CREATE TRIGGER {} {rest}", quote_ident(&name));
            Trigger { name, sql }
        })
        .collect()
}

/// The triggers of a workflow on the table it names, which `tables` must have.
fn wanted(
    config: &WorkerConfig,
    tables: &[Table],
    name: &str,
    workflow: &WorkflowDefinition,
) -> Result<Vec<Trigger>, String> {
    let Some(change) = &workflow.on_change else {
        return Ok(Vec::new());
    };
    let table = resolve(tables, &change.table)?;
    let columns = change.columns.iter();
    if let Some(column) = columns
        .clone()
        .find(|name| !table.columns.iter().any(|column| column.name == **name))
    {
        return Err(format!("`{}` has no column `{column}`", table.name));
    }
    let queues = config.effective_queues();
    let max_attempts = queues
        .get(&workflow.queue)
        .map_or(10, |queue| queue.effective_max_attempts());
    Ok(triggers(
        &config.worker.schema,
        name,
        &workflow.queue,
        max_attempts,
        change,
        (&table.schema, &table.name),
        &config.worker.changes.context,
    ))
}

/// The triggers of a workflow that is about to be saved.
pub async fn of(
    pool: &PgPool,
    config: &WorkerConfig,
    name: &str,
    workflow: &WorkflowDefinition,
) -> Result<Vec<Trigger>, sqlx::Error> {
    if workflow.on_change.is_none() {
        return Ok(Vec::new());
    }
    let tables = tables(pool, &config.worker.schema, Some(&[workflow])).await?;
    // Checked before
    wanted(config, &tables, name, workflow).map_err(sqlx::Error::Protocol)
}

struct Installed {
    schema: String,
    table: String,
    name: String,
    workflow: String,
}

/// The triggers there are: those that call the function of this worker's schema.
async fn installed(conn: &mut PgConnection, schema: &str) -> Result<Vec<Installed>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT n.nspname::text AS schema, c.relname::text AS table, t.tgname::text AS name, t.tgargs
         FROM pg_trigger t
         JOIN pg_class c ON c.oid = t.tgrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE t.tgfoid = to_regprocedure($1) AND t.tgparentid = 0",
    )
    .bind(format!("{}.capture_change()", quote_ident(schema)))
    .fetch_all(conn)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let args: Vec<u8> = row.get("tgargs");
            let workflow = args.split(|byte| *byte == 0).next().unwrap_or_default();
            Installed {
                schema: row.get("schema"),
                table: row.get("table"),
                name: row.get("name"),
                workflow: String::from_utf8_lossy(workflow).into_owned(),
            }
        })
        .collect())
}

/// Gives `workflow` exactly these triggers.
pub async fn install(
    conn: &mut PgConnection,
    schema: &str,
    workflow: &str,
    triggers: &[Trigger],
) -> Result<(), sqlx::Error> {
    let there = installed(conn, schema).await?;
    let missing: Vec<&Trigger> = triggers
        .iter()
        .filter(|trigger| !there.iter().any(|other| other.name == trigger.name))
        .collect();
    let stale: Vec<&Installed> = there
        .iter()
        .filter(|other| other.workflow == workflow)
        .filter(|other| !triggers.iter().any(|trigger| trigger.name == other.name))
        .collect();
    if missing.is_empty() && stale.is_empty() {
        return Ok(());
    }
    // Writes to the table wait while this does
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *conn)
        .await?;
    for trigger in missing {
        sqlx::raw_sql(AssertSqlSafe(trigger.sql.clone()))
            .execute(&mut *conn)
            .await?;
    }
    for Installed {
        schema,
        table,
        name,
        ..
    } in stale
    {
        let sql = format!(
            "DROP TRIGGER IF EXISTS {} ON {}.{}",
            quote_ident(name),
            quote_ident(schema),
            quote_ident(table)
        );
        sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(&mut *conn)
            .await?;
    }
    sqlx::query("SET LOCAL lock_timeout = DEFAULT")
        .execute(conn)
        .await?;
    Ok(())
}

/// Every workflow, of the configuration and of the database.
async fn workflows(
    pool: &PgPool,
    config: &WorkerConfig,
) -> Result<BTreeMap<String, WorkflowDefinition>, sqlx::Error> {
    let mut all = BTreeMap::new();
    for stored in store::workflows(pool, &config.worker.schema, None).await? {
        if let Ok(workflow) = serde_json::from_value(stored.definition) {
            all.insert(stored.name, workflow);
        }
    }
    for (name, target) in &config.worker.targets {
        // Also hides a stored one of the same name
        all.remove(name);
        if let Some(workflow) = target.workflow() {
            all.insert(name.clone(), workflow.clone());
        }
    }
    Ok(all)
}

/// Makes the triggers that are missing; `all` also drops those of workflows that are gone.
/// Returns why workflows could not get theirs.
pub async fn sync(
    pool: &PgPool,
    config: &WorkerConfig,
    all: bool,
) -> Result<BTreeMap<String, String>, sqlx::Error> {
    let schema = &config.worker.schema;
    let workflows = workflows(pool, config).await?;
    let there = installed(&mut *pool.acquire().await?, schema).await?;
    let mut failed = BTreeMap::new();
    let started: Vec<&WorkflowDefinition> = workflows
        .values()
        .filter(|workflow| workflow.on_change.is_some())
        .collect();
    let tables = if started.is_empty() {
        Vec::new()
    } else {
        tables(pool, schema, Some(&started)).await?
    };
    let mut names: BTreeSet<&str> = workflows
        .iter()
        .filter(|(_, workflow)| workflow.on_change.is_some())
        .map(|(name, _)| name.as_str())
        .collect();
    if all {
        names.extend(there.iter().map(|trigger| trigger.workflow.as_str()));
    }
    for name in names {
        let triggers = match workflows.get(name) {
            Some(workflow) => match wanted(config, &tables, name, workflow) {
                Ok(triggers) => triggers,
                Err(err) => {
                    failed.insert(name.to_string(), err);
                    continue;
                }
            },
            None => Vec::new(),
        };
        let done = async {
            let mut tx = pool.begin().await?;
            // One process at a time; whoever is second finds them there
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                .bind(format!("{schema}.workflow:{name}"))
                .execute(&mut *tx)
                .await?;
            install(&mut tx, schema, name, &triggers).await?;
            tx.commit().await
        };
        if let Err(err) = done.await {
            failed.insert(name.to_string(), err.to_string());
        }
    }
    Ok(failed)
}

/// Keeps the triggers there: tables can be made, or made again, while the worker runs.
pub async fn run(pool: PgPool, config: WorkerConfig, mut shutdown: watch::Receiver<bool>) {
    let mut before = BTreeMap::new();
    let mut first = true;
    loop {
        match sync(&pool, &config, first).await {
            Ok(failed) => {
                first = false;
                for (workflow, error) in &failed {
                    if before.get(workflow) != Some(error) {
                        tracing::error!(%workflow, %error, "changes do not start this workflow");
                    }
                }
                before = failed;
            }
            Err(err) => {
                tracing::warn!(error = %err, "the triggers of workflows cannot be looked at")
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(INTERVAL) => {}
            _ = shutdown.wait_for(|v| *v) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_is_read_from_the_payload() {
        let paths = |code| payload_paths(code);
        assert_eq!(paths(".payload.new.status"), [["new", "status"]]);
        assert_eq!(paths("{id: .payload.old?.id}"), [["old", "id"]]);
        assert_eq!(paths("Order {{ payload.new.id }}"), [["new", "id"]]);
        assert_eq!(paths("\"a:\\(.payload.new.id)\""), [["new", "id"]]);
        for other in [
            ".steps.a.payload.x",
            ".payload",
            ".payload[\"x\"]",
            "$payload.x",
            ".my_payload.x",
            ".payload_id.x",
        ] {
            assert!(paths(other).is_empty(), "{other}");
        }
    }

    #[test]
    fn a_trigger_is_named_after_what_it_does() {
        let change = |columns: &[&str]| ChangeTrigger {
            table: "a.b".into(),
            operations: vec![Operation::Update, Operation::Insert, Operation::Update],
            columns: columns.iter().map(|c| c.to_string()).collect(),
        };
        let make = |columns: &[&str]| {
            let context = [("user".to_string(), "jwt.sub".to_string())].into();
            let table = ("a", "b\"c");
            triggers("w", "it's", "q", 3, &change(columns), table, &context)
        };
        let all = make(&["x"]);
        assert_eq!(all.len(), 2);
        assert!(all[0].sql.contains("AFTER INSERT ON \"a\".\"b\"\"c\""));
        assert!(all[0].sql.contains("'it''s', 'q', '3'"));
        assert!(all[0].sql.contains(r#"'{"user":"jwt.sub"}'"#));
        assert!(all[1].sql.contains("OLD.\"x\" IS DISTINCT FROM NEW.\"x\""));
        assert_eq!(all, make(&["x"]));
        assert_eq!(all[0], make(&[])[0]);
        assert_ne!(all[1].name, make(&[])[1].name);
    }
}
