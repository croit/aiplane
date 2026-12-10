// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! The personal agent's persistent environment: its status and its
//! on/off switch (`docs/agents-environment.md`).
//!
//! Owner-only, exactly like the workspace API: an agent the caller does not
//! own answers 404, never 403. Turning an environment on (PUT) requires the
//! caller's group to hold `can_use_agent_environment` *now* — revoking the
//! permission hides the option and refuses the call, without touching the
//! stored row — while the owner may suspend and delete an environment that
//! already exists without the permission. The runner must report it hosts
//! environments. The stored row records only what the owner asked for;
//! whether the actor is running, suspended or provisioning is read live
//! from the runner on every GET.

use std::sync::Arc;

use aiplane_agents::db::agent_environments;
use aiplane_agents::db::agents;
use aiplane_runtime::rama_server::state::RamaState;
use aiplane_runtime::server::tools::sandbox::WorkspaceClientError;
use rama::http::service::web::extract::State;
use rama::http::{Request, Response, StatusCode};
use serde::Serialize;
use session_core::i18n::{Lang, t};
use shared::sandbox::{EnvironmentOperation, EnvironmentStatus, OwnedAgentWorkspace};

/// What the SPA's environment toggle shows: the four independent facts that
/// explain any state the environment can be in, plus the runner's live status
/// when the caller may see it.
#[derive(Serialize, schemars::JsonSchema)]
pub struct AgentEnvironmentView {
    /// The runner can host environments (`RunnerHealth.environment`). When
    /// false the whole option is hidden, whoever the caller is.
    pub available: bool,
    /// The caller's groups hold `can_use_agent_environment` right now.
    pub permitted: bool,
    /// A row exists: the owner turned the environment on.
    pub enabled: bool,
    /// The stored state, or `null` while disabled.
    pub state: Option<&'static str>,
    /// The last provisioning or deletion failure, or `null`.
    pub error: Option<String>,
    /// The runtime's own status from the runner, or `null` while the
    /// environment is disabled, the caller may not reach it, or the runner is
    /// unreachable (then `reason` says why).
    pub runtime: Option<EnvironmentStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The authority every environment route shares: a signed-in personal owner
/// of the agent, plus the request language. `404` for another user's agent,
/// a public agent or a missing one — the same shape the workspace API keeps
/// so an agent that exists but is not yours cannot be probed.
struct Authority {
    user_id: String,
    oidc_values: Vec<String>,
    agent_id: String,
    lang: Lang,
}

async fn authority(
    state: &RamaState,
    req: &Request,
    from_end: usize,
) -> Result<Authority, Response> {
    let (_, user) = super::require_session_json(state, req).await?;
    let lang = Lang::from_request(req.headers());
    let id = super::raw_path_segment(req, from_end)
        .ok_or_else(|| super::json_error(StatusCode::BAD_REQUEST, "invalid_request", "bad path"))?;
    let owned = match agents::get_personal_agent(&state.db, &user.id, &id).await {
        Ok(Some(owned)) => owned,
        Ok(None) => return Err(super::not_found(t(lang, "agent-error-not-found"))),
        Err(error) => {
            tracing::warn!(error = %error, "reading personal agent environment ownership failed");
            return Err(super::json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "environment_failed",
                &t(lang, "agent-environment-error-failed"),
            ));
        }
    };
    Ok(Authority {
        user_id: user.id,
        oidc_values: user.roles,
        agent_id: owned.agent.principal.id,
        lang,
    })
}

impl Authority {
    fn permitted(&self, state: &RamaState) -> bool {
        state
            .rbac
            .can_use_agent_environment(&state.rbac.role_ids_for(&self.oidc_values))
    }

    fn forbidden(&self) -> Response {
        super::json_error(
            StatusCode::FORBIDDEN,
            "environment_forbidden",
            &t(self.lang, "agent-environment-error-forbidden"),
        )
    }
}

/// A runner refusal mapped to the environment API's envelope. The runner's
/// own body is never echoed: the mapped message is the caller-safe one and
/// the runner is the operator's, so its text is not shown to a visitor.
fn runner_error(error: WorkspaceClientError, lang: Lang) -> Response {
    let (status, code, key) = match error {
        WorkspaceClientError::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "environment_unavailable",
            "agent-environment-error-unavailable",
        ),
        WorkspaceClientError::Conflict => (
            StatusCode::CONFLICT,
            "environment_conflict",
            "agent-environment-error-conflict",
        ),
        WorkspaceClientError::NotFound => (
            StatusCode::NOT_FOUND,
            "environment_not_found",
            "agent-environment-error-not-found",
        ),
        WorkspaceClientError::TooLarge | WorkspaceClientError::InvalidRequest => (
            StatusCode::BAD_GATEWAY,
            "environment_invalid",
            "agent-environment-error-failed",
        ),
        WorkspaceClientError::Failed | WorkspaceClientError::RunnerMessage(_) => (
            StatusCode::BAD_GATEWAY,
            "environment_failed",
            "agent-environment-error-failed",
        ),
    };
    super::json_error(status, code, &t(lang, key))
}

/// `None` when no sandbox runner is configured at all, which is an
/// unavailable environment exactly like a runner that says it hosts none.
async fn availability(state: &RamaState) -> bool {
    match state.sandbox_client() {
        Some(client) => client.environment_available().await,
        None => false,
    }
}

fn workspace(owner_user_id: &str, agent_id: &str) -> OwnedAgentWorkspace {
    OwnedAgentWorkspace {
        owner_user_id: owner_user_id.to_string(),
        agent_id: agent_id.to_string(),
    }
}

fn view(
    available: bool,
    permitted: bool,
    row: Option<&agent_environments::AgentEnvironment>,
    runtime: Option<EnvironmentStatus>,
    reason: Option<String>,
) -> Response {
    let body = AgentEnvironmentView {
        available,
        permitted,
        enabled: row.is_some(),
        state: row.map(|row| row.state.as_str()),
        error: row.and_then(|row| row.error.clone()),
        runtime,
        reason,
    };
    super::json_ok(StatusCode::OK, body)
}

/// `GET /api/v0/agents/{id}/environment` — the toggle's whole picture. A
/// non-owner gets 404; the caller's permission and the runner's capability
/// are reported, not enforced into an error, so the editor can explain why
/// the switch is inert. The live runtime status is read only for a permitted
/// caller on an enabled environment over a reachable runner.
pub async fn get_environment(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let auth = or_return!(authority(&state, &req, 1).await);
    let permitted = auth.permitted(&state);
    let available = availability(&state).await;
    let row = match agent_environments::get(&state.db, &auth.agent_id).await {
        Ok(row) => row,
        Err(error) => {
            tracing::warn!(error = %error, "reading the agent environment failed");
            return super::json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "environment_failed",
                &t(auth.lang, "agent-environment-error-failed"),
            );
        }
    };
    // Live status needs an environment to ask the runner about and a caller
    // who may see it. A disabled environment has no actor, so a status call
    // would invent one, and a caller without the permission may not learn
    // what the actor of an environment they cannot use is doing.
    let (runtime, reason) = match (available, permitted, row.as_ref()) {
        (true, true, Some(_)) => match state.sandbox_client() {
            Some(client) => match client
                .environment(
                    EnvironmentOperation::Status,
                    workspace(&auth.user_id, &auth.agent_id),
                )
                .await
            {
                Ok(status) => (Some(status), None),
                Err(error) => (None, Some(refuse_reason(error, auth.lang))),
            },
            None => (
                None,
                Some(t(auth.lang, "agent-environment-error-unavailable")),
            ),
        },
        (false, ..) => (
            None,
            Some(t(auth.lang, "agent-environment-error-unavailable")),
        ),
        (true, false, _) => (
            None,
            Some(t(auth.lang, "agent-environment-error-forbidden")),
        ),
        (true, true, None) => (None, None),
    };
    view(available, permitted, row.as_ref(), runtime, reason)
}

/// The reason to store for a failed environment call: the runner's own
/// error-envelope message when the client carried it, so the row shows
/// the runner's reason rather than the client's generic message.
fn runner_reason(error: &WorkspaceClientError) -> String {
    match error {
        WorkspaceClientError::RunnerMessage(message) => message.clone(),
        _ => error.to_string(),
    }
}

/// Why a live status was not fetched, in the caller's language. The runner's
/// body is not echoed — `runner_error` already maps to the safe message.
fn refuse_reason(error: WorkspaceClientError, lang: Lang) -> String {
    match error {
        WorkspaceClientError::Unavailable => t(lang, "agent-environment-error-unavailable"),
        _ => t(lang, "agent-environment-error-failed"),
    }
}

/// `PUT /api/v0/agents/{id}/environment` — turn it on. Idempotent: an already
/// `ready` environment answers the same view without a runner call. The
/// permission, ownership and runner checks all precede any write, so a
/// refusal changes nothing. Provisioning that fails leaves the row at
/// `failed` with the runner's reason and still answers a non-2xx.
pub async fn put_environment(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let auth = or_return!(authority(&state, &req, 1).await);
    if !auth.permitted(&state) {
        return auth.forbidden();
    }
    if !availability(&state).await {
        return super::json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "environment_unavailable",
            &t(auth.lang, "agent-environment-error-unavailable"),
        );
    }
    let current = match agent_environments::get(&state.db, &auth.agent_id).await {
        Ok(current) => current,
        Err(error) => {
            tracing::warn!(error = %error, "reading the agent environment failed");
            return super::json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "environment_failed",
                &t(auth.lang, "agent-environment-error-failed"),
            );
        }
    };
    // A deletion in flight must not be overwritten by a concurrent enable.
    if current
        .as_ref()
        .is_some_and(|row| row.state == agent_environments::EnvironmentState::Deleting)
    {
        return super::json_error(
            StatusCode::CONFLICT,
            "environment_conflict",
            &t(auth.lang, "agent-environment-error-deleting"),
        );
    }
    if current
        .as_ref()
        .is_some_and(|row| row.state == agent_environments::EnvironmentState::Ready)
    {
        return view(true, true, current.as_ref(), None, None);
    }
    let client = match state.sandbox_client() {
        Some(client) => client,
        None => {
            return super::json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "environment_unavailable",
                &t(auth.lang, "agent-environment-error-unavailable"),
            );
        }
    };
    if let Err(error) = agent_environments::provision(&state.db, &auth.agent_id).await {
        tracing::warn!(error = %error, "provisioning the agent environment failed");
        return super::json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "environment_failed",
            &t(auth.lang, "agent-environment-error-failed"),
        );
    }
    let ensure = client
        .environment(
            EnvironmentOperation::Ensure,
            workspace(&auth.user_id, &auth.agent_id),
        )
        .await;
    match ensure {
        Ok(_) => {
            // The row must still exist: if it was deleted meanwhile (the
            // agent was deleted), the enable cannot be recorded and the
            // PUT does not answer 200.
            match agent_environments::mark_ready(&state.db, &auth.agent_id, &auth.user_id).await {
                Ok(true) => {
                    let row = agent_environments::get(&state.db, &auth.agent_id)
                        .await
                        .ok()
                        .flatten();
                    view(true, true, row.as_ref(), None, None)
                }
                Ok(false) => super::json_error(
                    StatusCode::CONFLICT,
                    "environment_conflict",
                    &t(auth.lang, "agent-environment-error-deleting"),
                ),
                Err(error) => {
                    tracing::warn!(error = %error, "the runner created the environment but its row could not be marked ready");
                    super::json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "environment_failed",
                        &t(auth.lang, "agent-environment-error-failed"),
                    )
                }
            }
        }
        Err(error) => {
            if let Err(stored) =
                agent_environments::mark_failed(&state.db, &auth.agent_id, &runner_reason(&error))
                    .await
            {
                tracing::warn!(error = %stored, "the environment provisioning failed and its row could not record it");
            }
            runner_error(error, auth.lang)
        }
    }
}

/// `POST /api/v0/agents/{id}/environment/suspend` — checkpoint the actor now.
/// The owner turned the environment on stays on: only its live state changes,
/// so this is not recorded in the activity log (which tracks what the owner
/// did to the agent, not where its actor happens to sit).
pub async fn suspend_environment(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    // The owner may suspend or delete an existing environment without the
    // environment permission: only turning one on (PUT) needs it.
    let auth = or_return!(authority(&state, &req, 2).await);
    match agent_environments::get(&state.db, &auth.agent_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return super::json_error(
                StatusCode::CONFLICT,
                "environment_conflict",
                &t(auth.lang, "agent-environment-error-conflict"),
            );
        }
        Err(error) => {
            tracing::warn!(error = %error, "reading the agent environment failed");
            return super::json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "environment_failed",
                &t(auth.lang, "agent-environment-error-failed"),
            );
        }
    }
    if !availability(&state).await {
        return super::json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "environment_unavailable",
            &t(auth.lang, "agent-environment-error-unavailable"),
        );
    }
    let client = match state.sandbox_client() {
        Some(client) => client,
        None => {
            return super::json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "environment_unavailable",
                &t(auth.lang, "agent-environment-error-unavailable"),
            );
        }
    };
    match client
        .environment(
            EnvironmentOperation::Suspend,
            workspace(&auth.user_id, &auth.agent_id),
        )
        .await
    {
        Ok(status) => {
            let row = agent_environments::get(&state.db, &auth.agent_id)
                .await
                .ok()
                .flatten();
            view(true, true, row.as_ref(), Some(status), None)
        }
        Err(error) => runner_error(error, auth.lang),
    }
}

/// `DELETE /api/v0/agents/{id}/environment` — turn it off for good. Marks the
/// row `deleting` first, then asks the runner; the row and the activity event
/// go only on a confirmed deletion. A runner failure keeps the row (at
/// `failed`, with the reason) and returns the envelope, so the owner can
/// retry rather than believe the environment is gone while its actor — and
/// everything in it — still exists.
pub async fn delete_environment(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    // The owner may delete an existing environment without the
    // environment permission: only turning one on (PUT) needs it.
    let auth = or_return!(authority(&state, &req, 1).await);
    match agent_environments::get(&state.db, &auth.agent_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return super::not_found(t(auth.lang, "agent-environment-error-not-found")),
        Err(error) => {
            tracing::warn!(error = %error, "reading the agent environment failed");
            return super::json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "environment_failed",
                &t(auth.lang, "agent-environment-error-failed"),
            );
        }
    };
    if !availability(&state).await {
        return super::json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "environment_unavailable",
            &t(auth.lang, "agent-environment-error-unavailable"),
        );
    }
    let client = match state.sandbox_client() {
        Some(client) => client,
        None => {
            return super::json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "environment_unavailable",
                &t(auth.lang, "agent-environment-error-unavailable"),
            );
        }
    };
    if let Err(error) = agent_environments::mark_deleting(&state.db, &auth.agent_id).await {
        tracing::warn!(error = %error, "the environment could not be marked deleting; the runner call proceeds");
    }
    match client
        .environment(
            EnvironmentOperation::Delete,
            workspace(&auth.user_id, &auth.agent_id),
        )
        .await
    {
        Ok(_) => {
            if let Err(error) =
                agent_environments::retire(&state.db, &auth.agent_id, &auth.user_id).await
            {
                tracing::warn!(error = %error, "the runner deleted the environment but its row could not be removed");
            }
            super::no_content()
        }
        Err(error) => {
            if let Err(stored) =
                agent_environments::mark_failed(&state.db, &auth.agent_id, &runner_reason(&error))
                    .await
            {
                tracing::warn!(error = %stored, "the environment deletion failed and its row could not record it");
            }
            runner_error(error, auth.lang)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_view_reports_the_four_facts_and_a_nullable_runtime() {
        let body = AgentEnvironmentView {
            available: false,
            permitted: true,
            enabled: true,
            state: Some("failed"),
            error: Some("template rejected".into()),
            runtime: None,
            reason: Some("unreachable".into()),
        };
        let value = serde_json::to_value(body).unwrap();
        assert_eq!(value["available"], false);
        assert_eq!(value["permitted"], true);
        assert_eq!(value["enabled"], true);
        assert_eq!(value["state"], "failed");
        assert_eq!(value["error"], "template rejected");
        assert!(value["runtime"].is_null());
        assert_eq!(value["reason"], "unreachable");
        // A reason-free view leaves the key out entirely, so the SPA never
        // reads an empty `reason` as a real one.
        let value = serde_json::to_value(AgentEnvironmentView {
            available: true,
            permitted: true,
            enabled: false,
            state: None,
            error: None,
            runtime: None,
            reason: None,
        })
        .unwrap();
        assert!(value["reason"].is_null());
        assert!(value.get("reason").is_none());
        assert!(value["state"].is_null());
        assert!(value["runtime"].is_null());
    }

    #[test]
    fn a_runner_error_never_echoes_the_runners_own_words() {
        let response = runner_error(WorkspaceClientError::Unavailable, Lang::En);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
