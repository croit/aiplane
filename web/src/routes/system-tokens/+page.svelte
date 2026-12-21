<script lang="ts">
	import { untrack } from 'svelte';
	import { me } from '#lib/session.svelte.js';
	import { t } from '#lib/i18n.svelte.js';
	import EditModal from '#lib/components/EditModal.svelte';
	import Modal from '#lib/components/ui/Modal.svelte';
	import TokenSecret from '#lib/components/tokens/TokenSecret.svelte';
	import { systemTokensApi, type ListedPrincipal, type RevealedToken } from '#lib/system-tokens.js';
	import PrincipalCard from './PrincipalCard.svelte';

	let principals = $state<ListedPrincipal[] | null>(null);
	let listError = $state('');
	let creating = $state(false);
	let saving = $state(false);
	let createError = $state('');
	let name = $state('');
	let display = $state('');
	let description = $state('');
	let revealOpen = $state(false);
	let revealed = $state<RevealedToken | null>(null);
	const allowed = $derived(me.value?.can_manage_system_tokens === true);
	const validName = $derived(/^[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?$/.test(name.trim()));

	async function load() {
		listError = '';
		try {
			const { principals: visible } = await systemTokensApi.list();
			principals = visible.filter((principal) => principal.is_agent === false);
		} catch (error) {
			listError = (error as Error).message;
		}
	}

	$effect(() => {
		if (allowed) untrack(() => void load());
	});

	function openCreate() {
		name = display = description = createError = '';
		creating = true;
	}

	async function create() {
		if (!validName || saving) return;
		saving = true;
		createError = '';
		try {
			const { principal } = await systemTokensApi.create({ name: name.trim(), display, description });
			principals = [principal, ...(principals ?? [])];
			creating = false;
		} catch (error) {
			createError = (error as Error).message;
		} finally {
			saving = false;
		}
	}

	function reveal(token: RevealedToken) {
		revealed = token;
		revealOpen = true;
	}
</script>

{#if me.loaded && !allowed}
	{#if me.value}<p class="alert alert-warning">{t('system-token-error-permission-required')}</p>{/if}
{:else if allowed}
	<div class="flex flex-col gap-4">
		<header class="flex flex-wrap items-center justify-between gap-3">
			<h1 class="text-2xl font-semibold">{t('system-tokens-heading')}</h1>
			<button class="btn btn-primary btn-sm" type="button" onclick={openCreate} disabled={!principals || saving}>
				<span aria-hidden="true">+</span> {t('system-tokens-new')}
			</button>
		</header>
		{#if listError}
			<div class="alert alert-error" role="alert">
				<span>{listError}</span>
				<button class="btn btn-ghost btn-sm" type="button" onclick={load}>{t('agent-activity-retry')}</button>
			</div>
		{:else if !principals}
			<div class="skeleton h-24 w-full"></div>
		{:else if !principals.length}
			<p class="text-sm text-base-content/60">{t('system-tokens-empty')}</p>
		{:else}
			{#each principals as principal (principal.id)}
				<PrincipalCard {principal} onissued={reveal} />
			{/each}
		{/if}
	</div>

	<EditModal bind:open={creating} title={t('system-tokens-new')} description={t('system-tokens-new-help')}
		cancellabel={t('admin-cancel')} savelabel={t('system-tokens-create')}
		saving={saving || !validName} onsave={create}>
		<div class="flex flex-col gap-3">
			{#if createError}<p class="alert alert-error" role="alert">{createError}</p>{/if}
			<label class="flex flex-col gap-1">
				<span>{t('agents-create-display')}</span>
				<input class="input w-full" bind:value={display} />
			</label>
			<label class="flex flex-col gap-1">
				<span>{t('agents-create-id')}</span>
				<input class="input w-full font-mono" bind:value={name} maxlength="64" required />
				<span class="text-xs text-base-content/60">{t('system-tokens-id-help')}</span>
			</label>
			<label class="flex flex-col gap-1">
				<span>{t('agents-create-description')}</span>
				<textarea class="textarea w-full" bind:value={description}></textarea>
			</label>
		</div>
	</EditModal>

	<Modal bind:open={revealOpen} title={t('tokens-minted-heading')} onclose={() => (revealed = null)}>
		{#if revealed}<TokenSecret token={revealed} />{/if}
	</Modal>
{/if}
