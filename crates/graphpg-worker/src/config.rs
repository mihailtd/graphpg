//! Configuration loading and validation for `graphpg-worker`.

use crate::jq::Program;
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
        serializer.serialize_str(&format!("{}ms", self.0.as_millis()))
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
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,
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
    #[serde(default)]
    pub schedules: BTreeMap<String, ScheduleConfig>,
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
            batch_size: default_batch_size(),
            poll_interval: default_poll_interval(),
            retention: RetentionConfig::default(),
            unknown_target: UnknownTargetPolicy::Snooze,
            unknown_target_snooze: default_unknown_target_snooze(),
            pause_recheck_interval: default_pause_recheck_interval(),
            queues: BTreeMap::new(),
            targets: BTreeMap::new(),
            graphql: BTreeMap::new(),
            schedules: BTreeMap::new(),
        }
    }
}

impl WorkerSection {
    /// The endpoint called `name`, or the only one there is.
    pub fn graphql_endpoint(&self, name: Option<&str>) -> Result<&GraphqlEndpoint, String> {
        let mut endpoints = self.graphql.values();
        match (name, endpoints.next(), endpoints.next()) {
            (Some(name), ..) => self
                .graphql
                .get(name)
                .ok_or_else(|| format!("`{name}` is not defined in worker.graphql")),
            (None, Some(only), None) => Ok(only),
            _ => Err("name one of worker.graphql".into()),
        }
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
fn default_batch_size() -> usize {
    20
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
    /// Steps that run one after the other, each with the results of those before.
    Workflow {
        queue: String,
        #[serde(default)]
        description: Option<String>,
        steps: Vec<StepConfig>,
        /// Whether the results of the steps stay in the database once the run succeeds.
        #[serde(default = "default_true")]
        keep_outputs: bool,
    },
}

/// A step of a workflow. Its expressions are jq, on `{payload, steps, job}`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StepConfig {
    pub name: String,
    /// Skips the step (its result is `null`) unless this is neither `false` nor `null`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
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
        #[serde(default)]
        endpoint: Option<String>,
        query: String,
        #[serde(default)]
        variables: Option<String>,
    },
    Http {
        #[serde(default)]
        method: HttpMethod,
        /// `{name}` in the path is replaced by that of `params`.
        url: String,
        /// An object; what the path does not use goes to the query string.
        #[serde(default)]
        params: Option<String>,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        timeout: Option<HumanDuration>,
    },
    Sql {
        statement: String,
        /// Bound as `$1` (jsonb).
        #[serde(default)]
        params: Option<String>,
        #[serde(default)]
        role: Option<String>,
        #[serde(default)]
        statement_timeout: Option<HumanDuration>,
        /// Whether the result is the list of rows the statement returns, instead of their number.
        #[serde(default)]
        rows: bool,
    },
    /// Adds a job for each payload.
    Enqueue { target: String, payloads: String },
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
        }
    }

    /// Whether the step does more than compute a value.
    pub fn has_effects(&self) -> bool {
        !matches!(self, Self::Parse { .. } | Self::Map { .. })
    }

    /// The jq expressions, with the names of their fields.
    pub fn expressions(&self) -> Vec<(&'static str, &str)> {
        match self {
            Self::Parse { from, .. } => vec![("from", from)],
            Self::Map { expression } => vec![("expression", expression)],
            Self::Graphql { variables, .. } => variables
                .iter()
                .map(|v| ("variables", v.as_str()))
                .collect(),
            Self::Http { params, body, .. } => params
                .iter()
                .map(|v| ("params", v.as_str()))
                .chain(body.iter().map(|v| ("body", v.as_str())))
                .collect(),
            Self::Sql { params, .. } => params.iter().map(|v| ("params", v.as_str())).collect(),
            Self::Enqueue { payloads, .. } => vec![("payloads", payloads)],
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
        #[serde(default)]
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
}

impl TargetConfig {
    pub fn queue(&self) -> &str {
        match self {
            Self::Http { queue, .. } | Self::Sql { queue, .. } | Self::Workflow { queue, .. } => {
                queue
            }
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
    #[serde(default)]
    pub auth: Option<BoardAuthConfig>,
}

impl Default for BoardConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            listen: default_board_listen(),
            public_url: None,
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
    pub jwks_uri: Option<String>,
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
    #[serde(default)]
    pub logs: LogsConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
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

    fn validate_steps(&self, workflow: &str, steps: &[StepConfig], errors: &mut Vec<String>) {
        if steps.is_empty() {
            errors.push(format!("worker.targets.{workflow}.steps cannot be empty"));
        }
        let mut names = std::collections::HashSet::new();
        for step in steps {
            let mut fail = |message: String| {
                errors.push(format!(
                    "worker.targets.{workflow}.steps.{}{message}",
                    step.name
                ));
            };
            if !is_valid_pg_ident(&step.name) {
                fail(" must have a name of letters, digits and `_`".into());
            }
            if !names.insert(&step.name) {
                fail(" is there twice".into());
            }
            let when = step.when.iter().map(|code| ("when", code.as_str()));
            for (field, code) in when.chain(step.action.expressions()) {
                if let Err(err) = Program::compile(code) {
                    fail(format!(".{field}: {err}"));
                }
            }
            match &step.action {
                StepAction::Parse { format, .. } => match format {
                    ParseFormat::Csv { delimiter, .. } if !delimiter.is_ascii() => {
                        fail(".format.delimiter must be an ASCII character".into());
                    }
                    ParseFormat::Delimited {
                        separators,
                        row_separator,
                        ..
                    } if separators.is_empty()
                        || separators.iter().chain(row_separator).any(String::is_empty) =>
                    {
                        fail(".format.separators must have values, none of them empty".into());
                    }
                    ParseFormat::FixedWidth { columns }
                        if columns.is_empty()
                            || columns.iter().any(|c| c.start == 0 || c.length == 0) =>
                    {
                        fail(
                            ".format.columns must have columns with start and length from 1".into(),
                        );
                    }
                    _ => {}
                },
                StepAction::Graphql { endpoint, .. } => {
                    if let Err(err) = self.worker.graphql_endpoint(endpoint.as_deref()) {
                        fail(format!(".endpoint: {err}"));
                    }
                }
                StepAction::Http { url, .. } => {
                    let host = url
                        .split_once("://")
                        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(rest));
                    if !is_http_url(url) || host.is_none_or(|host| host.contains(['{', '}'])) {
                        fail(".url must start with http:// or https:// and a fixed host".into());
                    }
                }
                StepAction::Sql {
                    statement, role, ..
                } => {
                    if statement.trim().is_empty() {
                        fail(".statement cannot be empty".into());
                    }
                    if role.as_deref().is_some_and(|r| !is_valid_pg_ident(r)) {
                        fail(".role is not a valid PostgreSQL identifier".into());
                    }
                }
                StepAction::Enqueue { target, .. } => {
                    if !self.worker.targets.contains_key(target) {
                        fail(format!(
                            ".target `{target}` is not defined in worker.targets"
                        ));
                    }
                }
                StepAction::Map { .. } => {}
            }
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
        if self.worker.batch_size == 0 {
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
                TargetConfig::Workflow { steps, .. } => {
                    self.validate_steps(name, steps, &mut errors);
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

        for (name, schedule) in &self.worker.schedules {
            if !self.worker.targets.contains_key(&schedule.target) {
                errors.push(format!(
                    "worker.schedules.{name}.target `{}` is not defined in worker.targets",
                    schedule.target
                ));
            }
            let normalized = normalize_cron(&schedule.cron);
            if let Err(err) = Schedule::from_str(&normalized) {
                errors.push(format!(
                    "worker.schedules.{name}.cron `{}` is invalid: {err}",
                    schedule.cron
                ));
            }
            if Tz::from_str(&schedule.timezone).is_err() {
                errors.push(format!(
                    "worker.schedules.{name}.timezone `{}` is not a valid IANA timezone",
                    schedule.timezone
                ));
            }
        }

        if let Some(url) = &self.board.public_url {
            if !is_https_or_localhost(url) || url.contains(['?', '#']) {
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
                } else if !is_https_or_localhost(&oauth.issuer) {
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
                if !is_https_or_localhost(&oidc.issuer) {
                    errors.push(format!(
                        "board.auth.oidc.issuer `{}` must use https:// (except localhost/127.0.0.1)",
                        oidc.issuer
                    ));
                }
                if let Some(jwks) = &oidc.jwks_uri {
                    if !is_https_or_localhost(jwks) {
                        errors.push(format!(
                            "board.auth.oidc.jwks_uri `{jwks}` must use https:// (except localhost/127.0.0.1)"
                        ));
                    }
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

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Normalizes 5-field cron expressions and `@hourly`/`@daily`/etc. aliases into 6-field `cron` syntax.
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

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

pub fn is_https_or_localhost(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    match parsed.scheme() {
        "https" => true,
        "http" => matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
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
    fn only_localhost_may_do_without_https() {
        for good in [
            "https://a.example",
            "http://localhost:8080",
            "http://127.0.0.1/x",
        ] {
            assert!(is_https_or_localhost(good), "{good}");
        }
        for bad in [
            "http://a.example",
            "http://localhost.a.example",
            "ftp://localhost",
            "x",
        ] {
            assert!(!is_https_or_localhost(bad), "{bad}");
        }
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
}
