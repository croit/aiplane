<script lang="ts">
	import { ApiError } from '#lib/api.js';
	import {
		agentEnvironmentApi,
		environmentCanDelete,
		environmentCanSuspend,
		environmentDiagnostics,
		environmentStatus,
		environmentTabVisible,
		environmentToggleDisabled,
		environmentToggleIntent,
		type AgentEnvironmentBusy,
		type AgentEnvironmentView
	} from '#lib/agent-environment.js';
	import type { OwnedAgent } from '#lib/agent-state.js';
	import Modal from '#lib/components/ui/Modal.svelte';
	import StatusPill from '#lib/components/ui/StatusPill.svelte';
	import { t } from '#lib/i18n.svelte.js';

	let {
		agent,
		tabbed = false,
		active = false,
		onvisible = null
	}: {
		agent: OwnedAgent;
		tabbed?: boolean;
		active?: boolean;
		/** Reports whether the tab may be offered, after every loaded view. */
		onvisible?: ((visible: boolean) => void) | null;
	} = $props();
	let view = $state<AgentEnvironmentView | null>(null);
	let loading = $state(false);
	let loaded = $state(false);
	let busy = $state<AgentEnvironmentBusy>(null);
	let error = $state<string | null>(null);
	let confirming = $state(false);
	const status = $derived(view ? environmentStatus(view, busy) : null);
	const diagnostics = $derived(view ? environmentDiagnostics(view, t('agent-environment-error-unavailable')) : []);
	const message = (caught: unknown) => caught instanceof ApiError ? caught.serverMessage ?? caught.message : caught instanceof Error ? caught.message : t('agents-environment-error-load');

	async function refresh() {
		loading = true;
		error = null;
		try {
			view = await agentEnvironmentApi.load(agent.id);
			loaded = true;
			onvisible?.(environmentTabVisible(view));
		} catch (caught) {
			error = message(caught);
		} finally {
			loading = false;
		}
	}

	// Load once on mount rather than on first activation: the tab strip can
	// offer the tab once a loaded view says `permitted`, or for an existing
	// environment even when the permission was revoked, and the panel stays
	// mounted, so switching back never loses the loaded state.
	$effect(() => {
		if (!loaded && !loading && !error) void refresh();
	});

	async function run(action: Exclude<AgentEnvironmentBusy, null>) {
		busy = action;
		error = null;
		try {
			if (action === 'enable') await agentEnvironmentApi.enable(agent.id);
			else if (action === 'suspend') await agentEnvironmentApi.suspend(agent.id);
			else await agentEnvironmentApi.disable(agent.id);
		} catch (caught) {
			error = message(caught);
		} finally {
			confirming = false;
			busy = null;
			// The status is the resource's, not the response's: a refused
			// delete leaves a stored failed row, and a turn-on answers without
			// the live runtime the GET reads back.
			await refresh();
		}
	}

	function flip(event: MouseEvent) {
		const input = event.currentTarget as HTMLInputElement;
		// The view decides the checked state; nothing flips before the server agrees.
		event.preventDefault();
		const intent = view ? environmentToggleIntent(view, !input.checked, busy) : null;
		if (intent === 'enable') void run('enable');
		else if (intent === 'confirm-disable') confirming = true;
	}
</script>

{#snippet panelBody()}
	<div class="card card-border">
		<div class="card-body gap-2 p-4">
			<div class="flex flex-wrap items-center justify-between gap-2">
				<h3 class="card-title text-base">{t('agents-environment-heading')}</h3>
				<div class="flex flex-wrap items-center gap-2 text-sm">
					<label class="flex items-center gap-2">
						<input
							type="checkbox"
							class="toggle toggle-primary"
							checked={view?.enabled === true}
							disabled={!view || environmentToggleDisabled(view, busy)}
							onclick={flip}
						/>
						<span>{t('agents-environment-toggle')}</span>
					</label>
					{#if status}
						<span class="text-base-content/60">{t('agents-environment-status')}:</span>
						<StatusPill size="sm" tone={status.tone}>{t(status.key)}</StatusPill>
					{/if}
				</div>
			</div>
			<p class="text-sm text-base-content/70">{t('agents-environment-help')}</p>
			{#if loading && !view}
				<div class="skeleton h-16 w-full"></div>
			{:else}
				{#if error}<div class="alert alert-error py-2" role="alert"><span class="break-words">{error}</span></div>{/if}
				{#each diagnostics as line (line)}<p class="break-words text-sm text-error">{line}</p>{/each}
				{#if view}
					<div class="card-actions flex-wrap justify-end gap-2">
						<button class="btn btn-ghost btn-sm" type="button" disabled={loading || busy !== null} onclick={() => void refresh()}>{t('agents-environment-reload')}</button>
						{#if environmentCanSuspend(view)}
							<button class="btn btn-sm" type="button" disabled={busy !== null} onclick={() => void run('suspend')}>{t('agents-environment-suspend')}</button>
						{/if}
						{#if environmentCanDelete(view)}
							<button class="btn btn-outline btn-error btn-sm" type="button" disabled={busy !== null} onclick={() => (confirming = true)}>{t('agents-environment-delete')}</button>
						{/if}
					</div>
				{/if}
			{/if}
		</div>
	</div>
{/snippet}

{#if tabbed}
	<section hidden={!active} class="min-w-0" data-agent-panel="environment">{@render panelBody()}</section>
{:else}
	<div class="min-w-0">{@render panelBody()}</div>
{/if}

{#snippet disableActions()}
	<button class="btn btn-ghost" type="button" disabled={busy !== null} onclick={() => (confirming = false)}>{t('admin-cancel')}</button>
	<button class="btn btn-error" type="button" disabled={busy !== null} onclick={() => void run('disable')}>{t('agents-environment-delete-confirm')}</button>
{/snippet}

<Modal bind:open={confirming} size="sm" title={t('agents-environment-delete-title')} footer={disableActions}>
	<p class="text-sm">{t('agents-environment-delete-warning')}</p>
</Modal>
