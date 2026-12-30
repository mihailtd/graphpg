//! Jobs written in Rust, for a worker of your own that has this crate as a library.
//!
//! A job is a target of the configuration with `kind: rust`, so queues, retries, pauses, schedules,
//! encryption and the UI work as for every other target.
//!
//! ```ignore
//! #[derive(Serialize, Deserialize)]
//! struct SendEmail { to: String }
//!
//! impl Job for SendEmail {
//!     const TARGET: &'static str = "send_email";
//! }
//!
//! async fn send_email(job: SendEmail, run: Run) -> Result<(), JobError> {
//!     mailer::send(&job.to, &run.job_id).await?;
//!     Ok(())
//! }
//!
//! let jobs = Jobs::new(&config);
//! jobs.add(&SendEmail { to }).run_at(tomorrow).enqueue(&mut *transaction).await?;
//!
//! run_with_handlers(pool, config, Mode::Prod, Handlers::new().handle(send_email), shutdown).await?;
//! ```

use crate::config::{QueueConfig, StepAction, TargetConfig, WorkerConfig};
use crate::db::{self, JobKeyMode};
use crate::executor::ExecutionError;
use crate::sealing::Sealer;
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgExecutor, PgPool};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// The data of a job, which is its payload as JSON.
pub trait Job: Serialize + DeserializeOwned + Send + 'static {
    /// Its target in the configuration, with `kind: rust`.
    const TARGET: &'static str;
}

/// One try of a job.
#[derive(Clone)]
pub struct Run {
    pub job_id: String,
    /// The step, when a workflow calls the function.
    pub step: Option<String>,
    /// From 1.
    pub attempt: usize,
    /// That of the worker.
    pub pool: PgPool,
}

impl Run {
    /// The same for every try, and another for each step: use it to do things only once.
    pub fn key(&self) -> String {
        match &self.step {
            Some(step) => format!("{}:{step}", self.job_id),
            None => self.job_id.clone(),
        }
    }
}

/// Why a job is not done. `?` makes one of any error, and the job is tried again.
#[derive(Debug)]
pub struct JobError(ExecutionError);

impl JobError {
    /// Fails with a message, and is tried again.
    pub fn retry(message: impl Into<String>) -> Self {
        Self(ExecutionError::Retryable(message.into()))
    }

    /// Fails for good: it would only fail again.
    pub fn abort(message: impl Into<String>) -> Self {
        Self(ExecutionError::Abort(message.into()))
    }

    /// Is put off, which does not count as a try.
    pub fn snooze(delay: Duration, reason: impl Into<String>) -> Self {
        Self(ExecutionError::Snooze {
            delay,
            reason: reason.into(),
        })
    }
}

impl<E: std::error::Error> From<E> for JobError {
    fn from(error: E) -> Self {
        let mut message = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            message = format!("{message}: {cause}");
            source = cause.source();
        }
        Self::retry(message)
    }
}

type Handler =
    Arc<dyn Fn(Value, Run) -> BoxFuture<'static, Result<Value, ExecutionError>> + Send + Sync>;

/// The functions that do the jobs, and those that steps of workflows call.
#[derive(Clone, Default)]
pub struct Handlers {
    /// By target.
    jobs: BTreeMap<&'static str, Handler>,
    steps: BTreeMap<&'static str, Handler>,
}

fn handler<I, O, F, R>(name: &'static str, function: F) -> Handler
where
    I: DeserializeOwned + Send + 'static,
    O: Serialize,
    F: Fn(I, Run) -> R + Send + Sync + 'static,
    R: Future<Output = Result<O, JobError>> + Send + 'static,
{
    Arc::new(move |input, run| {
        let work = serde_json::from_value(input).map(|input| function(input, run));
        Box::pin(async move {
            let work = work.map_err(|err| {
                ExecutionError::Abort(format!("`{name}` cannot read what it gets: {err}"))
            })?;
            let output = work.await.map_err(|err| err.0)?;
            serde_json::to_value(output).map_err(|err| {
                ExecutionError::Abort(format!("the result of `{name}` is not JSON: {err}"))
            })
        })
    })
}

impl Handlers {
    pub fn new() -> Self {
        Self::default()
    }

    /// `handler` does the jobs of type `J`. It is dropped at an `.await` when the job takes longer
    /// than the `timeout` of its queue.
    #[must_use]
    pub fn handle<J, F, R>(mut self, handler: F) -> Self
    where
        J: Job,
        F: Fn(J, Run) -> R + Send + Sync + 'static,
        R: Future<Output = Result<(), JobError>> + Send + 'static,
    {
        let run = self::handler(J::TARGET, handler);
        assert!(
            self.jobs.insert(J::TARGET, run).is_none(),
            "`{}` has two handlers",
            J::TARGET
        );
        self
    }

    /// `function` can be called by steps of workflows with `kind: rust` and `function: <name>`. It
    /// gets the `input` of the step, and what it returns is the result of the step.
    #[must_use]
    pub fn step<I, O, F, R>(mut self, name: &'static str, function: F) -> Self
    where
        I: DeserializeOwned + Send + 'static,
        O: Serialize,
        F: Fn(I, Run) -> R + Send + Sync + 'static,
        R: Future<Output = Result<O, JobError>> + Send + 'static,
    {
        let run = handler(name, function);
        assert!(
            self.steps.insert(name, run).is_none(),
            "there are two functions `{name}` for steps"
        );
        self
    }

    pub(crate) async fn run_step(
        &self,
        name: &str,
        input: Value,
        run: Run,
    ) -> Result<Value, ExecutionError> {
        match self.steps.get(name) {
            Some(function) => function(input, run).await,
            // Another worker, or the next version of this one, may have it
            None => Err(ExecutionError::Retryable(format!(
                "this worker has no function `{name}`"
            ))),
        }
    }

    pub(crate) async fn run(
        &self,
        target: &str,
        payload: Value,
        run: Run,
    ) -> Result<(), ExecutionError> {
        match self.jobs.get(target) {
            Some(handler) => handler(payload, run).await.map(|_| ()),
            None => Err(ExecutionError::Retryable(format!(
                "this worker has no handler for `{target}`"
            ))),
        }
    }

    /// Checks that every `kind: rust` target has a handler and the other way round.
    pub(crate) fn check(&self, config: &WorkerConfig) -> Result<(), String> {
        let targets = &config.worker.targets;
        for (name, target) in targets {
            if matches!(target, TargetConfig::Rust { .. }) && !self.jobs.contains_key(name.as_str())
            {
                return Err(format!(
                    "worker.targets.{name} is of kind `rust`, but this program has no handler for it"
                ));
            }
        }
        for (name, target) in targets {
            let TargetConfig::Workflow(workflow) = target else {
                continue;
            };
            for step in &workflow.steps {
                if let StepAction::Rust { function, .. } = &step.action {
                    if !self.steps.contains_key(function.as_str()) {
                        return Err(format!(
                            "step `{}` of worker.targets.{name} calls `{function}`, which this program does not have",
                            step.name
                        ));
                    }
                }
            }
        }
        for name in self.jobs.keys() {
            if !matches!(targets.get(*name), Some(TargetConfig::Rust { .. })) {
                return Err(format!(
                    "the handler of `{name}` needs a target of that name in worker.targets, with `kind: rust`"
                ));
            }
        }
        Ok(())
    }
}

/// Adds jobs, to the queue that the configuration has for them.
#[derive(Clone)]
pub struct Jobs {
    config: Arc<WorkerConfig>,
    sealer: Sealer,
}

impl Jobs {
    pub fn new(config: &WorkerConfig) -> Self {
        Self {
            config: Arc::new(config.clone()),
            sealer: Sealer::of(config),
        }
    }

    /// A job to `enqueue`.
    pub fn add<'a, J: Job>(&'a self, job: &'a J) -> NewJob<'a, J> {
        NewJob {
            jobs: self,
            job,
            run_at: None,
            priority: 0,
            key: None,
            flags: Vec::new(),
        }
    }
}

#[must_use = "`enqueue` adds the job"]
pub struct NewJob<'a, J> {
    jobs: &'a Jobs,
    job: &'a J,
    run_at: Option<DateTime<Utc>>,
    priority: i32,
    key: Option<(&'a str, JobKeyMode)>,
    flags: Vec<&'a str>,
}

impl<'a, J: Job> NewJob<'a, J> {
    pub fn run_at(mut self, at: DateTime<Utc>) -> Self {
        self.run_at = Some(at);
        self
    }

    /// Higher ones come first.
    pub fn priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    /// The idempotency key, and what happens to a job that has it already.
    pub fn key(mut self, key: &'a str, mode: JobKeyMode) -> Self {
        self.key = Some((key, mode));
        self
    }

    /// Lets people pause the job with others that have the flag.
    pub fn flag(mut self, flag: &'a str) -> Self {
        self.flags.push(flag);
        self
    }

    /// Adds the job and returns its id. With a transaction, the job is there once that commits.
    pub async fn enqueue(self, executor: impl PgExecutor<'_>) -> Result<String, sqlx::Error> {
        let invalid = |message: String| sqlx::Error::Configuration(message.into());
        let config = &self.jobs.config;
        let target = config.worker.targets.get(J::TARGET);
        let queue = target
            .map(TargetConfig::queue)
            .ok_or_else(|| invalid(format!("`{}` is not in worker.targets", J::TARGET)))?;
        let max_attempts = config
            .effective_queues()
            .get(queue)
            .map_or(10, QueueConfig::effective_max_attempts);
        let payload = serde_json::to_value(self.job).map_err(|err| invalid(err.to_string()))?;
        let (key, mode) = self.key.unzip();
        db::enqueue_job_with_flags(
            executor,
            &config.worker.schema,
            queue,
            J::TARGET,
            &self.jobs.sealer.seal(&payload),
            self.run_at.unwrap_or_else(Utc::now),
            key,
            self.priority,
            max_attempts,
            mode.unwrap_or(JobKeyMode::Dedupe),
            &self.flags,
        )
        .await
    }
}
