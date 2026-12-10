// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! A personal agent's persistent environment (`docs/agents-environment.md`).
//!
//! One row means the owner turned the environment on. Its runtime state —
//! running, suspended, which services answer — comes live from the runner and
//! is never copied here; this table only records what was asked for and the
//! last provisioning or deletion failure the runner reported.
//!
//! The `agent_id` references `agents(principal_id)` with `ON DELETE CASCADE`,
//! so deleting the agent (by any path, including the account-deletion cascade)
//! removes the row; the workspace-cleanup sweeper still asks the runner to
//! delete the environment itself.

use aiplane_core::server::db::{DbError, Pool, WriteTx};
use jiff::Timestamp;
use sqlx::Row;

use super::agent_audit::{self, AuditKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvironmentState {
    Provisioning,
    Ready,
    Failed,
    Deleting,
}

impl EnvironmentState {
    /// The stored token, and the value the JSON API reports for the row's state.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provisioning => "provisioning",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Deleting => "deleting",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "provisioning" => Some(Self::Provisioning),
            "ready" => Some(Self::Ready),
            "failed" => Some(Self::Failed),
            "deleting" => Some(Self::Deleting),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEnvironment {
    pub agent_id: String,
    pub state: EnvironmentState,
    /// The last provisioning or deletion failure, as the runner reported it.
    pub error: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

fn decode_row(row: &sqlx::sqlite::SqliteRow) -> Result<AgentEnvironment, DbError> {
    let state: String = row.try_get("state")?;
    let state = EnvironmentState::parse(&state).ok_or_else(|| DbError::Decode {
        column: "state",
        source: anyhow::anyhow!("agent environment state `{state}` is not a stored state"),
    })?;
    Ok(AgentEnvironment {
        agent_id: row.try_get("agent_id")?,
        state,
        error: row.try_get("error")?,
        created_at: super::parse_ts(row.try_get("created_at")?, "created_at")?,
        updated_at: super::parse_ts(row.try_get("updated_at")?, "updated_at")?,
    })
}

/// The environment of one agent, when its owner turned it on.
pub async fn get(pool: &Pool, agent_id: &str) -> Result<Option<AgentEnvironment>, DbError> {
    let row = sqlx::query(
        "SELECT agent_id, state, error, created_at, updated_at
         FROM agent_environments WHERE agent_id = ?",
    )
    .bind(agent_id)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(decode_row).transpose()
}

/// Whether tools of this agent run in its environment: a row in state
/// `ready` is the gateway's half of the answer (permission is the other).
pub async fn is_ready(pool: &Pool, agent_id: &str) -> Result<bool, DbError> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM agent_environments WHERE agent_id = ? AND state = 'ready'",
    )
    .bind(agent_id)
    .fetch_one(pool)
    .await?
        > 0)
}

/// Record that the owner wants an environment (re)provisioned: insert the row
/// or move an existing one back to `provisioning` and clear the old error.
/// A retry after a failure is exactly this call again.
pub async fn provision(pool: &Pool, agent_id: &str) -> Result<(), DbError> {
    let now = Timestamp::now().to_string();
    sqlx::query(
        "INSERT INTO agent_environments (agent_id, state, error, created_at, updated_at)
         VALUES (?, 'provisioning', NULL, ?, ?)
         ON CONFLICT(agent_id) DO UPDATE SET
             state = 'provisioning', error = NULL, updated_at = excluded.updated_at",
    )
    .bind(agent_id)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// The runner confirmed the environment: mark it `ready` and record
/// `agent_environment_enabled` for its actor on the same transaction. A row
/// already `ready` (an idempotent re-enable) updates nothing and records
/// nothing. `Ok(false)` when there is no row — the agent was deleted.
pub async fn mark_ready(pool: &Pool, agent_id: &str, actor_id: &str) -> Result<bool, DbError> {
    let mut tx = WriteTx::begin(pool).await?;
    let now = Timestamp::now().to_string();
    let changed = sqlx::query(
        "UPDATE agent_environments SET state = 'ready', error = NULL, updated_at = ?
         WHERE agent_id = ? AND state != 'ready'",
    )
    .bind(&now)
    .bind(agent_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 1 {
        agent_audit::append(
            &mut tx,
            agent_audit::NewEvent::new(
                AuditKind::AgentEnvironmentEnabled,
                agent_id,
                serde_json::json!({ "state": "ready" }),
            )
            .by(Some(actor_id)),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(changed == 1)
}

/// The runner refused provisioning or deletion: keep the row, store its
/// error text for the owner to read, and leave the previous `created_at`.
pub async fn mark_failed(pool: &Pool, agent_id: &str, error: &str) -> Result<bool, DbError> {
    let now = Timestamp::now().to_string();
    Ok(sqlx::query(
        "UPDATE agent_environments SET state = 'failed', error = ?, updated_at = ?
         WHERE agent_id = ?",
    )
    .bind(error)
    .bind(&now)
    .bind(agent_id)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// The owner asked to delete the environment: mark `deleting` before the
/// runner call, so a lost response shows as a deletion in progress rather
/// than as a healthy environment.
pub async fn mark_deleting(pool: &Pool, agent_id: &str) -> Result<bool, DbError> {
    let now = Timestamp::now().to_string();
    Ok(sqlx::query(
        "UPDATE agent_environments SET state = 'deleting', updated_at = ?
         WHERE agent_id = ?",
    )
    .bind(&now)
    .bind(agent_id)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// The runner confirmed deletion: remove the row and record
/// `agent_environment_deleted` for its actor on the same transaction,
/// but only while the row is still in `deleting`: a concurrent deletion
/// already removed it.
/// `Ok(false)` when there is no row in `deleting`.
pub async fn retire(pool: &Pool, agent_id: &str, actor_id: &str) -> Result<bool, DbError> {
    let mut tx = WriteTx::begin(pool).await?;
    let deleted =
        sqlx::query("DELETE FROM agent_environments WHERE agent_id = ? AND state = 'deleting'")
            .bind(agent_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    if deleted == 1 {
        agent_audit::append(
            &mut tx,
            agent_audit::NewEvent::new(
                AuditKind::AgentEnvironmentDeleted,
                agent_id,
                serde_json::json!({}),
            )
            .by(Some(actor_id)),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(deleted == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{agents, system_principals::NewPrincipal};
    use aiplane_core::server::db::{
        self,
        users::{self, User},
    };
    use std::path::Path;

    async fn pool() -> Pool {
        let pool = db::open(Path::new(":memory:")).await.unwrap();
        let now = Timestamp::now();
        users::upsert(
            &pool,
            &User {
                id: "alice".into(),
                email: "alice@example.com".into(),
                name: None,
                roles: vec![],
                created_at: now,
                updated_at: now,
                timezone: None,
                speech_voice: None,
            },
        )
        .await
        .unwrap();
        pool
    }

    async fn owned_agent(pool: &Pool, name: &str) -> String {
        let (_, owned_agent) = agents::create_personal_agent(
            pool,
            &NewPrincipal {
                name,
                display: name,
                description: "",
            },
            r#"{"main":{}}"#,
            "alice",
            4,
        )
        .await
        .unwrap();
        owned_agent.unwrap().principal.id
    }

    async fn audit_kinds(pool: &Pool, agent_id: &str) -> Vec<String> {
        sqlx::query_scalar("SELECT kind FROM agent_audit WHERE principal_id = ? ORDER BY seq")
            .bind(agent_id)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn missing_agent_environment_reads_as_none_and_not_ready() {
        let pool = pool().await;
        let agent = owned_agent(&pool, "Quiet").await;
        assert_eq!(get(&pool, &agent).await.unwrap(), None);
        assert!(!is_ready(&pool, &agent).await.unwrap());
        assert!(
            !is_ready(&pool, "00000000-0000-4000-8000-000000000009")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn provisioning_transitions_record_the_actual_states_and_the_enable_once() {
        let pool = pool().await;
        let agent = owned_agent(&pool, "Hosted").await;
        provision(&pool, &agent).await.unwrap();
        let row = get(&pool, &agent).await.unwrap().unwrap();
        assert_eq!(row.agent_id, agent);
        assert_eq!(row.state, EnvironmentState::Provisioning);
        assert_eq!(row.error, None);
        assert!(!is_ready(&pool, &agent).await.unwrap());
        assert!(mark_ready(&pool, &agent, "alice").await.unwrap());
        let row = get(&pool, &agent).await.unwrap().unwrap();
        assert_eq!(row.state, EnvironmentState::Ready);
        assert!(is_ready(&pool, &agent).await.unwrap());
        // An idempotent re-enable changes nothing and records nothing new.
        assert!(!mark_ready(&pool, &agent, "alice").await.unwrap());
        assert_eq!(
            audit_kinds(&pool, &agent)
                .await
                .iter()
                .filter(|kind| kind.as_str() == "agent_environment_enabled")
                .count(),
            1
        );
        // A retry after a failure provisions again and clears the old error.
        assert!(
            mark_failed(&pool, &agent, "template rejected")
                .await
                .unwrap()
        );
        let row = get(&pool, &agent).await.unwrap().unwrap();
        assert_eq!(row.state, EnvironmentState::Failed);
        assert_eq!(row.error.as_deref(), Some("template rejected"));
        assert!(!is_ready(&pool, &agent).await.unwrap());
        provision(&pool, &agent).await.unwrap();
        assert_eq!(get(&pool, &agent).await.unwrap().unwrap().error, None);
        assert!(mark_deleting(&pool, &agent).await.unwrap());
        assert_eq!(
            get(&pool, &agent).await.unwrap().unwrap().state,
            EnvironmentState::Deleting
        );
    }

    #[tokio::test]
    async fn retire_only_deletes_a_row_that_is_still_deleting() {
        let pool = pool().await;
        let agent = owned_agent(&pool, "Hosted").await;
        provision(&pool, &agent).await.unwrap();
        assert!(mark_ready(&pool, &agent, "alice").await.unwrap());
        // A ready row is not deleted by a retire: only the deleting state
        // is.
        assert!(!retire(&pool, &agent, "alice").await.unwrap());
        assert!(get(&pool, &agent).await.unwrap().is_some());
        assert!(mark_deleting(&pool, &agent).await.unwrap());
        assert!(retire(&pool, &agent, "alice").await.unwrap());
        assert_eq!(get(&pool, &agent).await.unwrap(), None);
    }

    #[tokio::test]
    async fn transitions_without_a_row_change_nothing_and_retire_records_the_deletion() {
        let pool = pool().await;
        let agent = owned_agent(&pool, "Temporary").await;
        assert!(!mark_ready(&pool, &agent, "alice").await.unwrap());
        assert!(!mark_failed(&pool, &agent, "gone").await.unwrap());
        assert!(!mark_deleting(&pool, &agent).await.unwrap());
        assert!(!retire(&pool, &agent, "alice").await.unwrap());
        provision(&pool, &agent).await.unwrap();
        assert!(mark_ready(&pool, &agent, "alice").await.unwrap());
        assert!(mark_deleting(&pool, &agent).await.unwrap());
        assert!(retire(&pool, &agent, "alice").await.unwrap());
        assert_eq!(get(&pool, &agent).await.unwrap(), None);
        let kinds = audit_kinds(&pool, &agent).await;
        assert!(kinds.iter().any(|kind| kind == "agent_environment_enabled"));
        assert!(kinds.iter().any(|kind| kind == "agent_environment_deleted"));
    }

    #[tokio::test]
    async fn deleting_the_agent_cascades_the_environment_row() {
        let pool = pool().await;
        let agent = owned_agent(&pool, "Doomed").await;
        provision(&pool, &agent).await.unwrap();
        assert!(get(&pool, &agent).await.unwrap().is_some());
        assert!(agents::delete(&pool, &agent, "alice").await.unwrap());
        assert_eq!(get(&pool, &agent).await.unwrap(), None);
    }
}
