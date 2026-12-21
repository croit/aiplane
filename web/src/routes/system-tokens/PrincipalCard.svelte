<script lang="ts">
	import { onMount } from 'svelte';
	import { agentsApi, type AgentResources } from '#lib/agents.js';
	import type { PrincipalAuditEntry, SystemTokenToolsView } from '#lib/api.js';
	import { relativeTime } from '#lib/admin-comfyui.js';
	import { dt, locale, t } from '#lib/i18n.svelte.js';
	import { canChoosePriority, type Priority } from '#lib/priority.js';
	import {
		auditActorLabel, systemTokenCapabilities, systemTokensApi, type ListedPrincipal, type RevealedToken,
		type SystemPrincipal, type SystemToken, type TokenPriorityPolicy
	} from '#lib/system-tokens.js';
	import { tokenCapabilityKey } from '#lib/tokens.js';
	import GrantsPanel from '#lib/components/agents/GrantsPanel.svelte';
	import CapabilityPicker from '#lib/components/chat/CapabilityPicker.svelte';
	import EditModal from '#lib/components/EditModal.svelte';
	import PrioritySelect from '#lib/components/PrioritySelect.svelte';
	import StatusPill from '#lib/components/ui/StatusPill.svelte';

	let { principal, onissued }: { principal: ListedPrincipal; onissued: (token: RevealedToken) => void } = $props();
	const pickerId = $props.id();
	const titles = {
		grants: 'system-tokens-edit-grants',
		issue: 'system-tokens-issue',
		priority: 'priority-label',
		tools: 'tokens-tile-tools'
	} as const;
	type Editor = keyof typeof titles;

	let detail = $state<SystemPrincipal | null>(null);
	let loadError = $state('');
	let error = $state('');
	let busy = $state(false);
	let editor = $state<Editor>('grants');
	let open = $state(false);
	let selected = $state<SystemToken | null>(null);
	let resources = $state<AgentResources | null>(null);
	let policy = $state<TokenPriorityPolicy | null>(null);
	let tools = $state<SystemTokenToolsView | null>(null);
	let picker = $state<CapabilityPicker | null>(null);
	let tokenName = $state('');
	let ttlDays = $state<number | undefined>(undefined);
	let priority = $state<Priority | null>(null);
	let now = $state(Date.now());

	const shown = $derived(detail ?? principal);
	const editable = $derived(detail !== null && !shown.disabled_at && !loadError);
	const capabilities = $derived(tools ? systemTokenCapabilities(tools.capabilities, tools.tool_states) : []);
	const priorityValid = $derived(policy !== null && canChoosePriority(priority, policy.max_priority));
	const ttlValid = $derived(ttlDays === undefined || (Number.isInteger(ttlDays) && ttlDays >= 1 && ttlDays <= 1825));
	const canSave = $derived(editor === 'tools' ? !!tools : priorityValid && (editor !== 'issue' || (!!tokenName.trim() && ttlValid)));

	function creator(row: Pick<SystemToken, 'created_by_name' | 'created_by_email'>) {
		return row.created_by_name || row.created_by_email || t('system-tokens-unknown-user');
	}

	function activity(event: PrincipalAuditEntry): string {
		const info = typeof event.detail === 'object' && event.detail !== null
			? event.detail as Record<string, unknown> : {};
		const ref = typeof info.ref === 'string' ? info.ref : '';
		const token = typeof info.name === 'string' ? info.name
			: detail?.tokens.find((row) => row.id === info.token_id)?.name ?? '';
		const label = t(`system-tokens-event-${event.kind.replaceAll('_', '-')}`, { ref, token });
		const action = label.startsWith('system-tokens-event-') ? event.kind : label;
		return t('system-tokens-event-line', {
			action, actor: auditActorLabel(event, t('system-tokens-unknown-user')),
			date: dt(event.created_at)
		});
	}

	async function refresh() {
		try {
			detail = (await systemTokensApi.detail(principal.id)).principal;
			loadError = '';
		} catch (caught) {
			loadError = (caught as Error).message;
		}
	}

	onMount(() => {
		void refresh();
		const timer = setInterval(() => (now = Date.now()), 60_000);
		return () => clearInterval(timer);
	});

	async function run(action: () => Promise<void>) {
		if (busy) return;
		busy = true;
		error = '';
		try {
			await action();
		} catch (caught) {
			error = (caught as Error).message;
		} finally {
			busy = false;
		}
	}

	function edit(which: Editor, token: SystemToken | null = null) {
		if (!editable || busy) return;
		editor = which;
		selected = token;
		tokenName = '';
		ttlDays = undefined;
		priority = token?.priority ?? null;
		resources = policy = tools = null;
		open = true;
		void run(async () => {
			if (which === 'grants') resources = await agentsApi.resources(principal.id);
			else if (which === 'tools' && token) tools = await systemTokensApi.tools(principal.id, token.id);
			else policy = await systemTokensApi.priorityPolicy();
		});
	}

	function save() {
		if (!editable || !canSave) return;
		return run(async () => {
			if (editor === 'issue') {
				const issued = await systemTokensApi.issue(principal.id, { name: tokenName.trim(), ttl_days: ttlDays, priority });
				open = false;
				onissued({ name: issued.token.name, plaintext: issued.plaintext });
			} else if (editor === 'priority' && selected) {
				await systemTokensApi.savePriority(principal.id, selected.id, priority);
			} else if (editor === 'tools' && selected && tools) {
				await systemTokensApi.saveTools(principal.id, selected.id, tools);
			}
			open = false;
			await refresh();
		});
	}

	function revoke(token: SystemToken) {
		if (!confirm(t('tokens-revoke-confirm'))) return;
		void run(async () => {
			await systemTokensApi.revoke(principal.id, token.id);
			await refresh();
		});
	}

	function disable() {
		if (!confirm(t('system-tokens-disable-confirm'))) return;
		void run(async () => {
			await systemTokensApi.disable(principal.id);
			await refresh();
		});
	}
</script>

<article class="card card-border min-w-0">
	<div class="card-body min-w-0 gap-4 p-4 sm:p-5">
		<header class="flex flex-wrap items-baseline justify-between gap-x-4 gap-y-1">
			<h2 class="min-w-0 text-lg font-semibold wrap-anywhere">
				{shown.display} <span class="font-mono text-sm text-base-content/60">({shown.name})</span>
			</h2>
			<p class="text-sm text-base-content/60 wrap-anywhere">
				{t('system-tokens-created', { user: creator(shown), date: dt(shown.created_at, { dateStyle: 'medium' }) })}
			</p>
			{#if shown.disabled_at}<StatusPill tone="warn">{t('agents-disabled')}</StatusPill>{/if}
		</header>
		{#if shown.description}<p class="text-sm wrap-anywhere">{shown.description}</p>{/if}

		<div class="flex flex-wrap items-baseline gap-2 text-sm">
			<span class="font-medium">{t('system-tokens-grants')}</span>
			{#each shown.grants as grant (`${grant.kind}:${grant.ref}`)}
				{const kind = $derived(t(`agents-grant-kind-${grant.kind}`))}
				<span class="max-w-full rounded-box border border-base-300 px-2 py-1 wrap-anywhere">
					{kind.startsWith('agents-grant-kind-') ? grant.kind : kind} {grant.ref}
				</span>
			{:else}
				<span class="text-base-content/60">{t('agents-grants-empty')}</span>
			{/each}
			{#if editable}<button class="btn btn-ghost btn-sm" type="button" disabled={busy} onclick={() => edit('grants')}>{t('system-tokens-edit-grants')}</button>{/if}
		</div>

		{#if loadError}
			<div class="alert alert-error" role="alert">
				<span>{loadError}</span>
				<button class="btn btn-ghost btn-sm" type="button" disabled={busy} onclick={() => run(refresh)}>{t('agent-activity-retry')}</button>
			</div>
		{:else if !detail}
			<div class="skeleton h-12 w-full"></div>
		{/if}
		{#if error && !open}<p class="alert alert-error" role="alert">{error}</p>{/if}

		{#if detail}
			<section class="min-w-0 border-t border-base-300 pt-3">
				<h3 class="font-semibold">{t('tokens-tab-tokens')}</h3>
				<ul class="divide-y divide-base-300">
					{#each detail.tokens as token (token.id)}
						<li class="flex flex-wrap items-start justify-between gap-2 py-3">
							<div class="min-w-0 wrap-anywhere">
								<div class="flex flex-wrap items-center gap-2">
									<span class="font-medium">{token.name}</span>
									{#if token.revoked}<StatusPill tone="bad">{t('tokens-badge-revoked')}</StatusPill>
									{:else if Date.parse(token.expires_at) <= now}<StatusPill tone="warn">{t('admin-tokens-badge-expired')}</StatusPill>{/if}
								</div>
								<p class="text-xs text-base-content/60">
									{t('system-tokens-priority-value', { priority: token.priority === null ? t('priority-system-default') : t(`priority-${token.priority}`) })}
									· {t('tokens-row-meta', {
										created: dt(token.created_at),
										expires: dt(token.expires_at),
										last_used: token.last_used_at ? relativeTime(token.last_used_at, locale.current, now) : t('tokens-last-used-never')
									})}
									· {t('system-tokens-issued-by', { user: creator(token) })}
								</p>
							</div>
							{#if editable && !token.revoked}
								<div class="flex flex-wrap gap-1">
									<button class="btn btn-outline btn-sm" type="button" disabled={busy} onclick={() => edit('tools', token)}>{t('tokens-tile-tools')}</button>
									<button class="btn btn-outline btn-sm" type="button" disabled={busy} onclick={() => edit('priority', token)}>{t('priority-label')}</button>
									<button class="btn btn-ghost btn-sm text-error" type="button" disabled={busy} onclick={() => revoke(token)}>{t('tokens-revoke-button')}</button>
								</div>
							{/if}
						</li>
					{:else}
						<li class="py-2 text-sm text-base-content/60">{t('system-tokens-no-credentials')}</li>
					{/each}
				</ul>
				{#if editable}
					<div class="flex justify-end">
						<button class="btn btn-primary btn-sm" type="button" disabled={busy} onclick={() => edit('issue')}>{t('system-tokens-issue')}</button>
					</div>
				{/if}
			</section>

			<details class="min-w-0 border-t border-base-300 pt-3 text-sm">
				<summary class="cursor-pointer wrap-anywhere">
					<span class="font-medium">{t('system-tokens-activity')}</span>
					{#if detail.audit[0]} · {activity(detail.audit[0])}
					{:else} · {t('agent-activity-empty')}{/if}
				</summary>
				<ul class="mt-2 space-y-2 break-words ps-4 text-base-content/70">
					{#each detail.audit as event}<li>{activity(event)}</li>{/each}
				</ul>
			</details>
			{#if editable}
				<div class="flex justify-end">
					<button class="btn btn-ghost btn-sm text-error" type="button" disabled={busy} onclick={disable}>{t('system-tokens-disable')}</button>
				</div>
			{/if}
		{/if}
	</div>
</article>

<EditModal bind:open title={t(titles[editor])} description={selected?.name ?? shown.display}
	wide={editor === 'grants'} footer={editor === 'grants' ? 'close' : 'save'}
	cancellabel={t(editor === 'grants' ? 'ui-close' : 'admin-cancel')} savelabel={t('tokens-save')}
	saving={busy || !editable || !canSave} onsave={save}>
	<div class="flex flex-col gap-3">
		{#if error}<p class="alert alert-error" role="alert">{error}</p>{/if}
		{#if busy && !resources && !policy && !tools}<div class="skeleton h-12 w-full"></div>{/if}
		{#if editor === 'grants' && resources}
			<GrantsPanel agentId={principal.id} grants={shown.grants} {resources} writable={editable} onchanged={refresh} catalogOnly />
		{:else if editor === 'tools' && tools}
			<label class="flex items-start gap-3">
				<input class="toggle toggle-primary mt-0.5" type="checkbox" bind:checked={tools.tools_enabled} disabled={busy} />
				<span class="text-sm font-medium">{t('tokens-tool-use-label')}</span>
			</label>
			{#if tools.tools_enabled}
				<div class="flex flex-wrap items-center justify-between gap-3 rounded-box border border-base-300 p-3">
					<span class="text-sm">{t('tokens-tools-capabilities-help')}</span>
					<button type="button" class="btn btn-outline btn-sm" disabled={busy} onclick={() => picker?.show()}>{t('tokens-capabilities-summary')}</button>
				</div>
			{/if}
		{:else if (editor === 'issue' || editor === 'priority') && policy}
			{#if editor === 'issue'}
				<label class="flex flex-col gap-1">
					<span>{t('tokens-name-label')}</span>
					<input class="input w-full" bind:value={tokenName} maxlength="128" required />
				</label>
				<label class="flex flex-col gap-1">
					<span>{t('tokens-ttl-label')}</span>
					<input class="input w-32" type="number" min="1" max="1825" bind:value={ttlDays} />
					<span class="text-xs text-base-content/60">{t('system-tokens-ttl-help')}</span>
				</label>
			{/if}
			<PrioritySelect bind:value={priority} maximum={policy.max_priority} inheritLabel={t('priority-system-default')} disabled={busy} />
			{#if !policy.priority_enabled}<p class="alert alert-info">{t('priority-owner-disabled')}</p>{/if}
		{/if}
	</div>
</EditModal>

{#if open && editor === 'tools' && tools?.tools_enabled}
	<CapabilityPicker bind:this={picker} {capabilities} dialogId={pickerId} showActive={false} showTrigger={false}
		autoTip={t('system-tokens-tools-auto-tip')}
		onset={async (row, state) => { if (tools) tools.tool_states[tokenCapabilityKey(row)] = state; }} />
{/if}
