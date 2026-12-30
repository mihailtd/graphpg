//! Workflows: targets made of steps, each of which gets the results of those before it.
//!
//! A run is a job, so queues, retries, pauses, schedules and replays work as for any target. The
//! result of every step is stored (`<schema>.workflow_steps`), and a run that is tried again goes on
//! after those. When someone replays a failed run, steps that only compute run again, so that a
//! corrected expression counts; what a step did outside of this process is never repeated.
//!
//! Steps form a graph (`needs`), and those that do not need each other run at the same time. A run
//! that waits (`delay`, `wait`) goes back to its queue until it is time: it takes no memory and
//! survives restarts.
//!
//! What a step fails with has two parts: a summary for the job and the logs, and the details, which
//! can hold data of the run and are only stored with the step.

use crate::config::{
    below, connection, ContentKind, FileFormat, GraphqlEndpoint, HttpMethod, QueueConfig, RunAs,
    S3Operation, StepAction, StepConfig, WorkerConfig, WorkflowDefinition,
};
use crate::db::{self, quote_ident, JobKeyMode, NewJob};
use crate::executor::ExecutionError;
use crate::jobs::{self, Handlers};
use crate::jq::Program;
use crate::redirects::{self, Follow};
use crate::s3::Store;
use crate::sealing::Sealer;
use crate::session::Session;
use crate::store::{self, Received};
use crate::{mail, parse, s3, telemetry, transfer};
use base64::prelude::{Engine, BASE64_STANDARD};
use chrono::{DateTime, Utc};
use futures::stream::{FuturesUnordered, StreamExt};
use minijinja::{AutoEscape, Environment, UndefinedBehavior};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{StatusCode, Url};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sqlx::{AssertSqlSafe, Executor, PgPool, Postgres, Row};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{Instrument, Span};

/// Largest result of a step, and largest answer read over HTTP.
const MAX_OUTPUT: usize = 10 * 1024 * 1024;
/// Largest file, which is not stored.
pub(crate) const MAX_FILE: usize = 20 * 1024 * 1024;
/// Steps of a run that run at the same time.
const MAX_PARALLEL: usize = 8;
/// Compiled workflows that are kept.
const MAX_COMPILED: usize = 200;
/// Work that a template may do.
const TEMPLATE_FUEL: u64 = 1_000_000;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const ENQUEUE_CHUNK: usize = 1000;
/// Errors of graphpg that pass by themselves.
const RETRYABLE_CODES: [&str; 8] = [
    "AUTH_UNAVAILABLE",
    "DATABASE_UNAVAILABLE",
    "INTERNAL_SERVER_ERROR",
    "RATE_LIMITED",
    "SCHEMA_CHANGED",
    "SOURCE_UNAVAILABLE",
    "STALE_VERSION",
    "STATEMENT_TIMEOUT",
];

#[derive(Debug)]
pub(crate) struct StepError {
    pub(crate) retry: bool,
    summary: String,
    pub(crate) details: String,
}

impl StepError {
    pub(crate) fn abort(summary: impl Into<String>, details: impl ToString) -> Self {
        Self {
            retry: false,
            summary: summary.into(),
            details: details.to_string(),
        }
    }

    pub(crate) fn retry(summary: impl Into<String>, details: impl ToString) -> Self {
        Self {
            retry: true,
            ..Self::abort(summary, details)
        }
    }
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.summary, self.details)
    }
}

impl std::error::Error for StepError {}

impl From<sqlx::Error> for StepError {
    fn from(err: sqlx::Error) -> Self {
        let code = err.as_database_error().and_then(|e| e.code());
        match code.as_deref() {
            // What the statement or its data did wrong stays wrong
            Some(code)
                if ["22", "23", "42"]
                    .iter()
                    .any(|class| code.starts_with(class)) =>
            {
                Self::abort(format!("SQL error {code}"), err)
            }
            Some(code) => Self::retry(format!("SQL error {code}"), err),
            None => Self::retry("the database is unavailable", err),
        }
    }
}

/// A step whose expressions and templates are compiled.
pub(crate) struct Step {
    name: String,
    when: Option<Program>,
    action: StepAction,
    /// By field.
    programs: HashMap<&'static str, Program>,
    /// The templates, by field.
    templates: Environment<'static>,
}

impl Step {
    /// Fails with the field that is wrong, and why.
    pub(crate) fn new(config: &StepConfig) -> Result<Self, (&'static str, String)> {
        let compile = |field, code: &str| Program::compile(code).map_err(|err| (field, err));
        let mut templates = Environment::new();
        templates.set_undefined_behavior(UndefinedBehavior::SemiStrict);
        templates.set_fuel(Some(TEMPLATE_FUEL));
        templates.set_auto_escape_callback(|field| match field {
            "html" => AutoEscape::Html,
            _ => AutoEscape::None,
        });
        templates.set_formatter(|out, state, value| {
            if value.is_none() {
                return Ok(());
            }
            // As in JSON, not as in Python
            if value.kind() == minijinja::value::ValueKind::Bool {
                return Ok(out.write_str(if value.is_true() { "true" } else { "false" })?);
            }
            minijinja::escape_formatter(out, state, value)
        });
        for (field, template) in config.action.templates() {
            templates
                .add_template_owned(field, template.to_string())
                .map_err(|err| (field, format!("{err:#}")))?;
        }
        Ok(Self {
            name: config.name.clone(),
            when: config
                .when
                .as_deref()
                .map(|code| compile("when", code))
                .transpose()?,
            action: config.action.clone(),
            programs: config
                .action
                .expressions()
                .into_iter()
                .map(|(field, code)| Ok((field, compile(field, code)?)))
                .collect::<Result<_, _>>()?,
            templates,
        })
    }

    fn render(&self, field: &str, context: &Value) -> Result<String, StepError> {
        self.templates
            .get_template(field)
            .and_then(|template| template.render(minijinja::value::Serde(context)))
            .map_err(|err| {
                StepError::abort(
                    format!("the template in `{field}` failed"),
                    format!("{err:#}"),
                )
            })
    }

    fn eval(&self, field: &str, context: &Value) -> Result<Option<Value>, StepError> {
        self.programs
            .get(field)
            .map(|program| program.run(context))
            .transpose()
            .map_err(|err| StepError::abort(format!("the expression in `{field}` failed"), err))
    }

    fn text(&self, field: &str, context: &Value) -> Result<String, StepError> {
        match self.eval(field, context)? {
            Some(Value::String(text)) => Ok(text),
            Some(Value::Number(number)) => Ok(number.to_string()),
            _ => Err(StepError::abort(format!("`{field}` is not a text"), "")),
        }
    }

    /// Whether the step could use the result of `name`: by its expressions, looked at as text.
    fn may_use(&self, config: &StepConfig, name: &str) -> bool {
        let expressions = config.action.expressions().into_iter();
        expressions
            .chain(config.action.templates())
            .map(|(_, code)| code)
            .chain(config.when.as_deref())
            .any(|code| {
                code.contains(name)
                    || code
                        .match_indices("steps")
                        .any(|(at, word)| !code[at + word.len()..].trim_start().starts_with('.'))
            })
    }

    /// The values of all expressions; `None` when the step is skipped.
    fn inputs(&self, context: &Value) -> Result<Option<Inputs>, StepError> {
        if let Some(when) = &self.when {
            let when = when
                .run(context)
                .map_err(|err| StepError::abort("the expression in `when` failed", err))?;
            if matches!(when, Value::Null | Value::Bool(false)) {
                return Ok(None);
            }
        }
        Ok(Some(match &self.action {
            StepAction::Parse { format, .. } => {
                let from = self.eval("from", context)?;
                let Some(Value::String(text)) = from else {
                    return Err(StepError::abort("`from` is not a text", ""));
                };
                Inputs::Result(parse::parse(format, &text).map_err(|err| {
                    StepError::abort("the text does not have the expected format", err)
                })?)
            }
            StepAction::Map { .. } => {
                Inputs::Result(self.eval("expression", context)?.unwrap_or_default())
            }
            StepAction::If { .. } => {
                let value = self.eval("condition", context)?.unwrap_or_default();
                Inputs::Result(json!(!matches!(value, Value::Null | Value::Bool(false))))
            }
            StepAction::Graphql { .. } => Inputs::One(self.eval("variables", context)?),
            StepAction::Http { .. } => Inputs::Http {
                link: self.eval("link", context)?,
                params: self.eval("params", context)?,
                body: self.eval("body", context)?,
            },
            StepAction::Sql { .. } => Inputs::One(self.eval("params", context)?),
            StepAction::Enqueue { .. } => Inputs::One(self.eval("payloads", context)?),
            StepAction::Email { text, html, .. } => {
                let value = |field| -> Result<Value, StepError> {
                    Ok(self.eval(field, context)?.unwrap_or_default())
                };
                let render =
                    |field, set: bool| set.then(|| self.render(field, context)).transpose();
                Inputs::Email(Box::new(mail::Email {
                    to: value("to")?,
                    cc: value("cc")?,
                    reply_to: value("reply_to")?,
                    attachments: value("attachments")?,
                    subject: self.render("subject", context)?,
                    text: render("text", text.is_some())?,
                    html: render("html", html.is_some())?,
                }))
            }
            StepAction::S3 { .. } => Inputs::S3 {
                key: self.text("key", context)?,
                content: self.eval("content", context)?,
                params: self.eval("params", context)?,
            },
            StepAction::Rust { .. } => Inputs::One(Some(match self.eval("input", context)? {
                Some(input) => input,
                None => context["payload"].clone(),
            })),
            StepAction::Delay { duration, .. } => {
                Inputs::Until(match (duration, self.eval("until", context)?) {
                    (Some(duration), _) => Utc::now() + duration.0,
                    (None, until) => moment(&until.unwrap_or_default())?,
                })
            }
            StepAction::Wait { .. } => {
                let key = self.text("signal", context)?;
                if key.is_empty() {
                    return Err(StepError::abort("`signal` is empty", ""));
                }
                Inputs::Signal(key)
            }
        }))
    }
}

/// What the expressions of a step made.
enum Inputs {
    /// The step is done with that.
    Result(Value),
    One(Option<Value>),
    Email(Box<mail::Email>),
    S3 {
        key: String,
        content: Option<Value>,
        params: Option<Value>,
    },
    Until(DateTime<Utc>),
    Signal(String),
    Http {
        link: Option<Value>,
        params: Option<Value>,
        body: Option<Value>,
    },
}

/// How a step ended, for those that need it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Done(Option<&'static str>),
    Skipped,
    /// No path of the run came to it.
    NotReached,
}

impl State {
    /// Whether the way out called `exit` is taken.
    fn leads(self, exit: Option<&str>) -> bool {
        match self {
            Self::Done(taken) => exit.is_none() || exit == taken,
            Self::Skipped => exit.is_none(),
            Self::NotReached => false,
        }
    }
}

enum Outcome {
    Done(Value),
    Skipped,
    /// The run cannot go on here before that time.
    Waiting(DateTime<Utc>),
}

/// What an earlier try stored.
struct Stored {
    status: String,
    output: Value,
}

#[derive(Clone, Serialize)]
struct StepRow {
    step: String,
    position: usize,
    status: &'static str,
    output: Option<Value>,
    error: Option<String>,
    started_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
}

impl StepRow {
    fn finish(&mut self, status: &'static str, output: Option<Value>) {
        self.status = status;
        self.finished_at = Some(Utc::now());
        self.output = output;
    }
}

pub struct Workflow {
    definition: WorkflowDefinition,
    steps: Vec<Arc<Step>>,
    needs: Vec<Vec<(usize, Option<String>)>>,
    /// The steps whose results each one gets.
    ancestors: Vec<Vec<usize>>,
}

impl Workflow {
    fn new(definition: WorkflowDefinition) -> Result<Self, String> {
        let steps = definition
            .steps
            .iter()
            .map(|config| {
                Step::new(config)
                    .map(Arc::new)
                    .map_err(|(field, err)| format!("step `{}`: `{field}`: {err}", config.name))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let needs: Vec<Vec<(usize, Option<String>)>> = definition
            .needs()
            .map_err(|problem| problem.to_string())?
            .into_iter()
            .map(|needs| {
                let owned = |(n, exit): (usize, Option<&str>)| (n, exit.map(str::to_string));
                needs.into_iter().map(owned).collect()
            })
            .collect();
        let ancestors = (0..needs.len())
            .map(|n| {
                let mut found = HashSet::new();
                let mut left: Vec<usize> = needs[n].iter().map(|(need, _)| *need).collect();
                while let Some(n) = left.pop() {
                    if found.insert(n) {
                        left.extend(needs[n].iter().map(|(need, _)| *need));
                    }
                }
                found.into_iter().collect()
            })
            .collect();
        Ok(Self {
            definition,
            steps,
            needs,
            ancestors,
        })
    }

    pub fn queue(&self) -> &str {
        &self.definition.queue
    }
}

/// A workflow as a run uses it.
pub struct Found {
    workflow: Arc<Workflow>,
    /// Of workflows that are stored in the database.
    version: Option<i32>,
}

impl Found {
    pub fn queue(&self) -> &str {
        self.workflow.queue()
    }
}

/// One try of a run.
struct Run<'a> {
    workflow: &'a Workflow,
    job_id: &'a str,
    attempt: usize,
    /// The user whose request led to it.
    session: Option<&'a Session>,
    /// Results that cost nothing to make again: stored with the next write.
    unsaved: SyncMutex<Vec<StepRow>>,
    /// One step stores at a time. Only steps may wait for it: `run` does not poll them while it
    /// waits for something else, so the one that has it would never give it back.
    saving: Mutex<()>,
}

impl Run<'_> {
    fn unsaved(&self) -> std::sync::MutexGuard<'_, Vec<StepRow>> {
        self.unsaved.lock().expect("unsaved results lock poisoned")
    }

    fn note(&self, row: StepRow) {
        self.unsaved().push(row);
    }

    fn take_unsaved(&self) -> Vec<StepRow> {
        std::mem::take(&mut *self.unsaved())
    }

    fn row(&self, position: usize) -> StepRow {
        StepRow {
            step: self.workflow.steps[position].name.clone(),
            position,
            status: "running",
            output: None,
            error: None,
            started_at: Utc::now(),
            finished_at: None,
        }
    }
}

type Compiled = HashMap<(String, Option<i32>), Arc<Workflow>>;

pub struct Workflows {
    pool: PgPool,
    schema: String,
    /// Stays on the server it was sent to, along with what is secret in the request.
    http: reqwest::Client,
    /// Follows a redirect to any server.
    anywhere: reqwest::Client,
    config: Arc<WorkerConfig>,
    /// By name and version.
    compiled: SyncMutex<Compiled>,
    sealer: Sealer,
    handlers: Handlers,
}

impl Workflows {
    pub fn new(pool: PgPool, config: &WorkerConfig, handlers: Handlers) -> Self {
        Self {
            handlers,
            pool,
            schema: config.worker.schema.clone(),
            http: redirects::client(Follow::SameServer),
            anywhere: redirects::client(Follow::Anywhere),
            config: Arc::new(config.clone()),
            sealer: Sealer::of(config),
            compiled: SyncMutex::default(),
        }
    }

    fn compiled(
        &self,
        name: &str,
        version: Option<i32>,
        definition: impl FnOnce() -> WorkflowDefinition,
    ) -> Result<Found, ExecutionError> {
        let key = (name.to_string(), version);
        let mut compiled = self.compiled.lock().expect("workflow cache lock poisoned");
        if let Some(workflow) = compiled.get(&key) {
            let workflow = workflow.clone();
            return Ok(Found { workflow, version });
        }
        let workflow = Arc::new(Workflow::new(definition()).map_err(ExecutionError::Abort)?);
        if compiled.len() >= MAX_COMPILED {
            compiled.clear();
        }
        compiled.insert(key, workflow.clone());
        Ok(Found { workflow, version })
    }

    /// The workflow of the job: of the configuration, or the stored version that the run started
    /// with. `None` if there is none of that name.
    pub async fn find(&self, name: &str, job_id: &str) -> Result<Option<Found>, ExecutionError> {
        if let Some(target) = self.config.worker.targets.get(name) {
            let Some(definition) = target.workflow() else {
                return Ok(None);
            };
            return self.compiled(name, None, || definition.clone()).map(Some);
        }
        let unavailable =
            |err| ExecutionError::Retryable(format!("the workflow is unavailable: {err}"));
        let Some(current) = store::version_for_run(&self.pool, &self.schema, name, job_id)
            .await
            .map_err(unavailable)?
        else {
            return Ok(None);
        };
        if current.deleted {
            return Err(ExecutionError::Abort(format!(
                "workflow `{name}` was deleted"
            )));
        }
        let version = current.version;
        let key = (name.to_string(), Some(version));
        let cached = {
            let compiled = self.compiled.lock().expect("workflow cache lock poisoned");
            compiled.get(&key).cloned()
        };
        if let Some(workflow) = cached {
            return Ok(Some(Found {
                workflow,
                version: Some(version),
            }));
        }
        let definition = store::definition(&self.pool, &self.schema, name, version)
            .await
            .map_err(unavailable)?
            .ok_or_else(|| {
                ExecutionError::Abort(format!("version {version} of `{name}` is missing"))
            })?;
        let definition = serde_json::from_value(definition).map_err(|err| {
            ExecutionError::Abort(format!("version {version} of `{name}` is not valid: {err}"))
        })?;
        self.compiled(name, Some(version), || definition).map(Some)
    }

    /// Runs the steps, apart from those that already had their effect.
    pub async fn run(
        &self,
        found: &Found,
        name: &str,
        job_id: &str,
        attempt: usize,
        payload: &Value,
        session: Option<&Session>,
    ) -> Result<(), ExecutionError> {
        let workflow = &*found.workflow;
        let payload = workflow
            .definition
            .payload(payload.clone())
            .map_err(ExecutionError::Abort)?;
        let state_error =
            |err| ExecutionError::Retryable(format!("the state of the run is unavailable: {err}"));
        let (mut stored, replayed) = self
            .start(name, job_id, found.version)
            .await
            .map_err(state_error)?;
        for before in stored.values_mut() {
            before.output = self
                .sealer
                .open(before.output.take())
                .map_err(|err| ExecutionError::Retryable(err.into()))?;
        }
        let run = Run {
            workflow,
            job_id,
            attempt,
            session,
            unsaved: SyncMutex::default(),
            saving: Mutex::default(),
        };
        let base = json!({
            "payload": payload,
            "steps": {},
            "job": { "id": job_id, "workflow": name, "attempt": attempt },
        });

        let count = workflow.steps.len();
        let mut states: Vec<Option<State>> = vec![None; count];
        let mut outputs: Vec<Value> = vec![Value::Null; count];
        let mut started = vec![false; count];
        // Settled by an earlier try
        let configs = &workflow.definition.steps;
        let files: Vec<&str> = workflow
            .steps
            .iter()
            .filter(|step| step.action.reads_file())
            .map(|step| step.name.as_str())
            .collect();
        for (n, step) in workflow.steps.iter().enumerate() {
            let Some(before) = stored.get(&step.name) else {
                continue;
            };
            let again = replayed
                && !step.action.has_effects()
                && !files.iter().any(|file| step.may_use(&configs[n], file));
            if again || step.action.reads_file() {
                continue;
            }
            let state = match before.status.as_str() {
                "done" => {
                    outputs[n] = before.output.clone();
                    State::Done(exit(&step.action, &before.output))
                }
                "skipped" => State::Skipped,
                _ => continue,
            };
            (states[n], started[n]) = (Some(state), true);
        }
        // A file is not read again for steps that are over: it may be gone by now
        for (n, step) in workflow.steps.iter().enumerate() {
            let done = stored.get(&step.name).filter(|s| s.status == "done");
            let Some(before) = done.filter(|_| step.action.reads_file()) else {
                continue;
            };
            let needed = (0..count).any(|other| {
                states[other].is_none()
                    && other != n
                    && workflow.steps[other].may_use(&configs[other], &step.name)
            });
            if !needed {
                outputs[n] = before.output.clone();
                (states[n], started[n]) = (Some(State::Done(None)), true);
            }
        }

        let mut running = FuturesUnordered::new();
        let mut failure: Option<(String, StepError)> = None;
        let mut resume: Option<DateTime<Utc>> = None;
        loop {
            // Start what can start, which can settle further steps at once
            let mut changed = failure.is_none();
            while changed {
                changed = false;
                for n in 0..count {
                    let needs = &workflow.needs[n];
                    // Not only those it needs: what comes before them can be computed again
                    let ready = workflow.ancestors[n].iter().all(|&n| states[n].is_some());
                    if started[n] || !ready {
                        continue;
                    }
                    let reached = needs.is_empty()
                        || needs.iter().any(|(need, exit)| {
                            states[*need].is_some_and(|state| state.leads(exit.as_deref()))
                        });
                    if !reached {
                        (states[n], started[n]) = (Some(State::NotReached), true);
                        changed = true;
                        let mut row = run.row(n);
                        row.finish("not_reached", None);
                        run.note(row);
                    } else if running.len() < MAX_PARALLEL {
                        started[n] = true;
                        let mut context = base.clone();
                        for &before in &workflow.ancestors[n] {
                            let name = &workflow.steps[before].name;
                            context["steps"][name] = outputs[before].clone();
                        }
                        let before = stored.remove(&workflow.steps[n].name);
                        let run = &run;
                        let span = span(&configs[n]);
                        let of = span.clone();
                        let work = async move {
                            let mut row = run.row(n);
                            let result = self.step(run, n, context, before, &mut row).await;
                            note(&of, &result);
                            (n, row, result)
                        };
                        running.push(work.instrument(span));
                    }
                }
            }
            let Some((n, mut row, result)) = running.next().await else {
                break;
            };
            match result {
                Ok(Outcome::Done(output)) => {
                    states[n] = Some(State::Done(exit(&workflow.steps[n].action, &output)));
                    outputs[n] = output;
                }
                Ok(Outcome::Skipped) => states[n] = Some(State::Skipped),
                Ok(Outcome::Waiting(until)) => {
                    resume = Some(resume.map_or(until, |other| other.min(until)));
                }
                Err(err) => {
                    row.finish("failed", None);
                    row.error = Some(if err.details.is_empty() {
                        err.summary.clone()
                    } else {
                        format!("{}: {}", err.summary, err.details).replace('\0', "")
                    });
                    run.note(row);
                    // One that would fail again decides over one that might not
                    if failure
                        .as_ref()
                        .is_none_or(|(_, last)| last.retry && !err.retry)
                    {
                        failure = Some((workflow.steps[n].name.clone(), err));
                    }
                }
            }
        }
        drop(running);

        let unsaved = run.take_unsaved();
        let saved = self.save(&self.pool, job_id, &unsaved).await;
        if let Some((step, err)) = failure {
            if let Err(err) = saved {
                tracing::warn!(job_id, error = %err, "the failed step could not be stored");
            }
            let message = format!("step `{step}`: {}", err.summary);
            return Err(if err.retry {
                ExecutionError::Retryable(message)
            } else {
                ExecutionError::Abort(message)
            });
        }
        saved.map_err(state_error)?;
        if let Some(until) = resume {
            return Err(ExecutionError::Snooze {
                delay: (until - Utc::now()).to_std().unwrap_or_default(),
                reason: format!("waiting until {}", until.format("%Y-%m-%d %H:%M:%S UTC")),
            });
        }
        if !workflow.definition.keep_outputs {
            store::forget_results(&self.pool, &self.schema, job_id)
                .await
                .map_err(state_error)?;
        }
        Ok(())
    }

    /// Runs one step and stores its result, or leaves it in `unsaved`.
    async fn step(
        &self,
        run: &Run<'_>,
        position: usize,
        context: Value,
        before: Option<Stored>,
        row: &mut StepRow,
    ) -> Result<Outcome, StepError> {
        let step = &run.workflow.steps[position];
        let job_id = run.job_id;
        let waiting = before.filter(|before| before.status == "waiting");
        // It waits since an earlier try, for what was decided then
        if let (Some(before), StepAction::Delay { .. }) = (&waiting, &step.action) {
            return self
                .delay(run, row, moment(&before.output["until"])?, true)
                .await;
        }
        if let (Some(before), StepAction::Wait { timeout, .. }) = (&waiting, &step.action) {
            if let Some(key) = before.output["signal"].as_str() {
                return self.wait(run, row, key, timeout.0, true).await;
            }
        }

        let inputs = {
            // Large documents take a while: not on the threads that serve everything else
            let step = step.clone();
            tokio::task::spawn_blocking(move || step.inputs(&context))
                .await
                .map_err(|err| StepError::abort("the expressions crashed", err))??
        };
        let input = match inputs {
            None => {
                row.finish("skipped", None);
                run.note(row.clone());
                return Ok(Outcome::Skipped);
            }
            Some(Inputs::Result(output)) => {
                let output = storable(output)?;
                row.finish("done", Some(output.clone()));
                run.note(row.clone());
                return Ok(Outcome::Done(output));
            }
            Some(Inputs::Until(until)) => return self.delay(run, row, until, false).await,
            Some(Inputs::Signal(key)) => {
                let StepAction::Wait { timeout, .. } = &step.action else {
                    return Err(StepError::abort("the step has the wrong inputs", ""));
                };
                return self.wait(run, row, &key, timeout.0, false).await;
            }
            Some(input) => input,
        };

        let definition = &run.workflow.definition;
        let run_as = definition.steps[position].run_as;
        let user = match run_as.unwrap_or(definition.run_as) {
            RunAs::System => None,
            RunAs::User => {
                let max_age = self.config.worker.users.max_age.0;
                Some(Session::usable(run.session, max_age)?)
            }
        };
        self.save_with(run, row.clone()).await?;
        let output = match (&step.action, input) {
            (
                StepAction::Graphql {
                    endpoint, query, ..
                },
                Inputs::One(variables),
            ) => {
                let endpoints = &self.config.worker.graphql;
                let endpoint = connection(endpoints, "graphql", endpoint.as_deref())
                    .map_err(|err| StepError::abort(err, ""))?;
                self.graphql(endpoint, query, variables, user.is_some())
                    .await?
            }
            (StepAction::Http { .. }, Inputs::Http { link, params, body }) => {
                let key = format!("{job_id}:{}", step.name);
                self.request(&step.action, &key, link, params, body, user)
                    .await?
            }
            (
                StepAction::Sql {
                    statement,
                    role,
                    statement_timeout,
                    rows,
                    ..
                },
                Inputs::One(params),
            ) => {
                // The result is stored in the transaction of the statement: both happen, or neither
                let mut tx = self.pool.begin().await?;
                db::set_origin(&mut tx).await?;
                if let Some(user) = user {
                    user.apply(&mut tx).await?;
                } else if let Some(role) = role {
                    let sql = format!("SET LOCAL ROLE {}", quote_ident(role));
                    sqlx::query(AssertSqlSafe(sql)).execute(&mut *tx).await?;
                }
                if let Some(timeout) = statement_timeout {
                    let sql = format!(
                        "SET LOCAL statement_timeout = '{}ms'",
                        timeout.0.as_millis().max(1)
                    );
                    sqlx::query(AssertSqlSafe(sql)).execute(&mut *tx).await?;
                }
                let params = params.map(sqlx::types::Json);
                let output = if *rows {
                    let statement = statement.trim().trim_end_matches(';');
                    let sql = format!(
                        "WITH result AS ({statement}\n) SELECT coalesce(jsonb_agg(to_jsonb(result)), '[]') FROM result"
                    );
                    let query = sqlx::query_scalar::<_, Value>(AssertSqlSafe(sql));
                    match params {
                        Some(params) => query.bind(params).fetch_one(&mut *tx).await?,
                        None => query.fetch_one(&mut *tx).await?,
                    }
                } else {
                    let query = sqlx::query(AssertSqlSafe(statement.clone()));
                    let result = match params {
                        Some(params) => query.bind(params).execute(&mut *tx).await?,
                        None => query.execute(&mut *tx).await?,
                    };
                    json!({ "affected": result.rows_affected() })
                };
                let rights = role.is_some() || user.is_some();
                return self.commit(tx, job_id, row, output, user, rights).await;
            }
            (StepAction::Enqueue { target, .. }, Inputs::One(payloads)) => {
                self.enqueue(job_id, &step.name, target, payloads, user)
                    .await?
            }
            (
                StepAction::Email {
                    connection: name, ..
                },
                Inputs::Email(email),
            ) => {
                let server = connection(&self.config.worker.smtp, "smtp", name.as_deref())
                    .map_err(|err| StepError::abort(err, ""))?;
                if let Some(user) = user {
                    let to = mail::recipients(&email)?;
                    let to: Vec<&str> = to.iter().map(String::as_str).collect();
                    let access = server.access.as_deref();
                    user.check(&self.pool, access, "send", &to).await?;
                }
                mail::send(server, &format!("{job_id}.{}", step.name), *email).await?
            }
            (
                StepAction::S3 {
                    connection: name,
                    operation,
                    r#as,
                    content_type,
                    expires,
                    format,
                    query,
                    table,
                    statement,
                    ..
                },
                Inputs::S3 {
                    key,
                    content,
                    params,
                },
            ) => {
                let bucket = connection(&self.config.worker.s3, "s3", name.as_deref())
                    .map_err(|err| StepError::abort(err, ""))?;
                let access = bucket.access.as_deref();
                let listing = *operation == S3Operation::List;
                if let Some(user) = user {
                    // Of a list, what it has is checked
                    let things = if listing { vec![] } else { vec![key.as_str()] };
                    let name = operation.access();
                    user.check(&self.pool, access, name, &things).await?;
                }
                let own = match (user, &bucket.user_bucket) {
                    (Some(user), Some(query)) => Some(user.value(&self.pool, query).await?),
                    _ => None,
                };
                let store = Store::open(
                    &self.http,
                    bucket,
                    own.as_deref(),
                    user.map(|user| user.user.as_str()),
                    *operation,
                    &key,
                    expires.map(|e| e.0),
                )
                .await?;
                let format = || {
                    format.or_else(|| FileFormat::of(&key)).ok_or_else(|| {
                        let message =
                            "set `format`: the key does not end in .csv, .jsonl or .parquet";
                        StepError::abort(message, &key)
                    })
                };
                if *operation == S3Operation::Import {
                    let into = match (table, statement) {
                        (Some(table), _) => transfer::Destination::Table(table),
                        (_, Some(statement)) => transfer::Destination::Statement(statement, params),
                        _ => return Err(StepError::abort("set `table` or `statement`", "")),
                    };
                    // The result is stored with the rows: a file is not imported twice
                    let format = format()?;
                    let mut tx = self.pool.begin().await?;
                    db::set_origin(&mut tx).await?;
                    if let Some(user) = user {
                        user.apply(&mut tx).await?;
                    }
                    let import = transfer::import(&mut tx, &store, &key, format, into);
                    let output = import.await?;
                    let rights = user.is_some();
                    return self.commit(tx, job_id, row, output, user, rights).await;
                }
                let mut output = if let (S3Operation::Export, Some(query)) = (operation, query) {
                    let export = transfer::Export {
                        key: &key,
                        query,
                        params,
                        format: format()?,
                        content_type: content_type.as_deref(),
                    };
                    transfer::export(&self.pool, user, &store, export).await?
                } else {
                    let operation = s3::Operation {
                        operation: *operation,
                        key: &key,
                        content,
                        kind: *r#as,
                        content_type: content_type.as_deref(),
                        expires: expires.map(|e| e.0),
                    };
                    s3::run(&store, operation).await?
                };
                if let (Some(user), Some(access), true) = (user, access, listing) {
                    if let Some(objects) = output["objects"].as_array_mut() {
                        let keys: Vec<&str> =
                            objects.iter().filter_map(|o| o["key"].as_str()).collect();
                        let allowed = user.allowed(&self.pool, access, "list", &keys).await?;
                        let mut allowed = allowed.into_iter();
                        objects.retain(|_| allowed.next() == Some(true));
                    }
                }
                output
            }
            (StepAction::Rust { function, .. }, Inputs::One(input)) => {
                let of = jobs::Run {
                    job_id: job_id.to_string(),
                    step: Some(step.name.clone()),
                    attempt: run.attempt,
                    pool: self.pool.clone(),
                };
                let input = input.unwrap_or_default();
                match self.handlers.run_step(function, input, of).await {
                    Ok(output) => output,
                    Err(ExecutionError::Snooze { delay, .. }) => {
                        let delay = chrono::Duration::from_std(delay)
                            .unwrap_or(chrono::Duration::days(366));
                        return Ok(Outcome::Waiting(Utc::now() + delay));
                    }
                    Err(ExecutionError::Abort(err)) => return Err(StepError::abort(err, "")),
                    Err(err) => return Err(StepError::retry(err.to_string(), "")),
                }
            }
            _ => return Err(StepError::abort("the step has the wrong inputs", "")),
        };
        let output = if step.action.reads_file() {
            row.finish("done", Some(without_file(&output)));
            output
        } else {
            let output = storable(output)?;
            row.finish("done", Some(output.clone()));
            output
        };
        self.save(&self.pool, job_id, std::slice::from_ref(row))
            .await?;
        Ok(Outcome::Done(output))
    }

    /// Stores `row`, after everything that led to it.
    async fn save_with(&self, run: &Run<'_>, row: StepRow) -> Result<(), StepError> {
        // Held until all is stored: another step may be storing what led to this one
        let _saving = run.saving.lock().await;
        let mut rows = run.take_unsaved();
        rows.push(row);
        let saved = self.save(&self.pool, run.job_id, &rows).await;
        if saved.is_err() {
            rows.pop();
            run.unsaved().splice(0..0, rows);
        }
        Ok(saved?)
    }

    async fn delay(
        &self,
        run: &Run<'_>,
        row: &mut StepRow,
        until: DateTime<Utc>,
        stored: bool,
    ) -> Result<Outcome, StepError> {
        let output = json!({ "until": until });
        if until <= Utc::now() {
            row.finish("done", Some(output.clone()));
            self.save_with(run, row.clone()).await?;
            return Ok(Outcome::Done(output));
        }
        if !stored {
            (row.status, row.output) = ("waiting", Some(output));
            self.save_with(run, row.clone()).await?;
        }
        Ok(Outcome::Waiting(until))
    }

    async fn wait(
        &self,
        run: &Run<'_>,
        row: &mut StepRow,
        key: &str,
        timeout: Duration,
        stored: bool,
    ) -> Result<Outcome, StepError> {
        if !stored {
            (row.status, row.output) = ("waiting", Some(json!({ "signal": key })));
            self.save_with(run, row.clone()).await?;
        }
        let (pool, schema) = (&self.pool, &self.schema);
        let output = match store::wait(pool, schema, run.job_id, &row.step, key, timeout).await? {
            Received::Waiting(until) => return Ok(Outcome::Waiting(until)),
            Received::Signal(payload) => {
                let opened = self.sealer.open(payload);
                let payload = opened.map_err(|err| StepError::retry(err, ""))?;
                json!({ "outcome": "received", "payload": payload })
            }
            Received::Timeout => json!({ "outcome": "timeout", "payload": null }),
        };
        let output = storable(output)?;
        row.finish("done", Some(output.clone()));
        self.save_with(run, row.clone()).await?;
        Ok(Outcome::Done(output))
    }

    /// Notes the run, and returns what it already has, and whether someone replayed it.
    async fn start(
        &self,
        workflow: &str,
        job_id: &str,
        version: Option<i32>,
    ) -> Result<(HashMap<String, Stored>, bool), sqlx::Error> {
        let schema = quote_ident(&self.schema);
        let sql = format!(
            "WITH run AS (
                 INSERT INTO {schema}.workflow_runs AS r (job_id, workflow, version)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (job_id) DO UPDATE SET version = excluded.version, replayed = false
                 WHERE r.version IS DISTINCT FROM excluded.version OR r.replayed
             )
             SELECT step, status, output, (
                 SELECT r.replayed FROM {schema}.workflow_runs r WHERE r.job_id = $1
             ) AS replayed
             FROM {schema}.workflow_steps
             WHERE job_id = $1 AND status IN ('done', 'skipped', 'waiting')"
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(job_id)
            .bind(workflow)
            .bind(version)
            .fetch_all(&self.pool)
            .await?;
        let replayed = rows
            .first()
            .is_some_and(|row| row.get::<Option<bool>, _>("replayed") == Some(true));
        let stored = rows
            .into_iter()
            .map(|row| {
                let stored = Stored {
                    status: row.get("status"),
                    output: row.get::<Option<Value>, _>("output").unwrap_or_default(),
                };
                (row.get("step"), stored)
            })
            .collect();
        Ok((stored, replayed))
    }

    async fn commit(
        &self,
        mut tx: sqlx::Transaction<'_, Postgres>,
        job_id: &str,
        row: &mut StepRow,
        output: Value,
        user: Option<&Session>,
        other_rights: bool,
    ) -> Result<Outcome, StepError> {
        let output = storable(output)?;
        if user.is_some() {
            // Triggers put off to the commit would have the rights of the worker
            sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
                .execute(&mut *tx)
                .await?;
        }
        if other_rights {
            sqlx::query("SET LOCAL ROLE NONE").execute(&mut *tx).await?;
        }
        row.finish("done", Some(output.clone()));
        self.save(&mut *tx, job_id, std::slice::from_ref(row))
            .await?;
        tx.commit().await?;
        Ok(Outcome::Done(output))
    }

    async fn save<'e>(
        &self,
        connection: impl Executor<'e, Database = Postgres>,
        job_id: &str,
        rows: &[StepRow],
    ) -> Result<(), sqlx::Error> {
        if rows.is_empty() {
            return Ok(());
        }
        let rows: Vec<StepRow> = rows
            .iter()
            .map(|row| StepRow {
                output: row.output.as_ref().map(|output| self.sealer.seal(output)),
                ..row.clone()
            })
            .collect();
        // A step can be in `rows` twice, as running and as failed: only the last counts
        let sql = format!(
            "INSERT INTO {}.workflow_steps AS s
                 (job_id, step, position, status, output, error, started_at, finished_at)
             SELECT DISTINCT ON (r.value->>'step')
                    $1, r.value->>'step', (r.value->>'position')::int, r.value->>'status',
                    r.value->'output', r.value->>'error',
                    (r.value->>'started_at')::timestamptz, (r.value->>'finished_at')::timestamptz
             FROM jsonb_array_elements($2) WITH ORDINALITY AS r(value, n)
             ORDER BY r.value->>'step', r.n DESC
             ON CONFLICT (job_id, step) DO UPDATE SET
                 position = excluded.position, status = excluded.status, output = excluded.output,
                 error = excluded.error, started_at = excluded.started_at,
                 finished_at = excluded.finished_at,
                 attempts = s.attempts
                     + (excluded.status = 'running' OR s.status NOT IN ('running', 'waiting'))::int",
            quote_ident(&self.schema)
        );
        sqlx::query(AssertSqlSafe(sql))
            .bind(job_id)
            .bind(sqlx::types::Json(rows))
            .execute(connection)
            .await?;
        Ok(())
    }

    async fn graphql(
        &self,
        endpoint: &GraphqlEndpoint,
        query: &str,
        variables: Option<Value>,
        as_user: bool,
    ) -> Result<Value, StepError> {
        let mut request = self.http.post(&endpoint.url).timeout(endpoint.timeout.0);
        let unauthorized = |err: String| StepError::retry("the worker could not sign in", err);
        let mut authorization = match &endpoint.oauth {
            Some(provider) => {
                let token = crate::oauth::token(&self.http, provider).await;
                Some(format!("Bearer {}", token.map_err(unauthorized)?))
            }
            None => None,
        };
        for (name, value) in &endpoint.headers {
            if name.eq_ignore_ascii_case("authorization") {
                authorization.get_or_insert_with(|| value.clone());
            } else {
                request = request.header(name, value);
            }
        }
        if let Some(traceparent) = telemetry::traceparent() {
            request = request.header("traceparent", traceparent);
        }
        if as_user {
            // graphpg finds the user of the run itself. A scheme of its own, so that an API that
            // does not know it refuses, instead of answering with the rights of the worker
            let token = authorization
                .as_deref()
                .and_then(|value| value.split_once(' '))
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map(|(_, token)| token.trim())
                .ok_or_else(|| {
                    StepError::abort(
                        "the step runs as the user, for which the worker has to sign in to graphpg: set `oauth` of the endpoint",
                        "",
                    )
                })?;
            authorization = Some(format!("GraphpgRun {token}"));
            request = request.header("x-graphpg-run", telemetry::run_id().unwrap_or_default());
        }
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        // What graphpg logs, and tells the triggers of what it writes
        let configured = endpoint.headers.keys();
        if !configured
            .into_iter()
            .any(|name| name.eq_ignore_ascii_case("x-request-id"))
        {
            request = request.header("x-request-id", telemetry::run_id().unwrap_or_default());
        }
        let body = json!({ "query": query, "variables": variables.unwrap_or_else(|| json!({})) });
        let (status, _, body) = send(request.json(&body), MAX_OUTPUT).await?;
        let mut body = serde_json::from_slice::<Value>(&body).unwrap_or_default();

        let errors = body.get("errors").and_then(Value::as_array);
        if let Some(first) = errors.and_then(|errors| errors.first()) {
            let code = first["extensions"]["code"].as_str();
            let summary = format!(
                "the GraphQL API answered with an error ({})",
                code.map_or_else(|| status.to_string(), str::to_string)
            );
            let details = body["errors"].to_string();
            return Err(
                if retryable(status) || code.is_some_and(|c| RETRYABLE_CODES.contains(&c)) {
                    StepError::retry(summary, details)
                } else {
                    StepError::abort(summary, details)
                },
            );
        }
        if !status.is_success() {
            return Err(status_error("the GraphQL API", status, &body));
        }
        match body.get_mut("data") {
            Some(data) if !data.is_null() => Ok(data.take()),
            _ => Err(StepError::abort(
                "the answer is not from a GraphQL API",
                "it has no `data`",
            )),
        }
    }

    async fn request(
        &self,
        action: &StepAction,
        key: &str,
        link: Option<Value>,
        params: Option<Value>,
        body: Option<Value>,
        user: Option<&Session>,
    ) -> Result<Value, StepError> {
        let StepAction::Http {
            connection: name,
            method,
            url,
            headers,
            timeout,
            response,
            ..
        } = action
        else {
            return Err(StepError::abort("the step has the wrong inputs", ""));
        };
        // Such as a link to a file, which many servers keep elsewhere
        let plain = name.is_none() && headers.is_empty() && body.is_none();
        let client = if plain { &self.anywhere } else { &self.http };
        let mut all = HeaderMap::new();
        let mut set = |headers: &BTreeMap<String, String>| -> Result<(), StepError> {
            for (name, value) in headers {
                let invalid = || StepError::abort(format!("the header `{name}` is not valid"), "");
                let value = HeaderValue::from_str(value).map_err(|_| invalid())?;
                let name = HeaderName::try_from(name.as_str()).map_err(|_| invalid())?;
                all.insert(name, value);
            }
            Ok(())
        };
        set(headers)?;
        let mut access = None;
        let url = if let Some(name) = name {
            let base = connection(&self.config.worker.http, "http", Some(name))
                .map_err(|err| StepError::abort(err, ""))?;
            access = base.access.as_deref();
            set(&base.headers)?;
            let url =
                below(&base.url, url).map_err(|err| StepError::abort("`url` is wrong", err))?;
            request_url(&url, params)?
        } else if let Some(link) = link {
            let url = link
                .as_str()
                .and_then(|link| Url::parse(link).ok())
                .filter(|url| ["http", "https"].contains(&url.scheme()))
                .ok_or_else(|| StepError::abort("`link` is not an address", &link))?;
            add_query(url, params_object(params)?)
        } else {
            request_url(url, params)?
        };

        let method = match method {
            HttpMethod::Get => reqwest::Method::GET,
            HttpMethod::Post => reqwest::Method::POST,
            HttpMethod::Put => reqwest::Method::PUT,
            HttpMethod::Patch => reqwest::Method::PATCH,
            HttpMethod::Delete => reqwest::Method::DELETE,
        };
        if let Some(user) = user {
            user.check(&self.pool, access, method.as_str(), &[url.as_str()])
                .await?;
        }
        let mut request = client
            .request(method, url)
            .timeout(timeout.map_or(HTTP_TIMEOUT, |t| t.0))
            .header("idempotency-key", key);
        if let Some(traceparent) = telemetry::traceparent() {
            request = request.header("traceparent", traceparent);
        }
        if let Some(body) = body {
            // A text is sent as it is, with the content type of `headers`
            request = match body {
                Value::String(text) => request.body(text),
                body => request.json(&body),
            };
        }
        let limit = if action.reads_file() {
            MAX_FILE
        } else {
            MAX_OUTPUT
        };
        // `headers` replaces, so that a content type of its own is not sent twice
        let (status, headers, body) = send(request.headers(all), limit).await?;
        if !status.is_success() {
            return Err(status_error(
                "the server",
                status,
                &decode(ContentKind::Auto, body),
            ));
        }
        let mut output = json!({ "status": status.as_u16() });
        if *response == ContentKind::Base64 {
            output["size"] = json!(body.len());
            output["content_type"] = json!(headers
                .get("content-type")
                .and_then(|kind| kind.to_str().ok()));
        }
        output["body"] = decode(*response, body);
        Ok(output)
    }

    async fn enqueue(
        &self,
        job_id: &str,
        step: &str,
        target: &str,
        payloads: Option<Value>,
        user: Option<&Session>,
    ) -> Result<Value, StepError> {
        let payloads = match payloads {
            Some(Value::Array(payloads)) => payloads,
            Some(Value::Null) | None => Vec::new(),
            Some(payload) => vec![payload],
        };
        let queue = match self.config.worker.targets.get(target) {
            Some(target) => Some(target.queue().to_string()),
            None => store::queue(&self.pool, &self.schema, target).await?,
        };
        let queue = queue
            .as_deref()
            .ok_or_else(|| StepError::abort(format!("unknown target `{target}`"), ""))?;
        let max_attempts = self
            .config
            .effective_queues()
            .get(queue)
            .map_or(10, QueueConfig::effective_max_attempts);
        let run_at = Utc::now();
        let count = payloads.len();
        // The same keys when the step runs again: no job is added twice
        let keys: Vec<String> = (0..count)
            .map(|n| format!("workflow:{job_id}:{step}:{n}"))
            .collect();
        let jobs: Vec<NewJob<'_>> = payloads
            .into_iter()
            .zip(&keys)
            .map(|(payload, key)| NewJob {
                queue,
                target,
                payload: self.sealer.seal(&payload),
                run_at,
                idempotency_key: Some(key),
                priority: 0,
                max_attempts,
                job_key_mode: JobKeyMode::Dedupe,
                flags: Vec::new(),
            })
            .collect();
        for chunk in jobs.chunks(ENQUEUE_CHUNK) {
            db::enqueue_many_jobs(&self.pool, &self.schema, chunk, user).await?;
        }
        Ok(json!({ "jobs": count }))
    }
}

/// The span of a step. It says nothing about the data, which steps can only show in the board.
fn span(step: &StepConfig) -> Span {
    // Tempo and others draw a line to the server that continues the trace
    let kind = match step.action {
        StepAction::Http { .. } | StepAction::Graphql { .. } => "client",
        StepAction::Enqueue { .. } => "producer",
        _ => "internal",
    };
    tracing::info_span!(
        "workflow.step",
        otel.name = %step.name,
        otel.kind = kind,
        otel.status_code = tracing::field::Empty,
        otel.status_message = tracing::field::Empty,
        step = %step.name,
        kind = step.action.kind(),
        outcome = tracing::field::Empty,
    )
}

fn note(span: &Span, result: &Result<Outcome, StepError>) {
    let outcome = match result {
        Ok(Outcome::Done(_)) => "done",
        Ok(Outcome::Skipped) => "skipped",
        Ok(Outcome::Waiting(_)) => "waiting",
        Err(_) => "failed",
    };
    span.record("outcome", outcome);
    if let Err(err) = result {
        span.record("otel.status_code", "ERROR");
        span.record("otel.status_message", err.summary.as_str());
    }
}

fn retryable(status: StatusCode) -> bool {
    status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
}

pub(crate) fn status_error(who: &str, status: StatusCode, body: &Value) -> StepError {
    let summary = format!("{who} answered {status}");
    if retryable(status) {
        StepError::retry(summary, body)
    } else {
        StepError::abort(summary, body)
    }
}

/// The beginning of the answer.
pub(crate) async fn start(
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, StepError> {
    let response = request.send().await.map_err(not_sent)?;
    if let Some(to) = redirects::target(response.status(), response.url(), response.headers()) {
        return Err(StepError::abort(
            format!("the server sends the request on to {to}, where the worker does not follow: use that address if it is right"),
            "",
        ));
    }
    Ok(response)
}

fn not_sent(err: reqwest::Error) -> StepError {
    // A link can be a secret by itself
    let err = err.without_url();
    if err.is_builder() {
        StepError::abort("the request is not valid", err)
    } else {
        StepError::retry("the request failed", err)
    }
}

/// The answer, with a body of at most `limit`.
pub(crate) async fn send(
    request: reqwest::RequestBuilder,
    limit: usize,
) -> Result<(StatusCode, HeaderMap, Vec<u8>), StepError> {
    let mut response = start(request).await?;
    let (status, headers) = (response.status(), std::mem::take(response.headers_mut()));
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(not_sent)? {
        if body.len() + chunk.len() > limit {
            let limit = limit / 1024 / 1024;
            return Err(StepError::abort(
                format!("the answer is larger than {limit} MB"),
                "",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, headers, body))
}

/// `body` as JSON.
pub(crate) fn decode(kind: ContentKind, body: Vec<u8>) -> Value {
    let text = |body: &[u8]| Value::from(String::from_utf8_lossy(body));
    match kind {
        ContentKind::Auto => serde_json::from_slice(&body).unwrap_or_else(|_| text(&body)),
        ContentKind::Text => text(&body),
        ContentKind::Base64 => Value::from(BASE64_STANDARD.encode(body)),
    }
}

/// What is stored of a step that read a file.
fn without_file(output: &Value) -> Value {
    let mut output = output.clone();
    if let Some(fields) = output.as_object_mut() {
        for field in ["content", "body", "url"] {
            if let Some(value) = fields.get_mut(field) {
                *value = Value::from("(not stored)");
            }
        }
    }
    output
}

/// The way out of a step with that result.
fn exit(action: &StepAction, output: &Value) -> Option<&'static str> {
    match action {
        StepAction::If { .. } => Some(if output == &Value::Bool(true) {
            "yes"
        } else {
            "no"
        }),
        StepAction::Wait { .. } => Some(if output["outcome"] == "received" {
            "received"
        } else {
            "timeout"
        }),
        _ => None,
    }
}

/// A date and time as text, or seconds since 1970 as jq has them.
fn moment(value: &Value) -> Result<DateTime<Utc>, StepError> {
    match value {
        Value::String(text) => DateTime::parse_from_rfc3339(text).ok().map(|t| t.to_utc()),
        #[allow(clippy::cast_possible_truncation)]
        Value::Number(seconds) => seconds
            .as_f64()
            .and_then(|seconds| DateTime::from_timestamp_millis((seconds * 1000.0) as i64)),
        _ => None,
    }
    .filter(|time| *time <= Utc::now() + chrono::TimeDelta::days(366))
    .ok_or_else(|| {
        let summary = "`until` is not a time like 2030-01-31T09:00:00Z within a year";
        StepError::abort(summary, value)
    })
}

fn params_object(params: Option<Value>) -> Result<Map<String, Value>, StepError> {
    match params {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(params)) => Ok(params),
        Some(_) => Err(StepError::abort("`params` is not an object", "")),
    }
}

fn plain(value: Value) -> String {
    match value {
        Value::String(text) => text,
        value => value.to_string(),
    }
}

fn add_query(mut url: Url, params: Map<String, Value>) -> Url {
    if !params.is_empty() {
        let mut query = url.query_pairs_mut();
        for (name, value) in params {
            match value {
                Value::Null => {}
                Value::Array(values) => {
                    for value in values {
                        query.append_pair(&name, &plain(value));
                    }
                }
                value => {
                    query.append_pair(&name, &plain(value));
                }
            }
        }
    }
    url
}

/// `template` with the `{name}` of its path replaced, and the other `params` as query string.
fn request_url(template: &str, params: Option<Value>) -> Result<Url, StepError> {
    let invalid = |details: String| StepError::abort("the URL cannot be made", details);
    let mut params = params_object(params)?;
    // Whole segments are set by the URL library, which encodes them: a value cannot leave its place
    let mut url = Url::parse(template).map_err(|err| invalid(err.to_string()))?;
    let path = url.path().replace("%7B", "{").replace("%7D", "}");
    if path.contains('{') {
        let mut segments = Vec::new();
        for segment in path.split('/').skip(1) {
            let mut filled = String::new();
            let mut rest = segment;
            while let Some((before, after)) = rest.split_once('{') {
                let (name, after) = after
                    .split_once('}')
                    .ok_or_else(|| invalid("a `{` is not closed".into()))?;
                let value = params
                    .remove(name)
                    .filter(|value| !value.is_null())
                    .map(plain)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| invalid(format!("`params` has no `{name}`")))?;
                filled.push_str(before);
                filled.push_str(&value);
                rest = after;
            }
            filled.push_str(rest);
            if filled == "." || filled == ".." {
                return Err(invalid("a part of the path is `.` or `..`".into()));
            }
            segments.push(filled);
        }
        url.path_segments_mut()
            .map_err(|()| invalid("it has no path".into()))?
            .clear()
            .extend(segments);
    }
    Ok(add_query(url, params))
}

/// `value` if it is not too large, without the NUL characters that PostgreSQL cannot store.
fn storable(mut value: Value) -> Result<Value, StepError> {
    fn clean(value: &mut Value) {
        match value {
            Value::String(text) => text.retain(|c| c != '\0'),
            Value::Array(values) => values.iter_mut().for_each(clean),
            Value::Object(map) => {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(key, mut value)| {
                        clean(&mut value);
                        (key.replace('\0', ""), value)
                    })
                    .collect();
            }
            _ => {}
        }
    }
    let text = value.to_string();
    if text.len() > MAX_OUTPUT {
        return Err(StepError::abort("the result is larger than 10 MB", ""));
    }
    if text.contains("\\u0000") {
        clean(&mut value);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_take_parameters_without_leaving_their_place() {
        let url = |template, params| {
            request_url(template, Some(params))
                .map(|url| url.to_string())
                .map_err(|err| err.details)
        };
        assert_eq!(
            url(
                "https://api.test/v1/orders/{id}/x-{n}?a=1",
                json!({"id": "a/b?c#d %2e", "n": 5, "tag": ["x", "y&z"], "none": null})
            ),
            Ok("https://api.test/v1/orders/a%2Fb%3Fc%23d%20%252e/x-5?a=1&tag=x&tag=y%26z".into())
        );
        for id in [json!(".."), json!("."), json!(""), json!(null)] {
            assert!(url("https://api.test/{id}/x", json!({ "id": id })).is_err());
        }
        assert!(url("https://api.test/{id}", json!({})).is_err());
        assert!(url("https://api.test/", json!([1])).is_err());
    }

    #[test]
    fn results_can_be_stored() {
        let Ok(value) = storable(json!({"a\0": ["b\0c", {"d": "\0"}]})) else {
            panic!("storable");
        };
        assert_eq!(value, json!({"a": ["bc", {"d": ""}]}));
        assert!(storable(json!("x".repeat(MAX_OUTPUT))).is_err());
    }

    fn step(yaml: &str) -> Result<Step, (&'static str, String)> {
        Step::new(&serde_yaml::from_str(yaml).expect("a step"))
    }

    #[test]
    fn templates_escape_html_only_in_html() {
        let step = step(
            "{ name: mail, kind: email, to: .payload.to, subject: 'Hi {{ payload.name }}',
               html: '<b>{{ payload.name }}</b>{% if payload.nick %}!{% endif %}{{ payload.none }}' }",
        )
        .unwrap_or_else(|(field, err)| panic!("{field}: {err}"));
        let context = json!({"payload": {"to": "a@b.test", "name": "<Ann>", "none": null}});
        let Ok(Some(Inputs::Email(email))) = step.inputs(&context) else {
            panic!("an email");
        };
        assert_eq!(email.subject, "Hi <Ann>");
        assert_eq!(email.html.as_deref(), Some("<b>&lt;Ann&gt;</b>"));
        // A name that is not there is a mistake, not an empty text
        assert!(step
            .inputs(&json!({"payload": {"to": "a@b.test"}}))
            .is_err());
    }

    #[test]
    fn steps_tell_which_field_is_wrong() {
        let field = |yaml| step(yaml).err().map(|(field, _)| field);
        assert_eq!(
            field("{name: a, kind: map, expression: '.a |'}"),
            Some("expression")
        );
        assert_eq!(
            field("{name: a, kind: map, expression: ., when: nope}"),
            Some("when")
        );
        assert_eq!(
            field("{name: a, kind: email, to: ., subject: '{{ a', text: x}"),
            Some("subject")
        );
    }

    #[test]
    fn files_are_read_again_only_for_steps_that_could_use_them() {
        let uses = |yaml: &str| {
            let config = serde_yaml::from_str(yaml).unwrap();
            step(yaml).ok().unwrap().may_use(&config, "file")
        };
        assert!(uses(
            "{name: a, kind: map, expression: .steps.file.content}"
        ));
        assert!(uses(
            "{name: a, kind: map, expression: '.steps[\"fi\" + \"le\"]'}"
        ));
        assert!(uses("{name: a, kind: map, expression: '.steps | keys'}"));
        assert!(!uses("{name: a, kind: map, expression: .steps.other.id}"));
    }

    #[test]
    fn moments_are_texts_or_seconds() {
        assert_eq!(
            moment(&json!("2020-01-01T00:00:00+01:00")).unwrap(),
            moment(&json!(1_577_833_200)).unwrap()
        );
        for value in [
            json!(null),
            json!("tomorrow"),
            json!("9999-01-01T00:00:00Z"),
            json!(1e300),
        ] {
            assert!(moment(&value).is_err(), "{value}");
        }
    }
}
