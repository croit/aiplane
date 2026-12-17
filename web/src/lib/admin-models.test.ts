import test from 'node:test';
import assert from 'node:assert/strict';
import { catalogSections, configuredFacets, contextWindowHint, formatCatalogPrice, matchesModelFilter, naturalCompare, pricingUnitFor, selectedModelAdminTab } from './admin-models.ts';
import type { AdminModel } from './admin-models.ts';

const model: AdminModel = {
	openrouter_price: null,
	effective_price: null,
	name: 'Qwen/Qwen3',
	description: '',
	kind: 'chat',
	alias_target: null,
	served: true,
	served_by: [{ pool: 'chat', backends: ['gpu-0'] }],
	configured: true,
	resolved_reasoning_style: 'qwen',
	uses_token_budget: true,
	detected_context_window: null,
	effort_levels: [],
	defaults: {
		defaults_toml: 'temperature = 0.7',
		description: '',
		reasoning_style: null,
		context_window: 32768,
		input_price: 1,
		output_price: null,
		cache_read_price: null,
		pricing_unit: 'tokens',
		budget_low: null,
		budget_medium: 1024,
		budget_high: null,
		budget_xhigh: null,
		effort_low: null,
		effort_medium: null,
		effort_high: null,
		effort_xhigh: null,
		capabilities: { vision: true, tools: null }
	}
};

test('catalog prices show rounded localized values and distinguish missing and tiny prices from zero', () => {
	const n = (value: number, options?: Intl.NumberFormatOptions) => new Intl.NumberFormat('de', options).format(value);
	assert.equal(formatCatalogPrice(0.0784, n), '0,078');
	assert.equal(formatCatalogPrice(0.2358, n), '0,236');
	assert.equal(formatCatalogPrice(0.0023520000000000004, n), '0,002');
	assert.equal(formatCatalogPrice(0.22, n), '0,22');
	assert.equal(formatCatalogPrice(0.00000333, n), '< 0,001');
	assert.equal(formatCatalogPrice(0, n), '0');
	assert.equal(formatCatalogPrice(null, n), '—');
});

test('model administration defaults to the upstreams board and accepts only known tabs', () => {
	assert.equal(selectedModelAdminTab(''), 'upstreams');
	assert.equal(selectedModelAdminTab('?tab=upstreams'), 'upstreams');
	assert.equal(selectedModelAdminTab('?tab=openrouter'), 'openrouter');
	assert.equal(selectedModelAdminTab('?tab=catalog'), 'catalog');
	assert.equal(selectedModelAdminTab('?tab=aliases'), 'aliases');
	assert.equal(selectedModelAdminTab('?tab=defaults'), 'defaults');
	assert.equal(selectedModelAdminTab('?tab=fallbacks'), 'fallbacks');
	assert.equal(selectedModelAdminTab('?tab=routing'), 'routing');
	assert.equal(selectedModelAdminTab('?tab=unknown'), 'upstreams');
});

test('model filters combine section, kind, configuration, and name', () => {
	assert.equal(matchesModelFilter(model, 'active', 'qwen3'), true);
	assert.equal(matchesModelFilter(model, 'chat', 'qwen3'), true);
	assert.equal(matchesModelFilter(model, 'other', ''), false);
	assert.equal(matchesModelFilter({ ...model, alias_target: 'target', configured: false }, 'alias', 'qwen'), true);
	assert.equal(matchesModelFilter({ ...model, served: false }, 'inactive', ''), true);
	assert.equal(matchesModelFilter(model, 'inactive', ''), false);
	assert.equal(matchesModelFilter({ ...model, alias_target: 'target', served: false }, 'active', ''), false);
	assert.equal(matchesModelFilter(model, 'configured', ''), true);
	// The kind filters reach real models only — an alias is found by `alias`,
	// a stored override of a dead model stays visible under its own kind.
	assert.equal(matchesModelFilter({ ...model, alias_target: 'target' }, 'chat', ''), false);
	assert.equal(matchesModelFilter({ ...model, served: false }, 'chat', ''), true);
});

test('catalog sections split served real models, aliases, and dead overrides — each natsorted by name', () => {
	const sections = catalogSections([
		{ ...model, name: 'gpt-5' },
		{ ...model, name: 'gpt-4.1' },
		{ ...model, name: 'gpt-4' },
		{ ...model, name: 'gpt-4o' },
		{ ...model, name: 'fast', alias_target: 'gpt-4o', served: true, configured: false },
		{ ...model, name: 'big', alias_target: 'gpt-4', served: true, configured: false },
		{ ...model, name: 'legacy-10', served: false },
		{ ...model, name: 'legacy-2', served: false }
	]);
	assert.deepEqual(sections.active.map((entry) => entry.name), ['gpt-4', 'gpt-4.1', 'gpt-4o', 'gpt-5']);
	assert.deepEqual(sections.aliases.map((entry) => entry.name), ['big', 'fast']);
	assert.deepEqual(sections.inactive.map((entry) => entry.name), ['legacy-2', 'legacy-10']);
});

test('natural compare orders digit runs numerically, not lexicographically', () => {
	const names = ['qwen3-80', 'qwen3-8', 'qwen3-8a', 'qwen3-9', 'qwen3'];
	names.sort(naturalCompare);
	// Digit runs compare as numbers: 8 < 80, so `qwen3-8a` (8, then "a")
	// precedes `qwen3-80` (80), and both precede `qwen3-9`.
	assert.deepEqual(names, ['qwen3', 'qwen3-8', 'qwen3-8a', 'qwen3-9', 'qwen3-80']);
	assert.equal(naturalCompare('a', 'a'), 0);
	assert.equal(naturalCompare('a', 'ab') < 0, true);
});

test('configured facets retain every production summary badge', () => {
	assert.deepEqual(configuredFacets(model), ['price', 'context', 'budget', 'capabilities', 'toml']);
});

test('unconfigured non-chat models use their domain pricing unit', () => {
	assert.equal(pricingUnitFor({ ...model, kind: 'image', defaults: null }), 'images');
	assert.equal(pricingUnitFor({ ...model, kind: 'speech', defaults: null }), 'characters');
	assert.equal(pricingUnitFor({ ...model, kind: 'transcription', defaults: null }), 'seconds');
	assert.equal(pricingUnitFor({ ...model, kind: 'embedding', defaults: null }), 'tokens');
});

test('an empty context field reports what the backend said, or admits it said nothing', () => {
	assert.deepEqual(contextWindowHint('', 262144), {
		tone: 'info',
		key: 'admin-context-detected',
		window: 262144
	});
	// No ceiling exists to show — a hosted provider, or a model this backend
	// has not loaded. Inventing a default that looks like knowledge is the bug
	// this replaces.
	assert.deepEqual(contextWindowHint('', null), {
		tone: 'info',
		key: 'admin-context-unreported'
	});
});

test('lowering the context below what the backend serves is legitimate and passes quietly', () => {
	assert.deepEqual(contextWindowHint('32768', 262144), {
		tone: 'info',
		key: 'admin-context-detected',
		window: 262144
	});
	// Exactly equal is not "exceeds".
	assert.equal(contextWindowHint('262144', 262144)?.tone, 'info');
});

test('raising the context above what the backend serves warns', () => {
	assert.deepEqual(contextWindowHint('262144', 32768), {
		tone: 'warning',
		key: 'admin-context-exceeds-detected',
		window: 32768
	});
});

test('without a detected value no warning can honestly be made', () => {
	assert.deepEqual(contextWindowHint('999999', null), {
		tone: 'info',
		key: 'admin-context-unreported'
	});
});

test('a non-numeric or nonsensical entry says nothing rather than guessing', () => {
	assert.equal(contextWindowHint('abc', 32768), null);
	assert.equal(contextWindowHint('0', 32768), null);
	assert.equal(contextWindowHint('-5', 32768), null);
});

/**
 * The field is `<input type="number">`, so Svelte's binding hands back a
 * number — or `null` when it is cleared. The first cut declared `string` and
 * threw on the first keystroke; the tests passed because they only ever used
 * string literals.
 */
test('the hint survives the number and null the number input actually binds', () => {
	assert.deepEqual(contextWindowHint(262144, 32768), {
		tone: 'warning',
		key: 'admin-context-exceeds-detected',
		window: 32768
	});
	assert.deepEqual(contextWindowHint(16384, 32768), {
		tone: 'info',
		key: 'admin-context-detected',
		window: 32768
	});
	// Cleared field: same as empty string, not a crash.
	assert.deepEqual(contextWindowHint(null, 32768), {
		tone: 'info',
		key: 'admin-context-detected',
		window: 32768
	});
	assert.deepEqual(contextWindowHint(undefined, null), {
		tone: 'info',
		key: 'admin-context-unreported'
	});
});
