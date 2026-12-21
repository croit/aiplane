// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use thiserror::Error;

use super::config::{RbacConfig, RoleConfig};
use crate::server::db::gateway_groups::GroupSnapshot;
use crate::server::principal::{GrantKind, Principal};

/// Synthetic group that `$AIPLANE_BOOTSTRAP_ADMIN_GROUPS` values resolve to. It is
/// injected on every build/reload so a break-glass admin works regardless of
/// what's in (or missing from) the DB group tables — the anti-lockout anchor.
pub const BOOTSTRAP_ADMIN_GROUP: &str = "__bootstrap_admin__";

/// A group's grants, minus skills (those come via the [`Self::skill_overlay`]).
/// `is_admin` grants the admin UI + resource-restriction bypass; `is_default`
/// makes the group apply to every authenticated user.
#[derive(Debug, Clone, Default)]
struct GroupDef {
    priority: Option<crate::server::priority::Priority>,
    is_admin: bool,
    is_default: bool,
    can_manage_agents: bool,
    can_manage_personal_agents: bool,
    can_manage_system_tokens: bool,
    can_use_agent_environment: bool,
    tools: Vec<String>,
    /// Only populated on the config/test build path; the DB reload path leaves
    /// this empty and sources skills entirely from the overlay.
    skills: Vec<String>,
}

/// The whole resolvable state, swapped atomically on reload.
#[derive(Debug, Clone, Default)]
struct Snapshot {
    /// `(oidc_value, group)` mapping rows.
    mappings: Vec<(String, String)>,
    groups: HashMap<String, GroupDef>,
}

/// Runtime view of the RBAC tables (`gateway_groups`, `oidc_group_mappings`,
/// `group_tool_grants`) plus the skill-grant overlay (`skill_role_grants`).
///
/// A "gateway group" and an internal "role id" are the same thing in the same
/// namespace. The DB is the source of truth; this snapshot is rebuilt from it
/// at startup and after every admin edit ([`Self::reload`]). Tests and the
/// first-boot seed still construct it straight from config ([`Self::build`]).
#[derive(Debug, Clone)]
pub struct Resolver {
    inner: Arc<RwLock<Snapshot>>,
    /// UI-managed skill→group grants (`skill_role_grants`), keyed by skill name
    /// → the groups granted it. `*` as a skill name expands to every loaded
    /// skill. Interior mutability so the resolver shared by `AppState` and the
    /// `read_skill` tool updates without a rebuild.
    skill_overlay: Arc<RwLock<HashMap<String, Vec<String>>>>,
    /// Raw OIDC claim values that always resolve to admin, from
    /// `$AIPLANE_BOOTSTRAP_ADMIN_GROUPS`. Static — re-applied on
    /// every reload so a botched DB mapping can't lock the operator out.
    bootstrap_admin_groups: Vec<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ResolveError {
    #[error("duplicate role id `{0}`")]
    DuplicateRole(String),
    #[error("mapping references unknown role `{0}`")]
    UnknownRoleInMapping(String),
    #[error("default_role `{0}` is not a defined role")]
    UnknownDefaultRole(String),
}

/// The registry surface RBAC needs in order to resolve a grant: enumerate every
/// registered id (for a `*` grant) and check membership (for an explicit one).
///
/// A trait so the resolver can sit *below* the registries it filters against —
/// `ToolRegistry` lives in `aiplane-runtime` and `SkillRegistry` in
/// `aiplane-features`, both above this crate. It's used through generics, not
/// `dyn`, so there's no vtable on the request path.
pub trait GrantableSet {
    /// Every registered id, in any order.
    fn ids(&self) -> impl Iterator<Item = &str>;
    /// Whether `id` is registered.
    fn has(&self, id: &str) -> bool;
}

/// So call sites can pass the `Arc`-shared registries straight from `AppState`
/// without dereferencing at every call.
impl<T: GrantableSet + ?Sized> GrantableSet for std::sync::Arc<T> {
    fn ids(&self) -> impl Iterator<Item = &str> {
        (**self).ids()
    }

    fn has(&self, id: &str) -> bool {
        (**self).has(id)
    }
}

impl Resolver {
    /// Build straight from an [`RbacConfig`] and its roles. Used by tests;
    /// production reloads from the DB via [`Self::from_snapshot`] /
    /// [`Self::reload`]. `models` on each role is
    /// intentionally ignored — model access is governed per-pool now.
    pub fn build(rbac: RbacConfig, roles: Vec<RoleConfig>) -> Result<Self, ResolveError> {
        Self::build_with_bootstrap(rbac, roles, Vec::new())
    }

    pub fn build_with_bootstrap(
        rbac: RbacConfig,
        roles: Vec<RoleConfig>,
        bootstrap_admin_groups: Vec<String>,
    ) -> Result<Self, ResolveError> {
        let mut groups: HashMap<String, GroupDef> = HashMap::new();
        for role in roles {
            if groups.contains_key(&role.id) {
                return Err(ResolveError::DuplicateRole(role.id));
            }
            let is_default = rbac.default_role.as_deref() == Some(role.id.as_str());
            groups.insert(
                role.id.clone(),
                GroupDef {
                    priority: None,
                    is_admin: role.admin,
                    is_default,
                    can_manage_agents: false,
                    can_manage_personal_agents: false,
                    can_manage_system_tokens: false,
                    can_use_agent_environment: false,
                    tools: role.tools,
                    skills: role.skills,
                },
            );
        }
        if let Some(default) = rbac.default_role.as_deref()
            && !groups.contains_key(default)
        {
            return Err(ResolveError::UnknownDefaultRole(default.into()));
        }
        for m in &rbac.mappings {
            if !groups.contains_key(&m.role) {
                return Err(ResolveError::UnknownRoleInMapping(m.role.clone()));
            }
        }
        let mappings: Vec<(String, String)> = rbac
            .mappings
            .iter()
            .map(|m| (m.oidc_value.clone(), m.role.clone()))
            .collect();

        let mut snapshot = Snapshot { mappings, groups };
        apply_bootstrap(&mut snapshot, &bootstrap_admin_groups);
        Ok(Self {
            inner: Arc::new(RwLock::new(snapshot)),
            skill_overlay: Arc::new(RwLock::new(HashMap::new())),
            bootstrap_admin_groups,
        })
    }

    /// Build from a DB [`GroupSnapshot`] — the production startup path.
    pub fn from_snapshot(snap: GroupSnapshot, bootstrap_admin_groups: Vec<String>) -> Self {
        let snapshot = build_snapshot(&snap, &bootstrap_admin_groups);
        Self {
            inner: Arc::new(RwLock::new(snapshot)),
            skill_overlay: Arc::new(RwLock::new(HashMap::new())),
            bootstrap_admin_groups,
        }
    }

    pub fn with_snapshot(&self, snapshot: GroupSnapshot) -> Self {
        Self {
            inner: Arc::new(RwLock::new(build_snapshot(
                &snapshot,
                &self.bootstrap_admin_groups,
            ))),
            skill_overlay: self.skill_overlay.clone(),
            bootstrap_admin_groups: self.bootstrap_admin_groups.clone(),
        }
    }

    /// Swap in a freshly-loaded DB snapshot after an admin edit. Bootstrap
    /// admins are re-applied. Skills are handled separately via
    /// [`Self::set_skill_grant_overlay`].
    pub fn reload(&self, snap: GroupSnapshot) {
        let snapshot = build_snapshot(&snap, &self.bootstrap_admin_groups);
        if let Ok(mut guard) = self.inner.write() {
            *guard = snapshot;
        }
    }

    pub fn empty() -> Self {
        Self {
            inner: Arc::new(RwLock::new(Snapshot::default())),
            skill_overlay: Arc::new(RwLock::new(HashMap::new())),
            bootstrap_admin_groups: Vec::new(),
        }
    }

    /// Replace the dynamic skill-grant overlay from flat `(skill, group)` pairs
    /// (the shape stored in `skill_role_grants`). Called once at startup and
    /// after every admin edit.
    pub fn set_skill_grant_overlay(&self, grants: Vec<(String, String)>) {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for (skill, role) in grants {
            let roles = map.entry(skill).or_default();
            if !roles.iter().any(|r| r == &role) {
                roles.push(role);
            }
        }
        if let Ok(mut guard) = self.skill_overlay.write() {
            *guard = map;
        }
    }

    /// Overlay groups granting `skill` (`*` grants included verbatim). Powers
    /// the admin page's "Granted to" display.
    pub fn overlay_roles_for_skill(&self, skill: &str) -> Vec<String> {
        self.skill_overlay
            .read()
            .ok()
            .and_then(|g| g.get(skill).cloned())
            .unwrap_or_default()
    }

    /// Resolve a user's raw OIDC claim values to the set of group ids they hold:
    /// every default group first, then mapped groups in declaration order,
    /// deduplicated. This is the single "effective groups" seam every
    /// access check flows through.
    pub fn role_ids_for(&self, oidc_values: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        fn push(id: &str, out: &mut Vec<String>) {
            if !out.iter().any(|s| s == id) {
                out.push(id.to_string());
            }
        }
        let Ok(snap) = self.inner.read() else {
            return out;
        };
        // Default groups (stable order by name so the result is deterministic).
        let mut defaults: Vec<&String> = snap
            .groups
            .iter()
            .filter(|(_, g)| g.is_default)
            .map(|(name, _)| name)
            .collect();
        defaults.sort();
        for d in defaults {
            push(d, &mut out);
        }
        for (value, group) in &snap.mappings {
            if oidc_values.iter().any(|v| v == value) {
                push(group, &mut out);
            }
        }
        out
    }

    pub fn request_priority(
        &self,
        oidc_values: &[String],
        default: crate::server::priority::Priority,
    ) -> crate::server::priority::Priority {
        let groups = self.role_ids_for(oidc_values);
        self.priority_for_roles(&groups, default)
    }

    pub fn priority_for_roles(
        &self,
        groups: &[String],
        default: crate::server::priority::Priority,
    ) -> crate::server::priority::Priority {
        let snap = self.inner.read().unwrap();
        crate::server::priority::Priority::effective(
            None,
            groups
                .iter()
                .filter_map(|id| snap.groups.get(id).and_then(|group| group.priority)),
            default,
        )
    }

    /// Whether `group` is a group id this resolver knows, wherever it was
    /// defined: the database, an [`RbacConfig`], or the bootstrap admin group.
    pub fn has_group(&self, group: &str) -> bool {
        self.inner
            .read()
            .is_ok_and(|snap| snap.groups.contains_key(group))
    }

    /// Every group id [`Self::has_group`] knows, sorted.
    pub fn group_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .inner
            .read()
            .map(|snap| snap.groups.keys().cloned().collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    /// True if any of the given group ids is flagged `is_admin`.
    pub fn is_admin(&self, role_ids: &[String]) -> bool {
        let Ok(snap) = self.inner.read() else {
            return false;
        };
        role_ids
            .iter()
            .any(|id| snap.groups.get(id).is_some_and(|g| g.is_admin))
    }

    /// True if a resource restricted to `allowed_groups` is accessible to a user
    /// holding `role_ids`. The central enforcement primitive shared by pools,
    /// RAG collections, and MCP connectors:
    ///
    /// * empty `allowed_groups` → unrestricted (visible to all) — the opt-in
    ///   default that keeps existing setups unchanged;
    /// * admins bypass every restriction;
    /// * otherwise the user must hold at least one of the listed groups.
    pub fn resource_allowed(&self, role_ids: &[String], allowed_groups: &[String]) -> bool {
        if allowed_groups.is_empty() {
            return true;
        }
        if self.is_admin(role_ids) {
            return true;
        }
        allowed_groups
            .iter()
            .any(|g| role_ids.iter().any(|r| r == g))
    }

    /// True if any of the given groups may create and configure agents and
    /// their principals. `is_admin` implies it.
    pub fn can_manage_agents(&self, role_ids: &[String]) -> bool {
        let Ok(snap) = self.inner.read() else {
            return false;
        };
        role_ids.iter().any(|id| {
            snap.groups
                .get(id)
                .is_some_and(|g| g.is_admin || g.can_manage_agents)
        })
    }

    pub fn can_manage_personal_agents(&self, role_ids: &[String]) -> bool {
        let Ok(snap) = self.inner.read() else {
            return false;
        };
        role_ids.iter().any(|id| {
            snap.groups
                .get(id)
                .is_some_and(|g| g.is_admin || g.can_manage_personal_agents)
        })
    }

    /// True if any group permits managing standalone system tokens. Admins also hold it.
    pub fn can_manage_system_tokens(&self, role_ids: &[String]) -> bool {
        let Ok(snap) = self.inner.read() else {
            return false;
        };
        role_ids.iter().any(|id| {
            snap.groups
                .get(id)
                .is_some_and(|g| g.is_admin || g.can_manage_system_tokens)
        })
    }

    /// True if any of the given groups may turn on and use a personal agent's
    /// persistent environment (`docs/agents-environment.md`). `is_admin`
    /// implies it. Resolved at the time of the request: revoking the flag
    /// takes environments away immediately.
    pub fn can_use_agent_environment(&self, role_ids: &[String]) -> bool {
        let Ok(snap) = self.inner.read() else {
            return false;
        };
        role_ids.iter().any(|id| {
            snap.groups
                .get(id)
                .is_some_and(|g| g.is_admin || g.can_use_agent_environment)
        })
    }

    /// [`Self::resource_allowed`] for any acting principal. A person goes
    /// through their groups as always. A system principal holds exactly its
    /// grants: an empty `allowed_groups` does **not** open the resource to it,
    /// and there is no admin bypass.
    pub fn principal_resource_allowed(
        &self,
        principal: &Principal,
        kind: GrantKind,
        reference: &str,
        allowed_groups: &[String],
    ) -> bool {
        match principal {
            Principal::User { roles, .. } => {
                self.resource_allowed(&self.role_ids_for(roles), allowed_groups)
            }
            Principal::System(sp) => sp.grants.has(kind, reference),
        }
    }

    /// The skills (from `registry`, the operator's global skills) any acting
    /// principal may load: a person's group grants, or exactly a system
    /// principal's skill grants that are still loaded.
    pub fn principal_skills(
        &self,
        principal: &Principal,
        registry: &impl GrantableSet,
    ) -> Vec<String> {
        match principal {
            Principal::User { roles, .. } => {
                self.allowed_skills(&self.role_ids_for(roles), registry)
            }
            Principal::System(sp) => sp
                .grants
                .refs(GrantKind::Skill)
                .filter(|name| registry.has(name))
                .map(str::to_string)
                .collect(),
        }
    }

    /// Union of tool ids granted by any of the user's groups, filtered to
    /// registered tools. `*` expands to every registered tool.
    pub fn allowed_tools(&self, role_ids: &[String], registry: &impl GrantableSet) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let Ok(snap) = self.inner.read() else {
            return out;
        };
        for role_id in role_ids {
            let Some(group) = snap.groups.get(role_id) else {
                continue;
            };
            for tool in &group.tools {
                if tool == "*" {
                    for id in registry.ids() {
                        if !out.iter().any(|s| s == id) {
                            out.push(id.to_string());
                        }
                    }
                } else if registry.has(tool) && !out.iter().any(|s| s == tool) {
                    out.push(tool.clone());
                }
            }
        }
        out
    }

    /// Whether any of `role_ids`'s groups declares a tool grant that should
    /// also unlock the dynamically-loaded ComfyUI workflows (`comfyui_<id>`
    /// tools that aren't in the static registry). True when the group lists
    /// `*`, lists any `comfyui_*` id, or is admin-tier (admins bypass the
    /// tool gate entirely). The caller then expands the result of
    /// [`Self::allowed_tools`] with the live catalog's workflow ids.
    pub fn grants_comfyui_overlay(&self, role_ids: &[String]) -> ComfyuiGrant {
        let Ok(snap) = self.inner.read() else {
            return ComfyuiGrant::None;
        };
        let mut wildcard = false;
        let mut specific: Vec<String> = Vec::new();
        for role_id in role_ids {
            let Some(group) = snap.groups.get(role_id) else {
                continue;
            };
            for tool in &group.tools {
                // The family key grants every workflow the way `*` does, but
                // without reaching past ComfyUI. Workflows are created at
                // runtime, so an explicit list silently misses the next one.
                if tool == "*" || tool == crate::server::tool_naming::COMFYUI_KEY {
                    wildcard = true;
                } else if tool.starts_with(crate::server::tool_naming::COMFYUI_PREFIX)
                    && !specific.contains(tool)
                {
                    specific.push(tool.clone());
                }
            }
        }
        // Check admin using the snapshot we already hold — avoids
        // re-entrant read-lock on self.inner (which deadlocks against a
        // queued writer). Mirrors is_admin's logic but on `snap`.
        let is_admin = role_ids
            .iter()
            .any(|id| snap.groups.get(id).is_some_and(|g| g.is_admin));
        if is_admin {
            return ComfyuiGrant::Wildcard;
        }
        if wildcard {
            ComfyuiGrant::Wildcard
        } else if !specific.is_empty() {
            ComfyuiGrant::Specific(specific)
        } else {
            ComfyuiGrant::None
        }
    }

    /// How the caller's grants narrow their MCP tools.
    ///
    /// Connector `allowed_groups` decides which connectors a caller reaches;
    /// an explicit grant decides which tools may be used. No grant denies MCP.
    pub fn mcp_grant(&self, role_ids: &[String], mcp_prefix: &str) -> McpGrant {
        let Ok(snap) = self.inner.read() else {
            return McpGrant::Scoped(Vec::new());
        };
        let mut scoped: Vec<String> = Vec::new();
        for role_id in role_ids {
            let Some(group) = snap.groups.get(role_id) else {
                continue;
            };
            if group.is_admin {
                return McpGrant::Unscoped;
            }
            for tool in &group.tools {
                if tool == "*" {
                    return McpGrant::Unscoped;
                }
                if tool.starts_with(mcp_prefix) && !scoped.contains(tool) {
                    scoped.push(tool.clone());
                }
            }
        }
        if scoped.is_empty() {
            McpGrant::Scoped(Vec::new())
        } else {
            McpGrant::Scoped(scoped)
        }
    }

    /// Union of skill names granted by any of the user's groups, filtered to
    /// loaded skills. `*` expands to every loaded skill. Sources the DB `skill_role_grants` overlay and, on a resolver built
    /// directly from [`RoleConfig`]s (tests), each role's `skills` list.
    pub fn allowed_skills(&self, role_ids: &[String], registry: &impl GrantableSet) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Ok(snap) = self.inner.read() {
            for role_id in role_ids {
                let Some(group) = snap.groups.get(role_id) else {
                    continue;
                };
                for skill in &group.skills {
                    if skill == "*" {
                        for name in registry.ids() {
                            if !out.iter().any(|s| s == name) {
                                out.push(name.to_string());
                            }
                        }
                    } else if registry.has(skill) && !out.iter().any(|s| s == skill) {
                        out.push(skill.clone());
                    }
                }
            }
        }
        // DB overlay grants, additive. `*` as a skill name expands to every
        // loaded skill for the granted group.
        if let Ok(overlay) = self.skill_overlay.read() {
            for (skill, granted_roles) in overlay.iter() {
                let held = granted_roles
                    .iter()
                    .any(|gr| role_ids.iter().any(|rid| rid == gr));
                if !held {
                    continue;
                }
                if skill == "*" {
                    for name in registry.ids() {
                        if !out.iter().any(|s| s == name) {
                            out.push(name.to_string());
                        }
                    }
                } else if registry.has(skill) && !out.iter().any(|s| s == skill) {
                    out.push(skill.clone());
                }
            }
        }
        out
    }
}

/// Build a runtime [`Snapshot`] from a DB [`GroupSnapshot`], then apply the
/// bootstrap admins. Skills are left to the overlay (empty `GroupDef.skills`).
fn build_snapshot(snap: &GroupSnapshot, bootstrap: &[String]) -> Snapshot {
    let mut groups: HashMap<String, GroupDef> = HashMap::new();
    for g in &snap.groups {
        groups.insert(
            g.name.clone(),
            GroupDef {
                priority: g.priority,
                is_admin: g.is_admin,
                is_default: g.is_default,
                can_manage_agents: g.can_manage_agents,
                can_manage_personal_agents: g.can_manage_personal_agents,
                can_manage_system_tokens: g.can_manage_system_tokens,
                can_use_agent_environment: g.can_use_agent_environment,
                tools: Vec::new(),
                skills: Vec::new(),
            },
        );
    }
    for (group, tool) in &snap.tool_grants {
        groups
            .entry(group.clone())
            .or_default()
            .tools
            .push(tool.clone());
    }
    let mappings = snap.mappings.clone();
    let mut snapshot = Snapshot { mappings, groups };
    apply_bootstrap(&mut snapshot, bootstrap);
    snapshot
}

/// Result of [`Resolver::mcp_grant`] — how far the caller's grants narrow the
/// MCP tools their connectors already allow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpGrant {
    /// A wildcard grant or administrator group permits every tool of a
    /// connector that the caller can reach.
    Unscoped,
    /// The caller's grants name MCP explicitly, so only tools whose own id or
    /// whose `mcp__<server>` key appears here survive. Never widens: the
    /// connector ACL has already run by the time this applies.
    Scoped(Vec<String>),
}

impl McpGrant {
    /// Whether one MCP tool survives this grant. `server_key` is the tool's
    /// `mcp__<server>` family key, which the caller derives (the id→key rule
    /// lives with the tool catalog, two crates up).
    pub fn allows(&self, tool_id: &str, server_key: &str) -> bool {
        match self {
            Self::Unscoped => true,
            Self::Scoped(scoped) => scoped.iter().any(|g| g == tool_id || g == server_key),
        }
    }
}

/// Result of [`Resolver::grants_comfyui_overlay`] — describes which
/// `comfyui_*` tool ids the caller may use, given their RBAC grants.
#[derive(Debug, Clone)]
pub enum ComfyuiGrant {
    /// No ComfyUI grant at all — caller may not use any `comfyui_*` tool.
    None,
    /// Wildcard grant — caller may use every currently-loaded workflow.
    Wildcard,
    /// Explicit list — caller may use only these `comfyui_<id>` ids.
    Specific(Vec<String>),
}

/// Inject the synthetic admin group + a mapping for each bootstrap claim value.
fn apply_bootstrap(snapshot: &mut Snapshot, bootstrap: &[String]) {
    if bootstrap.is_empty() {
        return;
    }
    snapshot.groups.insert(
        BOOTSTRAP_ADMIN_GROUP.to_string(),
        GroupDef {
            priority: None,
            is_admin: true,
            is_default: false,
            can_manage_agents: true,
            can_manage_personal_agents: true,
            can_manage_system_tokens: false,
            can_use_agent_environment: true,
            tools: vec!["*".to_string()],
            skills: vec!["*".to_string()],
        },
    );
    for value in bootstrap {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        let pair = (value.to_string(), BOOTSTRAP_ADMIN_GROUP.to_string());
        if !snapshot.mappings.contains(&pair) {
            snapshot.mappings.push(pair);
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn group_priority_uses_mapped_membership_and_reloads_live() {
        use crate::server::{db, priority::Priority};
        let pool = db::open(std::path::Path::new(":memory:")).await.unwrap();
        for (name, priority) in [
            ("batch", Some(Priority::Low)),
            ("erp", Some(Priority::High)),
            ("base", None),
        ] {
            db::gateway_groups::upsert_group(&pool, name, "", false, name == "base")
                .await
                .unwrap();
            db::gateway_groups::set_priority(&pool, name, priority)
                .await
                .unwrap();
            db::gateway_groups::set_mappings_for_group(&pool, name, &[format!("oidc-{name}")])
                .await
                .unwrap();
        }
        let resolver = super::Resolver::empty();
        resolver.reload(db::gateway_groups::load_snapshot(&pool).await.unwrap());
        assert_eq!(
            resolver.request_priority(&[], Priority::Medium),
            Priority::Medium
        );
        assert_eq!(
            resolver.request_priority(&["oidc-batch".into()], Priority::Medium),
            Priority::Low
        );
        assert_eq!(
            resolver.request_priority(&["oidc-batch".into(), "oidc-erp".into()], Priority::Medium),
            Priority::High
        );
        assert_eq!(
            resolver.priority_for_roles(&["erp".into()], Priority::Medium),
            Priority::High
        );
        db::gateway_groups::set_priority(&pool, "erp", None)
            .await
            .unwrap();
        resolver.reload(db::gateway_groups::load_snapshot(&pool).await.unwrap());
        assert_eq!(
            resolver.request_priority(&["oidc-erp".into()], Priority::Medium),
            Priority::Medium
        );
    }

    use super::super::config::{RbacConfig, RoleConfig, RoleMapping};
    use super::*;

    /// A bare set of registered ids. The resolver's contract is
    /// "grant × registered ids → allowed", so the registries themselves are
    /// irrelevant here — and they now live in crates *above* this one
    /// (`ToolRegistry` in `aiplane-runtime`, `SkillRegistry` in
    /// `aiplane-features`), which a unit test in this crate can't reach:
    /// a `cfg(test)` build is a separate crate instance whose types wouldn't
    /// unify with theirs. Testing against [`GrantableSet`] directly is both the
    /// only option and the more focused one.
    struct Registered(Vec<String>);

    impl Registered {
        fn of(ids: &[&str]) -> Self {
            Self(ids.iter().map(|s| (*s).to_string()).collect())
        }
    }

    impl GrantableSet for Registered {
        fn ids(&self) -> impl Iterator<Item = &str> {
            self.0.iter().map(String::as_str)
        }

        fn has(&self, id: &str) -> bool {
            self.0.iter().any(|i| i == id)
        }
    }

    #[test]
    fn independent_current_snapshot_preserves_bootstrap_and_existing_skill_overlay() {
        use crate::server::db::gateway_groups::GroupRow;
        let snapshot = GroupSnapshot {
            groups: vec![GroupRow {
                priority: None,
                name: "members".into(),
                description: "".into(),
                is_admin: false,
                is_default: false,
                can_manage_agents: true,
                can_manage_personal_agents: false,
                can_manage_system_tokens: false,
                can_use_agent_environment: false,
            }],
            mappings: vec![("claim".into(), "members".into())],
            tool_grants: vec![("members".into(), "company_echo".into())],
        };
        let cached = Resolver::from_snapshot(snapshot.clone(), vec!["break-glass".into()]);
        cached.set_skill_grant_overlay(vec![("actual_skill".into(), "members".into())]);
        let independent = cached.with_snapshot(snapshot.clone());
        let roles = independent.role_ids_for(&["claim".into()]);
        assert!(independent.can_manage_agents(&roles));
        assert_eq!(
            independent.allowed_skills(&roles, &Registered::of(&["actual_skill"])),
            vec!["actual_skill"]
        );
        let mut changed = snapshot;
        changed.groups[0].can_manage_agents = false;
        changed.groups[0].is_admin = false;
        changed.mappings.clear();
        changed.tool_grants.clear();
        let revoked = cached.with_snapshot(changed);
        assert!(revoked.role_ids_for(&["claim".into()]).is_empty());
        assert!(!revoked.can_manage_agents(&revoked.role_ids_for(&["claim".into()])));
        assert!(cached.can_manage_agents(&cached.role_ids_for(&["claim".into()])));
        let bootstrap = revoked.role_ids_for(&["break-glass".into()]);
        assert!(revoked.is_admin(&bootstrap));
        assert!(revoked.can_manage_agents(&bootstrap));
        cached.set_skill_grant_overlay(vec![("next_skill".into(), "members".into())]);
        assert_eq!(
            independent.allowed_skills(&roles, &Registered::of(&["next_skill"])),
            vec!["next_skill"]
        );
        assert_eq!(
            cached.allowed_tools(
                &cached.role_ids_for(&["claim".into()]),
                &Registered::of(&["company_echo"])
            ),
            vec!["company_echo"]
        );
    }

    fn role(id: &str, tools: &[&str]) -> RoleConfig {
        RoleConfig {
            id: id.into(),
            admin: false,
            tools: tools.iter().map(|s| (*s).to_string()).collect(),
            skills: Vec::new(),
        }
    }

    fn admin_role(id: &str) -> RoleConfig {
        RoleConfig {
            id: id.into(),
            admin: true,
            tools: Vec::new(),
            skills: Vec::new(),
        }
    }

    const MCP: &str = "mcp__";

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    // Workflows are created at runtime, so an explicit list is stale the moment
    // the next one is added. The family key is the way to say "all of them"
    // without `*`, which would reach past ComfyUI to every other tool.
    #[test]
    fn comfyui_family_key_grants_every_workflow() {
        let r = Resolver::build(
            RbacConfig::default(),
            vec![role("art", &[crate::server::tool_naming::COMFYUI_KEY])],
        )
        .unwrap();
        assert!(matches!(
            r.grants_comfyui_overlay(&ids(&["art"])),
            ComfyuiGrant::Wildcard
        ));
    }

    #[test]
    fn comfyui_explicit_ids_stay_explicit() {
        let r = Resolver::build(
            RbacConfig::default(),
            vec![role("art", &["comfyui_upscale"])],
        )
        .unwrap();
        match r.grants_comfyui_overlay(&ids(&["art"])) {
            ComfyuiGrant::Specific(got) => assert_eq!(got, ids(&["comfyui_upscale"])),
            other => panic!("expected an explicit grant, got {other:?}"),
        }
    }

    #[test]
    fn mcp_is_denied_when_no_grant_mentions_it() {
        let r =
            Resolver::build(RbacConfig::default(), vec![role("staff", &["search_web"])]).unwrap();
        assert_eq!(r.mcp_grant(&ids(&["staff"]), MCP), McpGrant::Scoped(vec![]));
    }

    #[test]
    fn mcp_narrows_once_a_grant_names_it() {
        let r = Resolver::build(
            RbacConfig::default(),
            vec![role(
                "staff",
                &["search_web", "mcp__slack", "mcp__jira__create"],
            )],
        )
        .unwrap();
        assert_eq!(
            r.mcp_grant(&ids(&["staff"]), MCP),
            McpGrant::Scoped(ids(&["mcp__slack", "mcp__jira__create"]))
        );
    }

    #[test]
    fn mcp_stays_unscoped_for_a_wildcard_or_admin_group() {
        let r = Resolver::build(RbacConfig::default(), vec![role("power", &["*"])]).unwrap();
        assert_eq!(r.mcp_grant(&ids(&["power"]), MCP), McpGrant::Unscoped);
        let r = Resolver::build(RbacConfig::default(), vec![admin_role("ops")]).unwrap();
        assert_eq!(r.mcp_grant(&ids(&["ops"]), MCP), McpGrant::Unscoped);
    }

    // A user holding two groups gets the wider of the two, the same way every
    // other grant in this resolver unions rather than intersects.
    #[test]
    fn mcp_unscoped_group_wins_over_a_scoped_one() {
        let r = Resolver::build(
            RbacConfig::default(),
            vec![role("narrow", &["mcp__slack"]), role("broad", &["*"])],
        )
        .unwrap();
        assert_eq!(
            r.mcp_grant(&ids(&["narrow", "broad"]), MCP),
            McpGrant::Unscoped
        );
    }

    // Typst deliberately gets no family mechanism: its templates are registered
    // as ordinary tools at boot, so per-template and per-variant grants already
    // work through the normal registry path. Pinned because it is not obvious
    // from the outside that typst differs from ComfyUI here — and because a
    // future "expand a family key" shortcut in `allowed_tools` would silently
    // widen `typst_report` from the render tool to the whole template, since the
    // key and the render tool's id are the same string.
    #[test]
    fn typst_grants_stay_exact_and_need_no_family_key() {
        let reg = Registered::of(&[
            "typst_report",
            "typst_report_edit",
            "typst_report_read",
            "search_web",
        ]);
        let r = Resolver::build(
            RbacConfig::default(),
            vec![role("staff", &["typst_report", "typst_report_edit"])],
        )
        .unwrap();
        assert_eq!(
            r.allowed_tools(&ids(&["staff"]), &reg),
            ids(&["typst_report", "typst_report_edit"]),
            "an explicit list grants exactly what it names — no variant tags along"
        );
    }

    #[test]
    fn an_unscoped_grant_allows_every_tool_its_connector_allowed() {
        let grant = McpGrant::Unscoped;
        assert!(grant.allows("mcp__slack__post", "mcp__slack"));
        assert!(grant.allows("mcp__jira__create", "mcp__jira"));
    }

    #[test]
    fn a_server_key_grant_covers_that_server_and_no_other() {
        let grant = McpGrant::Scoped(ids(&["mcp__slack"]));
        assert!(grant.allows("mcp__slack__post", "mcp__slack"));
        assert!(grant.allows("mcp__slack__read", "mcp__slack"));
        assert!(!grant.allows("mcp__jira__create", "mcp__jira"));
    }

    // The point of per-tool narrowing: a connector the caller may reach, of
    // which they see one tool.
    #[test]
    fn a_tool_id_grant_covers_only_that_tool() {
        let grant = McpGrant::Scoped(ids(&["mcp__slack__post"]));
        assert!(grant.allows("mcp__slack__post", "mcp__slack"));
        assert!(!grant.allows("mcp__slack__delete", "mcp__slack"));
    }

    fn role_with_skills(id: &str, skills: &[&str]) -> RoleConfig {
        RoleConfig {
            id: id.into(),
            admin: false,
            tools: Vec::new(),
            skills: skills.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    fn skill_registry(names: &[&str]) -> Registered {
        Registered::of(names)
    }

    fn mapping(value: &str, role: &str) -> RoleMapping {
        RoleMapping {
            oidc_value: value.into(),
            role: role.into(),
        }
    }

    #[test]
    fn build_rejects_duplicate_roles() {
        let err = Resolver::build(RbacConfig::default(), vec![role("x", &[]), role("x", &[])])
            .unwrap_err();
        assert_eq!(err, ResolveError::DuplicateRole("x".into()));
    }

    #[test]
    fn build_rejects_unknown_default_role() {
        let rbac = RbacConfig {
            default_role: Some("ghost".into()),
            mappings: vec![],
        };
        let err = Resolver::build(rbac, vec![role("user", &[])]).unwrap_err();
        assert_eq!(err, ResolveError::UnknownDefaultRole("ghost".into()));
    }

    #[test]
    fn build_rejects_mapping_to_unknown_role() {
        let rbac = RbacConfig {
            default_role: None,
            mappings: vec![mapping("engineering", "engineering")],
        };
        let err = Resolver::build(rbac, vec![role("user", &[])]).unwrap_err();
        assert_eq!(
            err,
            ResolveError::UnknownRoleInMapping("engineering".into())
        );
    }

    #[test]
    fn role_ids_starts_with_default() {
        let rbac = RbacConfig {
            default_role: Some("user".into()),
            mappings: vec![],
        };
        let r = Resolver::build(rbac, vec![role("user", &[])]).unwrap();
        assert_eq!(r.role_ids_for(&[]), vec!["user".to_string()]);
    }

    #[test]
    fn role_ids_adds_mapped_roles() {
        let rbac = RbacConfig {
            default_role: Some("user".into()),
            mappings: vec![
                mapping("engineering", "engineering"),
                mapping("admin", "admin"),
            ],
        };
        let r = Resolver::build(
            rbac,
            vec![
                role("user", &[]),
                role("engineering", &[]),
                role("admin", &[]),
            ],
        )
        .unwrap();
        let ids = r.role_ids_for(&["engineering".into(), "qa".into()]);
        assert_eq!(ids, vec!["user".to_string(), "engineering".to_string()]);
    }

    #[test]
    fn role_ids_dedupes_when_multiple_values_map_to_same_role() {
        let rbac = RbacConfig {
            default_role: None,
            mappings: vec![
                mapping("eng-team-a", "engineering"),
                mapping("eng-team-b", "engineering"),
            ],
        };
        let r = Resolver::build(rbac, vec![role("engineering", &[])]).unwrap();
        let ids = r.role_ids_for(&["eng-team-a".into(), "eng-team-b".into()]);
        assert_eq!(ids, vec!["engineering".to_string()]);
    }

    #[test]
    fn is_admin_true_only_for_flagged_roles() {
        let r = Resolver::build(
            RbacConfig::default(),
            vec![role("user", &[]), admin_role("platform-admin")],
        )
        .unwrap();
        assert!(r.is_admin(&["platform-admin".into()]));
        assert!(r.is_admin(&["user".into(), "platform-admin".into()]));
        assert!(!r.is_admin(&["user".into()]));
    }

    #[test]
    fn is_admin_false_for_unflagged_role_named_admin() {
        let r = Resolver::build(RbacConfig::default(), vec![role("admin", &["*"])]).unwrap();
        assert!(!r.is_admin(&["admin".into()]));
    }

    #[test]
    fn is_admin_ignores_unknown_role_ids() {
        let r = Resolver::build(RbacConfig::default(), vec![admin_role("ops")]).unwrap();
        assert!(!r.is_admin(&["ghost".into()]));
        assert!(!r.is_admin(&[]));
    }

    #[test]
    fn bootstrap_admin_groups_resolve_to_admin() {
        // A raw OIDC claim value listed in bootstrap always resolves to admin,
        // even with no DB groups at all — the anti-lockout anchor.
        let r =
            Resolver::build_with_bootstrap(RbacConfig::default(), vec![], vec!["ldap-ops".into()])
                .unwrap();
        let ids = r.role_ids_for(&["ldap-ops".into()]);
        assert!(r.is_admin(&ids));
        // A user without the bootstrap claim is not admin.
        assert!(!r.is_admin(&r.role_ids_for(&["someone-else".into()])));
    }

    #[test]
    fn resource_allowed_opt_in_and_admin_bypass() {
        let r = Resolver::build(
            RbacConfig {
                default_role: None,
                mappings: vec![mapping("g-dev", "developers")],
            },
            vec![role("developers", &[]), admin_role("ops")],
        )
        .unwrap();
        // Unrestricted → everyone.
        assert!(r.resource_allowed(&[], &[]));
        // Restricted → only holders.
        assert!(r.resource_allowed(&["developers".into()], &["developers".into()]));
        assert!(!r.resource_allowed(&["other".into()], &["developers".into()]));
        // Admin bypass.
        assert!(r.resource_allowed(&["ops".into()], &["developers".into()]));
    }

    #[test]
    fn allowed_tools_unions_across_roles() {
        let reg = Registered::of(&["company_echo", "get_current_timestamp"]);
        let r = Resolver::build(
            RbacConfig::default(),
            vec![
                role("user", &["company_echo"]),
                role("engineering", &["get_current_timestamp"]),
            ],
        )
        .unwrap();
        let tools = r.allowed_tools(&["user".into(), "engineering".into()], &reg);
        assert!(tools.contains(&"company_echo".to_string()));
        assert!(tools.contains(&"get_current_timestamp".to_string()));
        assert_eq!(tools.len(), 2);
    }

    #[test]
    fn allowed_tools_wildcard_expands_to_all_registered() {
        let reg = Registered::of(&["company_echo", "get_current_timestamp"]);
        let r = Resolver::build(RbacConfig::default(), vec![role("admin", &["*"])]).unwrap();
        let tools = r.allowed_tools(&["admin".into()], &reg);
        assert_eq!(tools.len(), 2);
    }

    #[test]
    fn allowed_tools_skips_unregistered_ids_silently() {
        let reg = Registered::of(&["company_echo"]);
        let r = Resolver::build(
            RbacConfig::default(),
            vec![role("user", &["company_echo", "company.does.not.exist"])],
        )
        .unwrap();
        let tools = r.allowed_tools(&["user".into()], &reg);
        assert_eq!(tools, vec!["company_echo".to_string()]);
    }

    #[test]
    fn allowed_tools_ignores_unknown_role_ids() {
        let reg = Registered::of(&["company_echo"]);
        let r =
            Resolver::build(RbacConfig::default(), vec![role("user", &["company_echo"])]).unwrap();
        assert!(r.allowed_tools(&["nobody".into()], &reg).is_empty());
    }

    #[test]
    fn allowed_skills_unions_and_filters_to_loaded() {
        let reg = skill_registry(&["brand", "legal"]);
        let r = Resolver::build(
            RbacConfig::default(),
            vec![
                role_with_skills("user", &["brand", "ghost"]),
                role_with_skills("eng", &["legal"]),
            ],
        )
        .unwrap();
        let skills = r.allowed_skills(&["user".into(), "eng".into()], &reg);
        assert!(skills.contains(&"brand".to_string()));
        assert!(skills.contains(&"legal".to_string()));
        assert_eq!(skills.len(), 2);
    }

    #[test]
    fn allowed_skills_wildcard_expands_to_all_loaded() {
        let reg = skill_registry(&["brand", "legal"]);
        let r = Resolver::build(
            RbacConfig::default(),
            vec![role_with_skills("admin", &["*"])],
        )
        .unwrap();
        let skills = r.allowed_skills(&["admin".into()], &reg);
        assert_eq!(skills.len(), 2);
    }

    #[test]
    fn allowed_skills_overlay_unions_with_config() {
        let reg = skill_registry(&["brand", "legal"]);
        let r = Resolver::build(
            RbacConfig::default(),
            vec![role_with_skills("user", &["brand"])],
        )
        .unwrap();
        r.set_skill_grant_overlay(vec![("legal".into(), "user".into())]);
        let skills = r.allowed_skills(&["user".into()], &reg);
        assert!(skills.contains(&"brand".to_string()));
        assert!(skills.contains(&"legal".to_string()));
        assert_eq!(skills.len(), 2);
    }

    #[test]
    fn allowed_skills_overlay_wildcard_expands() {
        let reg = skill_registry(&["brand", "legal"]);
        let r = Resolver::build(RbacConfig::default(), vec![role("user", &[])]).unwrap();
        r.set_skill_grant_overlay(vec![("*".into(), "user".into())]);
        let skills = r.allowed_skills(&["user".into()], &reg);
        assert_eq!(skills.len(), 2);
    }

    #[test]
    fn allowed_skills_overlay_grants_to_a_role_with_no_config_skills() {
        let reg = skill_registry(&["brand"]);
        let r = Resolver::build(RbacConfig::default(), vec![role("user", &[])]).unwrap();
        assert!(r.allowed_skills(&["user".into()], &reg).is_empty());
        r.set_skill_grant_overlay(vec![("brand".into(), "user".into())]);
        assert_eq!(
            r.allowed_skills(&["user".into()], &reg),
            vec!["brand".to_string()]
        );
    }

    #[test]
    fn overlay_roles_for_skill_reports_grants_and_dedupes() {
        let r = Resolver::empty();
        r.set_skill_grant_overlay(vec![
            ("brand".into(), "eng".into()),
            ("brand".into(), "eng".into()),
            ("brand".into(), "qa".into()),
        ]);
        let mut roles = r.overlay_roles_for_skill("brand");
        roles.sort();
        assert_eq!(roles, vec!["eng".to_string(), "qa".to_string()]);
        assert!(r.overlay_roles_for_skill("missing").is_empty());
    }

    #[test]
    fn reload_swaps_snapshot() {
        use crate::server::db::gateway_groups::{GroupRow, GroupSnapshot};
        let r = Resolver::empty();
        assert!(r.role_ids_for(&["g-dev".into()]).is_empty());
        r.reload(GroupSnapshot {
            groups: vec![GroupRow {
                priority: Default::default(),
                name: "developers".into(),
                description: String::new(),
                is_admin: false,
                is_default: false,
                can_manage_agents: false,
                can_manage_personal_agents: false,
                can_manage_system_tokens: false,
                can_use_agent_environment: false,
            }],
            mappings: vec![("g-dev".into(), "developers".into())],
            // `company_echo` rather than a "real" tool id: this asserts that a
            // DB tool_grant resolves against the registry at all, and `Echo` is
            // the canonical trivial tool that stays in this crate.
            tool_grants: vec![("developers".into(), "company_echo".into())],
        });
        assert_eq!(
            r.role_ids_for(&["g-dev".into()]),
            vec!["developers".to_string()]
        );
        let reg = Registered::of(&["company_echo"]);
        assert_eq!(
            r.allowed_tools(&["developers".into()], &reg),
            vec!["company_echo".to_string()]
        );
    }

    fn snapshot_with(groups: &[(&str, bool, bool, bool)]) -> Resolver {
        use crate::server::db::gateway_groups::{GroupRow, GroupSnapshot};
        let r = Resolver::empty();
        r.reload(GroupSnapshot {
            groups: groups
                .iter()
                .map(
                    |&(name, is_admin, is_default, can_manage_agents)| GroupRow {
                        priority: Default::default(),
                        name: name.into(),
                        description: String::new(),
                        is_admin,
                        is_default,
                        can_manage_agents,
                        can_manage_personal_agents: false,
                        can_manage_system_tokens: false,
                        can_use_agent_environment: false,
                    },
                )
                .collect(),
            mappings: groups
                .iter()
                .map(|(name, ..)| (format!("claim-{name}"), name.to_string()))
                .collect(),
            tool_grants: vec![("everyone".into(), "*".into())],
        });
        r
    }

    fn system_with(grants: &[(GrantKind, &str)]) -> Principal {
        use crate::server::principal::{GrantSet, SystemPrincipal};
        Principal::System(SystemPrincipal {
            id: "p".into(),
            name: "ci".into(),
            grants: std::sync::Arc::new(GrantSet::new(
                grants.iter().map(|(k, r)| (*k, r.to_string())),
            )),
        })
    }

    #[test]
    fn agent_management_is_granted_by_its_flag_or_by_admin() {
        let r = snapshot_with(&[
            ("plain", false, false, false),
            ("managers", false, false, true),
            ("admins", true, false, false),
        ]);
        assert!(!r.can_manage_agents(&["plain".into()]));
        assert!(r.can_manage_agents(&["managers".into()]));
        assert!(r.can_manage_agents(&["admins".into()]));
        assert!(!r.can_manage_agents(&[]));
    }

    #[tokio::test]
    async fn agent_management_resolves_explicit_default_admin_and_revoked_snapshot() {
        use crate::server::db::gateway_groups as groups;
        let pool = crate::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        for (name, admin, default) in [
            ("personal-agents", false, false),
            ("agents", false, false),
            ("admins", true, false),
            ("everyone", false, true),
        ] {
            groups::upsert_group(&pool, name, "", admin, default)
                .await
                .unwrap();
            groups::set_mappings_for_group(&pool, name, &[format!("claim-{name}")])
                .await
                .unwrap();
        }
        groups::set_can_manage_agents(&pool, "agents", true)
            .await
            .unwrap();
        groups::set_can_manage_personal_agents(&pool, "personal-agents", true)
            .await
            .unwrap();
        let r = Resolver::from_snapshot(
            groups::load_snapshot(&pool).await.unwrap(),
            vec!["break-glass".into()],
        );
        let agent_roles = r.role_ids_for(&["claim-agents".into()]);
        assert!(r.can_manage_agents(&agent_roles));
        assert!(!r.can_manage_personal_agents(&agent_roles));
        let owned_agent_roles = r.role_ids_for(&["claim-personal-agents".into()]);
        assert!(r.can_manage_personal_agents(&owned_agent_roles));
        assert!(!r.can_manage_agents(&owned_agent_roles));
        assert!(r.can_manage_personal_agents(&r.role_ids_for(&["claim-admins".into()])));
        assert!(r.can_manage_personal_agents(&r.role_ids_for(&["break-glass".into()])));
        assert!(!r.can_manage_personal_agents(&r.role_ids_for(&[])));
        assert!(!r.can_manage_personal_agents(&["unknown".into()]));
        groups::set_can_manage_personal_agents(&pool, "personal-agents", false)
            .await
            .unwrap();
        r.reload(groups::load_snapshot(&pool).await.unwrap());
        assert!(!r.can_manage_personal_agents(&owned_agent_roles));
        assert!(r.can_manage_personal_agents(&r.role_ids_for(&["break-glass".into()])));
        groups::set_can_manage_personal_agents(&pool, "everyone", true)
            .await
            .unwrap();
        r.reload(groups::load_snapshot(&pool).await.unwrap());
        assert!(r.can_manage_personal_agents(&r.role_ids_for(&[])));
        assert!(!r.can_manage_agents(&r.role_ids_for(&[])));
    }

    #[tokio::test]
    async fn system_token_management_resolves_group_default_admin_and_revocation() {
        use crate::server::db::gateway_groups as groups;
        let pool = crate::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        for (name, admin, default) in [
            ("integrations", false, false),
            ("agents", false, false),
            ("admins", true, false),
            ("everyone", false, true),
        ] {
            groups::upsert_group(&pool, name, "", admin, default)
                .await
                .unwrap();
            groups::set_mappings_for_group(&pool, name, &[format!("claim-{name}")])
                .await
                .unwrap();
        }
        groups::set_can_manage_agents(&pool, "agents", true)
            .await
            .unwrap();
        groups::set_can_manage_system_tokens(&pool, "integrations", true)
            .await
            .unwrap();
        let resolver = Resolver::from_snapshot(
            groups::load_snapshot(&pool).await.unwrap(),
            vec!["break-glass".into()],
        );
        let roles = resolver.role_ids_for(&["claim-integrations".into()]);
        assert!(resolver.can_manage_system_tokens(&roles));
        assert!(!resolver.can_manage_agents(&roles));
        assert!(!resolver.can_manage_personal_agents(&roles));
        assert!(
            !resolver.can_manage_system_tokens(&resolver.role_ids_for(&["claim-agents".into()]))
        );
        assert!(
            resolver.can_manage_system_tokens(&resolver.role_ids_for(&["claim-admins".into()]))
        );
        assert!(resolver.can_manage_system_tokens(&resolver.role_ids_for(&["break-glass".into()])));
        assert!(!resolver.can_manage_system_tokens(&resolver.role_ids_for(&[])));
        groups::set_can_manage_system_tokens(&pool, "integrations", false)
            .await
            .unwrap();
        assert!(
            !groups::set_can_manage_system_tokens(&pool, "missing", true)
                .await
                .unwrap()
        );
        resolver.reload(groups::load_snapshot(&pool).await.unwrap());
        assert!(!resolver.can_manage_system_tokens(&roles));
        groups::set_can_manage_system_tokens(&pool, "everyone", true)
            .await
            .unwrap();
        resolver.reload(groups::load_snapshot(&pool).await.unwrap());
        assert!(resolver.can_manage_system_tokens(&resolver.role_ids_for(&[])));
    }

    #[tokio::test]
    async fn agent_environment_resolves_group_default_admin_and_revoked_snapshot() {
        use crate::server::db::gateway_groups as groups;
        let pool = crate::server::db::open(std::path::Path::new(":memory:"))
            .await
            .unwrap();
        for (name, admin, default) in [
            ("hosted", false, false),
            ("admins", true, false),
            ("everyone", false, true),
        ] {
            groups::upsert_group(&pool, name, "", admin, default)
                .await
                .unwrap();
            groups::set_mappings_for_group(&pool, name, &[format!("claim-{name}")])
                .await
                .unwrap();
        }
        let r = Resolver::from_snapshot(
            groups::load_snapshot(&pool).await.unwrap(),
            vec!["break-glass".into()],
        );
        assert!(!r.can_use_agent_environment(&r.role_ids_for(&["claim-hosted".into()])));
        assert!(r.can_use_agent_environment(&r.role_ids_for(&["claim-admins".into()])));
        assert!(r.can_use_agent_environment(&r.role_ids_for(&["break-glass".into()])));
        assert!(!r.can_use_agent_environment(&r.role_ids_for(&[])));
        assert!(!r.can_use_agent_environment(&["unknown".into()]));
        groups::set_can_use_agent_environment(&pool, "hosted", true)
            .await
            .unwrap();
        r.reload(groups::load_snapshot(&pool).await.unwrap());
        let hosted_roles = r.role_ids_for(&["claim-hosted".into()]);
        assert!(r.can_use_agent_environment(&hosted_roles));
        groups::set_can_use_agent_environment(&pool, "hosted", false)
            .await
            .unwrap();
        r.reload(groups::load_snapshot(&pool).await.unwrap());
        assert!(!r.can_use_agent_environment(&hosted_roles));
        assert!(r.can_use_agent_environment(&r.role_ids_for(&["break-glass".into()])));
    }

    #[test]
    fn agent_management_config_defaults_false_and_admin_or_bootstrap_implies_it() {
        let ordinary = Resolver::build(
            RbacConfig::default(),
            vec![RoleConfig {
                id: "plain".into(),
                admin: false,
                tools: vec![],
                skills: vec![],
            }],
        )
        .unwrap();
        assert!(!ordinary.can_manage_personal_agents(&["plain".into()]));
        let admin = Resolver::build(RbacConfig::default(), vec![admin_role("ops")]).unwrap();
        assert!(admin.can_manage_personal_agents(&["ops".into()]));
        let bootstrap = Resolver::build_with_bootstrap(
            RbacConfig::default(),
            vec![],
            vec!["break-glass".into()],
        )
        .unwrap();
        assert!(
            bootstrap.can_manage_personal_agents(&bootstrap.role_ids_for(&["break-glass".into()]))
        );
    }

    #[test]
    fn a_bootstrap_admin_can_manage_agents() {
        let r = Resolver::build_with_bootstrap(
            RbacConfig::default(),
            Vec::new(),
            vec!["break-glass".into()],
        )
        .unwrap();
        assert!(r.can_manage_agents(&r.role_ids_for(&["break-glass".into()])));
    }

    #[test]
    fn every_resolvable_group_is_known_wherever_it_was_defined() {
        let config = Resolver::build(RbacConfig::default(), vec![admin_role("ops")]).unwrap();
        assert!(config.has_group("ops"));
        assert!(config.can_manage_agents(&["ops".into()]));
        assert!(!config.has_group("ghost"));

        let db = snapshot_with(&[("managers", false, false, true)]);
        assert!(db.has_group("managers"));
        assert!(!db.has_group("ops"));

        let bootstrap = Resolver::build_with_bootstrap(
            RbacConfig::default(),
            Vec::new(),
            vec!["break-glass".into()],
        )
        .unwrap();
        assert!(bootstrap.has_group(BOOTSTRAP_ADMIN_GROUP));
        assert!(bootstrap.can_manage_agents(&[BOOTSTRAP_ADMIN_GROUP.into()]));
    }

    #[test]
    fn the_group_names_are_the_groups_it_knows_sorted() {
        let r = Resolver::build_with_bootstrap(
            RbacConfig::default(),
            vec![admin_role("ops"), admin_role("audit")],
            vec!["break-glass".into()],
        )
        .unwrap();
        let names = r.group_names();
        assert_eq!(names, [BOOTSTRAP_ADMIN_GROUP, "audit", "ops"]);
        assert!(names.iter().all(|g| r.has_group(g)));
    }

    #[test]
    fn an_open_resource_is_open_to_people_but_not_to_an_ungranted_principal() {
        let r = snapshot_with(&[("everyone", false, true, false)]);
        let user = Principal::User {
            id: "u".into(),
            roles: vec![],
        };
        assert!(r.principal_resource_allowed(&user, GrantKind::Model, "chat", &[]));
        assert!(!r.principal_resource_allowed(&system_with(&[]), GrantKind::Model, "chat", &[]));
        let granted = system_with(&[(GrantKind::Model, "chat")]);
        assert!(r.principal_resource_allowed(&granted, GrantKind::Model, "chat", &[]));
        assert!(r.principal_resource_allowed(
            &granted,
            GrantKind::Model,
            "chat",
            &["nobody".into()]
        ));
        assert!(!r.principal_resource_allowed(&granted, GrantKind::RagCollection, "chat", &[]));
    }

    #[test]
    fn a_principal_gets_only_its_granted_skills_never_the_default_groups() {
        let r = snapshot_with(&[("everyone", false, true, false)]);
        r.set_skill_grant_overlay(vec![("*".into(), "everyone".into())]);
        let reg = Registered::of(&["brand", "legal"]);
        let user = Principal::User {
            id: "u".into(),
            roles: vec![],
        };
        assert_eq!(r.principal_skills(&user, &reg).len(), 2);
        assert!(r.principal_skills(&system_with(&[]), &reg).is_empty());
        assert_eq!(
            r.principal_skills(
                &system_with(&[(GrantKind::Skill, "legal"), (GrantKind::Skill, "gone")]),
                &reg
            ),
            vec!["legal".to_string()]
        );
    }
}
