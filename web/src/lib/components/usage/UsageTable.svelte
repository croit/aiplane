<script lang="ts">
	import { t } from '#lib/i18n.svelte.js';
	import { usageCost, usageInteger } from '#lib/usage.js';
	import type { UsageGroup } from '#lib/usage-types.js';

	let { titleKey, keyKey, rows, showCost, currency, emptyLabel = '—' }: {
		titleKey: string;
		keyKey: string;
		rows: UsageGroup[];
		showCost: boolean;
		currency: string;
		emptyLabel?: string;
	} = $props();
</script>

<section class="card">
	<div class="card-body gap-2 p-4">
		<h2 class="card-title text-base">{t(titleKey)}</h2>
		{#if rows.length === 0}
			<p class="text-sm text-base-content/60">{t('usage-no-activity')}</p>
		{:else}
			<div class="overflow-x-auto">
				<table class="table table-sm">
					<thead><tr>
						<th>{t(keyKey)}</th><th class="text-right">{t('usage-col-requests')}</th><th class="text-right">{t('usage-col-tokens')}</th>
						{#if showCost}<th class="text-right">{t('usage-col-cost')}</th>{/if}<th class="text-right">{t('usage-col-errors')}</th>
					</tr></thead>
					<tbody>{#each rows as row (row.key)}<tr>
						<td class="max-w-xs break-all font-mono">{row.label || emptyLabel}</td>
						<td class="text-right font-mono tabular-nums">{usageInteger(row.requests)}</td><td class="text-right font-mono tabular-nums">{usageInteger(row.total_tokens)}</td>
						{#if showCost}<td class="text-right font-mono tabular-nums">{usageCost(row.cost, currency)}</td>{/if}
						<td class={['text-right font-mono tabular-nums', { 'text-error': row.errors > 0 }]}>{usageInteger(row.errors)}</td>
					</tr>{/each}</tbody>
				</table>
			</div>
		{/if}
	</div>
</section>
