import assert from 'node:assert/strict';
import test from 'node:test';
import {
	agentEnvironmentApi,
	environmentCanDelete,
	environmentCanSuspend,
	environmentDiagnostics,
	environmentStatus,
	environmentTabVisible,
	environmentToggleDisabled,
	environmentToggleIntent,
	type AgentEnvironmentView
} from './agent-environment.ts';
import { ApiError } from './api.ts';

/** A permitted owner on a runner that hosts environments, nothing turned on. */
const base: AgentEnvironmentView = {
	available: true,
	permitted: true,
	enabled: false,
	state: null,
	error: null,
	runtime: null
};

test('the environment tab shows for a permitted caller or for an existing environment', () => {
	assert.equal(environmentTabVisible(null), false);
	assert.equal(environmentTabVisible(undefined), false);
	assert.equal(environmentTabVisible({ ...base, permitted: false }), false);
	assert.equal(environmentTabVisible({ ...base, permitted: true }), true);
	// A runner without environments keeps the tab: the toggle explains itself.
	assert.equal(environmentTabVisible({ ...base, permitted: true, available: false, reason: 'no runner' }), true);
	// An environment that exists stays visible even when the permission was revoked.
	assert.equal(environmentTabVisible({ ...base, permitted: false, enabled: true, state: 'ready' }), true);
});

test('the status label follows the runtime state and never invents one', () => {
	const enabled: AgentEnvironmentView = { ...base, enabled: true, state: 'ready' };
	// A disabled environment has no status.
	assert.equal(environmentStatus({ ...base }), null);
	assert.deepEqual(environmentStatus({ ...enabled, runtime: { state: 'running' } }), { key: 'agents-environment-state-running', tone: 'ok' });
	assert.deepEqual(environmentStatus({ ...enabled, runtime: { state: 'provisioning' } }), { key: 'agents-environment-state-provisioning', tone: 'info' });
	assert.deepEqual(environmentStatus({ ...enabled, runtime: { state: 'suspended' } }), { key: 'agents-environment-state-suspended', tone: 'neutral' });
	assert.deepEqual(environmentStatus({ ...enabled, runtime: { state: 'failed', error: 'disk full' } }), { key: 'agents-environment-state-failed', tone: 'bad' });
	assert.deepEqual(environmentStatus({ ...enabled, runtime: { state: 'absent' } }), { key: 'agents-environment-state-absent', tone: 'neutral' });
	// No runtime: missing is missing, except the stored failure states.
	assert.deepEqual(environmentStatus({ ...enabled }), { key: 'agents-environment-status-unknown', tone: 'neutral' });
	assert.deepEqual(environmentStatus({ ...enabled, state: 'provisioning', runtime: null }), { key: 'agents-environment-status-unknown', tone: 'neutral' });
	assert.deepEqual(environmentStatus({ ...enabled, state: 'failed', error: 'boom' }), { key: 'agents-environment-state-failed', tone: 'bad' });
	assert.deepEqual(environmentStatus({ ...enabled, state: 'deleting' }), { key: 'agents-environment-state-deleting', tone: 'warn' });
	// While a turn-on or turn-off is pending the pending lifecycle state shows.
	assert.deepEqual(environmentStatus({ ...enabled, runtime: { state: 'running' } }, 'enable'), { key: 'agents-environment-state-provisioning', tone: 'info' });
	assert.deepEqual(environmentStatus({ ...enabled, runtime: null }, 'disable'), { key: 'agents-environment-state-deleting', tone: 'warn' });
	// Suspending does not fabricate a lifecycle state: the runtime answer stands.
	assert.deepEqual(environmentStatus({ ...enabled, runtime: { state: 'running' } }, 'suspend'), { key: 'agents-environment-state-running', tone: 'ok' });
});

test('the toggle is inert without runner support or while busy; without the permission only an existing environment can be acted on', () => {
	assert.equal(environmentToggleDisabled({ ...base }), false);
	assert.equal(environmentToggleDisabled({ ...base, available: false }), true);
	assert.equal(environmentToggleDisabled({ ...base, permitted: false }), true);
	assert.equal(environmentToggleDisabled({ ...base, permitted: false, enabled: true }), false);
	assert.equal(environmentToggleDisabled({ ...base }, 'enable'), true);
	assert.equal(environmentToggleDisabled({ ...base }, 'disable'), true);
	assert.equal(environmentToggleDisabled({ ...base }, 'suspend'), true);
});

test('suspend shows only for a running runtime and delete only for an enabled environment', () => {
	const enabled: AgentEnvironmentView = { ...base, enabled: true, state: 'ready' };
	assert.equal(environmentCanSuspend({ ...enabled, runtime: { state: 'running' } }), true);
	assert.equal(environmentCanSuspend({ ...enabled, runtime: { state: 'suspended' } }), false);
	assert.equal(environmentCanSuspend({ ...enabled, runtime: { state: 'provisioning' } }), false);
	assert.equal(environmentCanSuspend({ ...enabled, runtime: { state: 'failed', error: 'x' } }), false);
	assert.equal(environmentCanSuspend(enabled), false);
	assert.equal(environmentCanSuspend({ ...base, runtime: { state: 'running' } }), false);
	assert.equal(environmentCanSuspend({ ...enabled, available: false, runtime: { state: 'running' } }), false);
	assert.equal(environmentCanSuspend({ ...enabled, permitted: false, runtime: { state: 'running' } }), true);
	assert.equal(environmentCanDelete(enabled), true);
	assert.equal(environmentCanDelete({ ...enabled, available: false }), false);
	assert.equal(environmentCanDelete({ ...enabled, permitted: false }), true);
	assert.equal(environmentCanDelete({ ...base, state: 'failed', error: 'boom' }), false);
});

test('flipping the toggle turns on directly and turns off only through a confirm', () => {
	assert.equal(environmentToggleIntent({ ...base, enabled: true }, true), 'enable');
	assert.equal(environmentToggleIntent({ ...base, enabled: true }, false), 'confirm-disable');
	assert.equal(environmentToggleIntent({ ...base, available: false }, true), null);
	assert.equal(environmentToggleIntent({ ...base, permitted: false }, true), null);
	assert.equal(environmentToggleIntent({ ...base, permitted: false, enabled: true }, false), 'confirm-disable');
	assert.equal(environmentToggleIntent({ ...base, enabled: true }, true, 'suspend'), null);
});

test('diagnostics show the stored failure, the runtime failure and a missing-runtime reason', () => {
	const failed: AgentEnvironmentView = { ...base, enabled: true, state: 'failed', error: 'provisioning exploded' };
	assert.deepEqual(environmentDiagnostics(failed), ['provisioning exploded']);
	assert.deepEqual(environmentDiagnostics({ ...failed, runtime: { state: 'failed', error: 'runtime died' } }), ['provisioning exploded', 'runtime died']);
	// The same sentence stored and reported is shown once.
	assert.deepEqual(environmentDiagnostics({ ...failed, runtime: { state: 'failed', error: 'provisioning exploded' } }), ['provisioning exploded']);
	const unreachable: AgentEnvironmentView = { ...base, enabled: true, state: 'ready', reason: 'The runner is unreachable.' };
	assert.deepEqual(environmentDiagnostics(unreachable), ['The runner is unreachable.']);
	// A live runtime means the reason line is stale history.
	assert.deepEqual(environmentDiagnostics({ ...unreachable, runtime: { state: 'running' } }), []);
	const noRunner: AgentEnvironmentView = { ...base, available: false, reason: 'Runner hosts none.' };
	assert.deepEqual(environmentDiagnostics(noRunner), ['Runner hosts none.']);
	assert.deepEqual(environmentDiagnostics({ ...base, available: false }, 'translated fallback'), ['translated fallback']);
	assert.deepEqual(environmentDiagnostics({ ...base, available: false }), []);
	assert.deepEqual(environmentDiagnostics({ ...base }), []);
});

test('the environment API targets the exact routes through the shared transport', async (context) => {
	const original = globalThis.fetch;
	const calls: { path: string; method: string }[] = [];
	const view: AgentEnvironmentView = { ...base, enabled: true, state: 'ready', runtime: { state: 'running' } };
	globalThis.fetch = async (input, init) => {
		calls.push({ path: String(input), method: init?.method ?? 'GET' });
		if ((init?.method ?? 'GET') === 'DELETE') return new Response(null, { status: 204 });
		return Response.json(view);
	};
	context.after(() => { globalThis.fetch = original; });
	assert.deepEqual(await agentEnvironmentApi.load('agent/id'), view);
	assert.deepEqual(await agentEnvironmentApi.enable('agent/id'), view);
	assert.deepEqual(await agentEnvironmentApi.suspend('agent/id'), view);
	assert.equal(await agentEnvironmentApi.disable('agent/id'), undefined);
	assert.deepEqual(calls, [
		{ path: '/api/v0/agents/agent%2Fid/environment', method: 'GET' },
		{ path: '/api/v0/agents/agent%2Fid/environment', method: 'PUT' },
		{ path: '/api/v0/agents/agent%2Fid/environment/suspend', method: 'POST' },
		{ path: '/api/v0/agents/agent%2Fid/environment', method: 'DELETE' }
	]);
});

test('an environment refusal keeps the envelope message and code', async (context) => {
	const original = globalThis.fetch;
	globalThis.fetch = async () => Response.json(
		{ error: { message: 'The sandbox runner does not host agent environments.', type: 'server_error', code: 'environment_unavailable' } },
		{ status: 503 }
	);
	context.after(() => { globalThis.fetch = original; });
	for (const call of [
		() => agentEnvironmentApi.enable('harald'),
		() => agentEnvironmentApi.suspend('harald'),
		() => agentEnvironmentApi.disable('harald')
	]) {
		await assert.rejects(call(), (caught: unknown) => {
			assert.ok(caught instanceof ApiError);
			assert.equal(caught.status, 503);
			assert.equal(caught.code, 'environment_unavailable');
			assert.equal(caught.serverMessage, 'The sandbox runner does not host agent environments.');
			return true;
		});
	}
});
