// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Routing to a personal agent's persistent environment
//! (`docs/agents-environment.md`).
//!
//! The environment is never chosen by a tool argument or a request body: it
//! comes from the agent binding plus two facts checked at the time of the
//! request — the owner turned it on (an `agent_environments` row in state
//! `ready`) and the owner still holds `can_use_agent_environment`. A revoked
//! permission or a failed provisioning therefore drops execution back to the
//! ordinary per-turn sandbox, never into an environment the caller may not
//! use.

use shared::sandbox::WorkspacePurpose;

use aiplane_agents::db::agent_environments;

use crate::rama_server::state::RamaState;

/// The pure half of the decision: the environment serves the Purpose
/// [`WorkspacePurpose::Workspace`] only (a browser session keeps its own
/// profile), and only on a ready row for a permitted caller.
pub fn environment_scope_flag(ready: bool, permitted: bool, purpose: WorkspacePurpose) -> bool {
    purpose == WorkspacePurpose::Workspace && ready && permitted
}

/// Whether this request's workspace belongs to the agent's environment: the
/// two facts above, resolved against the caller's *current* groups.
///
/// `owner_oidc_values` are the raw claim values of the personal owner (the
/// acting user — a personal agent always runs as its owner). A DB failure
/// reads as "no environment": the ordinary sandbox is always a safe answer.
pub async fn environment_active(
    state: &RamaState,
    owner_oidc_values: &[String],
    agent_id: &str,
    purpose: WorkspacePurpose,
) -> bool {
    if purpose != WorkspacePurpose::Workspace {
        return false;
    }
    let permitted = state
        .rbac
        .can_use_agent_environment(&state.rbac.role_ids_for(owner_oidc_values));
    match agent_environments::is_ready(&state.db, agent_id).await {
        Ok(ready) => environment_scope_flag(ready, permitted, purpose),
        Err(error) => {
            tracing::warn!(error = %error, "reading the agent environment state failed");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aiplane_agents::db::{agent_environments, agents, system_principals::NewPrincipal};
    use aiplane_core::server::db::{
        gateway_groups,
        users::{self, User},
    };
    use jiff::Timestamp;

    #[test]
    fn the_environment_serves_the_workspace_purpose_only_for_a_permitted_ready_agent() {
        assert!(environment_scope_flag(
            true,
            true,
            WorkspacePurpose::Workspace
        ));
        assert!(!environment_scope_flag(
            true,
            true,
            WorkspacePurpose::Browser
        ));
        assert!(!environment_scope_flag(
            false,
            true,
            WorkspacePurpose::Workspace
        ));
        assert!(!environment_scope_flag(
            true,
            false,
            WorkspacePurpose::Workspace
        ));
        assert!(!environment_scope_flag(
            false,
            false,
            WorkspacePurpose::Browser
        ));
    }

    #[tokio::test]
    async fn a_ready_row_and_a_current_grant_route_the_workspace_and_nothing_else() {
        let state = crate::server::headless::tests::state_for("http://127.0.0.1:1").await;
        let now = Timestamp::now();
        users::upsert(
            &state.db,
            &User {
                id: "hosted-owner".into(),
                email: "hosted@example.com".into(),
                name: None,
                roles: vec!["claim-hosted".into()],
                created_at: now,
                updated_at: now,
                timezone: None,
                speech_voice: None,
            },
        )
        .await
        .unwrap();
        gateway_groups::upsert_group(&state.db, "hosted", "", false, false)
            .await
            .unwrap();
        gateway_groups::set_mappings_for_group(&state.db, "hosted", &["claim-hosted".into()])
            .await
            .unwrap();
        gateway_groups::set_can_use_agent_environment(&state.db, "hosted", true)
            .await
            .unwrap();
        state.reload_rbac().await;
        let (_, owned_agent) = agents::create_personal_agent(
            &state.db,
            &NewPrincipal {
                name: "Hosted",
                display: "Hosted",
                description: "",
            },
            r#"{"main":{}}"#,
            "hosted-owner",
            4,
        )
        .await
        .unwrap();
        let agent_id = owned_agent.unwrap().principal.id;
        let claims = ["claim-hosted".to_string()];

        // Permitted but no row: the ordinary per-turn container.
        assert!(!environment_active(&state, &claims, &agent_id, WorkspacePurpose::Workspace).await);
        // A row that is not ready yet (provisioning, then failed): still the
        // container — only `ready` routes to the environment.
        agent_environments::provision(&state.db, &agent_id)
            .await
            .unwrap();
        assert!(!environment_active(&state, &claims, &agent_id, WorkspacePurpose::Workspace).await);
        agent_environments::mark_ready(&state.db, &agent_id, "hosted-owner")
            .await
            .unwrap();
        // Ready and permitted: the Purpose Workspace runs in the environment,
        // the Browser never does.
        assert!(environment_active(&state, &claims, &agent_id, WorkspacePurpose::Workspace).await);
        assert!(!environment_active(&state, &claims, &agent_id, WorkspacePurpose::Browser).await);
        // Permission revoked at the time of the request: back to the container,
        // even though the row stays ready.
        gateway_groups::set_can_use_agent_environment(&state.db, "hosted", false)
            .await
            .unwrap();
        state.reload_rbac().await;
        assert!(!environment_active(&state, &claims, &agent_id, WorkspacePurpose::Workspace).await);
        assert!(
            agent_environments::is_ready(&state.db, &agent_id)
                .await
                .unwrap()
        );
        // An unpermitted claim that resolves to no group sees no environment.
        assert!(!environment_active(&state, &[], &agent_id, WorkspacePurpose::Workspace).await);
    }
}
