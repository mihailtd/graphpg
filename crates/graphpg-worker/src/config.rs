//! Configuration loading and validation for `graphpg-worker`.

use chrono_tz::Tz;
use clap::ValueEnum;
use cron::Schedule;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;
use thiserror::Error;

/// Runtime mode controlling defaults such as whether `apalis-board` is exposed.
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
    #[serde(default)]
    pub schedules: BTreeMap<String, ScheduleConfig>,
}

impl Default for WorkerSection {
    fn default() -> Self {
        Self {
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
            schedules: BTreeMap::new(),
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
}

impl TargetConfig {
    pub fn queue(&self) -> &str {
        match self {
            Self::Http { queue, .. } | Self::Sql { queue, .. } => queue,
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
    #[serde(default)]
    pub auth: Option<BoardAuthConfig>,
}

impl Default for BoardConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            listen: default_board_listen(),
            auth: None,
        }
    }
}

fn default_board_listen() -> String {
    "127.0.0.1:8081".into()
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct BoardAuthConfig {
    #[serde(default)]
    pub bearer_token: Option<String>,
    #[serde(default)]
    pub trusted_header: Option<TrustedHeaderAuth>,
    #[serde(default)]
    pub oidc: Option<OidcBoardAuth>,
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
}

impl Default for LogsConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            format: LogFormat::Text,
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
        self.board.enabled.unwrap_or(mode == Mode::Dev)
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

        if let Some(auth) = &self.board.auth {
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

pub fn is_https_or_localhost(url: &str) -> bool {
    url.starts_with("https://")
        || url.starts_with("http://localhost")
        || url.starts_with("http://127.0.0.1")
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

pub fn load_from_str(raw: &str) -> Result<WorkerConfig, ConfigError> {
    load_from_str_with_env(raw, |k| std::env::var(k).ok())
}

pub fn load_from_str_with_env<F>(raw: &str, lookup: F) -> Result<WorkerConfig, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let expanded = expand_env_with(raw, lookup)?;
    reject_database_url(&expanded)?;
    let cfg: WorkerConfig = serde_yaml::from_str(&expanded)?;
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
                let cfg = WorkerConfig::default();
                cfg.validate()
                    .map_err(|errs| ConfigError::Invalid(errs.join("; ")))?;
                Ok(cfg)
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
