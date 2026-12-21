import assert from 'node:assert/strict';
import { test } from 'node:test';
import { auditActorLabel, systemTokenCapabilities, systemTokensApi } from './system-tokens.ts';
import { grantorLabel } from './agents.ts';

test('grant attribution prefers the display name, then email, then the localized fallback', () => {
	const email = 'manager@example.com';
	const unknown = 'Unknown user';
	assert.equal(grantorLabel({ granted_by_name: 'Integration Manager', granted_by_email: email }, unknown), 'Integration Manager');
	assert.equal(grantorLabel({ granted_by_name: null, granted_by_email: email }, unknown), email);
	assert.equal(grantorLabel({ granted_by_name: '', granted_by_email: email }, unknown), email);
	assert.equal(grantorLabel({ granted_by_name: null, granted_by_email: null }, unknown), unknown);
});

test('audit attribution prefers name and email and never falls back to the raw actor id', () => {
	const actor = { actor_id: 'internal-user', actor_name: 'Integration Manager', actor_email: 'manager@example.com' };
	assert.equal(auditActorLabel(actor, 'Unknown user'), 'Integration Manager');
	assert.equal(auditActorLabel({ ...actor, actor_name: null }, 'Unknown user'), actor.actor_email);
	assert.equal(auditActorLabel({ ...actor, actor_name: null, actor_email: null }, 'Unknown user'), 'Unknown user');
});

test('system tool settings preserve server metadata and join modes using the token keys', () => {
	const capabilities = [
		{ key: 'time', kind: 'tool', title: 'Current time', description: 'Reads the clock.', group: 'utility', order: 10, can_disable: true, icon: null },
		{ key: 'mcp__erp', kind: 'tool', title: 'ERP', description: 'Queries invoices.', group: 'integrations', order: 9, can_disable: true, icon: null },
		{ key: 'report', kind: 'skill', title: 'Report', description: 'Writes a report.', group: 'skills', order: 255, can_disable: true, icon: null }
	] as const;
	const rows = systemTokenCapabilities(capabilities, { 'skill:report': 'on', 'mcp__erp': 'off', time: 'auto', unlisted: 'on' });
	assert.deepEqual(rows, [
		{ ...capabilities[0], state: 'auto' },
		{ ...capabilities[1], state: 'off' },
		{ ...capabilities[2], state: 'on' }
	]);
});

test('system tool and priority settings use the target principal and token routes', async (context) => {
	const draft = { tools_enabled: false, tool_states: { time: 'auto' } } as const;
	const view = { ...draft, ok: true, capabilities: [] };
	const requests: { path: string; method: string; body: unknown }[] = [];
	context.mock.method(globalThis, 'fetch', async (path: string, init?: RequestInit) => {
		const body = init?.body ? JSON.parse(String(init.body)) : undefined;
		requests.push({ path, method: init?.method ?? 'GET', body });
		return Response.json(body ?? view);
	});

	assert.deepEqual(await systemTokensApi.tools('system-id', 'token-id'), view);
	await systemTokensApi.saveTools('system-id', 'token-id', view);
	assert.deepEqual(await systemTokensApi.savePriority('system-id', 'token-id', null), { priority: null });
	const base = '/api/v0/system-principals/system-id/tokens/token-id';
	assert.deepEqual(requests, [
		{ path: `${base}/tools`, method: 'GET', body: undefined },
		{ path: `${base}/tools`, method: 'PUT', body: draft },
		{ path: `${base}/priority`, method: 'PUT', body: { priority: null } }
	]);
});
