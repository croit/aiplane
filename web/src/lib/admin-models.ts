export type ModelKind = 'chat' | 'embedding' | 'image' | 'speech' | 'transcription' | 'ocr' | 'rerank' | 'system_one';
export type ModelFilter = 'active' | 'all' | 'chat' | 'other' | 'alias' | 'inactive' | 'configured';
export type PricingUnit = 'tokens' | 'images' | 'characters' | 'seconds';
export const MODEL_ADMIN_TABS = ['upstreams', 'openrouter', 'catalog', 'aliases', 'defaults', 'fallbacks', 'routing'] as const;
export type ModelAdminTab = (typeof MODEL_ADMIN_TABS)[number];

export function selectedModelAdminTab(search: string): ModelAdminTab {
	const selected = new URLSearchParams(search).get('tab');
	return MODEL_ADMIN_TABS.find((tab) => tab === selected) ?? 'upstreams';
}

export interface ModelCapabilities {
	vision?: boolean | null;
	audio_input?: boolean | null;
	pdf_input?: boolean | null;
	tools?: boolean | null;
	parallel_tools?: boolean | null;
	structured_output?: boolean | null;
	fallback_vision?: string | null;
}

export interface ModelRates {
	input_price: number | null;
	output_price: number | null;
	cache_read_price: number | null;
	pricing_unit: PricingUnit;
}

export function formatCatalogPrice(value: number | null, n: (value: number, options?: Intl.NumberFormatOptions) => string): string {
	if (value === null) return '—';
	if (value > 0 && value < 0.001) return `< ${n(0.001)}`;
	return n(value, { maximumFractionDigits: 3 });
}

export interface ModelDefaults extends ModelRates {
	defaults_toml: string;
	description: string;
	reasoning_style: string | null;
	context_window: number | null;
	budget_low: number | null;
	budget_medium: number | null;
	budget_high: number | null;
	budget_xhigh: number | null;
	effort_low: string | null;
	effort_medium: string | null;
	effort_high: string | null;
	effort_xhigh: string | null;
	capabilities: ModelCapabilities;
}

/** The effort levels a model's reasoning can be tuned for — every one but `off`. */
export const TUNED_EFFORTS = ['low', 'medium', 'high', 'xhigh'] as const;
export type TunedEffort = (typeof TUNED_EFFORTS)[number];

/** The smallest thinking budget the server accepts (`MIN_THINKING_BUDGET`). */
export const MIN_THINKING_BUDGET = 1024;

/** One line of a model's provenance: the pool and its available backends. */
export interface ServedBy {
	pool: string;
	backends: string[];
}

export interface AdminModel {
	name: string;
	/** The picker description; empty when none is set. */
	description: string;
	kind: ModelKind;
	alias_target: string | null;
	/** An upstream pool currently advertises this model. */
	served: boolean;
	/** The pools routing this name right now, with the backends behind each. */
	served_by: ServedBy[];
	configured: boolean;
	resolved_reasoning_style: string;
	uses_token_budget: boolean;
	effort_levels: string[];
	/**
	 * The context window the serving backend reports, already capped by what
	 * it says it actually allocated. `null` when nothing serves this model, or
	 * when the server does not report one (Ollama, most hosted providers).
	 */
	detected_context_window: number | null;
	defaults: ModelDefaults | null;
	openrouter_price: ModelRates | null;
	effective_price: ModelRates | null;
}

/**
 * What to say beneath the context-window field.
 *
 * The value is discovered where the backend reports one, and the operator may
 * always override it. Lowering is legitimate — capping a model to save VRAM —
 * and passes without comment. Raising it above what the server actually serves
 * is the one case worth interrupting for: nothing here compacts the prompt,
 * and the server truncates it without an error, which is indistinguishable
 * from a model that has simply forgotten the start of the conversation.
 *
 * `null` means say nothing.
 */
export interface ContextHint {
	tone: 'info' | 'warning';
	key: 'admin-context-detected' | 'admin-context-unreported' | 'admin-context-exceeds-detected';
	window?: number;
}

/**
 * `entered` is deliberately not typed `string`.
 *
 * The field is `<input type="number">` with `bind:value`, and Svelte coerces
 * that binding to a number on every edit — so the state starts as the string
 * the row was seeded with and becomes `number | null` the moment anyone types.
 * Declaring `string` compiled, passed its tests (which only ever handed it
 * string literals) and threw `entered.trim is not a function` inside a
 * `$derived` on the first keystroke, taking the editor down with it.
 */
export function contextWindowHint(
	entered: string | number | null | undefined,
	detected: number | null
): ContextHint | null {
	// Where the number would come from if the operator supplied none. Also the
	// answer whenever their value is at or below it, and whenever there is
	// nothing to compare against.
	const provenance: ContextHint =
		detected === null
			? { tone: 'info', key: 'admin-context-unreported' }
			: { tone: 'info', key: 'admin-context-detected', window: detected };

	const typed = String(entered ?? '').trim();
	if (typed === '') return provenance;

	const value = Number(typed);
	// Not a usable window: say nothing rather than guess what was meant.
	if (!Number.isFinite(value) || value <= 0) return null;

	return detected !== null && value > detected
		? { tone: 'warning', key: 'admin-context-exceeds-detected', window: detected }
		: provenance;
}



export interface FeatureDefault {
	feature: string;
	model: string | null;
	available: string[];
}

export interface AdminModelsData {
	models: AdminModel[];
	all_models: string[];
	currency: string;
	feature_defaults: FeatureDefault[];
	search: { provider: string; searxng_url: string | null; brave_key_set: boolean; brave_key_hint: string | null; tavily_key_set: boolean; tavily_key_hint: string | null; tavily_enabled: boolean; tavily_active: boolean };
}

export function matchesModelFilter(model: AdminModel, filter: ModelFilter, query: string): boolean {
	const real = model.alias_target === null;
	const matchesFilter =
		filter === 'all' ||
		(filter === 'active' && model.served && real) ||
		(filter === 'chat' && real && model.kind === 'chat') ||
		(filter === 'other' && real && model.kind !== 'chat') ||
		(filter === 'alias' && !real) ||
		(filter === 'inactive' && !model.served) ||
		(filter === 'configured' && model.configured);
	return matchesFilter && model.name.toLowerCase().includes(query.trim().toLowerCase());
}

/**
 * Case-insensitive natural comparison: digit runs compare numerically, so
 * `gpt-4` < `gpt-4.1` < `gpt-4o` < `gpt-5` and `legacy-2` < `legacy-10`.
 */
export function naturalCompare(left: string, right: string): number {
	let i = 0;
	let j = 0;
	while (i < left.length && j < right.length) {
		const a = left[i];
		const b = right[j];
		if (a >= '0' && a <= '9' && b >= '0' && b <= '9') {
			let endI = i;
			while (endI < left.length && left[endI] >= '0' && left[endI] <= '9') endI++;
			let endJ = j;
			while (endJ < right.length && right[endJ] >= '0' && right[endJ] <= '9') endJ++;
			const difference = Number(left.slice(i, endI)) - Number(right.slice(j, endJ));
			if (difference !== 0) return difference;
			i = endI;
			j = endJ;
		} else {
			const lowA = a.toLowerCase();
			const lowB = b.toLowerCase();
			if (lowA !== lowB) return lowA < lowB ? -1 : 1;
			i++;
			j++;
		}
	}
	return left.length - right.length;
}

/** The catalog's three sections, each natsorted by name. */
export interface CatalogSections {
	active: AdminModel[];
	aliases: AdminModel[];
	inactive: AdminModel[];
}

export function catalogSections(models: AdminModel[]): CatalogSections {
	const byName = (entries: AdminModel[]) =>
		entries.slice().sort((left, right) => naturalCompare(left.name, right.name));
	return {
		active: byName(models.filter((entry) => entry.served && entry.alias_target === null)),
		aliases: byName(models.filter((entry) => entry.served && entry.alias_target !== null)),
		inactive: byName(models.filter((entry) => !entry.served))
	};
}

export function configuredFacets(model: AdminModel): string[] {
	const defaults = model.defaults;
	if (!defaults) return [];
	const capabilities = defaults.capabilities;
	const facets: string[] = [];
	if (
		defaults.input_price !== null ||
		defaults.output_price !== null ||
		defaults.cache_read_price !== null
	)
		facets.push('price');
	if (defaults.context_window !== null) facets.push('context');
	if (TUNED_EFFORTS.some((level) => defaults[`budget_${level}`] !== null || defaults[`effort_${level}`] !== null)) facets.push('budget');
	if (Object.values(capabilities).some((value) => value !== null && value !== undefined && value !== '')) facets.push('capabilities');
	if (defaults.defaults_toml.trim()) facets.push('toml');
	return facets;
}

export function pricingUnitFor(model: AdminModel): PricingUnit {
	const defaults = model.defaults;
	if (defaults && (defaults.input_price !== null || defaults.output_price !== null || defaults.cache_read_price !== null)) return defaults.pricing_unit;
	if (model.openrouter_price) return model.openrouter_price.pricing_unit;
	if (defaults) return defaults.pricing_unit;
	if (model.kind === 'image') return 'images';
	if (model.kind === 'speech') return 'characters';
	if (model.kind === 'transcription') return 'seconds';
	return 'tokens';
}
