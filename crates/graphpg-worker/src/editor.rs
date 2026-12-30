//! What the editor of the worker UI, and whoever makes workflows through the API, works with.
//!
//! A workflow belongs either to the configuration or to the database. Those of the configuration
//! can be looked at, without the addresses and headers that can hold its secrets.

use crate::changes;
use crate::config::{
    is_http_url, Problem, StepAction, StepConfig, WorkerConfig, WorkflowDefinition,
};
use crate::store::{self, Base, Saved, Version};
use crate::workflow::MAX_FILE;
use chrono::{DateTime, Utc};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use thiserror::Error;

const SCHEMA_TTL: Duration = Duration::from_secs(300);
const HIDDEN: &str = "(hidden)";

#[derive(Debug, Error)]
pub enum Error {
    #[error("workflow not found")]
    NotFound,
    #[error("{0}")]
    Forbidden(&'static str),
    #[error("{0}")]
    Invalid(String),
    #[error("the workflow has problems: {}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    Problems(Vec<Problem>),
    #[error("Someone else changed this workflow in the meantime.")]
    Conflict(Option<i32>),
    #[error("{0}")]
    Api(String),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

#[derive(Debug, Serialize)]
pub struct Detail {
    pub name: String,
    pub source: &'static str,
    /// Whether it can be changed here.
    pub editable: bool,
    pub version: Option<i32>,
    pub created_at: Option<DateTime<Utc>>,
    pub created_by: Option<String>,
    pub definition: Value,
    pub versions: Vec<Version>,
}

/// The workflow a run that starts now would use.
pub async fn find(
    pool: &PgPool,
    config: &WorkerConfig,
    name: &str,
) -> Result<WorkflowDefinition, Error> {
    if let Some(target) = config.worker.targets.get(name) {
        return target.workflow().cloned().ok_or(Error::NotFound);
    }
    let stored = store::workflow(pool, &config.worker.schema, name, None).await?;
    let stored = stored.ok_or(Error::NotFound)?;
    serde_json::from_value(stored.definition).map_err(|err| Error::Invalid(err.to_string()))
}

/// A workflow of the configuration, without what can be a secret.
fn without_secrets(mut workflow: WorkflowDefinition) -> WorkflowDefinition {
    for step in &mut workflow.steps {
        if let StepAction::Http {
            url,
            headers,
            connection,
            ..
        } = &mut step.action
        {
            headers
                .values_mut()
                .for_each(|value| *value = HIDDEN.into());
            if connection.is_none() && is_http_url(url) {
                *url = match reqwest::Url::parse(url) {
                    Ok(url) => format!("{}/{HIDDEN}", url.origin().ascii_serialization()),
                    Err(_) => HIDDEN.into(),
                };
            }
        }
    }
    workflow
}

pub async fn detail(
    pool: &PgPool,
    config: &WorkerConfig,
    name: &str,
    version: Option<i32>,
) -> Result<Detail, Error> {
    if let Some(target) = config.worker.targets.get(name) {
        let workflow = target.workflow().cloned().ok_or(Error::NotFound)?;
        return Ok(Detail {
            name: name.to_string(),
            source: "config",
            editable: false,
            version: None,
            created_at: None,
            created_by: None,
            definition: serde_json::to_value(without_secrets(workflow))
                .map_err(|err| Error::Invalid(err.to_string()))?,
            versions: Vec::new(),
        });
    }
    let schema = &config.worker.schema;
    let stored = store::workflow(pool, schema, name, version).await?;
    let stored = stored.ok_or(Error::NotFound)?;
    Ok(Detail {
        name: stored.name,
        source: "database",
        editable: config.board.edit_workflows,
        version: Some(stored.version),
        created_at: Some(stored.created_at),
        created_by: stored.created_by,
        definition: stored.definition,
        versions: store::versions(pool, schema, name).await?,
    })
}

pub async fn yaml(
    pool: &PgPool,
    config: &WorkerConfig,
    name: &str,
    version: Option<i32>,
) -> Result<String, Error> {
    let detail = detail(pool, config, name, version).await?;
    // Through the definition, whose fields come in the order that people write them in
    let invalid = |err: String| Error::Invalid(err);
    let workflow: WorkflowDefinition =
        serde_json::from_value(detail.definition).map_err(|err| invalid(err.to_string()))?;
    serde_yaml::to_string(&workflow).map_err(|err| invalid(err.to_string()))
}

/// Everything that is wrong with `definition`, and the workflow it is unless it cannot be read.
pub async fn check(
    pool: &PgPool,
    config: &WorkerConfig,
    name: &str,
    definition: &Value,
) -> Result<(Option<WorkflowDefinition>, Vec<Problem>), Error> {
    // Step by step, to tell which one cannot be read
    let steps = definition["steps"].as_array().into_iter().flatten();
    let mut problems: Vec<Problem> = steps
        .filter_map(|step| {
            let err = StepConfig::deserialize(step).err()?;
            Some(Problem {
                step: step["name"].as_str().map(str::to_string),
                field: None,
                message: err.to_string(),
            })
        })
        .collect();
    if !problems.is_empty() {
        return Ok((None, problems));
    }
    let workflow = match WorkflowDefinition::deserialize(definition) {
        Ok(workflow) => workflow,
        Err(err) => {
            problems.push(Problem {
                step: None,
                field: None,
                message: err.to_string(),
            });
            return Ok((None, problems));
        }
    };
    let targets = target_names(pool, config).await?;
    let is_target = |target: &str| target == name || targets.contains(target);
    problems = config.check_workflow(&workflow, is_target);
    if workflow.on_change.is_some() {
        let tables = changes::tables(pool, &config.worker.schema, Some(&[&workflow])).await?;
        let context = &config.worker.changes.context;
        problems.extend(changes::problems(&workflow, &tables, context));
    }
    if definition.to_string().contains(HIDDEN) {
        problems.push(Problem {
            step: None,
            field: None,
            message: format!("replace the values that are `{HIDDEN}`"),
        });
    }
    Ok((Some(workflow), problems))
}

async fn target_names(
    pool: &PgPool,
    config: &WorkerConfig,
) -> Result<BTreeSet<String>, sqlx::Error> {
    let stored = store::workflows(pool, &config.worker.schema, None).await?;
    let stored = stored.into_iter().map(|workflow| workflow.name);
    Ok(config
        .worker
        .targets
        .keys()
        .cloned()
        .chain(stored)
        .collect())
}

/// Most bytes of a workflow definition, as sent and with the aliases of YAML expanded.
pub const MAX_DEFINITION_BYTES: usize = 512 * 1024;

/// Whether a definition is small enough to read.
pub fn within_limit(body: &[u8]) -> bool {
    body.len() <= MAX_DEFINITION_BYTES
}

/// Reads YAML. A few kilobytes with aliases can stand for gigabytes, so this counts what it makes.
fn yaml_value(yaml: &[u8]) -> Result<Value, String> {
    let budget = Cell::new(MAX_DEFINITION_BYTES);
    Bounded(&budget)
        .deserialize(serde_yaml::Deserializer::from_slice(yaml))
        .map_err(|err| err.to_string())
}

/// Makes a [`Value`] and takes its size from what is left.
struct Bounded<'a>(&'a Cell<usize>);

impl Bounded<'_> {
    fn take<E: serde::de::Error>(&self, bytes: usize) -> Result<(), E> {
        let left = self.0.get().checked_sub(bytes + 1);
        self.0
            .set(left.ok_or_else(|| E::custom("the definition is too large"))?);
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for Bounded<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Bounded<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a value")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Value, E> {
        self.take(0)?;
        Ok(Value::Null)
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Value, E> {
        self.take(0)?;
        Ok(value.into())
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Value, E> {
        self.take(0)?;
        Ok(value.into())
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Value, E> {
        self.take(0)?;
        Ok(value.into())
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Value, E> {
        self.take(0)?;
        Ok(value.into())
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Value, E> {
        self.take(value.len())?;
        Ok(value.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        self.take(0)?;
        let mut list = Vec::new();
        while let Some(item) = items.next_element_seed(Bounded(self.0))? {
            list.push(item);
        }
        Ok(Value::Array(list))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Value, A::Error> {
        self.take(0)?;
        let mut map = serde_json::Map::new();
        while let Some(key) = entries.next_key::<String>()? {
            self.take(key.len())?;
            map.insert(key, entries.next_value_seed(Bounded(self.0))?);
        }
        Ok(Value::Object(map))
    }
}

#[derive(Debug, Deserialize)]
pub struct SaveWorkflow {
    pub definition: Value,
    /// The version that was changed; none for a new workflow.
    #[serde(default)]
    pub version: Option<i32>,
    #[serde(skip)]
    overwrite: bool,
}

impl SaveWorkflow {
    /// A definition that is kept elsewhere, and so wins over what is stored.
    pub fn from_yaml(yaml: &[u8]) -> Result<Self, String> {
        Ok(Self {
            definition: yaml_value(yaml)?,
            version: None,
            overwrite: true,
        })
    }
}

fn may_change(config: &WorkerConfig, name: &str) -> Result<(), Error> {
    if !config.board.edit_workflows {
        return Err(Error::Forbidden(
            "`board.edit_workflows` is off, so workflows can only be changed in the configuration",
        ));
    }
    if config.worker.targets.contains_key(name) {
        return Err(Error::Invalid(format!(
            "`{name}` is a target of the configuration: choose another name"
        )));
    }
    Ok(())
}

/// Saves a workflow, for runs that start from now on, and returns its version.
pub async fn save(
    pool: &PgPool,
    config: &WorkerConfig,
    name: &str,
    save: SaveWorkflow,
    user: Option<&str>,
) -> Result<i32, Error> {
    may_change(config, name)?;
    let allowed = |c: char| c.is_ascii_alphanumeric() || ['_', '-', '.'].contains(&c);
    let starts_well = name.starts_with(|c: char| c.is_ascii_alphanumeric());
    if !starts_well || name.len() > 100 || !name.chars().all(allowed) {
        return Err(Error::Invalid(
            "the name can have up to 100 letters, digits, `-`, `_` and `.`".into(),
        ));
    }
    let (workflow, problems) = check(pool, config, name, &save.definition).await?;
    let Some(workflow) = workflow.filter(|_| problems.is_empty()) else {
        return Err(Error::Problems(problems));
    };
    let definition =
        serde_json::to_value(&workflow).map_err(|err| Error::Invalid(err.to_string()))?;
    if definition.to_string().contains("\\u0000") {
        return Err(Error::Invalid("the workflow has a NUL character".into()));
    }
    let base = match save.version {
        _ if save.overwrite => Base::Any,
        Some(version) => Base::Version(version),
        None => Base::New,
    };
    let triggers = changes::of(pool, config, name, &workflow).await?;
    let schema = &config.worker.schema;
    match store::save(pool, schema, name, base, &definition, &triggers, user).await? {
        Saved::Version(version) => Ok(version),
        Saved::Conflict(Some(_)) if base == Base::New => Err(Error::Invalid(format!(
            "there is a workflow called `{name}` already"
        ))),
        Saved::Conflict(version) => Err(Error::Conflict(version)),
    }
}

pub async fn delete(
    pool: &PgPool,
    config: &WorkerConfig,
    name: &str,
    version: Option<i32>,
) -> Result<(), Error> {
    may_change(config, name)?;
    let base = version.map_or(Base::Any, Base::Version);
    match store::delete(pool, &config.worker.schema, name, base).await? {
        Saved::Version(_) => Ok(()),
        Saved::Conflict(None) => Err(Error::NotFound),
        Saved::Conflict(version) => Err(Error::Conflict(version)),
    }
}

/// What the forms offer: names, and the tables of the database.
pub async fn options(pool: &PgPool, config: &WorkerConfig) -> Result<Value, Error> {
    let worker = &config.worker;
    Ok(json!({
        "editable": config.board.edit_workflows,
        "queues": config.effective_queues().keys().collect::<Vec<_>>(),
        "targets": target_names(pool, config).await?,
        "graphql": worker.graphql.keys().collect::<Vec<_>>(),
        "http": worker.http.keys().collect::<Vec<_>>(),
        "smtp": worker.smtp.keys().collect::<Vec<_>>(),
        "tables": changes::tables(pool, &worker.schema, None).await?,
        "context": worker.changes.context.keys().collect::<Vec<_>>(),
        "s3": worker.s3.keys().collect::<Vec<_>>(),
    }))
}

/// The schemas of the GraphQL APIs, kept for a while.
#[derive(Default)]
pub struct Editor {
    http: reqwest::Client,
    schemas: Mutex<HashMap<String, (Instant, Value)>>,
}

impl Editor {
    /// `{sdl}` of the configured file, or `{introspection}` as the API answers with the headers
    /// of its connection.
    pub async fn schema(
        &self,
        config: &WorkerConfig,
        name: &str,
        refresh: bool,
    ) -> Result<Value, Error> {
        let graphql = &config.worker.graphql;
        let endpoint = graphql
            .get(name)
            .ok_or_else(|| Error::Invalid(format!("`{name}` is not defined in worker.graphql")))?;
        if !refresh {
            let schemas = self.schemas.lock().expect("schema cache lock poisoned");
            if let Some((_, schema)) = schemas
                .get(name)
                .filter(|(at, _)| at.elapsed() < SCHEMA_TTL)
            {
                return Ok(schema.clone());
            }
        }
        let schema = if let Some(path) = &endpoint.schema {
            let sdl = tokio::fs::read_to_string(path).await;
            json!({ "sdl": sdl.map_err(|err| Error::Api(format!("the schema file: {err}")))? })
        } else {
            let mut request = self.http.post(&endpoint.url).timeout(endpoint.timeout.0);
            if let Some(provider) = &endpoint.oauth {
                let token = crate::oauth::token(&self.http, provider).await;
                let failed = |err| Error::Api(format!("the worker could not sign in: {err}"));
                request = request.bearer_auth(token.map_err(failed)?);
            }
            for (name, value) in &endpoint.headers {
                if endpoint.oauth.is_none() || !name.eq_ignore_ascii_case("authorization") {
                    request = request.header(name, value);
                }
            }
            let request = request.json(&json!({ "query": INTROSPECTION }));
            let (status, _, body) = crate::workflow::send(request, MAX_FILE)
                .await
                .map_err(|err| Error::Api(err.to_string()))?;
            let mut body: Value = serde_json::from_slice(&body).unwrap_or_default();
            if !body["data"]["__schema"].is_object() {
                let why = body["errors"][0]["message"].as_str().map(str::to_string);
                let why = why.unwrap_or_else(|| format!("it answered {status}"));
                return Err(Error::Api(format!(
                    "the API does not tell its schema ({why}); set `schema` of worker.graphql.{name} to a file with it"
                )));
            }
            json!({ "introspection": body["data"].take() })
        };
        let mut schemas = self.schemas.lock().expect("schema cache lock poisoned");
        schemas.insert(name.to_string(), (Instant::now(), schema.clone()));
        Ok(schema)
    }
}

const INTROSPECTION: &str = "query IntrospectionQuery {
  __schema {
    queryType { name } mutationType { name } subscriptionType { name }
    types { ...FullType }
    directives { name description locations args { ...InputValue } }
  }
}
fragment FullType on __Type {
  kind name description
  fields(includeDeprecated: true) {
    name description args { ...InputValue } type { ...TypeRef } isDeprecated deprecationReason
  }
  inputFields { ...InputValue }
  interfaces { ...TypeRef }
  enumValues(includeDeprecated: true) { name description isDeprecated deprecationReason }
  possibleTypes { ...TypeRef }
}
fragment InputValue on __InputValue { name description type { ...TypeRef } defaultValue }
fragment TypeRef on __Type {
  kind name ofType { kind name ofType { kind name ofType { kind name ofType { kind name ofType {
    kind name ofType { kind name ofType { kind name }
  } } } } } }
}";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_reads_like_json_and_its_aliases_do_not_fill_the_memory() {
        let yaml =
            "a: &a [1, -2, 1.5, true, null, x, 'ä']\nb: *a\n1: {c: ''}\nd: |\n  two\n  lines\n";
        assert_eq!(
            yaml_value(yaml.as_bytes()).unwrap(),
            serde_yaml::from_str::<Value>(yaml).unwrap()
        );
        for item in ["1,".repeat(4000), format!("'{}'", "x".repeat(8000))] {
            let yaml = format!("a: &a [{item}]\nb: [{}]", "*a,".repeat(2700));
            assert!(within_limit(yaml.as_bytes()));
            let err = yaml_value(yaml.as_bytes()).unwrap_err();
            assert!(err.contains("too large"), "{err}");
        }
        assert!(!within_limit(&vec![b' '; MAX_DEFINITION_BYTES + 1]));
    }

    #[test]
    fn workflows_of_the_configuration_are_shown_without_secrets() {
        let workflow: WorkflowDefinition = serde_yaml::from_str(
            "queue: q
steps:
  - { name: a, kind: http, url: 'https://hooks.test/T0/secret?key=x', headers: { authorization: secret } }",
        )
        .unwrap();
        let shown = serde_json::to_string(&without_secrets(workflow)).unwrap();
        assert!(
            !shown.contains("secret") && !shown.contains("key=x"),
            "{shown}"
        );
        assert!(shown.contains("https://hooks.test/(hidden)"), "{shown}");
    }
}
