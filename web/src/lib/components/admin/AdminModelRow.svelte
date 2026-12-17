<script lang="ts">
	import { untrack } from 'svelte';
	import { configuredFacets, formatCatalogPrice } from '#lib/admin-models.js';
	import type { AdminModel } from '#lib/admin-models.js';
	import { n, t } from '#lib/i18n.svelte.js';

	let { model, currency }: {
		model: AdminModel;
		currency: string;
	} = $props();

	const defaults = untrack(() => model.defaults);

	function unitLabel(unit: string) {
		return t(`admin-price-unit-${unit}`);
	}

	function priceSummary() {
		const price = model.effective_price;
		if (!price || (price.input_price === null && price.output_price === null && price.cache_read_price === null)) return '—';
		return `${formatCatalogPrice(price.input_price, n)} / ${formatCatalogPrice(price.output_price, n)} / ${formatCatalogPrice(price.cache_read_price, n)} ${unitLabel(price.pricing_unit)}`;
	}

	function contextSummary() {
		const value = defaults?.context_window;
		if (value === null || value === undefined) return t('admin-value-default');
		return value >= 1000 ? `${Math.floor(value / 1000)}k` : value.toString();
	}

	function reasoningSummary() {
		if (defaults?.reasoning_style) {
			return model.resolved_reasoning_style === 'qwen' ? 'Qwen' : model.resolved_reasoning_style === 'openai' ? 'OpenAI' : model.resolved_reasoning_style === 'glm' ? 'GLM' : model.resolved_reasoning_style === 'anthropic' ? 'Anthropic' : 'none';
		}
		const style = model.resolved_reasoning_style === 'qwen' ? 'Qwen' : model.resolved_reasoning_style === 'openai' ? 'OpenAI' : model.resolved_reasoning_style === 'glm' ? 'GLM' : model.resolved_reasoning_style === 'anthropic' ? 'Anthropic' : 'none';
		return t('admin-reasoning-auto-resolved', { style });
	}

	const price = $derived(priceSummary());
	const facets = $derived(configuredFacets(model));
	const isChat = $derived(model.kind === 'chat');
</script>

{#if model.alias_target}
	<div class="border-b border-base-300 py-2 opacity-70" data-testid={`model-row-${model.name}`}>
		<div class="grid min-w-[752px] grid-cols-[minmax(170px,1.6fr)_82px_150px_84px_128px_minmax(110px,1.1fr)_64px] items-center gap-2.5">
			<span class="break-all font-mono text-sm text-base-content/70">{model.name} <span class="text-base-content/40">→ {model.alias_target}</span></span>
			<span><span class="badge badge-info badge-sm">{t('admin-alias-chip')}</span></span>
			<span class="text-xs text-base-content/40">{model.kind}</span><span></span><span></span>
			<span class="text-xs text-base-content/40">{t('admin-alias-inherits')}</span><span></span>
		</div>
	</div>
{:else}
	<div class="border-b border-base-300" data-testid={`model-row-${model.name}`}>
		<div class="py-2">
			<div class="grid min-w-[752px] grid-cols-[minmax(170px,1.6fr)_82px_150px_84px_128px_minmax(110px,1.1fr)_64px] items-center gap-2.5">
				<span class="flex min-w-0 flex-col gap-0.5">
					<span class="break-all font-mono text-sm font-semibold">{model.name}</span>
					{#if model.served_by.length}
						<a class="truncate text-[11px] leading-tight text-base-content/50 hover:text-primary" href={`/admin/models?tab=upstreams&q=${encodeURIComponent(model.name)}`} title={t('admin-served-by-open')}>{t('admin-served-by', { pools: model.served_by.map((entry) => `${entry.pool} (${entry.backends.join(', ')})`).join(' · ') })}</a>
					{/if}
				</span>
				<span><span class="badge badge-secondary badge-sm">{model.kind}</span></span>
				<span class="text-xs font-mono tabular-nums {price === '—' ? 'text-base-content/40' : ''}">{price}</span>
				<span class="text-xs font-mono tabular-nums {isChat && defaults?.context_window != null ? '' : 'text-base-content/40'}">{isChat ? contextSummary() : t('admin-value-na')}</span>
				<span class="text-xs {isChat ? '' : 'text-base-content/40'}">{isChat ? reasoningSummary() : t('admin-value-na')}</span>
				<span class="flex flex-wrap gap-1">
					{#if facets.length === 0}<span class="text-xs text-base-content/40">{t('admin-not-configured')}</span>{/if}
					{#each facets as facet}<span class="badge badge-ghost badge-sm">{t(`admin-badge-${facet === 'context' ? 'ctx' : facet === 'capabilities' ? 'caps' : facet}`)}</span>{/each}
				</span>
				<a class="btn btn-ghost btn-xs justify-self-end" href="/admin/models/edit?model={encodeURIComponent(model.name)}">{t('admin-edit-model')}</a>
			</div>
		</div>
	</div>
{/if}
