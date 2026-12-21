<script lang="ts">
	import { t } from '#lib/i18n.svelte.js';

	let { token }: { token: { name: string; plaintext: string } } = $props();
</script>

<p class="text-sm text-base-content/70">{t('tokens-minted-copy-warning')}</p>
<div class="mt-2 flex flex-col items-start gap-2 sm:flex-row">
	<pre class="m-0 w-full min-w-0 flex-1 select-all whitespace-pre-wrap break-all rounded-box border border-base-300 bg-base-100 p-3 font-mono text-xs">{token.plaintext}</pre>
	<button type="button" class="btn btn-sm shrink-0" onclick={() => navigator.clipboard?.writeText(token.plaintext)} aria-label={t('tokens-copy-aria')}>{t('webhooks-copy')}</button>
</div>
<p class="mb-0 mt-3 text-xs text-base-content/60">{t('tokens-minted-name', { name: token.name })}</p>
