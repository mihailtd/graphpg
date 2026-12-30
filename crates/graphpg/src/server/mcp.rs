//! Built-in automatic Streamable HTTP Model Context Protocol (MCP) endpoint (`mcp:` in `graphpg.yaml`).
//!
//! Zero manual manifest or sidecar process required:
//! - Indexes the live, RBAC-pruned GraphQL schema into an in-memory BM25 index (`search_schema`),
//! - Executes validated GraphQL queries under OAuth 2.0 / RLS and `limits` (`execute_query`),
//! - Auto-discovers PostgreSQL functions annotated with `COMMENT ON FUNCTION ... IS '@mcp ...'`
//!   as direct typed MCP tools.
use super::documents::{Origin, VALIDATION_FAILED};
use super::http::{execute_mcp_json, GraphQLRequest};
use super::ServerState;
use crate::catalog::DatabaseCatalog;
use crate::config::models::McpConfig;
use apollo_compiler::ast::{OperationType, Type, Value as AstValue};
use apollo_compiler::schema::{ExtendedType, FieldDefinition, ObjectType};
use apollo_compiler::validation::Valid;
use apollo_compiler::{ExecutableDocument, Schema};
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::{header, Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_TYPE_FIELDS: usize = 40;
/// Columns of the returned rows shown at most: what a query selects, so nearly all of them.
const MAX_ROW_FIELDS: usize = 200;
/// Length of a table's metrics in a match's SDL at most.
const MAX_METRICS_CHARS: usize = 1500;
/// Room kept in a match's SDL for the names of the types it leaves out.
const NOT_SHOWN_CHARS: usize = 300;
const BM25_K1: f64 = 1.5;
const BM25_B: f64 = 0.75;

#[derive(Debug, Clone)]
pub struct SchemaDoc {
    pub path: String,
    pub field_name: String,
    field_lower: String,
    pub kind: &'static str,
    pub summary: String,
    /// The field and the types around it, most needed first ([`SchemaDoc::sdl`]).
    sections: Vec<SdlSection>,
    tf: HashMap<String, f64>,
    doc_len: f64,
}

/// A type of a match's SDL.
#[derive(Debug, Clone)]
struct SdlSection {
    /// The type's name; empty for the field itself and for notes.
    name: String,
    text: String,
    rank: SectionRank,
    /// Words that ask for a type otherwise left out: any of these sets, all of its words.
    asked_by: Vec<Vec<String>>,
}

/// The order of a match's types, and which of them give way when it is too long.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SectionRank {
    /// The root field, with its arguments.
    Field,
    /// Its return type, and for a connection its rows' type: what a query selects.
    Returned,
    /// Its arguments' types.
    Argument,
    /// The types those refer to.
    Related,
    /// Shown only when the search names it: a connection's edges and aggregates, and the
    /// `condition` input beside the richer `filter`.
    OnRequest,
}

impl SchemaDoc {
    /// The SDL shown for a search of these words, at most `max_chars` long: whole types while
    /// they fit, then the names of the ones left out.
    fn sdl(&self, words: &[String], max_chars: usize) -> String {
        let budget = max_chars.saturating_sub(NOT_SHOWN_CHARS);
        let asked = |set: &Vec<String>| {
            !set.is_empty()
                && set.iter().all(|w| {
                    words
                        .iter()
                        .any(|q| q.trim_end_matches('s') == w.trim_end_matches('s'))
                })
        };
        let mut out = String::new();
        let mut used = 0usize;
        let mut not_shown = Vec::new();
        // Types asked for by name come right after what the field returns
        let mut sections: Vec<(SectionRank, &SdlSection)> = self
            .sections
            .iter()
            .filter_map(|s| match s.rank {
                SectionRank::OnRequest if s.asked_by.iter().any(asked) => {
                    Some((SectionRank::Returned, s))
                }
                SectionRank::OnRequest => {
                    not_shown.push(s.name.as_str());
                    None
                }
                rank => Some((rank, s)),
            })
            .collect();
        sections.sort_by_key(|(rank, _)| *rank);
        for (rank, section) in sections {
            let separator = if out.is_empty() { "" } else { "\n\n" };
            let left = budget.saturating_sub(used + separator.len());
            let len = section.text.chars().count();
            let text = if len <= left {
                section.text.clone()
            } else if rank <= SectionRank::Returned && left > 200 {
                truncate_chars(&section.text, left)
            } else {
                if !section.name.is_empty() {
                    not_shown.push(&section.name);
                }
                continue;
            };
            used += separator.len() + text.chars().count();
            out.push_str(separator);
            out.push_str(&text);
        }
        if !not_shown.is_empty() {
            let note = format!(
                "# Not shown (search for the name): {}",
                not_shown.join(", ")
            );
            let note: String = note.chars().take(NOT_SHOWN_CHARS - 2).collect();
            out.push_str("\n\n");
            out.push_str(&note);
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct FunctionTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
    pub query: String,
    pub operation_name: String,
}

#[derive(Debug, Clone)]
pub struct McpIndex {
    pub docs: Vec<SchemaDoc>,
    idf: HashMap<String, f64>,
    avgdl: f64,
    pub function_tools: Vec<FunctionTool>,
    pub mutations: bool,
    /// `mcp.any_query`: `execute_query` is not bound by the allow-list of persisted queries.
    pub any_query: bool,
    pub server_name: String,
    pub instructions: String,
    max_sdl_chars: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireTool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: &'a Value,
    annotations: ToolAnnotations,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolAnnotations {
    read_only_hint: bool,
    destructive_hint: bool,
}

impl McpIndex {
    /// Builds an in-memory BM25 schema search index and auto-discovers `@mcp` SQL function tools
    /// from the live RBAC-pruned GraphQL schema and database catalog.
    pub fn build(schema: &Valid<Schema>, catalog: &DatabaseCatalog, config: &McpConfig) -> Self {
        let mut docs = Vec::new();
        index_root_type(schema, "Query", "query", &mut docs);
        if config.mutations {
            index_root_type(schema, "Mutation", "mutation", &mut docs);
        }

        let n_docs = docs.len() as f64;
        let mut df: HashMap<String, usize> = HashMap::new();
        let mut total_len = 0.0;
        for doc in &docs {
            total_len += doc.doc_len;
            for term in doc.tf.keys() {
                *df.entry(term.clone()).or_insert(0) += 1;
            }
        }
        let avgdl = if docs.is_empty() {
            1.0
        } else {
            (total_len / n_docs).max(1.0)
        };
        let mut idf = HashMap::with_capacity(df.len());
        for (term, doc_freq) in df {
            let df_f = doc_freq as f64;
            let score = ((n_docs - df_f + 0.5) / (df_f + 0.5) + 1.0).ln().max(0.0);
            idf.insert(term, score);
        }

        let function_tools = build_function_tools(schema, catalog, config);
        let instructions = build_instructions(config, &function_tools);

        Self {
            docs,
            idf,
            avgdl,
            function_tools,
            mutations: config.mutations,
            any_query: config.any_query,
            server_name: config.server_name.clone(),
            instructions,
            max_sdl_chars: config.max_sdl_chars,
        }
    }

    pub fn doc_count(&self) -> usize {
        self.docs.len()
    }

    pub fn function_tool_count(&self) -> usize {
        self.function_tools.len()
    }

    /// Searches the indexed root fields and dependent types using Okapi BM25 + identifier match boosts.
    pub fn search(&self, query: &str, limit: usize) -> Vec<Value> {
        let limit = limit.clamp(1, 15);
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let query_lower = trimmed.to_ascii_lowercase();
        let raw_tokens = tokenize(trimmed);
        let mut q_tokens: Vec<String> = Vec::with_capacity(raw_tokens.len());
        let mut seen = HashSet::new();
        for tok in raw_tokens {
            if seen.insert(tok.clone()) {
                q_tokens.push(tok);
            }
        }
        if q_tokens.is_empty() {
            return Vec::new();
        }

        let mut scored: Vec<(f64, &SchemaDoc)> = self
            .docs
            .iter()
            .filter_map(|doc| {
                let mut score = 0.0;
                for tok in &q_tokens {
                    let tf = doc.tf.get(tok).copied().unwrap_or(0.0);
                    if tf > 0.0 {
                        let idf = self.idf.get(tok).copied().unwrap_or(0.0);
                        let denom =
                            tf + BM25_K1 * (1.0 - BM25_B + BM25_B * doc.doc_len / self.avgdl);
                        score += idf * ((tf * (BM25_K1 + 1.0)) / denom);
                    }
                    if doc.field_lower.contains(tok.as_str()) {
                        score += if doc.field_lower == *tok { 3.0 } else { 1.0 };
                    }
                }
                if doc.field_lower == query_lower {
                    score += 5.0;
                }
                (score > 0.0).then_some((score, doc))
            })
            .collect();

        scored.sort_by(|(sa, da), (sb, db)| {
            sb.partial_cmp(sa)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| da.path.cmp(&db.path))
        });

        scored
            .into_iter()
            .take(limit)
            .map(|(score, doc)| {
                json!({
                    "path": doc.path,
                    "kind": doc.kind,
                    "summary": doc.summary,
                    "score": (score * 10_000.0).round() / 10_000.0,
                    "sdl": doc.sdl(&q_tokens, self.max_sdl_chars),
                })
            })
            .collect()
    }
}

fn index_root_type(schema: &Schema, root_name: &str, kind: &'static str, out: &mut Vec<SchemaDoc>) {
    let Some(ExtendedType::Object(root)) = schema.types.get(root_name) else {
        return;
    };
    let mut field_names: Vec<&str> = root.fields.keys().map(|k| k.as_str()).collect();
    field_names.sort_unstable();

    for field_name in field_names {
        if field_name.starts_with("__") {
            continue;
        }
        let Some(field) = root.fields.get(field_name) else {
            continue;
        };
        let path = format!("{root_name}.{field_name}");
        let (sections, referenced_terms) = render_field_sdl(schema, root_name, field_name, field);
        let desc = field
            .description
            .as_ref()
            .map(|d| d.trim().replace('\n', " "))
            .unwrap_or_default();
        let arg_sig = format_arg_list(field);
        let summary = if desc.is_empty() {
            format!("{path}{arg_sig} -> {}", field.ty)
        } else {
            format!("{path}{arg_sig} -> {} — {desc}", field.ty)
        };

        let mut tf: HashMap<String, f64> = HashMap::new();
        let mut doc_len = 0.0;
        add_weighted_tokens(&mut tf, &mut doc_len, field_name, 3.0);
        if !desc.is_empty() {
            add_weighted_tokens(&mut tf, &mut doc_len, &desc, 2.0);
        }
        add_weighted_tokens(&mut tf, &mut doc_len, &arg_sig, 1.0);
        add_weighted_tokens(
            &mut tf,
            &mut doc_len,
            field.ty.inner_named_type().as_str(),
            1.5,
        );
        for term_src in referenced_terms {
            add_weighted_tokens(&mut tf, &mut doc_len, &term_src, 1.0);
        }

        out.push(SchemaDoc {
            path,
            field_name: field_name.to_string(),
            field_lower: field_name.to_ascii_lowercase(),
            kind,
            summary: truncate_chars(&summary, 500),
            sections,
            tf,
            doc_len: doc_len.max(1.0),
        });
    }
}

fn format_arg_list(field: &FieldDefinition) -> String {
    if field.arguments.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = field
        .arguments
        .iter()
        .map(|arg| match &arg.default_value {
            Some(def) => format!("{}: {} = {def}", arg.name, arg.ty),
            None => format!("{}: {}", arg.name, arg.ty),
        })
        .collect();
    format!("({})", parts.join(", "))
}

fn is_scalar_filter_input(name: &str) -> bool {
    matches!(
        name,
        "StringFilter"
            | "IntFilter"
            | "FloatFilter"
            | "BooleanFilter"
            | "UUIDFilter"
            | "DatetimeFilter"
            | "DateFilter"
            | "TimeFilter"
            | "JSONFilter"
            | "BigIntFilter"
            | "DecimalFilter"
            | "LTreeFilter"
    ) || name.ends_with("EnumFilter")
}

fn is_builtin_or_hub(name: &str) -> bool {
    matches!(
        name,
        "Int"
            | "Float"
            | "String"
            | "Boolean"
            | "ID"
            | "Query"
            | "Mutation"
            | "Subscription"
            | "PageInfo"
    )
}

fn render_field_sdl(
    schema: &Schema,
    root_name: &str,
    field_name: &str,
    field: &FieldDefinition,
) -> (Vec<SdlSection>, Vec<String>) {
    let mut sections = Vec::new();
    let mut extra_terms = Vec::new();

    let mut header = format!("type {root_name} {{\n");
    if let Some(desc) = &field.description {
        let cleaned = desc.trim().replace("\"\"\"", "\\\"\\\"\\\"");
        if !cleaned.is_empty() {
            header.push_str(&format!("  \"\"\"{cleaned}\"\"\"\n"));
        }
    }
    header.push_str(&format!(
        "  {field_name}{}: {}\n}}",
        format_arg_list(field),
        field.ty
    ));
    let section = |rank, name: &str, text| SdlSection {
        name: name.to_string(),
        text,
        rank,
        asked_by: Vec::new(),
    };
    sections.push(section(SectionRank::Field, "", header));

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let returned = field.ty.inner_named_type().to_string();
    let on_request = on_request_types(schema, field);
    let rows = connection_rows(schema, &returned);
    queue.push_back((returned.clone(), 0usize));
    if let Some(rows) = &rows {
        queue.push_back((rows.clone(), 1));
    }
    for arg in &field.arguments {
        queue.push_back((arg.ty.inner_named_type().to_string(), 0usize));
    }
    // The table's own metrics, always shown: the numbers its owner has defined
    if let Some((name, metrics)) = metrics_type(schema, &returned) {
        visited.insert(name.to_string());
        let mut lines = vec![
            "# The table's metrics, for aggregates { metrics { ... } } and groupedAggregates(groupBy: [...]) { keys metrics { ... } }".to_string(),
            format!("type {name} {{"),
        ];
        for (metric, def) in &metrics.fields {
            extra_terms.push(metric.to_string());
            let about = def
                .description
                .as_ref()
                .map(|d| d.trim().replace('\n', " "));
            extra_terms.extend(about.clone());
            lines.push(match about {
                Some(about) => format!("  {metric}: {} # {about}", def.ty),
                None => format!("  {metric}: {}", def.ty),
            });
        }
        lines.push("}".to_string());
        let text = truncate_chars(&lines.join("\n"), MAX_METRICS_CHARS);
        sections.push(section(SectionRank::Field, name, text));
    }

    let mut used_scalar_filter = false;
    let mut remaining_types = 10usize;

    while let Some((type_name, depth)) = queue.pop_front() {
        if remaining_types == 0 || is_builtin_or_hub(&type_name) {
            continue;
        }
        if is_scalar_filter_input(&type_name) {
            used_scalar_filter = true;
            continue;
        }
        if !visited.insert(type_name.clone()) {
            continue;
        }
        let Some(ext) = schema.types.get(type_name.as_str()) else {
            continue;
        };
        if matches!(ext, ExtendedType::Scalar(_)) {
            continue;
        }
        let asked_by = on_request.get(&type_name);
        if asked_by.is_none() {
            remaining_types -= 1;
        }
        extra_terms.push(type_name.clone());
        let selected = type_name == returned || rows.as_ref() == Some(&type_name);
        let rank = if asked_by.is_some() {
            SectionRank::OnRequest
        } else if selected {
            SectionRank::Returned
        } else if depth == 0 {
            SectionRank::Argument
        } else {
            SectionRank::Related
        };
        let max_fields = if selected {
            MAX_ROW_FIELDS
        } else {
            MAX_TYPE_FIELDS
        };

        let text = match ext {
            ExtendedType::Object(obj) => {
                let mut lines = vec![format!("type {type_name} {{")];
                let total = obj.fields.len();
                for (fname, fdef) in obj.fields.iter().take(max_fields) {
                    extra_terms.push(fname.to_string());
                    lines.push(format!("  {fname}{}: {}", format_arg_list(fdef), fdef.ty));
                    if depth < 1 {
                        let inner = fdef.ty.inner_named_type().as_str();
                        if !is_builtin_or_hub(inner) {
                            queue.push_back((inner.to_string(), depth + 1));
                        }
                    }
                }
                if total > max_fields {
                    lines.push(format!("  # ... +{} more fields", total - max_fields));
                }
                lines.push("}".to_string());
                lines.join("\n")
            }
            ExtendedType::Interface(iface) => {
                let mut lines = vec![format!("interface {type_name} {{")];
                let total = iface.fields.len();
                for (fname, fdef) in iface.fields.iter().take(MAX_TYPE_FIELDS) {
                    extra_terms.push(fname.to_string());
                    lines.push(format!("  {fname}{}: {}", format_arg_list(fdef), fdef.ty));
                }
                if total > MAX_TYPE_FIELDS {
                    lines.push(format!("  # ... +{} more fields", total - MAX_TYPE_FIELDS));
                }
                lines.push("}".to_string());
                lines.join("\n")
            }
            ExtendedType::InputObject(input) => {
                let mut lines = vec![format!("input {type_name} {{")];
                let total = input.fields.len();
                for (fname, fdef) in input.fields.iter().take(MAX_TYPE_FIELDS) {
                    extra_terms.push(fname.to_string());
                    lines.push(format!("  {fname}: {}", fdef.ty));
                    let inner = fdef.ty.inner_named_type().as_str();
                    if is_scalar_filter_input(inner) {
                        used_scalar_filter = true;
                    } else if depth < 1 && !is_builtin_or_hub(inner) {
                        queue.push_back((inner.to_string(), depth + 1));
                    }
                }
                if total > MAX_TYPE_FIELDS {
                    lines.push(format!("  # ... +{} more fields", total - MAX_TYPE_FIELDS));
                }
                lines.push("}".to_string());
                lines.join("\n")
            }
            ExtendedType::Enum(enm) => {
                let values: Vec<&str> = enm.values.keys().map(|k| k.as_str()).collect();
                for v in values.iter().take(MAX_TYPE_FIELDS) {
                    extra_terms.push((*v).to_string());
                }
                let lines = match sort_orders(&values) {
                    Some(lines) => lines,
                    None => {
                        let mut lines: Vec<String> = values
                            .iter()
                            .take(MAX_TYPE_FIELDS)
                            .map(|v| (*v).to_string())
                            .collect();
                        if values.len() > MAX_TYPE_FIELDS {
                            lines.push(format!(
                                "# ... +{} more values",
                                values.len() - MAX_TYPE_FIELDS
                            ));
                        }
                        lines
                    }
                };
                format!("enum {type_name} {{\n  {}\n}}", lines.join("\n  "))
            }
            ExtendedType::Union(u) => {
                let members: Vec<&str> = u.members.iter().map(|m| m.name.as_str()).collect();
                for m in &members {
                    extra_terms.push((*m).to_string());
                    if depth < 1 {
                        queue.push_back(((*m).to_string(), depth + 1));
                    }
                }
                format!("union {type_name} = {}", members.join(" | "))
            }
            ExtendedType::Scalar(_) => continue,
        };
        let mut section = section(rank, &type_name, text);
        if let Some(asked_by) = asked_by {
            section.asked_by.clone_from(asked_by);
        }
        sections.push(section);
    }

    if used_scalar_filter {
        sections.push(section(
            SectionRank::Argument,
            "",
            "# Scalar filter operators: equalTo, notEqualTo, in, notIn, isNull, ilike, contains, startsWith, greaterThanOrEqualTo, lessThanOrEqualTo"
                .to_string(),
        ));
    }

    (sections, extra_terms)
}

/// The type of the metrics in `type_name`'s aggregates, when the table has any.
fn metrics_type<'a>(schema: &'a Schema, type_name: &str) -> Option<(&'a str, &'a ObjectType)> {
    let object = |name: &str| match schema.types.get(name)? {
        ExtendedType::Object(object) => Some(object),
        _ => None,
    };
    let aggregates = object(type_name)?.fields.get("aggregates")?;
    let metrics = object(aggregates.ty.inner_named_type().as_str())?
        .fields
        .get("metrics")?;
    let name = metrics.ty.inner_named_type().as_str();
    // A column can be called `metrics` too
    if !name.ends_with("MetricsAggregate") {
        return None;
    }
    Some((name, object(name)?))
}

/// The type of a connection's rows (its `nodes`); none for other types.
fn connection_rows(schema: &Schema, type_name: &str) -> Option<String> {
    let ExtendedType::Object(object) = schema.types.get(type_name)? else {
        return None;
    };
    object.fields.get("edges")?;
    Some(
        object
            .fields
            .get("nodes")?
            .ty
            .inner_named_type()
            .to_string(),
    )
}

/// The types around `field` that are shown only when a search names them, each with the words
/// that do: its own name, or the words of the field it is under.
fn on_request_types(schema: &Schema, field: &FieldDefinition) -> HashMap<String, Vec<Vec<String>>> {
    let mut types: HashMap<String, Vec<Vec<String>>> = HashMap::new();
    let mut add = |type_name: &str, under: &str| {
        if is_builtin_or_hub(type_name) {
            return;
        }
        let mut words = tokenize(under);
        // `groupedAggregates` is asked for by "grouped aggregates" too
        if words.len() > 1 {
            words.remove(0);
        }
        types
            .entry(type_name.to_string())
            .or_insert_with(|| vec![vec![type_name.to_ascii_lowercase()]])
            .push(words);
    };
    let returned = field.ty.inner_named_type().as_str();
    if let (Some(rows), Some(ExtendedType::Object(connection))) = (
        connection_rows(schema, returned),
        schema.types.get(returned),
    ) {
        for (name, def) in &connection.fields {
            let inner = def.ty.inner_named_type().as_str();
            if inner != rows && matches!(schema.types.get(inner), Some(ExtendedType::Object(_))) {
                add(inner, name);
            }
        }
    }
    let argument = |name: &str| field.arguments.iter().find(|a| a.name == name);
    if let (Some(condition), Some(_)) = (argument("condition"), argument("filter")) {
        add(condition.ty.inner_named_type().as_str(), "condition");
    }
    types
}

/// The values of an `orderBy` enum by column instead of one by one: every column with an `_ASC`
/// and a `_DESC`, then those that also place NULLs, then any other value. None for other enums.
fn sort_orders(values: &[&str]) -> Option<Vec<String>> {
    const NULLS: [&str; 2] = ["_ASC_NULLS_FIRST", "_DESC_NULLS_LAST"];
    let all: HashSet<&str> = values.iter().copied().collect();
    let has = |column: &str, suffix: &str| all.contains(format!("{column}{suffix}").as_str());
    let columns: Vec<&str> = values
        .iter()
        .filter_map(|v| v.strip_suffix("_ASC"))
        .filter(|c| has(c, "_DESC"))
        .collect();
    if columns.is_empty() {
        return None;
    }
    let nullable: Vec<&str> = columns
        .iter()
        .copied()
        .filter(|c| NULLS.iter().all(|n| has(c, n)))
        .collect();
    let covered = |value: &str| {
        let under = |columns: &[&str], suffix: &str| {
            value
                .strip_suffix(suffix)
                .is_some_and(|c| columns.contains(&c))
        };
        under(&columns, "_ASC")
            || under(&columns, "_DESC")
            || NULLS.iter().any(|n| under(&nullable, n))
    };
    let mut lines = vec![format!(
        "# <COLUMN>_ASC | <COLUMN>_DESC, for: {}",
        columns.join(", ")
    )];
    if !nullable.is_empty() {
        lines.push(format!(
            "# <COLUMN>_ASC_NULLS_FIRST | <COLUMN>_DESC_NULLS_LAST, for: {}",
            nullable.join(", ")
        ));
    }
    lines.extend(
        values
            .iter()
            .filter(|v| !covered(v))
            .map(|v| (*v).to_string()),
    );
    Some(lines)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    if let Some(last_nl) = out.rfind('\n') {
        if last_nl > max_chars / 2 {
            out.truncate(last_nl);
        }
    }
    out.push_str("\n# ...truncated");
    out
}

fn add_weighted_tokens(tf: &mut HashMap<String, f64>, doc_len: &mut f64, text: &str, weight: f64) {
    for tok in tokenize(text) {
        *tf.entry(tok).or_insert(0.0) += weight;
        *doc_len += weight;
    }
}

fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_ascii_alphanumeric()) {
        if raw.len() < 2 {
            continue;
        }
        let lower = raw.to_ascii_lowercase();
        out.push(lower.clone());

        // Split camelCase / PascalCase words into constituent search tokens
        let bytes = raw.as_bytes();
        let mut start = 0usize;
        let mut segments = Vec::new();
        for i in 1..bytes.len() {
            let prev = bytes[i - 1];
            let curr = bytes[i];
            let next = bytes.get(i + 1).copied();
            let boundary = (curr.is_ascii_uppercase()
                && (prev.is_ascii_lowercase() || prev.is_ascii_digit()))
                || (curr.is_ascii_uppercase()
                    && prev.is_ascii_uppercase()
                    && next.is_some_and(|n| n.is_ascii_lowercase()));
            if boundary {
                if i > start {
                    segments.push(&raw[start..i]);
                }
                start = i;
            }
        }
        if start < raw.len() {
            segments.push(&raw[start..]);
        }
        if segments.len() > 1 {
            for seg in segments {
                if seg.len() >= 2 {
                    let seg_l = seg.to_ascii_lowercase();
                    if seg_l != lower {
                        out.push(seg_l);
                    }
                }
            }
        }
    }
    out
}

fn build_function_tools(
    schema: &Valid<Schema>,
    catalog: &DatabaseCatalog,
    config: &McpConfig,
) -> Vec<FunctionTool> {
    let mut funcs: Vec<_> = catalog
        .functions
        .iter()
        .filter(|f| f.mcp && !f.omit_root && !f.row_argument)
        .collect();
    funcs.sort_by(|a, b| {
        a.field_name
            .cmp(&b.field_name)
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut seen_names: HashSet<String> =
        ["search_schema".to_string(), "execute_query".to_string()]
            .into_iter()
            .collect();
    let mut tools = Vec::new();

    for f in funcs {
        if f.volatile && !config.mutations {
            continue;
        }
        let root_name = if f.volatile { "Mutation" } else { "Query" };
        let Some(ExtendedType::Object(root)) = schema.types.get(root_name) else {
            continue;
        };
        let Some(field) = root.fields.get(f.field_name.as_str()) else {
            continue;
        };

        let Some(selection) = build_selection_set(schema, &field.ty, 0) else {
            continue;
        };

        let mut properties = Map::new();
        let mut required = Vec::new();
        let mut var_decls = Vec::new();
        let mut call_args = Vec::new();

        for arg in &field.arguments {
            let mut var_schema = crate::openapi::extra::graphql_schema(schema, &arg.ty, 0);
            if let Some(default_val) = &arg.default_value {
                if let (Value::Object(ref mut obj), Some(json_default)) =
                    (&mut var_schema, ast_value_to_json(default_val))
                {
                    obj.insert("default".to_string(), json_default);
                }
                var_decls.push(format!("${}: {} = {default_val}", arg.name, arg.ty));
            } else {
                var_decls.push(format!("${}: {}", arg.name, arg.ty));
            }
            call_args.push(format!("{}: ${}", arg.name, arg.name));
            properties.insert(arg.name.to_string(), var_schema);
            if arg.ty.is_non_null() && arg.default_value.is_none() {
                required.push(json!(arg.name.as_str()));
            }
        }

        let mut input_schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": properties,
            "additionalProperties": false
        });
        if !required.is_empty() {
            input_schema["required"] = Value::Array(required);
        }

        let base_name = sanitize_tool_name(&f.field_name);
        let tool_name = unique_name(&base_name, &mut seen_names);
        let op_name = format!("McpFn_{tool_name}");
        let op_kw = if f.volatile { "mutation" } else { "query" };
        let vars_str = if var_decls.is_empty() {
            String::new()
        } else {
            format!("({})", var_decls.join(", "))
        };
        let args_str = if call_args.is_empty() {
            String::new()
        } else {
            format!("({})", call_args.join(", "))
        };
        let query = if selection.is_empty() {
            format!(
                "{op_kw} {op_name}{vars_str} {{ {}{args_str} }}",
                f.field_name
            )
        } else {
            format!(
                "{op_kw} {op_name}{vars_str} {{ {}{args_str} {selection} }}",
                f.field_name
            )
        };

        if ExecutableDocument::parse_and_validate(schema, &query, "mcp_function.graphql").is_err() {
            continue;
        }

        let description = f
            .mcp_description
            .clone()
            .or_else(|| field.description.as_ref().map(|d| d.trim().to_string()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("PostgreSQL function `{}`", f.field_name));

        tools.push(FunctionTool {
            name: tool_name,
            description,
            input_schema,
            read_only: !f.volatile,
            query,
            operation_name: op_name,
        });
    }

    tools
}

fn build_selection_set(schema: &Schema, ty: &Type, depth: usize) -> Option<String> {
    let named = ty.inner_named_type().as_str();
    match named {
        "Int" | "Float" | "String" | "Boolean" | "ID" => return Some(String::new()),
        _ => {}
    }
    match schema.types.get(named) {
        Some(ExtendedType::Scalar(_)) | Some(ExtendedType::Enum(_)) => Some(String::new()),
        Some(ExtendedType::Object(obj)) => {
            if depth >= 2 {
                return None;
            }
            let mut picks = Vec::new();
            for (fname, fdef) in &obj.fields {
                if fname.starts_with("__") || fname.ends_with("Connection") {
                    continue;
                }
                let has_required_arg = fdef
                    .arguments
                    .iter()
                    .any(|a| a.ty.is_non_null() && a.default_value.is_none());
                if has_required_arg {
                    continue;
                }
                if let Some(sub) = build_selection_set(schema, &fdef.ty, depth + 1) {
                    if sub.is_empty() {
                        picks.push(fname.to_string());
                    } else {
                        picks.push(format!("{fname} {sub}"));
                    }
                    if picks.len() >= 40 {
                        break;
                    }
                }
            }
            (!picks.is_empty()).then(|| format!("{{ {} }}", picks.join(" ")))
        }
        _ => None,
    }
}

fn ast_value_to_json(val: &AstValue) -> Option<Value> {
    match val {
        AstValue::Null => Some(Value::Null),
        AstValue::Boolean(b) => Some(Value::Bool(*b)),
        AstValue::Int(i) => i.as_str().parse::<i64>().ok().map(|n| json!(n)),
        AstValue::Float(f) => f.try_to_f64().ok().map(|n| json!(n)),
        AstValue::String(s) => Some(Value::String(s.to_string())),
        AstValue::Enum(e) => Some(Value::String(e.to_string())),
        AstValue::List(items) => {
            let arr: Option<Vec<Value>> = items.iter().map(|i| ast_value_to_json(i)).collect();
            arr.map(Value::Array)
        }
        AstValue::Object(fields) => {
            let mut map = Map::new();
            for (k, v) in fields {
                map.insert(k.to_string(), ast_value_to_json(v)?);
            }
            Some(Value::Object(map))
        }
        AstValue::Variable(_) => None,
    }
}

fn sanitize_tool_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "tool".to_string()
    } else {
        cleaned
    }
}

fn unique_name(base: &str, seen: &mut HashSet<String>) -> String {
    if seen.insert(base.to_string()) {
        return base.to_string();
    }
    for i in 2.. {
        let candidate = format!("{base}_{i}");
        if seen.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!()
}

fn peer_of(extensions: &Extensions) -> Option<std::net::IpAddr> {
    extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0.ip())
}

fn rpc_ok(id: Value, result: Value) -> Response {
    (
        StatusCode::OK,
        Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
    )
        .into_response()
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Response {
    (
        StatusCode::OK,
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message.into() }
        })),
    )
        .into_response()
}

pub(crate) async fn mcp_get_handler() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST, DELETE")],
        "GET SSE streams are not used; send JSON-RPC requests with POST",
    )
        .into_response()
}

pub(crate) async fn mcp_delete_handler() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

fn build_instructions(config: &McpConfig, function_tools: &[FunctionTool]) -> String {
    let mut lines = vec![
        "This MCP server exposes a PostgreSQL database through GraphPG's GraphQL API.".to_string(),
        String::new(),
        "Workflow:".to_string(),
    ];
    if function_tools.is_empty() {
        lines.push("- Always call `search_schema` first with concise English or schema/table keywords to inspect exact root fields, arguments, input filters, and enum values, then run a minimal GraphQL query with `execute_query`.".to_string());
    } else {
        let names: Vec<&str> = function_tools.iter().map(|t| t.name.as_str()).collect();
        lines.push(format!(
            "- Prefer calling the direct typed SQL function tools when they fit ({}). For anything else, call `search_schema` first with concise English or schema/table keywords to inspect exact fields and filters, then run a minimal GraphQL query with `execute_query`.",
            names.join(", ")
        ));
    }
    lines.push("- If `execute_query` returns a validation or execution error, read the error details, call `search_schema` if needed, fix the query, and retry.".to_string());
    lines.push(String::new());
    lines.push("GraphPG GraphQL dialect:".to_string());
    lines.push("- Connections take `(first, offset, condition, filter, orderBy)` and return `{ nodes { ... } totalCount pageInfo { hasNextPage endCursor } }`; bound list reads with `first` (e.g. `first: 25`).".to_string());
    lines.push("- Filter with `filter: { column: { equalTo, notEqualTo, in, notIn, isNull, ilike, contains, startsWith, greaterThanOrEqualTo, lessThanOrEqualTo } }` (never `where` or `_eq`) and sort with `orderBy: [COLUMN_ASC | COLUMN_DESC]`.".to_string());
    lines.push("- Search fields (`*FuzzySearch`, `*Search`, `*HybridSearch`) return `{ hits { score node { ... } } hasMore }`.".to_string());
    lines.push(String::new());
    lines.push("Security and mode:".to_string());
    lines.push("- Caller identity and PostgreSQL Row-Level Security are enforced from the authenticated OAuth 2.0 token; never fabricate or spoof user or tenant identifiers.".to_string());
    if config.mutations {
        lines.push("- Mutations are enabled on this endpoint; subscriptions are not supported over `/mcp`.".to_string());
    } else {
        lines.push(
            "- This endpoint is strictly read-only (`mutations` and `subscriptions` are disabled)."
                .to_string(),
        );
    }

    if let Some(extra) = config
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(String::new());
        lines.push(extra.to_string());
    }

    lines.join("\n")
}

fn search_schema_input_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "minLength": 1,
                "description": "Keywords, table/view/field names, or camelCase terms to search in the live RBAC-pruned GraphQL SDL."
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": 15,
                "default": 6,
                "description": "Maximum number of matching root fields and type definitions to return (1-15, default 6)."
            }
        },
        "required": ["query"],
        "additionalProperties": false
    })
}

fn execute_query_input_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "minLength": 1,
                "description": "Valid GraphQL operation string matching the SDL returned by search_schema."
            },
            "variables": {
                "type": "object",
                "description": "Optional GraphQL variables object."
            },
            "operationName": {
                "type": "string",
                "description": "Optional GraphQL operation name when the document defines multiple operations."
            }
        },
        "required": ["query"],
        "additionalProperties": false
    })
}

#[derive(Debug, Deserialize)]
pub(crate) struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: Option<String>,
    params: Option<Value>,
}

pub(crate) async fn mcp_post_handler(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    extensions: Extensions,
    payload: Result<Json<JsonRpcRequest>, JsonRejection>,
) -> Response {
    let auth_ctx = match state.authenticate(&headers).await {
        Ok(ctx) => ctx,
        Err(err) => return err.into_response(),
    };

    let Json(req) = match payload {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {err}") }
                })),
            )
                .into_response();
        }
    };

    let id = req.id;
    let Some(method) = req.method.as_deref() else {
        return rpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid JSON-RPC request: missing `method`",
        );
    };
    if id.is_none() || method.starts_with("notifications/") {
        return (StatusCode::ACCEPTED, Body::empty()).into_response();
    }
    let id = id.unwrap();

    let index = state.mcp_index();

    match method {
        "initialize" => {
            let negotiated_version = match req
                .params
                .as_ref()
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
            {
                Some(v @ ("2025-06-18" | "2025-03-26" | "2024-11-05")) => v,
                _ => MCP_PROTOCOL_VERSION,
            };
            rpc_ok(
                id,
                json!({
                    "protocolVersion": negotiated_version,
                    "capabilities": {
                        "tools": { "listChanged": false },
                        "prompts": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": index.server_name,
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": index.instructions
                }),
            )
        }
        "ping" => rpc_ok(id, json!({})),
        "prompts/list" => rpc_ok(
            id,
            json!({
                "prompts": [{
                    "name": "graphpg_usage",
                    "description": "How to discover schemas and write valid GraphPG GraphQL queries via MCP tools"
                }]
            }),
        ),
        "prompts/get" => {
            let params = req.params.as_ref().unwrap_or(&Value::Null);
            let Some(prompt_name) = params.get("name").and_then(Value::as_str) else {
                return rpc_error(id, -32602, "Invalid params: `name` is required");
            };
            if prompt_name != "graphpg_usage" {
                return rpc_error(id, -32602, format!("Unknown MCP prompt `{prompt_name}`"));
            }
            rpc_ok(
                id,
                json!({
                    "description": "How to discover schemas and write valid GraphPG GraphQL queries via MCP tools",
                    "messages": [{
                        "role": "user",
                        "content": {
                            "type": "text",
                            "text": index.instructions
                        }
                    }]
                }),
            )
        }
        "tools/list" => {
            let search_schema_val = search_schema_input_schema();
            let execute_query_val = execute_query_input_schema();
            let search_desc = "Search the live RBAC-pruned PostgreSQL GraphQL SDL using BM25 ranking. Returns matching root query fields along with their arguments, referenced types, input filters, and enums. Always call this before writing a GraphQL query with execute_query.";
            let exec_desc = if index.mutations {
                "Execute a GraphQL query or mutation against PostgreSQL under the caller's OAuth 2.0 session, Row-Level Security policies, and query safety limits. Subscriptions are rejected."
            } else {
                "Execute a strictly read-only GraphQL query against PostgreSQL under the caller's OAuth 2.0 session, Row-Level Security policies, and query safety limits. Mutations and subscriptions are rejected."
            };

            let mut wire = vec![
                WireTool {
                    name: "search_schema",
                    description: search_desc,
                    input_schema: &search_schema_val,
                    annotations: ToolAnnotations {
                        read_only_hint: true,
                        destructive_hint: false,
                    },
                },
                WireTool {
                    name: "execute_query",
                    description: exec_desc,
                    input_schema: &execute_query_val,
                    annotations: ToolAnnotations {
                        read_only_hint: !index.mutations,
                        destructive_hint: index.mutations,
                    },
                },
            ];
            for func in &index.function_tools {
                wire.push(WireTool {
                    name: &func.name,
                    description: &func.description,
                    input_schema: &func.input_schema,
                    annotations: ToolAnnotations {
                        read_only_hint: func.read_only,
                        destructive_hint: !func.read_only,
                    },
                });
            }
            rpc_ok(id, json!({ "tools": wire }))
        }
        "tools/call" => {
            let params = req.params.as_ref().unwrap_or(&Value::Null);
            let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                return rpc_error(id, -32602, "Invalid params: `name` is required");
            };
            let args = match params.get("arguments") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(map)) => map.clone(),
                Some(_) => {
                    return rpc_error(id, -32602, "Invalid params: `arguments` must be an object");
                }
            };

            if tool_name == "search_schema" {
                let Some(query) = args.get("query").and_then(Value::as_str) else {
                    return rpc_error(id, -32602, "Invalid params: `query` string is required");
                };
                if query.trim().is_empty() {
                    return rpc_error(id, -32602, "Invalid params: `query` must not be empty");
                }
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(6);
                let matches = index.search(query, limit);
                let structured = json!({ "matches": matches });
                let text = serde_json::to_string(&structured).unwrap_or_else(|_| "{}".to_string());
                return rpc_ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": structured,
                        "isError": false
                    }),
                );
            }

            if tool_name == "execute_query" {
                let Some(query_str) = args.get("query").and_then(Value::as_str) else {
                    return rpc_error(id, -32602, "Invalid params: `query` string is required");
                };
                let variables = match args.get("variables") {
                    None | Some(Value::Null) => None,
                    Some(v @ Value::Object(_)) => Some(v.clone()),
                    Some(_) => {
                        return rpc_ok(
                            id,
                            json!({
                                "content": [{ "type": "text", "text": "`variables` must be an object" }],
                                "isError": true
                            }),
                        );
                    }
                };
                let operation_name = args
                    .get("operationName")
                    .and_then(Value::as_str)
                    .map(str::to_string);

                let origin = if index.any_query {
                    Origin::Trusted
                } else {
                    Origin::Client
                };
                // `search_schema` shows the schema, so suggestions tell nothing more
                let doc = match state.parse_document(query_str, origin, true) {
                    Ok(doc) => doc,
                    Err(rejection) => {
                        let text = if rejection.code == VALIDATION_FAILED {
                            format!("GraphQL validation error: {}", rejection.message)
                        } else {
                            format!("{}: {}", rejection.code, rejection.message)
                        };
                        return rpc_ok(
                            id,
                            json!({
                                "content": [{ "type": "text", "text": text }],
                                "isError": true
                            }),
                        );
                    }
                };

                let ops_to_check: Vec<OperationType> = if let Some(ref name) = operation_name {
                    match doc.operations.get(Some(name.as_str())) {
                        Ok(op) => vec![op.operation_type],
                        Err(err) => {
                            return rpc_ok(
                                id,
                                json!({
                                    "content": [{ "type": "text", "text": err.to_graphql_error(&doc.sources).message }],
                                    "isError": true
                                }),
                            );
                        }
                    }
                } else {
                    doc.operations
                        .anonymous
                        .iter()
                        .chain(doc.operations.named.values())
                        .map(|op| op.operation_type)
                        .collect()
                };

                if ops_to_check.contains(&OperationType::Subscription) {
                    return rpc_ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": "Subscriptions are not supported over /mcp" }],
                            "isError": true
                        }),
                    );
                }
                if !index.mutations && ops_to_check.contains(&OperationType::Mutation) {
                    return rpc_ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": "Mutations are disabled on /mcp (read-only mode)" }],
                            "isError": true
                        }),
                    );
                }

                let gql_req = GraphQLRequest {
                    query: Some(query_str.to_string()),
                    operation_name,
                    variables,
                    extensions: None,
                    document_id: None,
                    on_error: None,
                };
                let peer = peer_of(&extensions);
                let (status, resp) = execute_mcp_json(state.clone(), auth_ctx, gql_req, peer).await;
                return to_tool_result(id, status, resp);
            }

            let Some(func) = index.function_tools.iter().find(|f| f.name == tool_name) else {
                return rpc_error(id, -32602, format!("Unknown MCP tool `{tool_name}`"));
            };
            let gql_req = GraphQLRequest {
                query: Some(func.query.clone()),
                operation_name: Some(func.operation_name.clone()),
                variables: Some(Value::Object(args)),
                extensions: None,
                document_id: None,
                on_error: None,
            };
            let peer = peer_of(&extensions);
            let (status, resp) = execute_mcp_json(state.clone(), auth_ctx, gql_req, peer).await;
            to_tool_result(id, status, resp)
        }
        other => rpc_error(id, -32601, format!("Method not found: {other}")),
    }
}

fn to_tool_result(id: Value, status: StatusCode, resp: Value) -> Response {
    let has_errors = !status.is_success()
        || resp
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|errs| !errs.is_empty());

    if has_errors {
        let text = serde_json::to_string_pretty(&resp).unwrap_or_else(|_| resp.to_string());
        rpc_ok(
            id,
            json!({
                "content": [{ "type": "text", "text": text }],
                "isError": true
            }),
        )
    } else {
        let data = resp.get("data").cloned().unwrap_or(Value::Null);
        let text = serde_json::to_string(&data).unwrap_or_else(|_| "null".to_string());
        rpc_ok(
            id,
            json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": data,
                "isError": false
            }),
        )
    }
}
