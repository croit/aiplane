// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! `/api/v0/system-principals` — create and configure non-person principals
//! (`docs/agents.md` → "Principals").
//!
//! A grant is capped at what the manager holds *at grant time*, checked with
//! the same rule that decides
//! the manager's own access to that resource, and is never re-derived from the
//! manager afterwards. Every change is written to `agent_audit` by the db
//! layer, in the same transaction as the change.
//!
//! An agent's principal (`docs/agents.md` → "Agent definition") is also reachable here, so for
//! one of those the caller needs agent management and a share — `read` to
//! see it, `write` to change it. Other principals require system-token
//! management and are visible only to their creator and admins.
//!
//! A token carries every grant of its principal, so issuing one is held to
//! the grant-time cap for all of them at once. Only agent principals' tokens
//! are capped again at authentication (`grant_holding::capped_to_minter`).

use session_core::i18n::{Lang, t};
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::Arc,
};

use jiff::Timestamp;
use rama::http::service::web::extract::State;
use rama::http::{Method, Request, Response, StatusCode};
use serde::Deserialize;
use shared::api::{TokenToolsSaved, UpdateTokenToolsRequest};

use super::json_agents::guard_principal;
use super::json_tokens::{TokenPriorityRequest, check_priority, priority_limits_for};
use super::tool_toggles::{
    CapabilityEntry, entries_for_tools, sort_entries, validate_token_states,
};
use super::{bad_request, internal, json_error, json_ok, no_content, not_found, raw_path_segment};
use aiplane_agents::db::agents::{self as agents_db, Access};
use aiplane_agents::db::system_principals::GrantChange;
use aiplane_agents::db::{agent_audit, system_principals as sp_db};
use aiplane_core::server::auth::token;
use aiplane_core::server::db::{
    WriteTx, mcp_catalog, system_token_tool_prefs, token_tool_prefs, users,
};
use aiplane_core::server::principal::GrantKind;
use aiplane_core::server::priority::Priority;
use aiplane_core::server::rbac::Resolver;
use aiplane_runtime::rama_server::state::RamaState;
use aiplane_runtime::server::grant_holding::{self, HoldRefusal};
use aiplane_runtime::server::tools::catalog;

/// Session + agent-management permission, or the 401/403 to return.
pub(crate) async fn require_agent_manager(
    state: &RamaState,
    req: &Request,
) -> Result<users::User, Response> {
    let (_, user) = super::require_session_json(state, req).await?;
    let role_ids = state.rbac.role_ids_for(&user.roles);
    if !state.rbac.can_manage_agents(&role_ids) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            &t(
                Lang::from_request(req.headers()),
                "agent-management-error-permission-required",
            ),
        ));
    }
    Ok(user)
}

pub(super) fn require_principal_management(
    policy: &Resolver,
    groups: &[String],
    agent_allowed: bool,
    lang: Lang,
) -> Result<(), Response> {
    if policy.can_manage_system_tokens(groups)
        || (agent_allowed && policy.can_manage_agents(groups))
    {
        return Ok(());
    }
    Err(json_error(
        StatusCode::FORBIDDEN,
        "forbidden",
        &t(
            lang,
            if agent_allowed {
                "system-token-error-either-permission"
            } else {
                "system-token-error-permission-required"
            },
        ),
    ))
}

pub(super) fn guard_standalone_principal(
    policy: &Resolver,
    user: &users::User,
    principal: &sp_db::PrincipalRow,
    lang: Lang,
) -> Result<(), Response> {
    let groups = policy.role_ids_for(&user.roles);
    if principal.created_by != user.id && !policy.is_admin(&groups) {
        return Err(not_found(t(lang, "system-token-error-not-managed")));
    }
    require_principal_management(policy, &groups, false, lang)
}

async fn require_principal_manager(
    state: &RamaState,
    req: &Request,
    agent_allowed: bool,
) -> Result<users::User, Response> {
    let (_, user) = super::require_session_json(state, req).await?;
    require_principal_management(
        &state.rbac,
        &state.rbac.role_ids_for(&user.roles),
        agent_allowed,
        Lang::from_request(req.headers()),
    )?;
    Ok(user)
}

struct PrincipalWrite {
    tx: WriteTx,
    principal: sp_db::PrincipalRow,
    current: users::User,
    is_agent: bool,
    is_admin: bool,
    max_priority: Priority,
    default_priority: Priority,
}

async fn begin_principal_write(
    state: &RamaState,
    manager: &users::User,
    id: &str,
    lang: Lang,
) -> Result<PrincipalWrite, Response> {
    let mut tx = WriteTx::begin(&state.db).await.map_err(internal)?;
    let (current, policy) =
        super::json_organizations::current_policy_in(state, &mut tx, &manager.id, lang).await?;
    let groups = policy.role_ids_for(&current.roles);
    require_principal_management(&policy, &groups, true, lang)?;
    let principal = sp_db::get_in(&mut tx, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| not_found(t(lang, "organization-error-not-found")))?;
    let is_agent = agents_db::get_in(&mut tx, id)
        .await
        .map_err(internal)?
        .is_some();
    if is_agent {
        if !policy.can_manage_agents(&groups)
            || matches!(
                agents_db::agent_owner_in(&mut tx, id)
                    .await
                    .map_err(internal)?,
                Some(agents_db::AgentOwner::User(_))
            )
            || aiplane_runtime::agents::access::effective_access_in(state, &mut tx, id, &current.id)
                .await
                .map_err(internal)?
                != Some(Access::Write)
        {
            return Err(not_found(t(lang, "organization-error-not-found")));
        }
    } else {
        guard_standalone_principal(&policy, &current, &principal, lang)?;
    }
    let default_priority = state.config().gateway.default_priority;
    let (_, max_priority) = priority_limits_for(&policy, &current.roles, default_priority);
    Ok(PrincipalWrite {
        tx,
        principal,
        current,
        is_agent,
        is_admin: policy.is_admin(&groups),
        max_priority,
        default_priority,
    })
}

async fn refuse_organization_execution(
    state: &RamaState,
    id: &str,
    lang: Lang,
) -> Result<(), Response> {
    if matches!(
        agents_db::agent_owner(&state.db, id)
            .await
            .map_err(internal)?,
        Some(agents_db::AgentOwner::Organization(_))
    ) {
        Err(json_error(
            StatusCode::FORBIDDEN,
            "organization_execution_unavailable",
            &t(lang, "organization-error-execution-unavailable"),
        ))
    } else {
        Ok(())
    }
}

/// A system principal as the API shows it.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct PrincipalView {
    pub id: String,
    pub name: String,
    pub display: String,
    pub description: String,
    pub created_by: String,
    pub created_by_email: Option<String>,
    pub created_by_name: Option<String>,
    #[schemars(with = "shared::api::TimestampSchema")]
    pub created_at: Timestamp,
    #[schemars(with = "Option<shared::api::TimestampSchema>")]
    pub disabled_at: Option<Timestamp>,
}

impl PrincipalView {
    fn of(p: &sp_db::PrincipalRow, creator: Option<users::User>) -> Self {
        let (created_by_email, created_by_name) = creator_fields(creator);
        Self {
            id: p.id.clone(),
            name: p.name.clone(),
            display: p.display.clone(),
            description: p.description.clone(),
            created_by: p.created_by.clone(),
            created_by_email,
            created_by_name,
            created_at: p.created_at,
            disabled_at: p.disabled_at,
        }
    }

    async fn load(state: &RamaState, p: &sp_db::PrincipalRow) -> Result<Self, Response> {
        let creator = users::find_by_id(&state.db, &p.created_by)
            .await
            .map_err(internal)?;
        Ok(Self::of(p, creator))
    }
}

type CreatorFields = (Option<String>, Option<String>);

fn creator_fields(creator: Option<users::User>) -> CreatorFields {
    creator.map_or((None, None), |user| (Some(user.email), user.name))
}

async fn cached_creator_fields(
    pool: &aiplane_core::server::db::Pool,
    people: &mut HashMap<String, CreatorFields>,
    id: &str,
) -> Result<CreatorFields, aiplane_core::server::db::DbError> {
    let fields = match people.entry(id.to_owned()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(creator_fields(users::find_by_id(pool, id).await?)),
    };
    Ok(fields.clone())
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct PrincipalWithGrants {
    #[serde(flatten)]
    pub principal: PrincipalView,
    pub is_agent: bool,
    pub grants: Vec<GrantView>,
}

/// One grant as the API shows it.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct GrantView {
    /// `tool`, `connector`, `skill`, `rag_collection`, `model`, `a2a_caller`
    /// or `a2a_agent`.
    pub kind: &'static str,
    #[serde(rename = "ref")]
    pub reference: String,
    pub granted_by: String,
    /// The grantor's current display name, if known.
    pub granted_by_name: Option<String>,
    /// The grantor's current email, null if the user no longer exists.
    pub granted_by_email: Option<String>,
    #[schemars(with = "shared::api::TimestampSchema")]
    pub granted_at: Timestamp,
    /// A `model` grant's pools, `null` for every pool serving it; absent on
    /// every other kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pools: Option<Option<Vec<String>>>,
}

impl GrantView {
    pub(super) async fn load(
        pool: &aiplane_core::server::db::Pool,
        principal_id: &str,
    ) -> Result<Vec<Self>, aiplane_core::server::db::DbError> {
        let grants = sp_db::grants(pool, principal_id).await?;
        let mut grantors = HashMap::new();
        let mut views = Vec::with_capacity(grants.len());
        for grant in &grants {
            let (email, name) =
                cached_creator_fields(pool, &mut grantors, &grant.granted_by).await?;
            views.push(Self {
                kind: grant.kind.as_str(),
                reference: grant.reference.clone(),
                granted_by: grant.granted_by.clone(),
                granted_by_name: name,
                granted_by_email: email,
                granted_at: grant.granted_at,
                pools: (grant.kind == GrantKind::Model).then(|| grant.pools.clone()),
            });
        }
        Ok(views)
    }
}

/// A `gws_` token without its secret.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct SystemTokenView {
    pub id: String,
    pub name: String,
    pub created_by: String,
    pub created_by_email: Option<String>,
    pub created_by_name: Option<String>,
    #[schemars(with = "shared::api::TimestampSchema")]
    pub created_at: Timestamp,
    #[schemars(with = "Option<shared::api::TimestampSchema>")]
    pub last_used_at: Option<Timestamp>,
    #[schemars(with = "shared::api::TimestampSchema")]
    pub expires_at: Timestamp,
    pub revoked: bool,
    pub priority: Option<Priority>,
}

impl SystemTokenView {
    fn of(t: &sp_db::SystemToken, creator: Option<users::User>) -> Self {
        let (created_by_email, created_by_name) = creator_fields(creator);
        Self {
            id: t.id.clone(),
            name: t.name.clone(),
            created_by: t.created_by.clone(),
            created_by_email,
            created_by_name,
            created_at: t.created_at,
            last_used_at: t.last_used_at,
            expires_at: t.expires_at,
            revoked: t.revoked_at.is_some(),
            priority: t.priority,
        }
    }
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct PrincipalList {
    pub principals: Vec<PrincipalWithGrants>,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct CreatedPrincipal {
    pub principal: PrincipalWithGrants,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct PrincipalDetailReply {
    pub principal: PrincipalDetail,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct PrincipalDetail {
    #[serde(flatten)]
    pub principal: PrincipalView,
    pub grants: Vec<GrantView>,
    pub tokens: Vec<SystemTokenView>,
    /// Newest first.
    pub audit: Vec<PrincipalAuditEntry>,
}

/// One management or run event on the principal.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct PrincipalAuditEntry {
    pub kind: String,
    pub actor_id: Option<String>,
    /// The actor's current display name, if known.
    pub actor_name: Option<String>,
    /// The actor's current email, null for a non-user event or missing user.
    pub actor_email: Option<String>,
    /// The run's call chain on a run event; `null` on a management event.
    pub chain: Option<serde_json::Value>,
    /// The event's own fields, which differ by `kind`.
    pub detail: serde_json::Value,
    #[schemars(with = "shared::api::TimestampSchema")]
    pub created_at: Timestamp,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct DisabledPrincipal {
    pub principal: PrincipalView,
}

/// What a grant request changed.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct GrantOutcome {
    pub kind: &'static str,
    #[serde(rename = "ref")]
    pub reference: String,
    /// The grant is new.
    pub added: bool,
    /// A `model` grant now reaches more pools.
    pub widened: bool,
}

/// A newly issued token. `plaintext` is shown here and nowhere else, ever.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct IssuedSystemToken {
    pub token: SystemTokenView,
    pub plaintext: String,
}

/// The principal named by the path segment `from_end` back, or the 404 —
/// also when `manager` may not reach it ([`guard_principal`]).
async fn principal_at(
    state: &RamaState,
    req: &Request,
    manager: &users::User,
    from_end: usize,
    need: Access,
) -> Result<sp_db::PrincipalRow, Response> {
    let Some(id) = raw_path_segment(req, from_end) else {
        return Err(bad_request("the URL is missing the principal id"));
    };
    let p = match sp_db::get(&state.db, &id).await {
        Ok(Some(p)) => p,
        Ok(None) => return Err(not_found(format!("there is no system principal `{id}`"))),
        Err(err) => return Err(internal(err)),
    };
    guard_principal(state, manager, &p, need, Lang::from_request(req.headers())).await?;
    Ok(p)
}

/// GET /api/v0/system-principals
pub async fn list(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let manager = or_return!(require_principal_manager(&state, &req, true).await);
    let lang = Lang::from_request(req.headers());
    let rows = match sp_db::list(&state.db).await {
        Ok(rows) => rows,
        Err(err) => return internal(err),
    };
    let mut out = Vec::with_capacity(rows.len());
    for p in &rows {
        let is_agent = match guard_principal(&state, &manager, p, Access::Read, lang).await {
            Ok(is_agent) => is_agent,
            Err(resp) if matches!(resp.status(), StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) => {
                continue;
            }
            Err(resp) => return resp,
        };
        let grants = match GrantView::load(&state.db, &p.id).await {
            Ok(g) => g,
            Err(err) => return internal(err),
        };
        out.push(PrincipalWithGrants {
            principal: or_return!(PrincipalView::load(&state, p).await),
            is_agent,
            grants,
        });
    }
    json_ok(StatusCode::OK, PrincipalList { principals: out })
}

#[derive(Deserialize, schemars::JsonSchema)]
#[schemars(rename = "PrincipalCreateBody")]
pub struct CreateBody {
    pub name: String,
    #[serde(default)]
    pub display: Option<String>,
    #[serde(default)]
    pub description: String,
}

/// POST /api/v0/system-principals — a new principal with no rights at all.
pub async fn create(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let manager = or_return!(require_principal_manager(&state, &req, false).await);
    let body: CreateBody = match super::read_json(req.into_body(), "the principal body").await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let name = body.name.trim();
    if let Some(reason) = sp_db::invalid_name_reason(name) {
        return bad_request(reason);
    }
    let display = body
        .display
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or(name);
    let created = sp_db::create(
        &state.db,
        &sp_db::NewPrincipal {
            name,
            display,
            description: body.description.trim(),
        },
        &manager.id,
    )
    .await;
    match created {
        Ok(Some(p)) => json_ok(
            StatusCode::CREATED,
            CreatedPrincipal {
                principal: PrincipalWithGrants {
                    principal: PrincipalView::of(&p, Some(manager)),
                    is_agent: false,
                    grants: Vec::new(),
                },
            },
        ),
        Ok(None) => json_error(
            StatusCode::CONFLICT,
            "conflict",
            &format!("a system principal named `{name}` already exists — pick another name"),
        ),
        Err(err) => internal(err),
    }
}

/// GET /api/v0/system-principals/{id} — the principal, its grants, tokens
/// and audit trail.
pub async fn detail(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let manager = or_return!(require_principal_manager(&state, &req, true).await);
    let p = match principal_at(&state, &req, &manager, 0, Access::Read).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let (grants, tokens, audit) = match tokio::try_join!(
        GrantView::load(&state.db, &p.id),
        sp_db::tokens(&state.db, &p.id),
        agent_audit::for_principal(&state.db, &p.id),
    ) {
        Ok(v) => v,
        Err(err) => return internal(err),
    };
    let mut token_views = Vec::with_capacity(tokens.len());
    for token in &tokens {
        let creator = or_return!(
            users::find_by_id(&state.db, &token.created_by)
                .await
                .map_err(internal)
        );
        token_views.push(SystemTokenView::of(token, creator));
    }
    let mut actors = HashMap::new();
    let mut audit_views = Vec::with_capacity(audit.len());
    for e in audit {
        let (actor_email, actor_name) = match e.actor_id.as_deref() {
            Some(id) => or_return!(
                cached_creator_fields(&state.db, &mut actors, id)
                    .await
                    .map_err(internal)
            ),
            None => (None, None),
        };
        audit_views.push(PrincipalAuditEntry {
            kind: e.kind,
            actor_id: e.actor_id,
            actor_name,
            actor_email,
            chain: e.chain,
            detail: e.detail,
            created_at: e.created_at,
        });
    }
    json_ok(
        StatusCode::OK,
        PrincipalDetailReply {
            principal: PrincipalDetail {
                principal: or_return!(PrincipalView::load(&state, &p).await),
                grants,
                tokens: token_views,
                audit: audit_views,
            },
        },
    )
}

/// POST /api/v0/system-principals/{id}/disable — disables it and revokes
/// every token it holds. Its grants stay, so re-enabling later is a
/// reconfiguration, not a rebuild.
pub async fn disable(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let lang = Lang::from_request(req.headers());
    let manager = or_return!(require_principal_manager(&state, &req, true).await);
    let p = match principal_at(&state, &req, &manager, 1, Access::Write).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let PrincipalWrite { mut tx, .. } =
        or_return!(begin_principal_write(&state, &manager, &p.id, lang).await);
    let changed = match sp_db::disable_in(&mut tx, &p.id, &manager.id).await {
        Ok(changed) => changed,
        Err(error) => return internal(error),
    };
    if let Err(error) = tx.commit().await {
        return internal(error);
    }
    if changed {
        aiplane_agents::db::embed_keys::origins_changed();
        // Disabling a principal stops its personal agent's in-flight runs, the
        // same as deleting or deactivating the agent — so a suspended run never
        // orphans on a disabled principal.
        if let Some(owner) = aiplane_agents::db::agents::personal_agent_owner(&state.db, &p.id)
            .await
            .ok()
            .flatten()
            && let Err(error) = aiplane_runtime::agents::resume::cancel_personal_runs_for_agent(
                &state, &owner, &p.id,
            )
            .await
        {
            tracing::warn!(
                principal = %p.id,
                %error,
                "cancelling the disabled principal's personal runs"
            );
        }
    }
    match sp_db::get(&state.db, &p.id).await {
        Ok(Some(p)) => json_ok(
            StatusCode::OK,
            DisabledPrincipal {
                principal: or_return!(PrincipalView::load(&state, &p).await),
            },
        ),
        Ok(None) => not_found("the principal was removed while it was being disabled"),
        Err(err) => internal(err),
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct GrantBody {
    /// `tool`, `connector`, `skill`, `rag_collection`, `model`, `a2a_caller`
    /// or `a2a_agent`.
    pub kind: String,
    #[serde(rename = "ref")]
    pub reference: String,
}

fn parse_grant(body: &GrantBody) -> Result<(GrantKind, &str), Response> {
    let kind = GrantKind::parse(&body.kind).ok_or_else(|| {
        bad_request(format!(
            "`{}` is not a grant kind — use one of tool, connector, skill, rag_collection, pool, \
             a2a_caller, a2a_agent",
            body.kind
        ))
    })?;
    let reference = body.reference.trim();
    if reference.is_empty() {
        return Err(bad_request("a grant needs a `ref`"));
    }
    if reference.contains('*') {
        return Err(bad_request(
            "a system principal cannot be granted a wildcard — grant each resource by name",
        ));
    }
    Ok((kind, reference))
}

/// `Ok` when `manager` may hand out a token for `principal`: an admin always,
/// anyone else only while they hold every grant it has. A grant that could
/// not be made today (its resource is gone) counts as not held.
async fn manager_holds_every_grant(
    state: &RamaState,
    write: &mut PrincipalWrite,
) -> Result<(), Response> {
    if write.is_admin {
        return Ok(());
    }
    let grants = sp_db::grants_in(&mut write.tx, &write.principal.id)
        .await
        .map_err(internal)?;
    for g in &grants {
        let scope = grant_holding::grant_scope_in(
            state,
            &mut write.tx,
            &write.current.id,
            g.kind,
            &g.reference,
            None,
        )
        .await;
        let held = match scope {
            Ok(Some(scope)) if !write.is_agent && g.kind == GrantKind::Model => {
                match (&g.pools, scope.pools) {
                    (_, None) => true,
                    (Some(granted), Some(held)) => granted.iter().all(|pool| held.contains(pool)),
                    (None, Some(_)) => false,
                }
            }
            Ok(Some(_)) if g.kind == GrantKind::A2aCaller => !matches!(
                agents_db::agent_owner_in(&mut write.tx, &g.reference)
                    .await
                    .map_err(internal)?,
                Some(agents_db::AgentOwner::User(_))
            ),
            Ok(Some(_)) => true,
            Err(HoldRefusal::Db(err)) => return Err(internal(err)),
            Ok(None) | Err(_) => false,
        };
        if !held {
            return Err(json_error(
                StatusCode::FORBIDDEN,
                "token_exceeds_manager",
                &format!(
                    "cannot issue a token for `{}`: it holds {} `{}`, which you do not hold \
                     yourself, and a token would hand it to whoever has the token. Ask an admin \
                     to issue the token, or revoke that grant first.",
                    write.principal.name,
                    kind_label(g.kind),
                    g.reference
                ),
            ));
        }
    }
    Ok(())
}

fn kind_label(kind: GrantKind) -> &'static str {
    match kind {
        GrantKind::Tool => "tool",
        GrantKind::Connector => "connector",
        GrantKind::Skill => "skill",
        GrantKind::RagCollection => "RAG collection",
        GrantKind::Model => "model",
        GrantKind::A2aCaller => "A2A caller",
        GrantKind::A2aAgent => "A2A agent",
    }
}

/// POST /api/v0/system-principals/{id}/grants — add one grant, capped at
/// what the caller holds right now: `{kind, ref, added, widened}`. `201`
/// when it is new; `200` otherwise, with `widened` true when a `model` grant
/// now reaches more pools (a regrant never narrows one).
pub async fn grant(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let lang = Lang::from_request(req.headers());
    let manager = or_return!(require_principal_manager(&state, &req, true).await);
    let p = match principal_at(&state, &req, &manager, 1, Access::Write).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let body: GrantBody = match super::read_json(req.into_body(), "the grant body").await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let (kind, reference) = match parse_grant(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let change = match add_capped_grant(&state, &manager, &p.id, kind, reference, lang).await {
        Ok(change) => change,
        Err(resp) => return resp,
    };
    let added = change == GrantChange::Added;
    json_ok(
        if added {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        GrantOutcome {
            kind: kind.as_str(),
            reference: reference.to_string(),
            added,
            widened: change == GrantChange::Widened,
        },
    )
}

/// Grant `kind` `reference` to principal `principal_id` (whose access the
/// caller already checked), capped at what `manager` holds right now.
pub(crate) async fn add_capped_grant(
    state: &RamaState,
    manager: &users::User,
    principal_id: &str,
    kind: GrantKind,
    reference: &str,
    lang: Lang,
) -> Result<GrantChange, Response> {
    let PrincipalWrite {
        mut tx, is_agent, ..
    } = begin_principal_write(state, manager, principal_id, lang).await?;
    if !is_agent
        && kind == GrantKind::Tool
        && !aiplane_runtime::server::tools::catalog::system_bearer_tool(reference)
    {
        let key = if aiplane_runtime::server::tools::catalog::acts_for_person(reference) {
            "system-token-error-person-tool"
        } else {
            "system-token-error-chat-tool"
        };
        return Err(bad_request(t(lang, key)));
    }
    if kind == GrantKind::A2aCaller {
        let held = aiplane_runtime::agents::access::effective_access_in(
            state,
            &mut tx,
            reference,
            &manager.id,
        )
        .await
        .map_err(internal)?;
        super::json_agents::require_held(held, reference, Access::Write)?;
    }
    let scope = grant_holding::grant_scope_in(
        state,
        &mut tx,
        &manager.id,
        kind,
        reference,
        Some(principal_id),
    )
    .await
    .map_err(|refusal| match refusal {
        HoldRefusal::Missing(_) => not_found(refusal.to_string()),
        HoldRefusal::Invalid(why) => bad_request(why),
        HoldRefusal::AdminOnly(why) => {
            json_error(StatusCode::FORBIDDEN, "grant_exceeds_manager", &why)
        }
        HoldRefusal::Db(error) => internal(error),
    })?;
    let Some(scope) = scope else {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "grant_exceeds_manager",
            &format!(
                "cannot grant {} `{reference}`: you do not hold it yourself, and a manager can only grant what they hold. Ask an admin to grant it to one of your groups, or have someone who holds it make this grant.",
                kind_label(kind)
            ),
        ));
    };
    let result = sp_db::add_scoped_grant_in(
        &mut tx,
        principal_id,
        kind,
        reference,
        scope.pools.as_deref(),
        &manager.id,
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(result)
}

/// POST /api/v0/system-principals/{id}/grants/revoke — remove one grant. Any
/// manager may narrow a principal; no holding check.
pub async fn revoke_grant(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let lang = Lang::from_request(req.headers());
    let manager = or_return!(require_principal_manager(&state, &req, true).await);
    let p = match principal_at(&state, &req, &manager, 2, Access::Write).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let body: GrantBody = match super::read_json(req.into_body(), "the grant body").await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let Some(kind) = GrantKind::parse(&body.kind) else {
        return bad_request(format!("`{}` is not a grant kind", body.kind));
    };
    let reference = body.reference.trim();
    let PrincipalWrite { mut tx, .. } =
        or_return!(begin_principal_write(&state, &manager, &p.id, lang).await);
    let result = sp_db::remove_grant_in(&mut tx, &p.id, kind, reference, &manager.id).await;
    if result.is_ok()
        && let Err(error) = tx.commit().await
    {
        return internal(error);
    }
    match result {
        Ok(true) => no_content(),
        Ok(false) => not_found(format!(
            "`{}` holds no {} grant `{reference}`",
            p.name,
            kind_label(kind)
        )),
        Err(err) => internal(err),
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct TokenBody {
    pub name: String,
    #[serde(default, deserialize_with = "token_ttl_days")]
    pub ttl_days: Option<i64>,
    #[schemars(with = "Option<Priority>")]
    priority: Option<serde_json::Value>,
}

fn token_ttl_days<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<i64>, D::Error> {
    Option::<i64>::deserialize(value)
        .map_err(|error| serde::de::Error::custom(format_args!("ttl_days: {error}")))
}

/// POST /api/v0/system-principals/{id}/tokens — issue a `gws_` token, capped
/// like a grant ([`manager_holds_every_grant`]). The plaintext is in this
/// response and nowhere else, ever.
pub async fn issue_token(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let lang = Lang::from_request(req.headers());
    let manager = or_return!(require_principal_manager(&state, &req, true).await);
    let p = match principal_at(&state, &req, &manager, 1, Access::Write).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    if let Err(response) = refuse_organization_execution(&state, &p.id, lang).await {
        return response;
    }
    let body: TokenBody = or_return!(super::read_json(req.into_body(), "the token body").await);
    let priority = match body.priority.map(serde_json::from_value).transpose() {
        Ok(priority) => priority,
        Err(_) => return bad_request(t(lang, "priority-error-issue-body")),
    };
    let (name, expires_at) = match token::token_terms(
        &body.name,
        body.ttl_days,
        state.config().gateway.token_ttl_days,
        Timestamp::now(),
    ) {
        Ok(terms) => terms,
        Err(message) => return bad_request(message),
    };
    let mut write = or_return!(begin_principal_write(&state, &manager, &p.id, lang).await);
    if write.principal.disabled_at.is_some() {
        return json_error(
            StatusCode::CONFLICT,
            "principal_disabled",
            &format!(
                "`{}` is disabled, so a token for it would never authenticate",
                p.name
            ),
        );
    }
    or_return!(check_priority(
        Some(priority.unwrap_or(write.default_priority)),
        write.max_priority,
        lang,
    ));
    or_return!(manager_holds_every_grant(&state, &mut write).await);
    let (plaintext, hash) = token::mint_system();
    let token = or_return!(
        sp_db::insert_token_in(
            &mut write.tx,
            &p.id,
            name,
            &hash,
            expires_at,
            &write.current.id,
            priority,
        )
        .await
        .map_err(internal)
    );
    or_return!(write.tx.commit().await.map_err(internal));
    json_ok(
        StatusCode::CREATED,
        IssuedSystemToken {
            token: SystemTokenView::of(&token, Some(write.current)),
            plaintext,
        },
    )
}

/// PUT /api/v0/system-principals/{id}/tokens/{token_id}/priority
pub async fn token_priority(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let lang = Lang::from_request(req.headers());
    let manager = or_return!(require_principal_manager(&state, &req, true).await);
    let principal = or_return!(principal_at(&state, &req, &manager, 3, Access::Write).await);
    or_return!(refuse_organization_execution(&state, &principal.id, lang).await);
    let Some(token_id) = raw_path_segment(&req, 1) else {
        return bad_request(t(lang, "priority-error-body"));
    };
    let body: TokenPriorityRequest = match super::read_json(req.into_body(), "token priority").await
    {
        Ok(body) => body,
        Err(_) => return bad_request(t(lang, "priority-error-body")),
    };
    let mut write = or_return!(begin_principal_write(&state, &manager, &principal.id, lang).await);
    or_return!(check_priority(
        Some(body.priority.unwrap_or(write.default_priority)),
        write.max_priority,
        lang,
    ));
    let saved = match sp_db::set_token_priority_in(
        &mut write.tx,
        &principal.id,
        &token_id,
        body.priority,
        &write.current.id,
    )
    .await
    {
        Ok(saved) => saved,
        Err(err) => {
            tracing::error!(%err, "saving system token priority");
            return internal(t(lang, "priority-error-internal"));
        }
    };
    if !saved {
        return not_found(t(lang, "priority-error-not-found"));
    }
    or_return!(write.tx.commit().await.map_err(internal));
    json_ok(StatusCode::OK, body)
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct SystemTokenToolsView {
    #[serde(flatten)]
    pub settings: TokenToolsSaved,
    /// Picker metadata; `tool_states` supplies the mode for each tool or skill.
    pub capabilities: Vec<CapabilityEntry>,
}

async fn token_capabilities(
    state: &RamaState,
    tx: &mut WriteTx,
    principal_id: &str,
    lang: Lang,
) -> Result<Vec<CapabilityEntry>, aiplane_core::server::db::DbError> {
    let grants = sp_db::grants_in(tx, principal_id).await?;
    let available = state.grantable_tool_ids();
    let mut tools = Vec::new();
    let mut capabilities = Vec::new();
    for grant in &grants {
        match grant.kind {
            GrantKind::Tool
                if catalog::system_bearer_tool(&grant.reference)
                    && available.contains(&grant.reference) =>
            {
                tools.push(grant.reference.clone());
            }
            GrantKind::Connector => {
                if let Some(connector) = mcp_catalog::get_in(tx, &grant.reference).await?
                    && connector.enabled
                    && connector.has_shared_identity()
                {
                    capabilities.push(CapabilityEntry::connector(connector));
                }
            }
            _ => {}
        }
    }
    let has_skill_loader = tools.iter().any(|id| id == catalog::READ_SKILL_ID);
    capabilities.extend(
        entries_for_tools(state, &tools, lang)
            .into_iter()
            .filter(|entry| entry.key != catalog::READ_SKILL_ID)
            .map(CapabilityEntry::tool),
    );
    if has_skill_loader && let Some(skills) = state.skills() {
        let skills = skills.current();
        for grant in grants
            .into_iter()
            .filter(|grant| grant.kind == GrantKind::Skill)
        {
            if let Some(skill) = skills.get(&grant.reference) {
                capabilities.push(CapabilityEntry::skill(grant.reference, Some(skill)));
            }
        }
    }
    sort_entries(&mut capabilities, |entry| entry);
    Ok(capabilities)
}

/// GET or PUT /api/v0/system-principals/{id}/tokens/{token_id}/tools
pub async fn token_tools(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let lang = Lang::from_request(req.headers());
    let manager = or_return!(require_principal_manager(&state, &req, true).await);
    let principal = or_return!(principal_at(&state, &req, &manager, 3, Access::Write).await);
    or_return!(refuse_organization_execution(&state, &principal.id, lang).await);
    let Some(token_id) = raw_path_segment(&req, 1) else {
        return not_found(t(lang, "priority-error-not-found"));
    };
    let body: Option<UpdateTokenToolsRequest> = if req.method() == Method::PUT {
        match super::read_json(req.into_body(), "the token tool settings").await {
            Ok(body) => Some(body),
            Err(_) => return bad_request(t(lang, "system-token-error-tool-settings")),
        }
    } else {
        None
    };
    let PrincipalWrite {
        mut tx, current, ..
    } = or_return!(begin_principal_write(&state, &manager, &principal.id, lang).await);
    let existing = or_return!(
        sp_db::token_tools_enabled_in(&mut tx, &principal.id, &token_id)
            .await
            .map_err(internal)
    );
    let Some(tools_enabled) = existing else {
        return not_found(t(lang, "priority-error-not-found"));
    };
    let capabilities = or_return!(
        token_capabilities(&state, &mut tx, &principal.id, lang)
            .await
            .map_err(internal)
    );
    let keys: HashSet<_> = capabilities
        .iter()
        .map(|entry| {
            if entry.kind == "skill" {
                format!("skill:{}", entry.key)
            } else {
                entry.key.clone()
            }
        })
        .collect();
    if let Some(body) = body {
        let Ok(states) = validate_token_states(&keys, &body.tool_states) else {
            return bad_request(t(lang, "system-token-error-tool-settings"));
        };
        let updated = or_return!(
            sp_db::set_token_tools_in(
                &mut tx,
                &principal.id,
                &token_id,
                body.tools_enabled,
                &states,
                &current.id,
            )
            .await
            .map_err(internal)
        );
        if !updated {
            return not_found(t(lang, "priority-error-not-found"));
        }
        or_return!(tx.commit().await.map_err(internal));
        return json_ok(
            StatusCode::OK,
            TokenToolsSaved {
                ok: true,
                tools_enabled: body.tools_enabled,
                tool_states: body.tool_states,
            },
        );
    }

    let stored = or_return!(
        system_token_tool_prefs::states_for_token(&mut *tx, &token_id)
            .await
            .map_err(internal)
    );
    or_return!(tx.commit().await.map_err(internal));
    json_ok(
        StatusCode::OK,
        SystemTokenToolsView {
            settings: TokenToolsSaved {
                ok: true,
                tools_enabled,
                tool_states: keys
                    .into_iter()
                    .map(|key| {
                        let mode = stored
                            .get(&key)
                            .copied()
                            .unwrap_or(system_token_tool_prefs::DEFAULT_MODE);
                        (key, token_tool_prefs::mode_name(mode).into())
                    })
                    .collect(),
            },
            capabilities,
        },
    )
}

/// POST /api/v0/system-principals/{id}/tokens/{token_id}/revoke
pub async fn revoke_token(State(state): State<Arc<RamaState>>, req: Request) -> Response {
    let lang = Lang::from_request(req.headers());
    let manager = or_return!(require_principal_manager(&state, &req, true).await);
    let p = match principal_at(&state, &req, &manager, 3, Access::Write).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    if let Err(response) = refuse_organization_execution(&state, &p.id, lang).await {
        return response;
    }
    let Some(token_id) = raw_path_segment(&req, 1) else {
        return bad_request("the URL is missing the token id");
    };
    let PrincipalWrite { mut tx, .. } =
        or_return!(begin_principal_write(&state, &manager, &p.id, lang).await);
    if or_return!(
        sp_db::revoke_token_in(&mut tx, &p.id, &token_id, &manager.id)
            .await
            .map_err(internal)
    ) {
        or_return!(tx.commit().await.map_err(internal));
        no_content()
    } else {
        not_found(format!("`{}` has no live token `{token_id}`", p.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn grant_view_keeps_model_pools_and_has_no_identity_for_an_unknown_grantor() {
        let pool = aiplane_core::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        let principal = sp_db::create(
            &pool,
            &sp_db::NewPrincipal {
                name: "test",
                display: "Test",
                description: "",
            },
            "missing-user",
        )
        .await
        .unwrap()
        .unwrap();
        sp_db::add_grant(
            &pool,
            &principal.id,
            GrantKind::Model,
            "model",
            "missing-user",
        )
        .await
        .unwrap();
        let views = GrantView::load(&pool, &principal.id).await.unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].granted_by, "missing-user");
        assert_eq!(views[0].granted_by_email, None);
        assert_eq!(views[0].granted_by_name, None);
        assert_eq!(views[0].pools, Some(None));
    }

    #[tokio::test]
    async fn token_priority_and_tool_settings_require_a_session() {
        use aiplane_core::rama_server::session::SessionStore;
        use aiplane_core::server::{
            config::Config, db, upstreams::UpstreamRegistry, usage::UsageHandle,
        };
        use aiplane_runtime::server::{AppState, tools::ToolRegistry};

        let db = db::open(std::path::Path::new(":memory:")).await.unwrap();
        let app = AppState::new(
            Config::default(),
            db.clone(),
            UpstreamRegistry::new(&Default::default()).unwrap(),
            Arc::new(ToolRegistry::new()),
            Arc::new(Resolver::empty()),
        );
        let state = State(Arc::new(RamaState::new(
            app,
            SessionStore::new(db, [0; 32]),
            UsageHandle::disabled(),
        )));
        let req = Request::builder()
            .method("PUT")
            .uri("/api/v0/system-principals/principal/tokens/token/priority")
            .body(rama::http::Body::empty())
            .unwrap();
        assert_eq!(
            token_priority(state.clone(), req).await.status(),
            StatusCode::UNAUTHORIZED
        );
        for method in [Method::GET, Method::PUT] {
            let req = Request::builder()
                .method(method)
                .uri("/api/v0/system-principals/principal/tokens/token/tools")
                .body(rama::http::Body::empty())
                .unwrap();
            assert_eq!(
                token_tools(state.clone(), req).await.status(),
                StatusCode::UNAUTHORIZED
            );
        }
    }

    #[test]
    fn standalone_access_checks_visibility_before_the_management_flag() {
        let resolver = Resolver::empty();
        let principal = sp_db::PrincipalRow {
            id: "principal".into(),
            name: "integration".into(),
            display: "Integration".into(),
            description: String::new(),
            created_by: "creator".into(),
            created_at: Timestamp::now(),
            disabled_at: None,
        };
        let mut user = users::User {
            id: "other".into(),
            email: "other@example.test".into(),
            name: None,
            roles: vec![],
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
            timezone: None,
            speech_voice: None,
        };
        assert_eq!(
            guard_standalone_principal(&resolver, &user, &principal, Lang::En)
                .unwrap_err()
                .status(),
            StatusCode::NOT_FOUND
        );
        user.id = "creator".into();
        assert_eq!(
            guard_standalone_principal(&resolver, &user, &principal, Lang::En)
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn a_wildcard_or_unknown_kind_is_refused_before_any_lookup() {
        let body = |kind: &str, reference: &str| GrantBody {
            kind: kind.into(),
            reference: reference.into(),
        };
        assert!(parse_grant(&body("tool", "*")).is_err());
        assert!(parse_grant(&body("skill", "brand*")).is_err());
        assert!(parse_grant(&body("pool", "chat")).is_err());
        assert!(parse_grant(&body("tool", "  ")).is_err());
        let ok = body("model", " qwen ");
        assert_eq!(parse_grant(&ok).unwrap(), (GrantKind::Model, "qwen"));
    }

    #[test]
    fn every_grant_kind_has_a_label() {
        for kind in GrantKind::ALL {
            assert!(!kind_label(kind).is_empty());
        }
    }
}
