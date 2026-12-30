//! The user of a run, whose rights the steps with `run_as: user` have.
//!
//! graphpg names the settings (role and claims) it gives a signed-in user's transaction, and
//! `enqueue` keeps their values in the job (`<schema>.current_session`). There is no token in it:
//! it is of use only to who can already write jobs. The values are removed once the run is done, or
//! too old to be used (`<schema>.forget_users`).

use crate::workflow::StepError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use std::time::Duration;

#[derive(Clone, PartialEq, Deserialize, Serialize)]
pub struct Session {
    pub user: String,
    /// When the user made the request that led to the run.
    pub at: DateTime<Utc>,
    /// The role and the claims, as `(setting, value)`.
    settings: Vec<(String, Option<String>)>,
}

/// Without the claims, which can be personal.
impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("at", &self.at)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// The user of a run, or why no step can have their rights.
    pub(crate) fn usable(session: Option<&Self>, max_age: Duration) -> Result<&Self, StepError> {
        let session = session.ok_or_else(|| {
            StepError::abort(
                "the step runs as the user, and no signed-in user started this run",
                "",
            )
        })?;
        let age = (Utc::now() - session.at).to_std().unwrap_or_default();
        if age > max_age {
            return Err(StepError::abort(
                "the step runs as the user, whose request is too long ago (`worker.users.max_age`)",
                format!("it was at {}", session.at),
            ));
        }
        if session.settings.is_empty() {
            return Err(StepError::abort(
                "the step runs as the user, whose claims were removed when the run ended",
                "",
            ));
        }
        let role = session.settings.iter().find(|(name, _)| name == "role");
        if !role
            .is_some_and(|(_, role)| role.as_deref().is_some_and(|r| !["", "none"].contains(&r)))
        {
            // The rights would be those of the worker
            return Err(StepError::abort(
                "the step runs as the user, whose requests have no role: set `auth.roles.authenticated` of graphpg",
                "",
            ));
        }
        Ok(session)
    }

    /// Gives the open transaction the rights of the user.
    pub(crate) async fn apply(&self, conn: &mut PgConnection) -> Result<(), sqlx::Error> {
        let names: Vec<&str> = self
            .settings
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        let own = [
            ("request.user", self.user.clone()),
            ("request.session", json!(names).to_string()),
            ("request.session_at", self.at.to_rfc3339()),
        ];
        // The role last: it may not be allowed to do any of this
        let is_role = |name: &str| name == "role";
        let claims = self.settings.iter().filter(|(name, _)| !is_role(name));
        let role = self.settings.iter().filter(|(name, _)| is_role(name));
        let all = claims
            .chain(role)
            .map(|(name, value)| (name.as_str(), value.clone().unwrap_or_default()));
        let (names, values): (Vec<&str>, Vec<String>) = own.into_iter().chain(all).unzip();
        sqlx::query(
            "SELECT count(set_config(s.name, s.value, true)) FROM unnest($1::text[], $2::text[]) AS s(name, value)",
        )
        .bind(names)
        .bind(values)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// What `query` of a connection answers with the rights of the user, such as their bucket.
    pub(crate) async fn value(&self, pool: &PgPool, query: &str) -> Result<String, StepError> {
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        self.apply(&mut tx).await?;
        let sql = format!("SELECT ({}\n)::text", query.trim().trim_end_matches(';'));
        let value: Option<String> = sqlx::query_scalar(AssertSqlSafe(sql))
            .fetch_one(&mut *tx)
            .await?;
        tx.rollback().await?;
        value
            .filter(|value| !value.is_empty())
            .ok_or_else(|| StepError::abort("the user has no bucket", ""))
    }

    /// Which of `things` the user may use, by the `access` query of a connection.
    pub(crate) async fn allowed(
        &self,
        pool: &PgPool,
        access: &str,
        operation: &str,
        things: &[&str],
    ) -> Result<Vec<bool>, StepError> {
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        self.apply(&mut tx).await?;
        let sql = format!(
            "SELECT coalesce(({}\n), false)",
            access.trim().trim_end_matches(';')
        );
        let mut allowed = Vec::with_capacity(things.len());
        for thing in things {
            let answer: bool = sqlx::query_scalar(AssertSqlSafe(sql.as_str()))
                .bind(thing)
                .bind(operation)
                .fetch_one(&mut *tx)
                .await?;
            allowed.push(answer);
        }
        tx.rollback().await?;
        Ok(allowed)
    }

    /// Fails unless the user may use all of `things`.
    pub(crate) async fn check(
        &self,
        pool: &PgPool,
        access: Option<&str>,
        operation: &str,
        things: &[&str],
    ) -> Result<(), StepError> {
        let access = access.ok_or_else(|| {
            StepError::abort(
                "the step runs as the user, and its connection has no `access` query",
                "",
            )
        })?;
        let allowed = self.allowed(pool, access, operation, things).await?;
        match allowed.iter().position(|allowed| !allowed) {
            None => Ok(()),
            Some(n) => Err(StepError::abort(
                "the user has no access to this",
                format!("{operation} {}", things[n]),
            )),
        }
    }
}
