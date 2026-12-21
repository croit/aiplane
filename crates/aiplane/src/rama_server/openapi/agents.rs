// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! Agents, their tests, inbox, system principals, embed keys and the architect.
//!
//! Agent principal management requires agent management and a share;
//! standalone principal management requires system-token management and
//! creator or administrator access.

use super::*;
use crate::rama_server::pages::architect;
use crate::rama_server::pages::json_agent_activity as activity;
use crate::rama_server::pages::json_agent_assist as assist;
use crate::rama_server::pages::json_agent_resources as resources;
use crate::rama_server::pages::json_agent_test as test_chat;
use crate::rama_server::pages::json_agent_tests as tests;
use crate::rama_server::pages::json_agents as agents;
use crate::rama_server::pages::json_embed_keys as embed_keys;
use crate::rama_server::pages::json_inbox as inbox;
use crate::rama_server::pages::json_organizations as organizations;
use crate::rama_server::pages::json_principals as principals;
use crate::rama_server::pages::json_tokens::TokenPriorityRequest;

pub(super) fn operations() -> Vec<Op> {
    const GRANT_ATTRIBUTION: &str = "Grants include `granted_by` and the grantor's nullable `granted_by_name` and `granted_by_email`.";
    const WRITE_PRINCIPAL: &str = "Requires `can_manage_agents` and a write share for an agent principal, or `can_manage_system_tokens` and creator or administrator access for a standalone principal.";
    vec![
        get("/api/v0/admin/organizations", Access::Admin)
            .ok(json::<organizations::AdminOrganizationList>())
            .errors(&[404]),
        post("/api/v0/admin/organizations", Access::Admin)
            .body(json::<organizations::OrganizationBody>())
            .created(json::<organizations::AdminOrganizationReply>())
            .errors(&[400, 404, 413]),
        put("/api/v0/admin/organizations/{id}", Access::Admin)
            .body(json::<organizations::OrganizationEditBody>())
            .ok(json::<organizations::AdminOrganizationReply>())
            .errors(&[400, 404, 409, 413]),
        get("/api/v0/organizations", Access::Session)
            .ok(json::<organizations::OrganizationList>())
            .errors(&[404]),
        get("/api/v0/organizations/{id}", Access::Session)
            .ok(json::<organizations::OrganizationDetail>())
            .errors(&[400, 404]),
        post("/api/v0/organizations/{id}/agents", Access::Session)
            .body(json::<organizations::OrganizationAgentBody>())
            .created(json::<organizations::OrganizationAgentReply>())
            .errors(&[400, 403, 404, 409, 413]),
        post(
            "/api/v0/organizations/{id}/agents/{agent}/active",
            Access::Session,
        )
        .body(json::<organizations::OrganizationAgentActiveBody>())
        .ok(json::<organizations::OrganizationAgentReply>())
        .errors(&[400, 404, 409, 413]),
        get("/api/v0/system-principals", Access::Session)
            .description("Lists principals the caller can read, with grants and grantor attribution. Requires `can_manage_agents` or `can_manage_system_tokens`; agent shares and standalone creator or administrator access limit the results.")
            .ok(json::<principals::PrincipalList>())
            .errors(&[403]),
        post("/api/v0/system-principals", Access::Session)
            .description("Creates a standalone principal with no grants. Requires `can_manage_system_tokens`.")
            .body(json::<principals::CreateBody>())
            .created(json::<principals::CreatedPrincipal>())
            .errors(&[400, 403, 409]),
        get("/api/v0/system-principals/{id}", Access::Session)
            .description("Returns the principal, its grants with grantor attribution, tokens and audit trail with nullable actor name and email. Requires `can_manage_agents` and a read share for an agent principal, or `can_manage_system_tokens` and creator or administrator access for a standalone principal.")
            .ok(json::<principals::PrincipalDetailReply>())
            .errors(&[400, 403, 404]),
        post("/api/v0/system-principals/{id}/disable", Access::Session)
            .description(WRITE_PRINCIPAL)
            .ok(json::<principals::DisabledPrincipal>())
            .errors(&[400, 403, 404]),
        post("/api/v0/system-principals/{id}/grants", Access::Session)
            .description(concat!(
                "Grant a resource the caller holds. Standalone principals can only be granted bearer-usable tools. ",
                "Requires `can_manage_agents` and a write share for an agent principal, or ",
                "`can_manage_system_tokens` and creator or administrator access for a standalone principal."
            ))
            .body(json::<principals::GrantBody>())
            .created(json::<principals::GrantOutcome>())
            .ok(json::<principals::GrantOutcome>())
            .errors(&[400, 403, 404]),
        post(
            "/api/v0/system-principals/{id}/grants/revoke",
            Access::Session,
        )
        .description(WRITE_PRINCIPAL)
        .body(json::<principals::GrantBody>())
        .no_content()
        .errors(&[400, 403, 404]),
        post("/api/v0/system-principals/{id}/tokens", Access::Session)
            .description(concat!(
                "Issues a token only if the caller holds every grant. Standalone tokens use the ",
                "principal's grants without a request-time minter cap. Requires `can_manage_agents` ",
                "and a write share for an agent principal, or `can_manage_system_tokens` and creator ",
                "or administrator access for a standalone principal. An omitted or null priority ",
                "requests the gateway default. The resulting priority cannot exceed a non-admin ",
                "caller's inherited request priority."
            ))
            .body(json::<principals::TokenBody>())
            .created(json::<principals::IssuedSystemToken>())
            .errors(&[400, 403, 404, 409]),
        post(
            "/api/v0/system-principals/{id}/tokens/{token_id}/revoke",
            Access::Session,
        )
        .description(WRITE_PRINCIPAL)
        .no_content()
        .errors(&[400, 403, 404]),
        put(
            "/api/v0/system-principals/{id}/tokens/{token_id}/priority",
            Access::Session,
        )
        .description(concat!(
            "Sets a live system token's priority, or clears it with null to use the gateway default. ",
            "The resulting priority cannot exceed a non-admin caller's inherited request priority. ",
            "Requires write access to the principal."
        ))
        .body(json::<TokenPriorityRequest>())
        .ok(json::<TokenPriorityRequest>())
        .errors(&[400, 403, 404]),
        get("/api/v0/system-principals/{id}/tokens/{token_id}/tools", Access::Session)
            .description(concat!(
                "Reads the master tool switch and the On, Off or Auto states of the principal's ",
                "eligible granted capabilities, with picker metadata. Person tools and per-user connectors are omitted. ",
                "Requires write access to the principal."
            ))
            .ok(json::<principals::SystemTokenToolsView>())
            .errors(&[403, 404]),
        put("/api/v0/system-principals/{id}/tokens/{token_id}/tools", Access::Session)
            .description(concat!(
                "Sets a live system token's master tool switch and replaces explicit capability states. ",
                "Missing states default to On. Requires write access to the principal."
            ))
            .body(json::<shared::api::UpdateTokenToolsRequest>())
            .ok(json::<shared::api::TokenToolsSaved>())
            .errors(&[400, 403, 404]),
        get("/api/v0/agent-resources", Access::Session)
            .description(concat!(
                "Lists grantable resources. With no `agent_id`, requires agent management. ",
                "Agent targets require agent management and a read share. Standalone targets ",
                "require system-token management and creator or administrator access, and only list bearer-usable tools."
            ))
            .query::<resources::AgentResourcesQuery>()
            .ok(json::<resources::AgentResources>())
            .errors(&[403, 404]),
        post("/api/v0/agent-architect", Access::Session)
            .body(json::<architect::StartBody>())
            .ok(json::<architect::ArchitectConversation>())
            .created(json::<architect::ArchitectConversation>())
            .errors(&[400, 403, 404, 503]),
        get(
            "/api/v0/agent-architect/{session_id}/agent-plan",
            Access::Session,
        )
        .ok(json::<architect::AgentPlanReply>())
        .errors(&[403, 404]),
        post(
            "/api/v0/agent-architect/{session_id}/agent-plan",
            Access::Session,
        )
        .body(json::<architect::ApplyAgentPlanBody>())
        .ok(json::<architect::AppliedAgentPlan>())
        .created(json::<architect::AppliedAgentPlan>())
        .errors(&[400, 403, 404, 409]),
        get("/api/v0/agents/inbox", Access::Session)
            .ok(json::<aiplane_runtime::agents::inbox::InboxList>()),
        get("/api/v0/agents/inbox/events", Access::Session).ok(sse::<inbox::InboxEvent>()),
        post("/api/v0/agents/inbox/{id}/answer", Access::Session)
            .body(json::<inbox::AnswerBody>())
            .accepted(json::<inbox::Resumed>())
            .errors(&[400, 403, 404, 409, 503]),
        put("/api/v0/agents/{id}/active", Access::Session)
            .body(json::<aiplane_api::pages::json_owned_agents::ActiveBody>())
            .ok(json::<serde_json::Value>())
            .errors(&[400, 403, 404, 409]),
        get("/api/v0/agents/{id}/workspace", Access::Session)
            .ok(json::<
                aiplane_api::pages::json_agent_workspace::AgentWorkspaceView,
            >())
            .errors(&[400, 404, 409, 413, 503]),
        get("/api/v0/agents/{id}/workspace/file", Access::Session)
            .ok(Content::Bytes("application/octet-stream"))
            .errors(&[400, 404, 409, 413, 503]),
        put("/api/v0/agents/{id}/workspace/file", Access::Session)
            .body(Content::Bytes("application/octet-stream"))
            .no_content()
            .errors(&[400, 404, 409, 413, 503]),
        post("/api/v0/agents/{id}/workspace/folder", Access::Session)
            .body(json::<
                aiplane_api::pages::json_agent_workspace::WorkspaceFolderBody,
            >())
            .no_content()
            .errors(&[400, 404, 409, 413, 503]),
        delete("/api/v0/agents/{id}/workspace/entry", Access::Session)
            .no_content()
            .errors(&[400, 404, 409, 413, 503]),
        get("/api/v0/agents/{id}/environment", Access::Session)
            .ok(json::<
                aiplane_api::pages::json_agent_environment::AgentEnvironmentView,
            >())
            .errors(&[400, 404, 500]),
        put("/api/v0/agents/{id}/environment", Access::Session)
            .ok(json::<
                aiplane_api::pages::json_agent_environment::AgentEnvironmentView,
            >())
            .errors(&[400, 403, 404, 409, 500, 502, 503]),
        post("/api/v0/agents/{id}/environment/suspend", Access::Session)
            .ok(json::<
                aiplane_api::pages::json_agent_environment::AgentEnvironmentView,
            >())
            .errors(&[400, 404, 409, 500, 502, 503]),
        delete("/api/v0/agents/{id}/environment", Access::Session)
            .no_content()
            .errors(&[400, 404, 409, 500, 502, 503]),
        get("/api/v0/agents/{id}/profile", Access::Session)
            .ok(json::<
                aiplane_api::pages::json_owned_agents::AgentProfileView,
            >())
            .errors(&[400, 404]),
        put("/api/v0/agents/{id}/profile", Access::Session)
            .body(json::<
                aiplane_api::pages::json_owned_agents::AgentProfileBody,
            >())
            .ok(json::<
                aiplane_api::pages::json_owned_agents::AgentProfileView,
            >())
            .errors(&[400, 404, 409]),
        get("/api/v0/agents/{id}/access", Access::Session)
            .ok(json::<aiplane_api::pages::json_owned_agents::AgentAccessView>())
            .errors(&[400, 404]),
        get("/api/v0/agents/{id}/connections", Access::Session)
            .ok(json::<
                aiplane_api::pages::json_owned_agents::AgentConnectionsView,
            >())
            .errors(&[400, 404]),
        put("/api/v0/agents/{id}/connections/{key}", Access::Session)
            .body(json::<
                aiplane_api::pages::json_owned_agents::AgentConnectionSelectionBody,
            >())
            .ok(json::<
                aiplane_api::pages::json_owned_agents::AgentConnectionsView,
            >())
            .errors(&[400, 403, 404, 409, 413]),
        delete("/api/v0/agents/{id}/connections/{key}", Access::Session)
            .body(json::<
                aiplane_api::pages::json_owned_agents::AgentConnectionVersionBody,
            >())
            .ok(json::<
                aiplane_api::pages::json_owned_agents::AgentConnectionsView,
            >())
            .errors(&[400, 403, 404, 409, 413]),
        post(
            "/api/v0/agents/{id}/connections/{key}/connect",
            Access::Session,
        )
        .body(json::<
            aiplane_api::pages::json_owned_agents::AgentConnectionVersionBody,
        >())
        .ok(json::<
            aiplane_api::pages::json_owned_agents::AgentAuthorizationView,
        >())
        .errors(&[400, 403, 404, 409, 413, 502]),
        put("/api/v0/agents/{id}/access", Access::Session)
            .body(json::<aiplane_api::pages::json_owned_agents::AgentAccessBody>())
            .ok(json::<aiplane_api::pages::json_owned_agents::AgentAccessView>())
            .errors(&[400, 404, 409]),
        post("/api/v0/agents/{id}/sessions", Access::Session)
            .created(json::<aiplane_api::pages::chat::json_api::SessionEnvelope>())
            .errors(&[400, 403, 404, 409, 500]),
        get("/api/v0/agents/{id}/memories", Access::Session)
            .ok(json::<aiplane_api::pages::json_owned_agents::AgentMemoryList>())
            .errors(&[400, 404]),
        post("/api/v0/agents/{id}/memories", Access::Session)
            .body(json::<aiplane_api::pages::json_owned_agents::AgentMemoryBody>())
            .created(json::<aiplane_api::pages::json_owned_agents::AgentMemoryView>())
            .errors(&[400, 404]),
        put("/api/v0/agents/{id}/memories/{memory_id}", Access::Session)
            .body(json::<aiplane_api::pages::json_owned_agents::AgentMemoryBody>())
            .ok(json::<aiplane_api::pages::json_owned_agents::AgentMemoryView>())
            .errors(&[400, 404]),
        delete("/api/v0/agents/{id}/memories/{memory_id}", Access::Session)
            .no_content()
            .errors(&[400, 404]),
        get("/api/v0/agents", Access::Session)
            .ok(json::<agents::AgentList>())
            .errors(&[403]),
        post("/api/v0/agents", Access::Session)
            .body(json::<agents::CreateBody>())
            .created(json::<agents::CreatedAgentAnyReply>())
            .errors(&[400, 403, 409, 422]),
        get("/api/v0/agents/{id}", Access::Session)
            .description(GRANT_ATTRIBUTION)
            .ok(json::<agents::AgentDetailReply>())
            .errors(&[400, 403, 404]),
        delete("/api/v0/agents/{id}", Access::Session)
            .no_content()
            .errors(&[400, 403, 404]),
        put("/api/v0/agents/{id}/draft", Access::Session)
            .body(json::<agents::DraftBody>())
            .ok(json::<agents::SavedDraft>())
            .errors(&[400, 403, 404, 409, 422]),
        post("/api/v0/agents/{id}/draft/restore", Access::Session)
            .body(json::<agents::RestoreBody>())
            .ok(json::<agents::RestoredDraft>())
            .errors(&[400, 403, 404, 409, 422]),
        post("/api/v0/agents/{id}/publish", Access::Session)
            .created(json::<agents::Published>())
            .errors(&[400, 403, 404, 409, 422]),
        post("/api/v0/agents/{id}/test/messages", Access::Session)
            .body(json::<test_chat::TestMessageBody>())
            .accepted(json::<test_chat::TestTurnStarted>())
            .errors(&[400, 403, 404, 409, 422, 503]),
        get("/api/v0/agents/{id}/test/{session}/events", Access::Session)
            .ok(sse::<session_core::chat_json::ChatEvent>())
            .errors(&[400, 403, 404]),
        post("/api/v0/agents/{id}/test/{session}/cancel", Access::Session)
            .body(json::<test_chat::PrivateTurnCancelBody>())
            .ok(json::<crate::rama_server::pages::Done>())
            .errors(&[400, 403, 404]),
        get(
            "/api/v0/agents/{id}/test/{session}/turns/{turn}/debug",
            Access::Session,
        )
        .ok(json::<test_chat::TurnDebugView>())
        .errors(&[400, 403, 404, 409]),
        post("/api/v0/agents/{id}/assist/suggest", Access::Session)
            .body(json::<assist::SuggestBody>())
            .ok(json::<aiplane_runtime::agents::assist::Suggested>())
            .errors(&[400, 403, 404, 429, 502, 503]),
        post("/api/v0/agents/{id}/assist/improve", Access::Session)
            .body(json::<assist::ImproveBody>())
            .ok(json::<aiplane_runtime::agents::assist::ImprovedText>())
            .errors(&[400, 403, 404, 429, 502, 503]),
        post(
            "/api/v0/agents/{id}/conversations/{session}/turns/{turn}/resume",
            Access::Session,
        )
        .body(json::<test_chat::StaffResumeBody>())
        .accepted(json::<inbox::Resumed>())
        .errors(&[400, 403, 404, 409, 503]),
        get("/api/v0/agents/{id}/tests", Access::Session)
            .ok(json::<tests::TestSuite>())
            .errors(&[400, 403, 404]),
        post("/api/v0/agents/{id}/tests", Access::Session)
            .body(json::<tests::CaseDto>())
            .created(json::<tests::CaseReply>())
            .errors(&[400, 403, 404, 409, 422]),
        post("/api/v0/agents/{id}/tests/run", Access::Session)
            .body(json::<tests::RunBody>())
            .created(json::<tests::RunDetail>())
            .errors(&[400, 403, 404]),
        put("/api/v0/agents/{id}/tests/{case}", Access::Session)
            .body(json::<tests::CaseDto>())
            .ok(json::<tests::CaseReply>())
            .errors(&[400, 403, 404, 409, 422]),
        delete("/api/v0/agents/{id}/tests/{case}", Access::Session)
            .no_content()
            .errors(&[400, 403, 404]),
        get("/api/v0/agents/{id}/test-runs", Access::Session)
            .ok(json::<tests::RunList>())
            .errors(&[400, 403, 404]),
        get("/api/v0/agents/{id}/test-runs/{run}", Access::Session)
            .ok(json::<tests::RunDetail>())
            .errors(&[400, 403, 404]),
        get("/api/v0/agents/{id}/versions", Access::Session)
            .ok(json::<agents::VersionList>())
            .errors(&[400, 403, 404]),
        get("/api/v0/agents/{id}/analytics", Access::Session)
            .param("from", Scalar::String, false)
            .param("to", Scalar::String, false)
            .param("version", Scalar::Integer, false)
            .ok(json::<agents::AnalyticsView>())
            .errors(&[400, 403, 404]),
        get("/api/v0/agents/{id}/activity", Access::Session)
            .param("conversation", Scalar::String, false)
            .param("kind", Scalar::String, false)
            .param("from", Scalar::String, false)
            .param("to", Scalar::String, false)
            .param("cursor", Scalar::Integer, false)
            .param("order", Scalar::String, false)
            .param("limit", Scalar::Integer, false)
            .ok(json::<activity::ActivityPageView>())
            .errors(&[400, 403, 404]),
        get("/api/v0/agents/{id}/activity/export", Access::Session)
            .param("conversation", Scalar::String, false)
            .param("kind", Scalar::String, false)
            .param("from", Scalar::String, false)
            .param("to", Scalar::String, false)
            .ok(Content::Text("application/x-ndjson"))
            .errors(&[400, 403, 404]),
        get("/api/v0/agents/{id}/activity/verify", Access::Session)
            .param("full", Scalar::Boolean, false)
            .ok(json::<activity::Verified>())
            .errors(&[400, 403, 404]),
        post("/api/v0/agents/{id}/live", Access::Session)
            .body(json::<agents::LiveBody>())
            .ok(json::<agents::LiveVersion>())
            .errors(&[400, 403, 404]),
        get("/api/v0/agents/{id}/shares", Access::Session)
            .ok(json::<agents::ShareList>())
            .errors(&[400, 403, 404]),
        get("/api/v0/agents/{id}/communication", Access::Session)
            .ok(json::<agents::CommunicationReply>())
            .errors(&[400, 403, 404]),
        put("/api/v0/agents/{id}/communication", Access::Session)
            .body(json::<agents::CommunicationChange>())
            .ok(json::<agents::CommunicationReply>())
            .errors(&[400, 403, 404, 409, 413]),
        post("/api/v0/agents/{id}/shares", Access::Session)
            .body(json::<agents::ShareBody>())
            .created(json::<agents::ShareSet>())
            .ok(json::<agents::ShareSet>())
            .errors(&[400, 403, 404, 409, 422]),
        post("/api/v0/agents/{id}/shares/revoke", Access::Session)
            .body(json::<agents::ShareBody>())
            .no_content()
            .errors(&[400, 403, 404, 409]),
        get("/api/v0/agents/{id}/share-subjects", Access::Session)
            .param("q", Scalar::String, false)
            .ok(json::<agents::ShareSubjects>())
            .errors(&[400, 403, 404]),
        get("/api/v0/agents/{id}/channels", Access::Session)
            .ok(json::<inbox::ChannelList>())
            .errors(&[400, 403, 404]),
        post("/api/v0/agents/{id}/channels", Access::Session)
            .body(json::<inbox::ChannelBody>())
            .created(json::<inbox::CreatedChannel>())
            .errors(&[400, 403, 404, 409, 422]),
        delete("/api/v0/agents/{id}/channels/{channel_id}", Access::Session)
            .no_content()
            .errors(&[400, 403, 404]),
        get("/api/v0/agents/{id}/embed-keys", Access::Session)
            .ok(json::<embed_keys::EmbedKeyList>())
            .errors(&[400, 403, 404]),
        post("/api/v0/agents/{id}/embed-keys", Access::Session)
            .body(json::<embed_keys::EmbedKeyBody>())
            .created(json::<embed_keys::CreatedEmbedKey>())
            .errors(&[400, 403, 404]),
        post(
            "/api/v0/agents/{id}/embed-keys/{key_id}/revoke",
            Access::Session,
        )
        .no_content()
        .errors(&[400, 403, 404]),
    ]
}
