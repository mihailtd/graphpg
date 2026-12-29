//! Shared metrics: aggregate expressions over a table's rows, defined once (`@metric` in the
//! table's SQL comment, or `metrics` of the entity in `graphpg.yaml`) and served by every API
//! next to the built-in aggregates (see `docs/metrics.md`).
//!
//! PostgreSQL checks each definition when the schema is read, by evaluating it for no rows: that
//! gives its type, and rejects what is not one aggregate value for a set of rows.
use super::inspector::{CatalogError, CatalogInspector};
use super::models::{is_graphql_name, CommentHints, DatabaseCatalog, MetricMetadata, PgType};
use crate::compiler::quote_qualified;
use crate::config::Config;
use tokio_postgres::error::SqlState;

/// A `@metric` line: `<name>: <expression>`, with an optional ` -- <description>`.
pub(crate) fn parse_hint(text: &str) -> Option<MetricMetadata> {
    let (name, rest) = text.split_once(':')?;
    let name = name.trim();
    let (sql, description) = split_comment(rest);
    let sql = sql.trim();
    (is_graphql_name(name) && !name.starts_with("__") && !sql.is_empty()).then(|| MetricMetadata {
        name: name.to_string(),
        sql: sql.to_string(),
        description: description
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty()),
        pg_type: PgType::Numeric,
    })
}

/// Splits `text` at its first `--` outside quotes.
fn split_comment(text: &str) -> (&str, Option<&str>) {
    let mut quote = None;
    for (i, c) in text.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None if text[i..].starts_with("--") => return (&text[..i], Some(&text[i + 2..])),
            None => {}
        }
    }
    (text, None)
}

/// Whether `sql` stands on its own inside parentheses: balanced, without comments, statement
/// ends, parameters or dollar and escape quotes. PostgreSQL then sees one expression.
fn check_text(sql: &str) -> Result<(), String> {
    let mut quote = None;
    let mut depth = 0i32;
    let bytes = sql.as_bytes();
    for (i, c) in sql.char_indices() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '\'' {
                return Err("a string cannot contain a backslash".to_string());
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return Err("unbalanced parentheses".to_string());
                }
            }
            ';' | '$' => return Err(format!("`{c}` is not allowed")),
            '-' | '/' if bytes.get(i + 1) == Some(if c == '-' { &b'-' } else { &b'*' }) => {
                return Err("comments are not allowed".to_string())
            }
            _ => {}
        }
    }
    if quote.is_some() {
        return Err("a quote is not closed".to_string());
    }
    if depth != 0 {
        return Err("unbalanced parentheses".to_string());
    }
    Ok(())
}

impl CatalogInspector<'_> {
    /// Reads and checks the metrics of every table. A wrong one in `graphpg.yaml` is a config
    /// error; a wrong one in a comment is left out, with a warning (a comment never keeps the
    /// server from starting).
    pub(super) async fn inspect_metrics(
        &self,
        config: &Config,
        catalog: &mut DatabaseCatalog,
    ) -> Result<(), CatalogError> {
        let mut errors = Vec::new();
        for i in 0..catalog.tables.len() {
            let table = &catalog.tables[i];
            let (schema, name) = (table.schema.clone(), table.name.clone());
            let hints = CommentHints::parse(table.description.as_deref());
            for bad in hints.bad_metrics {
                tracing::warn!(
                    "`@metric {bad}` in the comment of `{schema}.{name}` is not `<name>: <expression>`: ignored"
                );
            }
            // (metric, its place in the config)
            let mut defined: Vec<(MetricMetadata, Option<String>)> = Vec::new();
            for metric in hints.metrics {
                defined.retain(|(m, _)| m.name != metric.name);
                defined.push((metric, None));
            }
            for (key, entity) in &config.entities {
                if entity.metrics.is_empty()
                    || crate::config::entity_table(catalog, config, key) != Some(i)
                {
                    continue;
                }
                for (metric_name, metric) in &entity.metrics {
                    let path = format!("entities.{key}.metrics.{metric_name}");
                    if !is_graphql_name(metric_name) || metric_name.starts_with("__") {
                        errors.push(format!("{path}: not a valid GraphQL name"));
                        continue;
                    }
                    defined.retain(|(m, _)| m.name != *metric_name);
                    defined.push((
                        MetricMetadata {
                            name: metric_name.clone(),
                            sql: metric.sql.trim().to_string(),
                            description: metric.description.clone(),
                            pg_type: PgType::Numeric,
                        },
                        Some(path),
                    ));
                }
            }
            let mut metrics = Vec::new();
            for (mut metric, path) in defined {
                match self
                    .metric_type(&schema, &name, &metric.sql, config.rbac.enabled)
                    .await?
                {
                    Ok(None) => {}
                    Ok(Some(pg_type)) => {
                        metric.pg_type = pg_type;
                        metrics.push(metric);
                    }
                    Err(reason) => match path {
                        Some(path) => errors.push(format!("{path}.sql: {reason}")),
                        None => tracing::warn!(
                            "the metric `{}` in the comment of `{schema}.{name}` is left out: {reason}",
                            metric.name
                        ),
                    },
                }
            }
            catalog.tables[i].metrics = metrics;
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(CatalogError::Config(errors))
        }
    }

    /// The type of the aggregate expression `sql` over a table, or why it is none: evaluated
    /// for no rows, which reads nothing. `Ok(Ok(None))`: the pruning role may not read it.
    async fn metric_type(
        &self,
        schema: &str,
        table: &str,
        sql: &str,
        pruning: bool,
    ) -> Result<Result<Option<PgType>, String>, CatalogError> {
        if let Err(reason) = check_text(sql) {
            return Ok(Err(reason));
        }
        let from = format!("{} _m WHERE false", quote_qualified(schema, table));
        // Without rows an aggregate still has one value; a constant or a column has none
        let values = format!("SELECT count(*) FROM (SELECT ({sql}) FROM {from}) _v");
        match self.guarded_query(&values, &[]).await? {
            Ok(rows) if rows[0].get::<_, i64>(0) == 1 => {}
            Ok(_) => {
                return Ok(Err(
                    "it aggregates nothing (sum, count, avg, ...)".to_string()
                ))
            }
            Err(e) if privilege(&e) && pruning => return Ok(Ok(None)),
            Err(e) if privilege(&e) => {}
            Err(e) => return refused(e),
        }
        // `HAVING` takes no set-returning and no window functions, nor a bare column
        let value = format!("SELECT ({sql}) FROM {from} HAVING ({sql}) IS NULL OR true");
        let typed = format!("SELECT pg_typeof(({value}))::oid");
        let oid = match self.guarded_query(&typed, &[]).await? {
            Ok(rows) => rows[0].get::<_, u32>(0),
            Err(e) if privilege(&e) => {
                // Requests run as other roles, which may read it: its type is known anyway
                self.client.prepare(&value).await?.columns()[0]
                    .type_()
                    .oid()
            }
            Err(e) if e.code() == Some(&SqlState::DIVISION_BY_ZERO) => {
                return Ok(Err(
                    "it divides by zero when there are no rows: use `/ nullif(..., 0)`".to_string(),
                ))
            }
            Err(e) => return refused(e),
        };
        Ok(match self.type_of_oid(oid).await? {
            Some(ty) => Ok(Some(ty)),
            None => Err(
                "its type is not one an API can return: cast it (`::numeric`, `::text`)"
                    .to_string(),
            ),
        })
    }
}

fn privilege(e: &tokio_postgres::Error) -> bool {
    e.code() == Some(&SqlState::INSUFFICIENT_PRIVILEGE)
}

/// What PostgreSQL says about an expression; a lost connection stays an error.
fn refused(e: tokio_postgres::Error) -> Result<Result<Option<PgType>, String>, CatalogError> {
    match e.as_db_error() {
        Some(db) => Ok(Err(db.message().to_string())),
        None => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_metric_line_has_a_name_an_expression_and_a_description() {
        let m = parse_hint(
            " noShowRate: 100.0 * count(*) FILTER (WHERE status = 'no -- show') / count(*) -- In percent ",
        )
        .unwrap();
        assert_eq!(m.name, "noShowRate");
        assert_eq!(
            m.sql,
            "100.0 * count(*) FILTER (WHERE status = 'no -- show') / count(*)"
        );
        assert_eq!(m.description.as_deref(), Some("In percent"));
        let cast = parse_hint("total: sum(amount)::float8").unwrap();
        assert_eq!(
            (cast.sql.as_str(), cast.description),
            ("sum(amount)::float8", None)
        );
        for bad in [
            "no expression",
            "a b: sum(x)",
            "x: ",
            "x: -- only words",
            "__x: sum(y)",
        ] {
            assert!(parse_hint(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn an_expression_cannot_leave_its_parentheses() {
        for good in [
            "sum(a) / nullif(count(*), 0)",
            "count(*) FILTER (WHERE b = ')')",
            "1 - 2",
        ] {
            assert!(check_text(good).is_ok(), "{good}");
        }
        for bad in [
            "sum(a)) FROM t; DROP TABLE t",
            "sum(a)), (count(*)",
            "sum(a",
            "sum(a) -- x",
            "sum(a) /* x */",
            "$1",
            "sum(a);",
            "count(*) FILTER (WHERE b = 'x)",
            "count(*) FILTER (WHERE b = E'\\')')",
        ] {
            assert!(check_text(bad).is_err(), "{bad}");
        }
    }
}
