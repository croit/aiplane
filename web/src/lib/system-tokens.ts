import { adminJson, adminPost, adminPut } from './admin-client.ts';
import type { ChatCapability, Grant, PrincipalAuditEntry, SystemTokenToolsView, UpdateTokenToolsRequest } from './api.ts';
import type { Priority } from './priority.ts';
import { tokenCapabilityKey, type TokenManagementDetails } from './tokens.ts';

type Creator = {
	created_by: string;
	created_by_name: string | null;
	created_by_email: string | null;
};

interface Principal extends Creator {
	id: string;
	name: string;
	display: string;
	description: string;
	created_at: string;
	disabled_at: string | null;
	grants: Grant[];
}

export interface ListedPrincipal extends Principal {
	is_agent: boolean;
}

export interface SystemPrincipal extends Principal {
	tokens: SystemToken[];
	audit: PrincipalAuditEntry[];
}

export interface SystemToken extends Creator {
	id: string;
	name: string;
	created_at: string;
	last_used_at: string | null;
	expires_at: string;
	revoked: boolean;
	priority: Priority | null;
}

export type RevealedToken = { name: string; plaintext: string };
export type TokenPriorityPolicy = Pick<TokenManagementDetails, 'max_priority' | 'priority_enabled'>;

const root = '/api/v0/system-principals';
const principalPath = (id: string) => `${root}/${encodeURIComponent(id)}`;
const tokenPath = (id: string, token: string) => `${principalPath(id)}/tokens/${encodeURIComponent(token)}`;

export const systemTokensApi = {
	list: () => adminJson<{ principals: ListedPrincipal[] }>(root),
	create: (body: { name: string; display: string; description: string }) =>
		adminPost<{ principal: ListedPrincipal }>(root, body),
	detail: (id: string) => adminJson<{ principal: SystemPrincipal }>(principalPath(id)),
	disable: (id: string) => adminPost(`${principalPath(id)}/disable`),
	issue: (id: string, body: { name: string; ttl_days?: number; priority: Priority | null }) =>
		adminPost<{ token: SystemToken; plaintext: string }>(`${principalPath(id)}/tokens`, body),
	revoke: (id: string, token: string) => adminPost<void>(`${tokenPath(id, token)}/revoke`),
	tools: (id: string, token: string) => adminJson<SystemTokenToolsView>(`${tokenPath(id, token)}/tools`),
	saveTools: (id: string, token: string, { tools_enabled, tool_states }: UpdateTokenToolsRequest) =>
		adminPut<UpdateTokenToolsRequest>(`${tokenPath(id, token)}/tools`, { tools_enabled, tool_states }),
	savePriority: (id: string, token: string, priority: Priority | null) =>
		adminPut<{ priority: Priority | null }>(`${tokenPath(id, token)}/priority`, { priority }),
	priorityPolicy: () => adminJson<TokenPriorityPolicy>('/api/v0/tokens/details')
};

export function systemTokenCapabilities(
	capabilities: ReadonlyArray<Omit<ChatCapability, 'state'>>,
	states: UpdateTokenToolsRequest['tool_states']
): ChatCapability[] {
	return capabilities.map((capability) => ({
		...capability,
		state: states[tokenCapabilityKey(capability)] ?? 'on'
	}));
}

export function auditActorLabel(event: Pick<PrincipalAuditEntry, 'actor_name' | 'actor_email'>, unknown: string): string {
	return event.actor_name?.trim() || event.actor_email?.trim() || unknown;
}
