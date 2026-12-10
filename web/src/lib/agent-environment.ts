/**
 * The pure half of the agent Environment tab (`docs/agents-environment.md`):
 * the shape of `GET|PUT|DELETE /api/v0/agents/{id}/environment`, when the tab
 * shows, what status it may honestly display, and which actions are offered.
 * No framework imports, so `node --test` covers it.
 *
 * The view is the four independent facts the gateway reports — runner
 * capability, caller permission, the stored row, and the live runtime status —
 * plus the server's own translated `reason` and stored `error` texts. This
 * module never turns a stored state into a runtime label: a missing runtime is
 * shown as unknown, not as an invented status.
 */
import { request } from './api.ts';
import type { Tone } from './ui-variants.ts';

/** The lifecycle state stored on the gateway row. */
export type AgentEnvironmentStoredState = 'provisioning' | 'ready' | 'failed' | 'deleting';

/** The actor state the runner reports live. */
export type AgentEnvironmentRuntimeState = 'provisioning' | 'running' | 'suspended' | 'failed' | 'absent';

export interface AgentEnvironmentRuntime {
	state: AgentEnvironmentRuntimeState;
	/** The runtime's own failure description when `state` is `failed`. */
	error?: string | null;
}

/** Mirrors `AgentEnvironmentView` in `json_agent_environment.rs`. */
export interface AgentEnvironmentView {
	/** The runner can host environments; when false the whole option is inert. */
	available: boolean;
	/** The caller's groups hold `can_use_agent_environment` right now. */
	permitted: boolean;
	/** A row exists: the owner turned the environment on. */
	enabled: boolean;
	/** The stored state, or `null` while disabled. */
	state: AgentEnvironmentStoredState | null;
	/** The last provisioning or deletion failure, as reported. */
	error: string | null;
	/** The live runtime status, or `null` while the runner has none to give. */
	runtime: AgentEnvironmentRuntime | null;
	/** Why the runtime status is missing, already translated by the server. */
	reason?: string | null;
}

/** The in-flight lifecycle call, or `null` when idle. */
export type AgentEnvironmentBusy = 'enable' | 'disable' | 'suspend' | null;

function environmentUrl(agentId: string, endpoint = ''): string {
	return `/api/v0/agents/${encodeURIComponent(agentId)}/environment${endpoint}`;
}

export const agentEnvironmentApi = {
	load: (agentId: string) => request<AgentEnvironmentView>(environmentUrl(agentId)),
	enable: (agentId: string) => request<AgentEnvironmentView>(environmentUrl(agentId), { method: 'PUT' }),
	suspend: (agentId: string) => request<AgentEnvironmentView>(environmentUrl(agentId, '/suspend'), { method: 'POST' }),
	disable: (agentId: string) => request<void>(environmentUrl(agentId), { method: 'DELETE' })
};

/**
 * Whether the editor offers the tab: a loaded view that says `permitted`
 * opens it (the toggle can turn an environment on), and a view that has an
 * existing environment stays visible even when the permission was revoked
 * (the owner may still suspend and delete it).
 */
export function environmentTabVisible(view: AgentEnvironmentView | null | undefined): boolean {
	if (!view) return false;
	return view.enabled === true || view.permitted === true;
}

export interface EnvironmentStatus {
	key: string;
	tone: Tone;
}

/**
 * The runtime labels, spelled out so every key is a literal a catalog check
 * can find. A stored `ready` is never a status: live state comes from the
 * runner alone, and without a runtime the honest answer is unknown.
 */
const RUNTIME_STATUS: Record<AgentEnvironmentRuntimeState, EnvironmentStatus> = {
	provisioning: { key: 'agents-environment-state-provisioning', tone: 'info' },
	running: { key: 'agents-environment-state-running', tone: 'ok' },
	suspended: { key: 'agents-environment-state-suspended', tone: 'neutral' },
	failed: { key: 'agents-environment-state-failed', tone: 'bad' },
	absent: { key: 'agents-environment-state-absent', tone: 'neutral' }
};

const UNKNOWN_STATUS: EnvironmentStatus = { key: 'agents-environment-status-unknown', tone: 'neutral' };
const FAILED_STATUS: EnvironmentStatus = { key: 'agents-environment-state-failed', tone: 'bad' };
const DELETING_STATUS: EnvironmentStatus = { key: 'agents-environment-state-deleting', tone: 'warn' };
const PROVISIONING_STATUS: EnvironmentStatus = { key: 'agents-environment-state-provisioning', tone: 'info' };

/** The status pill next to the toggle; `null` when there is no environment. */
export function environmentStatus(view: AgentEnvironmentView, busy: AgentEnvironmentBusy = null): EnvironmentStatus | null {
	if (!view.enabled) return null;
	if (busy === 'enable') return PROVISIONING_STATUS;
	if (busy === 'disable') return DELETING_STATUS;
	if (view.runtime) return RUNTIME_STATUS[view.runtime.state];
	// The stored failure and deletion states are lifecycle facts the owner
	// asked for; a stored ready or provisioning with no live runtime is not.
	if (view.state === 'failed') return FAILED_STATUS;
	if (view.state === 'deleting') return DELETING_STATUS;
	return UNKNOWN_STATUS;
}

/**
 * The server's own words that explain the current view: the stored failure,
 * the runtime's failure, and the reason a live status is missing (which also
 * carries the translated unavailable message). `unavailableText` is the
 * catalog fallback for the one view the server may answer without a reason.
 */
export function environmentDiagnostics(view: AgentEnvironmentView, unavailableText?: string): string[] {
	const lines: string[] = [];
	const push = (line: string | null | undefined) => {
		if (line && !lines.includes(line)) lines.push(line);
	};
	if (!view.available) {
		push(view.reason ?? unavailableText);
		return lines;
	}
	if (view.state === 'failed') push(view.error);
	if (view.runtime?.state === 'failed') push(view.runtime.error);
	if (!view.runtime) push(view.reason);
	return lines;
}

/** The toggle is inert without runner support or while a call runs. Without
 * the permission it only stays disabled when no environment exists: an
 * existing environment can still be suspended and deleted by its owner. */
export function environmentToggleDisabled(view: AgentEnvironmentView, busy: AgentEnvironmentBusy = null): boolean {
	if (!view.available || busy !== null) return true;
	if (!view.permitted && view.enabled !== true) return true;
	return false;
}

/** What flipping the toggle to `next` does: turn on, open the confirm, or nothing.
 * Turning on needs the permission; turning off is the owner's delete. */
export function environmentToggleIntent(view: AgentEnvironmentView, next: boolean, busy: AgentEnvironmentBusy = null): 'enable' | 'confirm-disable' | null {
	if (environmentToggleDisabled(view, busy)) return null;
	if (next) return view.permitted ? 'enable' : null;
	return 'confirm-disable';
}

/** Suspend is offered only while the runner says the actor is running. The
 * owner may suspend an existing environment without the permission. */
export function environmentCanSuspend(view: AgentEnvironmentView): boolean {
	return view.available && view.enabled && view.runtime?.state === 'running';
}

/** Delete is offered only for an existing environment on a usable runner;
 * the owner may delete one without the permission. */
export function environmentCanDelete(view: AgentEnvironmentView): boolean {
	return view.available && view.enabled;
}
