//! Configuration loading and validation for `graphpg-worker`.

use crate::sealing::Sealer;
use crate::secure_url::SecureUrl;
use crate::workflow::Step;
use chrono_tz::Tz;
use clap::ValueEnum;
use cron::Schedule;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;
use thiserror::Error;

/// Runtime mode controlling defaults such as whether the board is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    Dev,
    Prod,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid YAML config: {0}")]
    Yaml(#[from] serde_yaml::Error),
    #[error("{0}")]
    Invalid(String),
}

/// Duration parsed from human strings like `500ms`, `10s`, `5m`, `1h`, `7d`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HumanDuration(pub Duration);

impl HumanDuration {
    pub fn as_millis_i64(self) -> i64 {
        self.0.as_millis().min(i64::MAX as u128) as i64
    }
}

impl<'de> Deserialize<'de> for HumanDuration {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        parse_duration(&raw)
            .map(HumanDuration)
            .map_err(serde::de::Error::custom)
    }
}

impl Serialize for HumanDuration {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// In the largest unit that fits: `5m`, not `300s`.
impl std::fmt::Display for HumanDuration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = self.0.as_millis();
        let (size, unit) = [
            (86_400_000, "d"),
            (3_600_000, "h"),
            (60_000, "m"),
            (1000, "s"),
        ]
        .into_iter()
        .find(|(size, _)| ms > 0 && ms.is_multiple_of(*size))
        .unwrap_or((1, "ms"));
        write!(f, "{}{unit}", ms / size)
    }
}

pub fn parse_duration(raw: &str) -> Result<Duration, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("duration cannot be empty".into());
    }
    let (digits, unit) = if let Some(v) = s.strip_suffix("ms") {
        (v, "ms")
    } else if let Some(v) = s.strip_suffix('s') {
        (v, "s")
    } else if let Some(v) = s.strip_suffix('m') {
        (v, "m")
    } else if let Some(v) = s.strip_suffix('h') {
        (v, "h")
    } else if let Some(v) = s.strip_suffix('d') {
        (v, "d")
    } else {
        return Err(format!(
            "invalid duration `{raw}`: expected suffix ms, s, m, h, or d"
        ));
    };
    let n: u64 = digits
        .trim()
        .parse()
        .map_err(|_| format!("invalid duration number in `{raw}`"))?;
    let dur = match unit {
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n.saturating_mul(60)),
        "h" => Duration::from_secs(n.saturating_mul(3600)),
        "d" => Duration::from_secs(n.saturating_mul(86_400)),
        _ => unreachable!(),
    };
    Ok(dur)
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct WorkerConfig {
    #[serde(default)]
    pub database: DatabaseConfig,
    #[serde(default)]
    pub worker: WorkerSection,
    #[serde(default)]
    pub board: BoardConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    #[serde(default = "default_pool_size")]
    pub pool_size: u32,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            pool_size: default_pool_size(),
        }
    }
}

fn default_pool_size() -> u32 {
    20
}

/// What a `graphpg-worker` process does. Processes with different roles share one database, which
/// is all they need to work together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Runs jobs and schedules, and serves the board when `board.enabled`.
    #[default]
    All,
    /// Serves the board only: runs no jobs and no schedules.
    Board,
    /// Runs jobs and schedules only: never serves the board.
    Worker,
}

impl Role {
    pub fn runs_jobs(self) -> bool {
        self != Self::Board
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Board => "board",
            Self::Worker => "worker",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InstallMode {
    #[default]
    Auto,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UnknownTargetPolicy {
    #[default]
    Snooze,
    Abort,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_retention_completed")]
    pub completed: HumanDuration,
    #[serde(default = "default_retention_dead")]
    pub dead: HumanDuration,
    #[serde(default = "default_retention_interval")]
    pub interval: HumanDuration,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            completed: default_retention_completed(),
            dead: default_retention_dead(),
            interval: default_retention_interval(),
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_retention_completed() -> HumanDuration {
    HumanDuration(Duration::from_secs(7 * 86_400))
}
fn default_retention_dead() -> HumanDuration {
    HumanDuration(Duration::from_secs(30 * 86_400))
}
fn default_retention_interval() -> HumanDuration {
    HumanDuration(Duration::from_secs(3600))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSection {
    #[serde(default)]
    pub role: Role,
    #[serde(default = "default_schema")]
    pub schema: String,
    #[serde(default)]
    pub install: InstallMode,
    #[serde(default = "default_shutdown_grace")]
    pub shutdown_grace: HumanDuration,
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval: HumanDuration,
    #[serde(default = "default_missed_heartbeats")]
    pub missed_heartbeats: usize,
    /// The most jobs to take at once. Not needed: a worker takes no more than it has slots for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<usize>,
    #[serde(default = "default_poll_interval")]
    pub poll_interval: HumanDuration,
    #[serde(default)]
    pub retention: RetentionConfig,
    #[serde(default)]
    pub unknown_target: UnknownTargetPolicy,
    #[serde(default = "default_unknown_target_snooze")]
    pub unknown_target_snooze: HumanDuration,
    #[serde(default = "default_pause_recheck_interval")]
    pub pause_recheck_interval: HumanDuration,
    #[serde(default)]
    pub queues: BTreeMap<String, QueueConfig>,
    #[serde(default)]
    pub targets: BTreeMap<String, TargetConfig>,
    /// The GraphQL APIs that `graphql` steps of workflows call, by name.
    #[serde(default)]
    pub graphql: BTreeMap<String, GraphqlEndpoint>,
    /// The HTTP APIs, mail servers and buckets of workflows, by name.
    #[serde(default)]
    pub http: BTreeMap<String, HttpConnection>,
    #[serde(default)]
    pub smtp: BTreeMap<String, SmtpConnection>,
    #[serde(default)]
    pub s3: BTreeMap<String, S3Connection>,
    #[serde(default)]
    pub schedules: BTreeMap<String, ScheduleConfig>,
    #[serde(default)]
    pub changes: ChangesConfig,
    #[serde(default)]
    pub users: UsersConfig,
    #[serde(default)]
    pub encryption: Option<EncryptionConfig>,
}

/// Encrypts the payloads of jobs and the results of steps in the database.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EncryptionConfig {
    /// 32 bytes in base64 each. The first encrypts; all of them decrypt.
    pub keys: Vec<String>,
    /// `false` only decrypts what is there, to turn encryption off.
    #[serde(default = "default_true")]
    pub seal: bool,
}

/// What `on_change` saves with a change.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangesConfig {
    /// The fields of `payload.context`, each with where its value comes from.
    #[serde(default = "default_change_context")]
    pub context: BTreeMap<String, String>,
}

impl Default for ChangesConfig {
    fn default() -> Self {
        Self {
            context: default_change_context(),
        }
    }
}

/// The users that runs belong to.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UsersConfig {
    /// How long after the request of a user its runs have their rights.
    #[serde(default = "default_users_max_age")]
    pub max_age: HumanDuration,
}

impl Default for UsersConfig {
    fn default() -> Self {
        Self {
            max_age: default_users_max_age(),
        }
    }
}

fn default_users_max_age() -> HumanDuration {
    HumanDuration(Duration::from_secs(7 * 24 * 3600))
}

/// Whose rights a step has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RunAs {
    /// Those of the worker and its connections.
    #[default]
    System,
    /// Those of the signed-in user whose request led to the run.
    User,
}

impl RunAs {
    fn is_system(&self) -> bool {
        *self == Self::System
    }
}

/// The names that the events of graphpg have too.
fn default_change_context() -> BTreeMap<String, String> {
    [
        ("user", "user"),
        ("role", "role"),
        ("login", "login"),
        ("requestId", "request_id"),
        ("traceId", "trace_id"),
        ("transactionId", "transaction_id"),
    ]
    .map(|(name, source)| (name.to_string(), source.to_string()))
    .into()
}

/// Whether `source` is one that `change_context()` of the database knows.
fn is_context_source(source: &str) -> bool {
    let word = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if let Some(claim) = source.strip_prefix("jwt.") {
        return !claim.is_empty() && !claim.contains('\0');
    }
    if let Some(setting) = source.strip_prefix("setting.") {
        // Of PostgreSQL's own only this: reading others can fail, and with it the change
        return setting == "application_name"
            || (setting.contains('.') && setting.split('.').all(word));
    }
    [
        "user",
        "role",
        "login",
        "request_id",
        "trace_id",
        "transaction_id",
    ]
    .contains(&source)
}

impl Default for WorkerSection {
    fn default() -> Self {
        Self {
            role: Role::default(),
            schema: default_schema(),
            install: InstallMode::Auto,
            shutdown_grace: default_shutdown_grace(),
            heartbeat_interval: default_heartbeat_interval(),
            missed_heartbeats: default_missed_heartbeats(),
            batch_size: None,
            poll_interval: default_poll_interval(),
            retention: RetentionConfig::default(),
            unknown_target: UnknownTargetPolicy::Snooze,
            unknown_target_snooze: default_unknown_target_snooze(),
            pause_recheck_interval: default_pause_recheck_interval(),
            queues: BTreeMap::new(),
            targets: BTreeMap::new(),
            graphql: BTreeMap::new(),
            http: BTreeMap::new(),
            smtp: BTreeMap::new(),
            s3: BTreeMap::new(),
            schedules: BTreeMap::new(),
            changes: ChangesConfig::default(),
            users: UsersConfig::default(),
            encryption: None,
        }
    }
}

/// The connection called `name`, or the only one there is.
pub fn connection<'a, T>(
    all: &'a BTreeMap<String, T>,
    section: &str,
    name: Option<&str>,
) -> Result<&'a T, String> {
    let mut values = all.values();
    match (name, values.next(), values.next()) {
        (Some(name), ..) => all
            .get(name)
            .ok_or_else(|| format!("`{name}` is not defined in worker.{section}")),
        (None, Some(only), None) => Ok(only),
        (None, None, _) => Err(format!("worker.{section} has none")),
        _ => Err(format!("name one of worker.{section}")),
    }
}

fn default_schema() -> String {
    "graphpg_worker".into()
}
fn default_shutdown_grace() -> HumanDuration {
    HumanDuration(Duration::from_secs(30))
}
fn default_heartbeat_interval() -> HumanDuration {
    HumanDuration(Duration::from_secs(15))
}
fn default_missed_heartbeats() -> usize {
    4
}
fn default_poll_interval() -> HumanDuration {
    HumanDuration(Duration::from_secs(1))
}
fn default_unknown_target_snooze() -> HumanDuration {
    HumanDuration(Duration::from_secs(15))
}
fn default_pause_recheck_interval() -> HumanDuration {
    HumanDuration(Duration::from_secs(30))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RetryConfig {
    #[serde(default = "default_max_attempts")]
    pub max_attempts: i32,
    #[serde(default = "default_retry_backoff")]
    pub backoff: HumanDuration,
    #[serde(default = "default_retry_max_backoff")]
    pub max_backoff: HumanDuration,
    #[serde(default = "default_true")]
    pub jitter: bool,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: default_max_attempts(),
            backoff: default_retry_backoff(),
            max_backoff: default_retry_max_backoff(),
            jitter: true,
        }
    }
}

fn default_retry_backoff() -> HumanDuration {
    HumanDuration(Duration::from_secs(10))
}
fn default_retry_max_backoff() -> HumanDuration {
    HumanDuration(Duration::from_secs(3600))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueConfig {
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_queue_timeout")]
    pub timeout: HumanDuration,
    #[serde(default)]
    pub max_attempts: Option<i32>,
    #[serde(default)]
    pub retry: RetryConfig,
    #[serde(default)]
    pub rate_limit: Option<RateLimitConfig>,
    #[serde(default)]
    pub batch_size: Option<usize>,
}

impl QueueConfig {
    pub fn effective_max_attempts(&self) -> i32 {
        self.max_attempts.unwrap_or(self.retry.max_attempts)
    }

    pub fn effective_retry(&self) -> RetryConfig {
        let mut r = self.retry.clone();
        if let Some(m) = self.max_attempts {
            r.max_attempts = m;
        }
        r
    }
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            concurrency: default_concurrency(),
            timeout: default_queue_timeout(),
            max_attempts: None,
            retry: RetryConfig::default(),
            rate_limit: None,
            batch_size: None,
        }
    }
}

fn default_concurrency() -> usize {
    4
}
fn default_queue_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(30))
}
fn default_max_attempts() -> i32 {
    10
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitConfig {
    pub max: u64,
    pub per: HumanDuration,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TargetConfig {
    Http {
        queue: String,
        url: String,
        #[serde(default)]
        secret: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        timeout: Option<HumanDuration>,
        #[serde(default)]
        retry_4xx: bool,
    },
    Sql {
        queue: String,
        #[serde(default)]
        role: Option<String>,
        statement: String,
        #[serde(default)]
        statement_timeout: Option<HumanDuration>,
        #[serde(default)]
        pass_payload: bool,
    },
    /// Steps that pass their results on.
    Workflow(Box<WorkflowDefinition>),
    /// A function of a program that has the worker as a library: see [`crate::jobs`].
    Rust { queue: String },
}

/// A workflow, of the configuration or made in the UI.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowDefinition {
    pub queue: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What the payload of a run has.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<InputConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<WorkflowSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_change: Option<ChangeTrigger>,
    /// Of the steps that do not say it themselves.
    #[serde(default, skip_serializing_if = "RunAs::is_system")]
    pub run_as: RunAs,
    pub steps: Vec<StepConfig>,
    /// Whether the results of the steps stay in the database once the run succeeds.
    #[serde(default = "default_true")]
    pub keep_outputs: bool,
    /// Where the editor draws the steps.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub layout: BTreeMap<String, Position>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Position {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InputType {
    #[default]
    String,
    Number,
    Boolean,
    /// Any JSON.
    Json,
}

/// A field of the payload.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InputConfig {
    pub name: String,
    #[serde(default, rename = "type")]
    pub kind: InputType,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Has a workflow run for each row of a table that changes, with the change as its payload.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeTrigger {
    /// `schema.table`, or `table`.
    pub table: String,
    #[serde(default = "Operation::all")]
    pub operations: Vec<Operation>,
    /// Updates count only when one of these columns changes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Insert,
    Update,
    Delete,
}

impl Operation {
    fn all() -> Vec<Self> {
        vec![Self::Insert, Self::Update, Self::Delete]
    }
}

/// When a workflow runs by itself.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowSchedule {
    pub cron: String,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default = "default_payload")]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub catch_up: CatchUp,
}

/// What is wrong with a workflow, and where.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(step) = &self.step {
            write!(f, "steps.{step}")?;
        }
        if let Some(field) = &self.field {
            let dot = if self.step.is_some() { "." } else { "" };
            write!(f, "{dot}{field}")?;
        }
        write!(f, ": {}", self.message)
    }
}

/// The position of a step, and the exit of it that leads on.
type Need<'a> = (usize, Option<&'a str>);

impl WorkflowDefinition {
    /// The steps before each one, by position, with the exit that leads here.
    ///
    /// Without `needs`, that is the step above. Fails for steps that do not exist.
    pub fn needs(&self) -> Result<Vec<Vec<Need<'_>>>, Problem> {
        let position = |name: &str| self.steps.iter().position(|step| step.name == name);
        self.steps
            .iter()
            .enumerate()
            .map(|(n, step)| match &step.needs {
                None => Ok(n.checked_sub(1).map(|n| (n, None)).into_iter().collect()),
                Some(needs) => needs
                    .iter()
                    .map(|need| {
                        let (name, exit) = match need.split_once('.') {
                            Some((name, exit)) => (name, Some(exit)),
                            None => (need.as_str(), None),
                        };
                        let fail = |message: String| Problem {
                            step: Some(step.name.clone()),
                            field: Some("needs".into()),
                            message,
                        };
                        let at = position(name)
                            .ok_or_else(|| fail(format!("there is no step `{name}`")))?;
                        let exits = self.steps[at].action.exits();
                        if exit.is_some_and(|exit| !exits.contains(&exit)) {
                            return Err(fail(format!("`{name}` has no such exit: `{need}`")));
                        }
                        Ok((at, exit))
                    })
                    .collect(),
            })
            .collect()
    }

    /// `payload` with the defaults of `inputs`, if it has what they ask for.
    pub fn payload(&self, mut payload: serde_json::Value) -> Result<serde_json::Value, String> {
        use serde_json::Value;
        if self.inputs.is_empty() {
            return Ok(payload);
        }
        if payload.is_null() {
            payload = default_payload();
        }
        let Some(fields) = payload.as_object_mut() else {
            return Err("the payload is not an object".into());
        };
        for input in &self.inputs {
            let name = &input.name;
            if fields.get(name).is_none_or(Value::is_null) {
                if let Some(default) = &input.default {
                    fields.insert(name.clone(), default.clone());
                }
            }
            let fits = match (fields.get(name), input.kind) {
                (None | Some(Value::Null), _) => {
                    if input.required {
                        return Err(format!("the payload needs `{name}`"));
                    }
                    continue;
                }
                (Some(value), InputType::String) => value.is_string(),
                (Some(value), InputType::Number) => value.is_number(),
                (Some(value), InputType::Boolean) => value.is_boolean(),
                (Some(_), InputType::Json) => true,
            };
            if !fits {
                let kind = format!("{:?}", input.kind).to_lowercase();
                return Err(format!("`{name}` of the payload is not a {kind}"));
            }
        }
        Ok(payload)
    }
}

/// A step of a workflow. Its expressions are jq, on `{payload, steps, job}`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StepConfig {
    pub name: String,
    /// The steps that end before this one starts: the one above when missing. `check.yes` is the
    /// exit `yes` of `check`; without a step that leads here, this one does not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<Vec<String>>,
    /// Skips the step (its result is `null`) unless this is neither `false` nor `null`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// That of the workflow when missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as: Option<RunAs>,
    #[serde(flatten)]
    pub action: StepAction,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepAction {
    /// Makes JSON of a text.
    Parse { from: String, format: ParseFormat },
    /// Makes a value of the earlier results.
    Map { expression: String },
    /// Runs a query or mutation at a GraphQL endpoint, such as graphpg.
    Graphql {
        /// Name in `worker.graphql`; not needed when there is only one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        variables: Option<String>,
    },
    /// Leaves by `yes`, or by `no` when the condition is `false` or `null`.
    If { condition: String },
    Http {
        /// Name in `worker.http`, whose headers are sent and whose address the `url` is below.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection: Option<String>,
        #[serde(default)]
        method: HttpMethod,
        /// `{name}` in the path is replaced by that of `params`.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        url: String,
        /// Makes the whole address, instead of `url`: for links that another step got.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<String>,
        #[serde(default, skip_serializing_if = "ContentKind::is_auto")]
        response: ContentKind,
        /// An object; what the path does not use goes to the query string.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout: Option<HumanDuration>,
    },
    Sql {
        statement: String,
        /// Bound as `$1` (jsonb).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        statement_timeout: Option<HumanDuration>,
        /// Whether the result is the list of rows the statement returns, instead of their number.
        #[serde(default)]
        rows: bool,
    },
    /// Adds a job for each payload.
    Enqueue { target: String, payloads: String },
    /// Sends an email. The texts are templates (`{{ payload.name }}`).
    Email {
        /// Name in `worker.smtp`; not needed when there is only one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection: Option<String>,
        /// An address, or a list of them.
        to: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cc: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
        subject: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        html: Option<String>,
        /// A list of `{name, content}`, with `base64: true` and `type` for files.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachments: Option<String>,
    },
    /// Works on a bucket of S3 or a storage with its API.
    S3 {
        /// Name in `worker.s3`; not needed when there is only one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection: Option<String>,
        operation: S3Operation,
        /// The key of the object, or the prefix to list.
        key: String,
        /// What `put` stores.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        /// What `get` makes of the object, and `put` of `content`.
        #[serde(default, skip_serializing_if = "ContentKind::is_auto")]
        r#as: ContentKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_type: Option<String>,
        /// How long the link of `presign` and `presign_put` works (15 minutes).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires: Option<HumanDuration>,
        /// Of the file of `export` and `import`; by the end of the key when missing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<FileFormat>,
        /// The rows that `export` stores. `$1` is `params` (jsonb).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        /// Where `import` puts the rows, by the names of the columns.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        table: Option<String>,
        /// What `import` does with the rows instead: `$1` is a list of them (jsonb), up to 1,000 at a
        /// time, and `$2` is `params`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        statement: Option<String>,
        /// For `query` or `statement`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<String>,
    },
    /// Calls a function of a program that has the worker as a library: see [`crate::jobs`].
    Rust {
        function: String,
        /// What it gets; the payload when missing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<String>,
    },
    /// Continues after a time (`for`), or at one (`until`).
    Delay {
        #[serde(default, rename = "for", skip_serializing_if = "Option::is_none")]
        duration: Option<HumanDuration>,
        /// A date and time as text, or seconds since 1970.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<String>,
    },
    /// Continues by `received` when `<schema>.signal` is called with the name, or by `timeout`.
    Wait {
        signal: String,
        #[serde(default = "default_wait_timeout")]
        timeout: HumanDuration,
    },
}

/// Longest time that a run waits.
const MAX_WAIT: Duration = Duration::from_secs(366 * 24 * 3600);

fn default_wait_timeout() -> HumanDuration {
    HumanDuration(Duration::from_secs(7 * 24 * 3600))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum S3Operation {
    Get,
    Put,
    Delete,
    List,
    /// A link to download the object, which works for a while.
    Presign,
    /// A link to upload the object, which works for a while.
    PresignPut,
    /// Stores the rows of `query`, without having them all in memory.
    Export,
    /// Puts the rows of a file into `table`, or gives them to `statement`.
    Import,
}

impl S3Operation {
    /// What the `access` query of the connection gets.
    pub(crate) fn access(self) -> &'static str {
        match self {
            Self::Get | Self::Import => "get",
            Self::Put | Self::Export | Self::PresignPut => "put",
            Self::Delete => "delete",
            Self::List => "list",
            Self::Presign => "presign",
        }
    }
}

/// How the rows of a file are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileFormat {
    /// With the names of the columns in the first line.
    Csv,
    /// An object on each line.
    Jsonl,
    Parquet,
}

impl FileFormat {
    /// By the end of the key.
    pub fn of(key: &str) -> Option<Self> {
        let (_, end) = key.rsplit_once('.')?;
        match end.to_ascii_lowercase().as_str() {
            "csv" => Some(Self::Csv),
            "jsonl" | "ndjson" => Some(Self::Jsonl),
            "parquet" => Some(Self::Parquet),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    /// JSON if it is, otherwise text.
    #[default]
    Auto,
    Text,
    /// For files such as images. The result is not stored.
    Base64,
}

impl ContentKind {
    fn is_auto(&self) -> bool {
        *self == Self::Auto
    }
}

impl StepAction {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Parse { .. } => "parse",
            Self::Map { .. } => "map",
            Self::Graphql { .. } => "graphql",
            Self::Http { .. } => "http",
            Self::Sql { .. } => "sql",
            Self::Enqueue { .. } => "enqueue",
            Self::If { .. } => "if",
            Self::Email { .. } => "email",
            Self::S3 { .. } => "s3",
            Self::Rust { .. } => "rust",
            Self::Delay { .. } => "delay",
            Self::Wait { .. } => "wait",
        }
    }

    /// Whether the step does more than compute a value.
    pub fn has_effects(&self) -> bool {
        !matches!(self, Self::Parse { .. } | Self::Map { .. }) && !self.reads_file()
    }

    /// Whether the step only reads a file, or makes a link to one. It is not stored, but read again
    /// when needed.
    pub fn reads_file(&self) -> bool {
        matches!(
            self,
            Self::S3 {
                operation: S3Operation::Get | S3Operation::Presign | S3Operation::PresignPut,
                ..
            } | Self::Http {
                method: HttpMethod::Get,
                response: ContentKind::Base64,
                ..
            }
        )
    }

    /// The ways out of the step, for the `needs` of others.
    pub fn exits(&self) -> &'static [&'static str] {
        match self {
            Self::If { .. } => &["yes", "no"],
            Self::Wait { .. } => &["received", "timeout"],
            _ => &[],
        }
    }

    /// The templates, with the names of their fields.
    pub fn templates(&self) -> Vec<(&'static str, &str)> {
        match self {
            Self::Email {
                subject,
                text,
                html,
                ..
            } => [
                Some(("subject", subject)),
                text.as_ref().map(|t| ("text", t)),
                html.as_ref().map(|t| ("html", t)),
            ]
            .into_iter()
            .flatten()
            .map(|(field, template)| (field, template.as_str()))
            .collect(),
            _ => Vec::new(),
        }
    }

    /// The jq expressions, with the names of their fields.
    pub fn expressions(&self) -> Vec<(&'static str, &str)> {
        fn set<'a>(
            fields: impl IntoIterator<Item = (&'static str, &'a Option<String>)>,
        ) -> Vec<(&'static str, &'a str)> {
            fields
                .into_iter()
                .filter_map(|(field, code)| Some((field, code.as_deref()?)))
                .collect()
        }
        match self {
            Self::Parse { from, .. } => vec![("from", from)],
            Self::Map { expression } => vec![("expression", expression)],
            Self::If { condition } => vec![("condition", condition)],
            Self::Graphql { variables, .. } => set([("variables", variables)]),
            Self::Http {
                link, params, body, ..
            } => set([("link", link), ("params", params), ("body", body)]),
            Self::Sql { params, .. } => set([("params", params)]),
            Self::Enqueue { payloads, .. } => vec![("payloads", payloads)],
            Self::Email {
                to,
                cc,
                reply_to,
                attachments,
                ..
            } => {
                let mut fields = vec![("to", to.as_str())];
                fields.extend(set([
                    ("cc", cc),
                    ("reply_to", reply_to),
                    ("attachments", attachments),
                ]));
                fields
            }
            Self::Rust { input, .. } => set([("input", input)]),
            Self::S3 {
                key,
                content,
                params,
                ..
            } => {
                let mut fields = vec![("key", key.as_str())];
                fields.extend(set([("content", content), ("params", params)]));
                fields
            }
            Self::Delay { until, .. } => set([("until", until)]),
            Self::Wait { signal, .. } => vec![("signal", signal)],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    #[default]
    Post,
    Put,
    Patch,
    Delete,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ParseFormat {
    Json {},
    Csv {
        #[serde(default = "default_csv_delimiter")]
        delimiter: char,
        /// Whether the first line has the names: rows are objects, otherwise lists.
        #[serde(default = "default_true")]
        header: bool,
    },
    /// Rows split at separators, one inside the other: lists of lists.
    Delimited {
        /// Any line ending when missing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        row_separator: Option<String>,
        separators: Vec<String>,
        /// An object of the rows by their first field, instead of a list.
        #[serde(default)]
        key_by_first: bool,
    },
    FixedWidth {
        columns: Vec<FixedWidthColumn>,
    },
    Xml {
        /// Elements that are always a list, also when there is one.
        #[serde(default)]
        lists: Vec<String>,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FixedWidthColumn {
    pub name: String,
    /// Position of the first character, from 1.
    pub start: usize,
    pub length: usize,
}

fn default_csv_delimiter() -> char {
    ','
}

/// A GraphQL API that workflows call.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GraphqlEndpoint {
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "default_queue_timeout")]
    pub timeout: HumanDuration,
    /// Signs the worker in with its own account, instead of an `Authorization` header.
    #[serde(default)]
    pub oauth: Option<ClientCredentials>,
    /// A file with the schema (SDL), for the editor when the API allows no introspection.
    #[serde(default)]
    pub schema: Option<std::path::PathBuf>,
}

/// An account of the worker at an OAuth 2.0 provider (the client credentials grant).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClientCredentials {
    /// Gets the secret of the worker.
    pub token_url: SecureUrl,
    pub client_id: String,
    pub client_secret: String,
    #[serde(default)]
    pub scope: String,
}

/// An HTTP API that workflows call, with the secrets it needs.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConnection {
    /// Steps can only call addresses below this one.
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Whether a user may use `$1` (the address) for `$2` (the method): a query that
    /// steps with `run_as: user` run with the rights of the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SmtpConnection {
    /// `smtps://user:password@host:465`, or `smtp://…?tls=required` for STARTTLS.
    pub url: String,
    /// The sender, such as `Shop <orders@example.com>`.
    pub from: String,
    /// Whether a user may use `$1` (an address) for `$2` (`send`): a query that
    /// steps with `run_as: user` run with the rights of the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct S3Connection {
    pub endpoint: String,
    #[serde(default = "default_s3_region")]
    pub region: String,
    /// Not needed with `user_bucket`, unless steps run as the system.
    #[serde(default)]
    pub bucket: String,
    /// The bucket of a user: a query that steps with `run_as: user` run with the rights of the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_bucket: Option<String>,
    #[serde(default)]
    pub access_key_id: String,
    #[serde(default)]
    pub secret_access_key: String,
    /// Instead of keys: the worker shows the token of its account, and gets keys that work for an
    /// hour and only for what the step does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<S3SignIn>,
    /// `endpoint/bucket/key` instead of `bucket.endpoint/key`, as MinIO and others want.
    #[serde(default = "default_true")]
    pub path_style: bool,
    /// Whether a user may use `$1` (the key) for `$2` (the operation): a query that
    /// steps with `run_as: user` run with the rights of the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
}

/// Temporary keys from a security token service (`AssumeRoleWithWebIdentity`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct S3SignIn {
    /// The account of the worker. Its access tokens have to be JWTs that the storage trusts.
    pub oauth: ClientCredentials,
    /// The role to take, which AWS needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_arn: Option<String>,
    /// The address of the token service. It gets the token.
    pub url: SecureUrl,
    /// For steps with `run_as: user`: exchanges the token of the worker for one of the user, so
    /// that the storage decides by who the user is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_user: Option<UserToken>,
}

/// A token of the user, from the provider that they signed in with (RFC 8693, token exchange). The
/// account of the worker needs the right to impersonate them there.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UserToken {
    /// The application that exchanges tokens, when the provider wants another than the account of
    /// the worker, as ZITADEL does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub scope: String,
    /// Who the token is for; that of the worker's token when missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    /// How the provider calls the id of a user in the place of a token.
    #[serde(default = "default_user_id_type")]
    pub subject_token_type: String,
}

fn default_user_id_type() -> String {
    "urn:zitadel:params:oauth:token-type:user_id".into()
}

fn default_s3_region() -> String {
    "us-east-1".into()
}

impl TargetConfig {
    pub fn queue(&self) -> &str {
        match self {
            Self::Http { queue, .. } | Self::Sql { queue, .. } | Self::Rust { queue } => queue,
            Self::Workflow(workflow) => &workflow.queue,
        }
    }

    pub fn workflow(&self) -> Option<&WorkflowDefinition> {
        match self {
            Self::Workflow(workflow) => Some(workflow),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CatchUp {
    #[default]
    Latest,
    None,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleConfig {
    pub cron: String,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    pub target: String,
    #[serde(default = "default_payload")]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub catch_up: CatchUp,
}

fn default_timezone() -> String {
    "UTC".into()
}
fn default_payload() -> serde_json::Value {
    serde_json::Value::Object(Default::default())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BoardConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default = "default_board_listen")]
    pub listen: String,
    /// The board's address in a browser, such as `https://jobs.example.com`.
    #[serde(default)]
    pub public_url: Option<String>,
    /// Whether people can make and change workflows in the UI.
    #[serde(default = "default_true")]
    pub edit_workflows: bool,
    #[serde(default)]
    pub auth: Option<BoardAuthConfig>,
}

impl Default for BoardConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            listen: default_board_listen(),
            public_url: None,
            edit_workflows: true,
            auth: None,
        }
    }
}

fn default_board_listen() -> String {
    "127.0.0.1:8081".into()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BoardAuthConfig {
    #[serde(default)]
    pub bearer_token: Option<String>,
    #[serde(default)]
    pub trusted_header: Option<TrustedHeaderAuth>,
    #[serde(default)]
    pub oidc: Option<OidcBoardAuth>,
    /// Signing in on the board's own page with a username and a password.
    #[serde(default)]
    pub password: Option<PasswordLogin>,
    /// Signing in with an OAuth 2.0 / OpenID Connect provider.
    #[serde(default)]
    pub oauth: Option<OAuthLogin>,
    /// Signs the sessions of `password` and `oauth`. Random at each start when not set.
    #[serde(default)]
    pub session_secret: Option<String>,
    #[serde(default = "default_session_ttl")]
    pub session_ttl: HumanDuration,
}

impl Default for BoardAuthConfig {
    fn default() -> Self {
        Self {
            bearer_token: None,
            trusted_header: None,
            oidc: None,
            password: None,
            oauth: None,
            session_secret: None,
            session_ttl: default_session_ttl(),
        }
    }
}

impl BoardAuthConfig {
    /// Whether anything at all is needed to use the board.
    pub fn is_configured(&self) -> bool {
        self.bearer_token.is_some()
            || self.trusted_header.is_some()
            || self.oidc.is_some()
            || self.password.is_some()
            || self.oauth.is_some()
    }
}

fn default_session_ttl() -> HumanDuration {
    HumanDuration(Duration::from_secs(12 * 3600))
}

// The fields may be missing in YAML, as each can come from the environment; `validate` wants them.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct PasswordLogin {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct OAuthLogin {
    pub issuer: String,
    pub client_id: String,
    /// Not needed for a public client: PKCE is always used.
    pub client_secret: Option<String>,
    pub scopes: Vec<String>,
}

impl Default for OAuthLogin {
    fn default() -> Self {
        Self {
            issuer: String::new(),
            client_id: String::new(),
            client_secret: None,
            scopes: ["openid", "profile", "email"].map(String::from).to_vec(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OidcBoardAuth {
    pub issuer: String,
    #[serde(deserialize_with = "deserialize_string_or_vec")]
    pub audience: Vec<String>,
    #[serde(default)]
    pub jwks_uri: Option<SecureUrl>,
    #[serde(default = "default_leeway_seconds")]
    pub leeway_seconds: u64,
    #[serde(default)]
    pub required_claim: Option<RequiredClaim>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RequiredClaim {
    pub path: String,
    pub contains: String,
}

fn default_leeway_seconds() -> u64 {
    30
}

fn deserialize_string_or_vec<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(s) => Ok(vec![s]),
        OneOrMany::Many(v) => Ok(v),
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedHeaderAuth {
    pub name: String,
    #[serde(default)]
    pub allowed_values: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    /// `service.name` of what is exported. Unset: `OTEL_SERVICE_NAME`, else `graphpg-worker`.
    #[serde(default)]
    pub service_name: Option<String>,
    #[serde(default)]
    pub logs: LogsConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
    #[serde(default)]
    pub traces: TracesConfig,
    #[serde(default)]
    pub otlp: OtlpConfig,
}

impl TelemetryConfig {
    pub fn resolved_service_name(&self) -> String {
        self.service_name
            .clone()
            .or_else(|| std::env::var("OTEL_SERVICE_NAME").ok())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "graphpg-worker".into())
    }
}

/// One trace for each run of a job, with a span for each step.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TracesConfig {
    /// Share of runs whose trace is recorded, from 0 to 1.
    #[serde(default = "default_sample_ratio")]
    pub sample_ratio: f64,
    /// Where people look at a trace, with `{trace_id}` in it: the board links to it.
    #[serde(default)]
    pub url: Option<String>,
}

impl Default for TracesConfig {
    fn default() -> Self {
        Self {
            sample_ratio: default_sample_ratio(),
            url: None,
        }
    }
}

fn default_sample_ratio() -> f64 {
    1.0
}

/// OpenTelemetry export over OTLP/HTTP (protobuf), with the settings that graphpg has.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OtlpConfig {
    /// Base URL, like `http://localhost:4318`. Unset: `OTEL_EXPORTER_OTLP_ENDPOINT`, else no export.
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub traces: bool,
    #[serde(default = "default_true")]
    pub metrics: bool,
    #[serde(default = "default_true")]
    pub logs: bool,
    /// How often metrics are pushed.
    #[serde(default = "default_export_interval")]
    pub interval: HumanDuration,
}

impl Default for OtlpConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            headers: BTreeMap::new(),
            traces: true,
            metrics: true,
            logs: true,
            interval: default_export_interval(),
        }
    }
}

fn default_export_interval() -> HumanDuration {
    HumanDuration(Duration::from_secs(60))
}

impl OtlpConfig {
    pub fn resolved_endpoint(&self) -> Option<String> {
        self.endpoint
            .clone()
            .filter(|endpoint| !endpoint.is_empty())
            .or_else(|| std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").ok())
            .filter(|endpoint| !endpoint.is_empty())
            .map(|endpoint| endpoint.trim_end_matches('/').to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LogsConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default)]
    pub format: LogFormat,
    #[serde(default)]
    pub store: LogStoreConfig,
}

/// The copy of the logs in PostgreSQL, which the board shows for all processes. Short-term only.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LogStoreConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_log_retention")]
    pub retention: HumanDuration,
    /// Size of the table on disk over which the oldest hours are dropped.
    #[serde(default = "default_log_max_size_mb")]
    pub max_size_mb: u32,
}

impl Default for LogStoreConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retention: default_log_retention(),
            max_size_mb: default_log_max_size_mb(),
        }
    }
}

fn default_log_retention() -> HumanDuration {
    HumanDuration(Duration::from_secs(7 * 86_400))
}
fn default_log_max_size_mb() -> u32 {
    500
}

impl Default for LogsConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            format: LogFormat::Text,
            store: LogStoreConfig::default(),
        }
    }
}

fn default_log_level() -> String {
    "info".into()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    #[serde(default = "default_metrics_enabled")]
    pub enabled: bool,
    #[serde(default = "default_metrics_path")]
    pub path: String,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: default_metrics_enabled(),
            path: default_metrics_path(),
        }
    }
}

fn default_metrics_enabled() -> bool {
    true
}
fn default_metrics_path() -> String {
    "/metrics".into()
}

impl WorkerConfig {
    pub fn board_enabled(&self, mode: Mode) -> bool {
        match self.worker.role {
            Role::All => self.board.enabled.unwrap_or(mode == Mode::Dev),
            Role::Board => true,
            Role::Worker => false,
        }
    }

    /// Checks what depends on how the process is started (`--mode`, `--role`): a board that is
    /// wanted and turned off, and a production board anyone could use.
    pub fn validate_start(&self, mode: Mode) -> Result<(), String> {
        if self.worker.role == Role::Board && self.board.enabled == Some(false) {
            return Err("role `board` serves only the board, but board.enabled is false".into());
        }
        let has_auth = self
            .board
            .auth
            .as_ref()
            .is_some_and(BoardAuthConfig::is_configured);
        if mode == Mode::Prod && self.board_enabled(mode) && !has_auth {
            return Err(
                "the board needs a login in --mode prod: set BOARD_USERNAME and BOARD_PASSWORD, \
                 or configure board.auth (password, oauth, bearer_token, trusted_header or oidc)"
                    .into(),
            );
        }
        Ok(())
    }

    /// Returns configured queues, falling back to a single `"default"` queue when none are listed.
    pub fn effective_queues(&self) -> BTreeMap<String, QueueConfig> {
        if self.worker.queues.is_empty() {
            let mut map = BTreeMap::new();
            map.insert("default".to_string(), QueueConfig::default());
            map
        } else {
            self.worker.queues.clone()
        }
    }

    /// What is wrong with a workflow; `is_target` knows the targets that jobs can be added for.
    pub fn check_workflow(
        &self,
        workflow: &WorkflowDefinition,
        is_target: impl Fn(&str) -> bool,
    ) -> Vec<Problem> {
        let mut problems = Vec::new();
        let mut fail = |step: Option<&str>, field: &str, message: String| {
            problems.push(Problem {
                step: step.map(str::to_string),
                field: Some(field.to_string()).filter(|field| !field.is_empty()),
                message,
            });
        };
        if !self.effective_queues().contains_key(&workflow.queue) {
            let message = format!("`{}` is not configured in worker.queues", workflow.queue);
            fail(None, "queue", message);
        }
        if let Some(schedule) = &workflow.schedule {
            for (field, message) in schedule_problems(&schedule.cron, &schedule.timezone) {
                fail(None, &format!("schedule.{field}"), message);
            }
            let user_step =
                |step: &StepConfig| step.run_as.unwrap_or(workflow.run_as) == RunAs::User;
            if workflow.steps.iter().any(user_step) {
                let message = "starts runs without a user, which steps with `run_as: user` need";
                fail(None, "schedule", message.into());
            }
            if let Err(err) = workflow.payload(schedule.payload.clone()) {
                fail(None, "schedule.payload", err);
            }
        }
        if let Some(change) = &workflow.on_change {
            if self.worker.install == InstallMode::Manual {
                let message = "needs `worker.install: auto`, which makes the triggers";
                fail(None, "on_change", message.into());
            }
            if change.operations.is_empty() {
                fail(None, "on_change.operations", "name at least one".into());
            }
            if !change.columns.is_empty() && !change.operations.contains(&Operation::Update) {
                let message = "are for updates, which do not start this workflow";
                fail(None, "on_change.columns", message.into());
            }
            if !workflow.inputs.is_empty() {
                let message = "a workflow that changes start gets the change, not inputs";
                fail(None, "inputs", message.into());
            }
        }
        let mut names = std::collections::HashSet::new();
        for input in &workflow.inputs {
            if input.name.is_empty() || !names.insert(&input.name) {
                let message = "the inputs need names, each once".into();
                fail(None, "inputs", message);
            }
        }
        if workflow.steps.is_empty() {
            fail(None, "steps", "cannot be empty".into());
        }

        let mut names = std::collections::HashSet::new();
        for config in &workflow.steps {
            let mut fail = |field: &str, message: String| fail(Some(&config.name), field, message);
            if !is_valid_pg_ident(&config.name) {
                fail("name", "use letters, digits and `_`".into());
            }
            if !names.insert(&config.name) {
                fail("name", "is there twice".into());
            }
            if let Err((field, message)) = Step::new(config) {
                fail(field, message);
            }
            self.check_action(&config.action, &is_target, &mut fail);
            if config.run_as.unwrap_or(workflow.run_as) == RunAs::User {
                self.check_user_step(&config.action, &mut fail);
            }
        }
        match workflow.needs() {
            Err(problem) => problems.push(problem),
            Ok(needs) => {
                // Take away what can run until nothing is left, or only circles
                let mut left: Vec<usize> = (0..needs.len()).collect();
                loop {
                    let before = left.len();
                    let blocked = left.clone();
                    left.retain(|&n| needs[n].iter().any(|(need, _)| blocked.contains(need)));
                    if left.len() == before {
                        break;
                    }
                }
                if let Some(&n) = left.first() {
                    problems.push(Problem {
                        step: Some(workflow.steps[n].name.clone()),
                        field: Some("needs".into()),
                        message: "the steps wait for each other in a circle".into(),
                    });
                }
            }
        }
        problems
    }

    /// What a step needs so that it can have the rights of a user.
    fn check_user_step(&self, action: &StepAction, fail: &mut impl FnMut(&str, String)) {
        let worker = &self.worker;
        let (kind, access) = match action {
            StepAction::Sql { role: Some(_), .. } => {
                fail("role", "is that of the user, with `run_as: user`".into());
                return;
            }
            StepAction::Http {
                connection: None, ..
            } => {
                let message = "needs a `connection` with an `access` query, or `run_as: system`";
                fail("run_as", message.into());
                return;
            }
            StepAction::Http {
                connection: Some(name),
                ..
            } => ("http", worker.http.get(name).map(|c| &c.access)),
            StepAction::Email {
                connection: name, ..
            } => {
                let found = connection(&worker.smtp, "smtp", name.as_deref());
                ("smtp", found.ok().map(|c| &c.access))
            }
            StepAction::S3 {
                connection: name, ..
            } => {
                let found = connection(&worker.s3, "s3", name.as_deref());
                ("s3", found.ok().map(|c| &c.access))
            }
            StepAction::Rust { .. } => {
                let message = "a function has the rights of the worker: set `run_as: system`";
                fail("run_as", message.into());
                return;
            }
            _ => return,
        };
        if let Some(None) = access {
            let message = format!(
                "needs an `access` query at its connection in worker.{kind}, or `run_as: system`"
            );
            fail("run_as", message);
        }
    }

    fn check_action(
        &self,
        action: &StepAction,
        is_target: impl Fn(&str) -> bool,
        fail: &mut impl FnMut(&str, String),
    ) {
        let worker = &self.worker;
        match action {
            StepAction::Parse { format, .. } => match format {
                ParseFormat::Csv { delimiter, .. } if !delimiter.is_ascii() => {
                    fail("format.delimiter", "must be an ASCII character".into());
                }
                ParseFormat::Delimited {
                    separators,
                    row_separator,
                    ..
                } if separators.is_empty()
                    || separators.iter().chain(row_separator).any(String::is_empty) =>
                {
                    let message = "must have values, none of them empty".into();
                    fail("format.separators", message);
                }
                ParseFormat::FixedWidth { columns }
                    if columns.is_empty()
                        || columns.iter().any(|c| c.start == 0 || c.length == 0) =>
                {
                    let message = "must have columns with start and length from 1".into();
                    fail("format.columns", message);
                }
                _ => {}
            },
            StepAction::Graphql {
                endpoint, query, ..
            } => {
                if let Err(err) = connection(&worker.graphql, "graphql", endpoint.as_deref()) {
                    fail("endpoint", err);
                }
                if query.trim().is_empty() {
                    fail("query", "cannot be empty".into());
                }
            }
            StepAction::Http {
                url,
                link: Some(_),
                connection,
                ..
            } => {
                if !url.is_empty() || connection.is_some() {
                    let message = "cannot be set along with `url` or `connection`".into();
                    fail("link", message);
                }
            }
            StepAction::Http {
                url,
                connection: Some(name),
                ..
            } => match worker.http.get(name) {
                None => fail(
                    "connection",
                    format!("`{name}` is not defined in worker.http"),
                ),
                Some(base) => {
                    if let Err(err) = below(&base.url, url) {
                        fail("url", err);
                    }
                }
            },
            StepAction::Http { url, .. } => {
                let host = url
                    .split_once("://")
                    .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(rest));
                if !is_http_url(url) || host.is_none_or(|host| host.contains(['{', '}'])) {
                    let message = "must start with http:// or https:// and a fixed host".into();
                    fail("url", message);
                }
            }
            StepAction::Sql {
                statement, role, ..
            } => {
                if statement.trim().is_empty() {
                    fail("statement", "cannot be empty".into());
                }
                if role.as_deref().is_some_and(|r| !is_valid_pg_ident(r)) {
                    fail("role", "is not a valid PostgreSQL identifier".into());
                }
            }
            StepAction::Enqueue { target, .. } => {
                if !is_target(target) {
                    fail(
                        "target",
                        format!("`{target}` is neither a target nor a workflow"),
                    );
                }
            }
            StepAction::Email {
                connection: name,
                text,
                html,
                ..
            } => {
                if let Err(err) = connection(&worker.smtp, "smtp", name.as_deref()) {
                    fail("connection", err);
                }
                if text.is_none() && html.is_none() {
                    fail("text", "an email needs `text` or `html`".into());
                }
            }
            StepAction::S3 {
                connection: name,
                operation,
                content,
                expires,
                query,
                table,
                statement,
                params,
                ..
            } => {
                let found = connection(&worker.s3, "s3", name.as_deref());
                let signs_in = found.as_ref().is_ok_and(|c| c.sign_in.is_some());
                if let Err(err) = found {
                    fail("connection", err);
                }
                let (export, import) = (
                    *operation == S3Operation::Export,
                    *operation == S3Operation::Import,
                );
                if export != query.is_some() {
                    fail("query", "belongs to `export`, which needs it".into());
                }
                if import != (table.is_some() != statement.is_some()) {
                    let message =
                        "`import` needs either `table` or `statement`, and others neither";
                    fail("table", message.into());
                }
                if params.is_some() && query.is_none() && statement.is_none() {
                    fail("params", "is for `query` or `statement`".into());
                }
                // The keys that sign the link do not live longer
                if signs_in && expires.is_some_and(|e| e.0 > Duration::from_secs(12 * 3600)) {
                    fail("expires", "can be up to 12h with `sign_in`".into());
                }
                if *operation == S3Operation::Put && content.is_none() {
                    fail("content", "`put` needs what to store".into());
                }
                // The longest time that S3 signs a link for
                if expires.is_some_and(|e| {
                    !(Duration::from_secs(1)..=Duration::from_secs(7 * 24 * 3600)).contains(&e.0)
                }) {
                    fail("expires", "must be between 1s and 7d".into());
                }
            }
            StepAction::Rust { function, .. } => {
                if function.is_empty() {
                    fail("function", "is empty".into());
                }
            }
            StepAction::Delay { duration, until } => {
                if duration.is_some() == until.is_some() {
                    fail("for", "set either `for` or `until`".into());
                }
                if duration.is_some_and(|d| d.0 > MAX_WAIT) {
                    fail("for", "can be up to 366d".into());
                }
            }
            StepAction::Wait { timeout, .. } => {
                if timeout.0.is_zero() || timeout.0 > MAX_WAIT {
                    fail("timeout", "must be between 1s and 366d".into());
                }
            }
            StepAction::Map { .. } | StepAction::If { .. } => {}
        }
    }

    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.database.pool_size == 0 {
            errors.push("database.pool_size must be greater than 0".into());
        }
        if !is_valid_pg_ident(&self.worker.schema) {
            errors.push(format!(
                "worker.schema `{}` must match [a-zA-Z_][a-zA-Z0-9_]* (max 63 chars)",
                self.worker.schema
            ));
        }
        if self.worker.batch_size == Some(0) {
            errors.push("worker.batch_size must be greater than 0".into());
        }
        if self.worker.missed_heartbeats == 0 {
            errors.push("worker.missed_heartbeats must be greater than 0".into());
        }
        if self.worker.poll_interval.0.is_zero() {
            errors.push("worker.poll_interval must be greater than 0".into());
        }
        if self.worker.unknown_target_snooze.0.is_zero() {
            errors.push("worker.unknown_target_snooze must be greater than 0".into());
        }
        if self.worker.pause_recheck_interval.0.is_zero() {
            errors.push("worker.pause_recheck_interval must be greater than 0".into());
        }
        if self.worker.retention.completed.0.is_zero()
            || self.worker.retention.dead.0.is_zero()
            || self.worker.retention.interval.0.is_zero()
        {
            errors.push("worker.retention durations must be greater than 0".into());
        }

        if let Err(err) = Sealer::new(self.worker.encryption.as_ref()) {
            errors.push(err);
        }

        let queues = self.effective_queues();
        for (name, q) in &queues {
            if name.trim().is_empty() {
                errors.push("queue name cannot be empty".into());
            }
            if q.concurrency == 0 {
                errors.push(format!("worker.queues.{name}.concurrency must be > 0"));
            }
            let retry = q.effective_retry();
            if retry.max_attempts < 1 {
                errors.push(format!(
                    "worker.queues.{name}.retry.max_attempts must be >= 1"
                ));
            }
            if retry.backoff.0.is_zero() {
                errors.push(format!("worker.queues.{name}.retry.backoff must be > 0"));
            }
            if retry.max_backoff.0 < retry.backoff.0 {
                errors.push(format!(
                    "worker.queues.{name}.retry.max_backoff must be >= backoff"
                ));
            }
            if q.batch_size == Some(0) {
                errors.push(format!("worker.queues.{name}.batch_size must be > 0"));
            }
            if let Some(rl) = &q.rate_limit {
                if rl.max == 0 || rl.per.0.is_zero() {
                    errors.push(format!(
                        "worker.queues.{name}.rate_limit must have max > 0 and per > 0"
                    ));
                }
            }
        }

        for (name, target) in &self.worker.targets {
            if !queues.contains_key(target.queue()) {
                errors.push(format!(
                    "worker.targets.{name}.queue `{}` is not configured in worker.queues",
                    target.queue()
                ));
            }
            match target {
                TargetConfig::Http { url, .. } => {
                    if !url.starts_with("http://") && !url.starts_with("https://") {
                        errors.push(format!(
                            "worker.targets.{name}.url `{url}` must start with http:// or https://"
                        ));
                    }
                }
                TargetConfig::Sql {
                    role, statement, ..
                } => {
                    if let Some(r) = role {
                        if !is_valid_pg_ident(r) {
                            errors.push(format!(
                                "worker.targets.{name}.role `{r}` is not a valid PostgreSQL identifier"
                            ));
                        }
                    }
                    if statement.trim().is_empty() {
                        errors.push(format!("worker.targets.{name}.statement cannot be empty"));
                    }
                }
                TargetConfig::Rust { .. } => {}
                TargetConfig::Workflow(workflow) => {
                    let is_target = |target: &str| self.worker.targets.contains_key(target);
                    errors.extend(
                        self.check_workflow(workflow, is_target)
                            .iter()
                            .filter(|problem| problem.field.as_deref() != Some("queue"))
                            .map(|problem| format!("worker.targets.{name}.{problem}")),
                    );
                }
            }
        }

        for (name, endpoint) in &self.worker.graphql {
            if !is_http_url(&endpoint.url) {
                errors.push(format!(
                    "worker.graphql.{name}.url `{}` must start with http:// or https://",
                    endpoint.url
                ));
            }
        }

        for (name, connection) in &self.worker.http {
            let url = &connection.url;
            if !is_http_url(url) || url.contains(['?', '#', '{']) {
                errors.push(format!(
                    "worker.http.{name}.url must start with http:// or https://, without a query"
                ));
            }
        }
        for (name, connection) in &self.worker.s3 {
            if !is_http_url(&connection.endpoint) {
                errors.push(format!(
                    "worker.s3.{name}.endpoint must start with http:// or https://"
                ));
            }
            if connection.bucket.is_empty() && connection.user_bucket.is_none() {
                errors.push(format!("worker.s3.{name} needs a bucket"));
            }
            let as_user = connection.sign_in.as_ref().and_then(|s| s.as_user.as_ref());
            if as_user.is_some_and(|u| u.client_id.is_some() != u.client_secret.is_some()) {
                errors.push(format!(
                    "worker.s3.{name}.sign_in.as_user needs both client_id and client_secret, or neither"
                ));
            }
            let keys = [&connection.access_key_id, &connection.secret_access_key];
            let right = match connection.sign_in {
                Some(_) => keys.iter().all(|key| key.is_empty()),
                None => !keys.iter().any(|key| key.is_empty()),
            };
            if !right {
                errors.push(format!(
                    "worker.s3.{name} needs either access_key_id and secret_access_key, or sign_in"
                ));
            }
        }
        for (name, connection) in &self.worker.smtp {
            if let Err(err) = crate::mail::check(connection) {
                errors.push(format!("worker.smtp.{name}{err}"));
            }
        }

        for (name, schedule) in &self.worker.schedules {
            if !self.worker.targets.contains_key(&schedule.target) {
                errors.push(format!(
                    "worker.schedules.{name}.target `{}` is not defined in worker.targets",
                    schedule.target
                ));
            }
            for (field, message) in schedule_problems(&schedule.cron, &schedule.timezone) {
                errors.push(format!("worker.schedules.{name}.{field} {message}"));
            }
        }

        if let Some(url) = &self.board.public_url {
            if SecureUrl::parse(url).is_err() || url.contains(['?', '#']) {
                errors.push(format!(
                    "board.public_url `{url}` must be an https:// address (except localhost/127.0.0.1)"
                ));
            }
        }

        if let Some(auth) = &self.board.auth {
            if let Some(login) = &auth.password {
                if login.username.is_empty() || login.password.is_empty() {
                    errors.push(
                        "board.auth.password needs a username and a password (BOARD_USERNAME, BOARD_PASSWORD)"
                            .into(),
                    );
                }
                if login.username.contains(':') {
                    errors.push("board.auth.password.username cannot contain `:`".into());
                }
            }
            if let Some(oauth) = &auth.oauth {
                if oauth.issuer.is_empty() || oauth.client_id.is_empty() {
                    errors.push(
                        "board.auth.oauth needs an issuer and a client_id (BOARD_OAUTH_ISSUER, BOARD_OAUTH_CLIENT_ID)"
                            .into(),
                    );
                } else if SecureUrl::parse(&oauth.issuer).is_err() {
                    errors.push(format!(
                        "board.auth.oauth.issuer `{}` must use https:// (except localhost/127.0.0.1)",
                        oauth.issuer
                    ));
                }
                if self.board.public_url.is_none() {
                    errors.push(
                        "board.auth.oauth needs board.public_url (BOARD_PUBLIC_URL), the address the provider sends people back to"
                            .into(),
                    );
                }
                if !oauth.scopes.iter().any(|scope| scope == "openid") {
                    errors.push("board.auth.oauth.scopes must contain `openid`".into());
                }
            }
            if auth.session_secret.as_ref().is_some_and(|s| s.len() < 32) {
                errors.push(
                    "board.auth.session_secret must have at least 32 characters (`openssl rand -hex 32`)"
                        .into(),
                );
            }
            if auth.session_ttl.0 < Duration::from_secs(60) {
                errors.push("board.auth.session_ttl must be at least 1m".into());
            }
            if let Some(token) = &auth.bearer_token {
                if token.trim().is_empty() {
                    errors.push("board.auth.bearer_token cannot be empty".into());
                }
            }
            if let Some(hdr) = &auth.trusted_header {
                if hdr.name.trim().is_empty() {
                    errors.push("board.auth.trusted_header.name cannot be empty".into());
                }
            }
            if let Some(oidc) = &auth.oidc {
                if SecureUrl::parse(&oidc.issuer).is_err() {
                    errors.push(format!(
                        "board.auth.oidc.issuer `{}` must use https:// (except localhost/127.0.0.1)",
                        oidc.issuer
                    ));
                }
                if oidc.audience.is_empty() || oidc.audience.iter().any(|a| a.trim().is_empty()) {
                    errors.push("board.auth.oidc.audience must contain at least one value".into());
                }
                if let Some(req) = &oidc.required_claim {
                    if req.path.trim().is_empty() || req.contains.trim().is_empty() {
                        errors.push(
                            "board.auth.oidc.required_claim.path and contains cannot be empty"
                                .into(),
                        );
                    }
                }
            }
        }

        for (name, source) in &self.worker.changes.context {
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                errors.push(format!(
                    "worker.changes.context: `{name}` has to be of letters, digits and `_`"
                ));
            }
            if !is_context_source(source) {
                errors.push(format!(
                    "worker.changes.context.{name}: `{source}` is none of user, role, login, \
                     request_id, trace_id, transaction_id, jwt.<claim> and setting.<name.of_setting>"
                ));
            }
        }

        let store = &self.telemetry.logs.store;
        let hours = store.retention.0.as_secs() / 3600;
        if !(1..=30 * 24).contains(&hours) {
            errors.push("telemetry.logs.store.retention must be between 1h and 30d".into());
        }
        if store.max_size_mb < 10 {
            errors.push("telemetry.logs.store.max_size_mb must be at least 10".into());
        }

        if !self.telemetry.metrics.path.starts_with('/') {
            errors.push("telemetry.metrics.path must start with '/'".into());
        }
        let is_url = |url: &str| url.starts_with("http://") || url.starts_with("https://");
        let traces = &self.telemetry.traces;
        if !(0.0..=1.0).contains(&traces.sample_ratio) {
            errors.push("telemetry.traces.sample_ratio must be between 0 and 1".into());
        }
        if let Some(url) = &traces.url {
            if !is_url(url) || !url.contains("{trace_id}") {
                errors.push(
                    "telemetry.traces.url must be an http:// or https:// URL with {trace_id}"
                        .into(),
                );
            }
        }
        let otlp = &self.telemetry.otlp;
        if otlp
            .endpoint
            .as_deref()
            .is_some_and(|e| !e.is_empty() && !is_url(e))
        {
            errors.push("telemetry.otlp.endpoint must be an http:// or https:// URL".into());
        }
        if otlp.interval.0.is_zero() {
            errors.push("telemetry.otlp.interval must be longer than 0".into());
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Normalizes 5-field cron expressions and `@hourly`/`@daily`/etc. aliases into 6-field `cron` syntax.
fn schedule_problems(cron: &str, timezone: &str) -> Vec<(&'static str, String)> {
    let mut problems = Vec::new();
    if let Err(err) = Schedule::from_str(&normalize_cron(cron)) {
        problems.push(("cron", format!("`{cron}` is invalid: {err}")));
    }
    if Tz::from_str(timezone).is_err() {
        let message = format!("`{timezone}` is not a valid IANA timezone");
        problems.push(("timezone", message));
    }
    problems
}

/// The address `path` has below `base`, which it cannot leave: its headers can be secret.
pub fn below(base: &str, path: &str) -> Result<String, String> {
    let path = path.trim_start_matches('/');
    let plain = path.split(['?', '#']).next().unwrap_or_default();
    let leaves = |part: &str| {
        let part = part.to_ascii_lowercase().replace("%2e", ".");
        part == "." || part == ".."
    };
    if plain.contains([':', '\\']) || plain.split('/').any(leaves) {
        return Err("must be a path below the address of the connection".into());
    }
    Ok(format!("{}/{path}", base.trim_end_matches('/')))
}

pub fn normalize_cron(expr: &str) -> String {
    let trimmed = expr.trim();
    match trimmed {
        "@yearly" | "@annually" => "0 0 0 1 1 *".into(),
        "@monthly" => "0 0 0 1 * *".into(),
        "@weekly" => "0 0 0 * * 0".into(),
        "@daily" | "@midnight" => "0 0 0 * * *".into(),
        "@hourly" => "0 0 * * * *".into(),
        other => {
            let fields = other.split_whitespace().count();
            if fields == 5 {
                format!("0 {other}")
            } else {
                other.to_string()
            }
        }
    }
}

pub(crate) fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

pub fn is_valid_pg_ident(ident: &str) -> bool {
    let bytes = ident.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

/// Expands `${VAR}` and `${VAR:-default}` references inside non-comment YAML lines using `lookup`.
pub fn expand_env_with<F>(raw: &str, lookup: F) -> Result<String, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(raw.len());
    for line in raw.split_inclusive('\n') {
        if line.trim_start().starts_with('#') {
            out.push_str(line);
            continue;
        }
        let mut rest = line;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                return Err(ConfigError::Invalid(
                    "unterminated `${...}` in config".into(),
                ));
            };
            let expr = &after[..end];
            let value = if let Some((var, default)) = expr.split_once(":-") {
                lookup(var)
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| default.to_string())
            } else {
                lookup(expr).ok_or_else(|| {
                    ConfigError::Invalid(format!("environment variable `{expr}` is not set"))
                })?
            };
            out.push_str(&value);
            rest = &after[end + 1..];
        }
        out.push_str(rest);
    }
    Ok(out)
}

fn reject_database_url(raw_yaml: &str) -> Result<(), ConfigError> {
    let doc: serde_yaml::Value = serde_yaml::from_str(raw_yaml)?;
    if let Some(db) = doc.get("database") {
        if db.get("url").is_some() {
            return Err(ConfigError::Invalid(
                "database.url is not a config key: the connection string is a secret, set DATABASE_URL".into(),
            ));
        }
    }
    Ok(())
}

/// Applies the `BOARD_*` variables, which win over the file. Unlike `${VAR}` in the file, their
/// values may hold any character, as they never pass through YAML. Empty ones count as not set.
fn apply_board_env(board: &mut BoardConfig, lookup: impl Fn(&str) -> Option<String>) {
    let var = |name: &str| lookup(name).filter(|value| !value.is_empty());
    if let Some(url) = var("BOARD_PUBLIC_URL") {
        board.public_url = Some(url);
    }

    let (username, password) = (var("BOARD_USERNAME"), var("BOARD_PASSWORD"));
    if username.is_some() || password.is_some() {
        let login = board
            .auth
            .get_or_insert_default()
            .password
            .get_or_insert_default();
        login.username = username.unwrap_or(std::mem::take(&mut login.username));
        login.password = password.unwrap_or(std::mem::take(&mut login.password));
    }

    let (issuer, client_id) = (var("BOARD_OAUTH_ISSUER"), var("BOARD_OAUTH_CLIENT_ID"));
    let client_secret = var("BOARD_OAUTH_CLIENT_SECRET");
    if issuer.is_some() || client_id.is_some() || client_secret.is_some() {
        let oauth = board
            .auth
            .get_or_insert_default()
            .oauth
            .get_or_insert_default();
        oauth.issuer = issuer.unwrap_or(std::mem::take(&mut oauth.issuer));
        oauth.client_id = client_id.unwrap_or(std::mem::take(&mut oauth.client_id));
        oauth.client_secret = client_secret.or(oauth.client_secret.take());
    }

    if let Some(secret) = var("BOARD_SESSION_SECRET") {
        board.auth.get_or_insert_default().session_secret = Some(secret);
    }
}

pub fn load_from_str(raw: &str) -> Result<WorkerConfig, ConfigError> {
    load_from_str_with_env(raw, |k| std::env::var(k).ok())
}

pub fn load_from_str_with_env<F>(raw: &str, lookup: F) -> Result<WorkerConfig, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let expanded = expand_env_with(raw, &lookup)?;
    reject_database_url(&expanded)?;
    let mut cfg: WorkerConfig = serde_yaml::from_str(&expanded)?;
    apply_board_env(&mut cfg.board, lookup);
    cfg.validate()
        .map_err(|errs| ConfigError::Invalid(errs.join("; ")))?;
    Ok(cfg)
}

pub fn load_from_path(path: Option<&Path>) -> Result<WorkerConfig, ConfigError> {
    match path {
        Some(p) => {
            let content = std::fs::read_to_string(p)?;
            load_from_str(&content)
        }
        None => {
            let default_path = Path::new("graphpg-worker.yaml");
            if default_path.exists() {
                let content = std::fs::read_to_string(default_path)?;
                load_from_str(&content)
            } else {
                load_from_str("{}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_database_url_in_yaml() {
        let yaml = r#"
database:
  url: postgres://localhost/test
"#;
        let err = load_from_str(yaml).unwrap_err().to_string();
        assert!(err.contains("DATABASE_URL"), "{err}");
    }

    #[test]
    fn the_secret_of_the_worker_is_only_sent_encrypted() {
        let load = |token_url: &str| {
            load_from_str(&format!(
                "worker: {{ graphql: {{ api: {{ url: 'http://graphpg:4000/graphql', oauth: {{ token_url: '{token_url}', client_id: w, client_secret: s }} }} }} }}"
            ))
        };
        for url in [
            "https://idp.example.com/token",
            "http://localhost:8080/token",
        ] {
            assert!(load(url).is_ok(), "{url}");
        }
        for url in ["http://idp.example.com/token", "idp.example.com/token"] {
            let err = load(url).unwrap_err().to_string();
            assert!(
                err.contains("graphql.api.oauth: the address must use https://"),
                "{err}"
            );
        }
    }

    #[test]
    fn workflows_are_checked() {
        let load = |step: &str| {
            let yaml = format!(
                "worker:\n  graphql: {{ api: {{ url: 'http://graphpg:8080/graphql' }} }}\n  targets:\n    w:\n      kind: workflow\n      queue: default\n      steps:\n        - {step}\n"
            );
            load_from_str(&yaml).map_err(|err| err.to_string())
        };
        for good in [
            "{ name: a, kind: map, expression: '.payload', when: '.payload.x' }",
            "{ name: a, kind: parse, from: '.payload', format: { type: csv, delimiter: ';' } }",
            "{ name: a, kind: parse, from: '.payload', format: { type: json } }",
            "{ name: a, kind: graphql, query: '{ a }' }",
            "{ name: a, kind: http, method: GET, url: 'https://api.test/{id}', params: '{id: 1}' }",
            "{ name: a, kind: sql, statement: 'SELECT 1', rows: true }",
            "{ name: a, kind: enqueue, target: w, payloads: '[]' }",
        ] {
            let config = load(good).unwrap_or_else(|err| panic!("{good}: {err}"));
            assert_eq!(config.worker.targets["w"].queue(), "default");
        }
        for (bad, message) in [
            ("{ name: a, kind: map, expression: '.payload |' }", "jq"),
            ("{ name: a, kind: map, expression: 'nope' }", "nope"),
            ("{ name: a, kind: map, expression: '.', when: 'nope' }", "when"),
            ("{ name: a, kind: map, expression: '.', extra: 1 }", "extra"),
            ("{ name: a-b, kind: map, expression: '.' }", "name"),
            ("{ name: a, kind: graphql, endpoint: other, query: '{ a }' }", "other"),
            ("{ name: a, kind: http, url: 'https://{host}/' }", "host"),
            ("{ name: a, kind: enqueue, target: x, payloads: '[]' }", "`x`"),
            (
                "{ name: a, kind: parse, from: '.', format: { type: delimited, separators: [''] } }",
                "separators",
            ),
            (
                "{ name: a, kind: map, expression: '.' }\n        - { name: a, kind: map, expression: '.' }",
                "twice",
            ),
        ] {
            let err = load(bad).unwrap_err();
            assert!(err.contains(message), "{bad}: {err}");
        }
    }

    #[test]
    fn the_context_of_changes_is_checked() {
        let load = |context: &str| {
            load_from_str(&format!(
                "worker: {{ changes: {{ context: {{ {context} }} }} }}"
            ))
            .map_err(|err| err.to_string())
        };
        for good in [
            "",
            "user: jwt.sub, clinic: jwt.org.id",
            "app: setting.application_name, a: setting.my.name",
        ] {
            assert!(load(good).is_ok(), "{good}: {:?}", load(good));
        }
        for bad in [
            "a: sub",
            "a: jwt.",
            "a: setting.data_directory",
            "'a b': user",
        ] {
            assert!(load(bad).unwrap_err().contains("changes.context"), "{bad}");
        }
        let defaults = WorkerConfig::default().worker.changes.context;
        assert_eq!(defaults["requestId"], "request_id");
    }

    #[test]
    fn log_store_has_limits() {
        let load =
            |store: &str| load_from_str(&format!("telemetry: {{ logs: {{ store: {store} }} }}"));
        let store = load("{ retention: 12h }").unwrap().telemetry.logs.store;
        assert!(store.enabled);
        assert_eq!(store.max_size_mb, 500);
        for bad in [
            "{ retention: 5m }",
            "{ retention: 90d }",
            "{ max_size_mb: 1 }",
        ] {
            assert!(load(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn board_login_comes_from_the_environment() {
        let load = |yaml: &str, env: &[(&str, &str)]| {
            load_from_str_with_env(yaml, |name| {
                let found = env.iter().find(|(key, _)| *key == name)?;
                Some(found.1.to_string())
            })
        };
        let user = ("BOARD_USERNAME", "ops");
        // Characters that would break YAML are fine
        let cfg = load("{}", &[user, ("BOARD_PASSWORD", "a: #\"'${x}")]).unwrap();
        let login = cfg.board.auth.as_ref().unwrap().password.as_ref().unwrap();
        assert_eq!(
            (login.username.as_str(), login.password.as_str()),
            ("ops", "a: #\"'${x}")
        );
        let board = "worker: { role: board }";
        assert!(load(board, &[])
            .unwrap()
            .validate_start(Mode::Prod)
            .is_err());
        let both = [user, ("BOARD_PASSWORD", "p")];
        assert!(load(board, &both)
            .unwrap()
            .validate_start(Mode::Prod)
            .is_ok());
        // Half a login is a mistake, not an open board
        for half in [
            user,
            ("BOARD_PASSWORD", "p"),
            ("BOARD_OAUTH_CLIENT_ID", "c"),
        ] {
            assert!(load("{}", &[half]).is_err(), "{half:?}");
        }
        assert!(load("{}", &[user, ("BOARD_PASSWORD", "")]).is_err());

        let oauth = [
            ("BOARD_OAUTH_ISSUER", "https://auth.example.com"),
            ("BOARD_OAUTH_CLIENT_ID", "c"),
        ];
        let err = load("{}", &oauth).unwrap_err().to_string();
        assert!(err.contains("BOARD_PUBLIC_URL"), "{err}");
        let url = "board: { public_url: https://jobs.example.com/x }";
        let auth = load(url, &oauth).unwrap().board.auth.unwrap();
        assert_eq!(auth.oauth.unwrap().scopes[0], "openid");
        let short = "board: { auth: { session_secret: short } }";
        assert!(load(short, &[]).is_err());
    }

    #[test]
    fn role_decides_who_serves_the_board() {
        let load = |yaml: &str| load_from_str_with_env(yaml, |_| None).unwrap();
        let all = load("worker: { role: all }");
        assert_eq!(all.worker.role, WorkerConfig::default().worker.role);
        assert!(all.board_enabled(Mode::Dev) && !all.board_enabled(Mode::Prod));
        let board = load("worker: { role: board }");
        assert!(board.board_enabled(Mode::Prod) && !board.worker.role.runs_jobs());
        // A shared config can enable the board: the worker role still does not serve it
        let worker = load("worker: { role: worker }\nboard: { enabled: true }");
        assert!(!worker.board_enabled(Mode::Dev) && worker.worker.role.runs_jobs());
        assert!(worker.validate_start(Mode::Prod).is_ok());

        let off = load("worker: { role: board }\nboard: { enabled: false }");
        assert!(off.validate_start(Mode::Dev).is_err());
    }

    #[test]
    fn production_board_requires_auth() {
        let load = |yaml: &str| load_from_str_with_env(yaml, |_| None).unwrap();
        for open in [
            "board: { enabled: true }",
            "board: { enabled: true, auth: {} }",
            "worker: { role: board }",
        ] {
            let cfg = load(open);
            assert!(cfg.validate_start(Mode::Dev).is_ok(), "{open}");
            assert!(cfg.validate_start(Mode::Prod).is_err(), "{open}");
        }
        let guarded = load("board: { enabled: true, auth: { bearer_token: t } }");
        assert!(guarded.validate_start(Mode::Prod).is_ok());
        assert!(load("{}").validate_start(Mode::Prod).is_ok());
    }

    #[test]
    fn parses_queues_targets_and_schedules_with_env() {
        let yaml = r#"
database:
  pool_size: 10
worker:
  schema: graphpg_worker
  queues:
    workflows:
      concurrency: 8
      timeout: 30s
      max_attempts: 5
      rate_limit: { max: 20, per: 1s }
  targets:
    post_visit_feedback:
      kind: http
      queue: workflows
      url: ${INTERNAL_URL}/api/jobs
      secret: ${WEBHOOK_SECRET:-whsec_dGVzdA==}
    dispatch_reminders:
      kind: sql
      queue: workflows
      role: programme_scheduler
      statement: "SELECT portal.dispatch_programme_reminders()"
      statement_timeout: 15s
  schedules:
    reminders:
      cron: "*/5 * * * *"
      timezone: Europe/Bucharest
      target: dispatch_reminders
board:
  listen: 127.0.0.1:8081
"#;
        let cfg = load_from_str_with_env(yaml, |key| match key {
            "INTERNAL_URL" => Some("http://127.0.0.1:3000".into()),
            _ => None,
        })
        .unwrap();

        assert_eq!(cfg.database.pool_size, 10);
        assert!(cfg.board_enabled(Mode::Dev));
        assert!(!cfg.board_enabled(Mode::Prod));
        assert_eq!(cfg.worker.queues["workflows"].concurrency, 8);
        assert!(matches!(
            cfg.worker.targets["post_visit_feedback"],
            TargetConfig::Http { .. }
        ));
        assert!(matches!(
            cfg.worker.targets["dispatch_reminders"],
            TargetConfig::Sql { .. }
        ));
    }

    #[test]
    fn rejects_invalid_target_queue_and_timezone() {
        let yaml = r#"
worker:
  queues:
    email:
      concurrency: 2
  targets:
    bad:
      kind: sql
      queue: missing_queue
      statement: "SELECT 1"
  schedules:
    bad_sched:
      cron: "not a cron"
      timezone: Mars/Olympus
      target: missing_target
"#;
        let err = load_from_str(yaml).unwrap_err().to_string();
        assert!(err.contains("missing_queue"), "{err}");
        assert!(err.contains("missing_target"), "{err}");
        assert!(err.contains("Mars/Olympus"), "{err}");
    }

    #[test]
    fn normalizes_five_field_cron() {
        assert_eq!(normalize_cron("*/15 * * * *"), "0 */15 * * * *");
        assert_eq!(normalize_cron("@hourly"), "0 0 * * * *");
        assert_eq!(normalize_cron("*/30 * * * * *"), "*/30 * * * * *");
    }

    #[test]
    fn ignores_env_placeholders_in_comment_lines() {
        let yaml = "# bearer_token: ${UNSET_SECRET}\ndatabase:\n  pool_size: 4\n";
        let cfg = load_from_str(yaml).unwrap();
        assert_eq!(cfg.database.pool_size, 4);
    }

    #[test]
    fn parses_retry_retention_catch_up_and_oidc_and_rejects_insecure_issuer() {
        let yaml = r#"
worker:
  unknown_target: snooze
  retention:
    enabled: true
    completed: 14d
    dead: 60d
    interval: 30m
  queues:
    email:
      concurrency: 4
      retry:
        max_attempts: 6
        backoff: 5s
        max_backoff: 5m
        jitter: false
  targets:
    ping:
      kind: sql
      queue: email
      statement: "SELECT 1"
  schedules:
    ping_sched:
      cron: "0 * * * *"
      target: ping
      catch_up: none
board:
  auth:
    oidc:
      issuer: https://auth.innovi.care
      audience: api-aud
      required_claim:
        path: urn:zitadel:iam:org:project:roles
        contains: platform_admin
"#;
        let cfg = load_from_str(yaml).unwrap();
        assert_eq!(cfg.worker.queues["email"].effective_max_attempts(), 6);
        assert!(!cfg.worker.queues["email"].effective_retry().jitter);
        assert_eq!(
            cfg.worker.retention.completed.0,
            Duration::from_secs(14 * 86_400)
        );
        assert_eq!(cfg.worker.schedules["ping_sched"].catch_up, CatchUp::None);
        assert_eq!(
            cfg.board
                .auth
                .as_ref()
                .unwrap()
                .oidc
                .as_ref()
                .unwrap()
                .audience,
            vec!["api-aud"]
        );

        let bad = r#"
board:
  auth:
    oidc:
      issuer: http://auth.example.com
      audience: [a]
"#;
        let err = load_from_str(bad).unwrap_err().to_string();
        assert!(err.contains("https://"), "{err}");
    }

    fn problems(steps: &str) -> Vec<String> {
        let config = load_from_str_with_env(
            "worker: { http: { api: { url: 'https://api.test/v1' } }, smtp: { mail: { url: 'smtp://mail.test', from: a@b.test } } }",
            |_| None,
        )
        .unwrap();
        let workflow = serde_yaml::from_str(&format!("queue: default\nsteps: {steps}")).unwrap();
        let problems = config.check_workflow(&workflow, |target| target == "known");
        problems.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn workflows_are_checked_as_graphs() {
        let map = |name: &str, needs: &str| {
            format!("{{ name: {name}, kind: map, expression: '1', needs: [{needs}] }}")
        };
        let check = "{ name: check, kind: if, condition: .payload.ok }";
        let steps = |steps: &[&str]| problems(&format!("[{}]", steps.join(", ")));
        // In any order
        assert_eq!(
            steps(&[&map("c", "a, b"), &map("a", ""), &map("b", "a")]),
            [] as [&str; 0]
        );
        assert_eq!(steps(&[check, &map("a", "check.yes")]), [] as [&str; 0]);
        assert_eq!(
            steps(&[check, &map("a", "check.maybe")]),
            ["steps.a.needs: `check` has no such exit: `check.maybe`"]
        );
        assert_eq!(
            steps(&[&map("a", "nobody")]),
            ["steps.a.needs: there is no step `nobody`"]
        );
        assert!(steps(&[&map("a", "b"), &map("b", "a")])[0].contains("circle"));
        assert!(steps(&[&map("a", "a")])[0].contains("circle"));
    }

    #[test]
    fn steps_are_checked() {
        for (step, expected) in [
            (
                "{ name: a, kind: http, connection: api, url: /orders }",
                None,
            ),
            (
                "{ name: a, kind: http, connection: api, url: ../admin }",
                Some("a.url"),
            ),
            (
                "{ name: a, kind: http, connection: api, url: '%2e%2E/x' }",
                Some("a.url"),
            ),
            (
                "{ name: a, kind: http, connection: api, url: 'https://evil.test' }",
                Some("a.url"),
            ),
            (
                "{ name: a, kind: http, connection: none, url: /orders }",
                Some("a.connection"),
            ),
            (
                "{ name: a, kind: http, url: 'https://{host}/' }",
                Some("a.url"),
            ),
            ("{ name: a, kind: http, link: .payload.url }", None),
            (
                "{ name: a, kind: http, link: ., url: 'https://a.test' }",
                Some("a.link"),
            ),
            (
                "{ name: a, kind: email, to: '\"a@b.test\"', subject: Hi, text: x }",
                None,
            ),
            (
                "{ name: a, kind: email, to: ., subject: Hi }",
                Some("a.text"),
            ),
            (
                "{ name: a, kind: s3, operation: get, key: . }",
                Some("a.connection"),
            ),
            ("{ name: a, kind: delay, for: 3d }", None),
            ("{ name: a, kind: delay }", Some("a.for")),
            ("{ name: a, kind: delay, for: 400d }", Some("a.for")),
            (
                "{ name: a, kind: wait, signal: ., timeout: 0s }",
                Some("a.timeout"),
            ),
            (
                "{ name: a, kind: enqueue, target: known, payloads: . }",
                None,
            ),
            (
                "{ name: a, kind: enqueue, target: other, payloads: . }",
                Some("a.target"),
            ),
        ] {
            let problems = problems(&format!("[{step}]"));
            match expected {
                None => assert_eq!(problems, [] as [&str; 0], "{step}"),
                Some(field) => {
                    assert!(problems[0].contains(field), "{step}: {problems:?}");
                }
            }
        }
    }

    #[test]
    fn payloads_get_defaults_and_are_checked() {
        use serde_json::json;
        let workflow: WorkflowDefinition = serde_yaml::from_str(
            "{ queue: q, steps: [], inputs: [{ name: day, required: true }, { name: size, type: number, default: 10 }] }",
        )
        .unwrap();
        assert_eq!(
            workflow.payload(json!({"day": "mon", "more": 1})),
            Ok(json!({"day": "mon", "more": 1, "size": 10}))
        );
        assert!(workflow.payload(json!(null)).unwrap_err().contains("`day`"));
        assert!(workflow.payload(json!([1])).is_err());
        assert!(workflow
            .payload(json!({"day": "mon", "size": "x"}))
            .is_err());
    }

    #[test]
    fn durations_are_written_in_the_largest_unit() {
        for text in ["0ms", "1500ms", "90s", "5m", "36h", "2d"] {
            let duration = HumanDuration(parse_duration(text).unwrap());
            assert_eq!(duration.to_string(), text);
        }
        assert_eq!(HumanDuration(Duration::from_secs(300)).to_string(), "5m");
    }
}
