<script module lang="ts">
	export type BackupProgress = { operation: string; current: string; total: number; done: number; files: Record<string, [number, number]> };
</script>

<script lang="ts">
	import { invoke } from '@tauri-apps/api/core';
	import { onMount } from 'svelte';

	let { yandex = false, connected, locale, tab = 'settings', onprogress, describe }: { yandex?: boolean; connected: boolean; locale: string; tab?: 'settings' | 'progress'; onprogress?: (progress: BackupProgress) => void; describe?: (path: string) => string } = $props();
	type Status = { yandex?: boolean; automatic: boolean; yandex_automatic?: boolean; running: boolean; pending_backup?: boolean; last_success_ms: number | null; yandex_last_success_ms?: number; error: string | null; progress?: BackupProgress };
	let status = $state<Status>();
	let automatic = $derived((yandex ? status?.yandex_automatic : status?.automatic) ?? false);
	let lastSuccess = $derived(yandex ? status?.yandex_last_success_ms : status?.last_success_ms);
	let saving = $state(false);
	let restoring = $state(false);
	let prepared = $state<string>();
	let error = $state('');
	async function refresh() {
		status = await invoke<Status>('library_backup_status');
		onprogress?.(status?.progress && Boolean(status.yandex) === yandex ? status.progress : { operation: '', current: '', total: 0, done: 0, files: {} });
	}
	onMount(() => {
		const update = () => void refresh().catch(() => {});
		update();
		const timer = setInterval(update, 400);
		return () => clearInterval(timer);
	});

	async function setAutomatic(enabled: boolean) {
		error = '';
		try {
			await invoke('library_backup_set_automatic', yandex ? { enabled, yandex } : { enabled });
			await refresh();
		} catch (failure) { error = String(failure); }
	}
	async function save() {
		saving = true;
		error = '';
		try { await invoke('library_backup_save_now', yandex ? { yandex } : undefined); }
		catch (failure) { error = String(failure); }
		finally {
			await refresh().catch(() => {});
			saving = false;
		}
	}

	async function prepareRestore() {
		restoring = true;
		prepared = undefined;
		error = '';
		try {
			prepared = await invoke<string>('library_backup_prepare_restore', yandex ? { yandex } : undefined);
		} catch (failure) { error = String(failure); }
		finally {
			await refresh().catch(() => {});
			restoring = false;
		}
	}
	async function applyRestore(id: string) {
		restoring = true;
		try { await invoke('library_backup_apply_restore', { id }); }
		catch (failure) { error = String(failure); }
		finally { restoring = false; }
	}
</script>

<section class:compact={tab === 'progress'} aria-label={locale === 'ru' ? 'Бекап библиотеки' : 'Library backup'}>
	{#if tab === 'settings'}
	<h2>{locale === 'ru' ? 'Бекап библиотеки' : 'Library backup'}</h2>
	<label><input type="checkbox" checked={automatic} disabled={!status || (!connected && !automatic)} onchange={(event) => void setAutomatic(event.currentTarget.checked)} /> {locale === 'ru' ? 'Автоматический бекап' : 'Automatic backup'}</label>
	<button class="ghost" disabled={!connected || saving || restoring || status?.running} onclick={() => void save()}>
		{locale === 'ru' ? 'Сохранить сейчас' : 'Save now'}
	</button>
	<button class="ghost" disabled={!connected || saving || restoring || status?.running} onclick={() => void prepareRestore()}>
		{locale === 'ru' ? 'Подготовить восстановление' : 'Prepare restore'}
	</button>
	{/if}
	{#if tab === 'progress'}
	{#if status?.progress?.total && Boolean(status.yandex) === yandex}
		{@const progress = status.progress}
		<p title={locale === 'ru' ? 'Учитываются и файлы, уже сохранённые на Диске' : 'Includes files already saved on Drive'}>{progress.operation === 'restore' ? (locale === 'ru' ? 'Восстановление' : 'Restore') : (locale === 'ru' ? 'Сверка и бекап' : 'Check and back up')} · {Math.floor(progress.done / progress.total * 100)}% <progress aria-label={locale === 'ru' ? 'Общий прогресс' : 'Overall progress'} max={progress.total} value={progress.done}></progress></p>
		{#if status.running && progress.current}
			{@const [done, total] = progress.files[progress.current] ?? [0, 1]}
			{@const name = describe?.(progress.current) ?? progress.current}
			<p role="status" title={name}><span>{name}</span><progress aria-label={`${locale === 'ru' ? 'Текущий файл' : 'Current file'}: ${name}`} max={Math.max(1, total)} value={done}></progress></p>
			{#if yandex && progress.operation === 'upload' && total > 1}
				<p>{done === total - 1
					? (locale === 'ru' ? 'Ожидание ответа и проверка на Яндекс.Диске…' : 'Waiting for Yandex Disk to verify the upload…')
					: `${(Math.min(done, total - 1) / 1048576).toFixed(1)} / ${((total - 1) / 1048576).toFixed(1)} ${locale === 'ru' ? 'МиБ' : 'MiB'}`}</p>
			{/if}
		{/if}
	{:else if saving || restoring || status?.running}
		<p role="status">{restoring || status?.progress?.operation === 'restore'
			? (locale === 'ru' ? 'Получение списка файлов…' : 'Reading the file list…')
			: (locale === 'ru' ? 'Подготовка снимка библиотеки…' : 'Preparing the library snapshot…')}</p>
		<progress aria-label={locale === 'ru' ? 'Подготовка' : 'Preparing'}></progress>
	{:else}
		<p>{locale === 'ru' ? 'Нет активных операций' : 'No active operations'}</p>
	{/if}
	{/if}
	{#if !yandex && status?.pending_backup && !status.running}
		<p role="status">{connected
			? (locale === 'ru' ? 'Незавершённый бекап будет продолжен автоматически.' : 'The unfinished backup will resume automatically.')
			: (locale === 'ru' ? 'Для продолжения бекапа подключите Google Drive.' : 'Connect Google Drive to resume the backup.')}</p>
	{/if}
	{#if prepared}
		<p role="status">{locale === 'ru' ? 'Копия проверена. При подтверждении приложение перезапустится, а прежняя библиотека будет сохранена для отката.' : 'Backup verified. Confirming restarts the app and keeps the previous library for rollback.'}</p>
		<button disabled={restoring || status?.running} onclick={() => prepared && void applyRestore(prepared)}>{locale === 'ru' ? 'Восстановить всё' : 'Restore everything'}</button>
		<button disabled={restoring} onclick={() => prepared = undefined}>{locale === 'ru' ? 'Отмена' : 'Cancel'}</button>
	{/if}
	{#if tab === 'settings' && lastSuccess != null}
		<p>{locale === 'ru' ? 'Последняя проверенная копия:' : 'Last verified backup:'} {new Date(lastSuccess).toLocaleString(locale)}</p>
	{/if}
	{#if error || (status?.error && Boolean(status.yandex) === yandex)}<p role="alert">{error || status?.error}</p>{/if}
	{#if !yandex && status?.automatic && !status.running && (!connected || (status.error && status.progress?.operation !== 'restore'))}
		<p role="status">{!connected
			? (locale === 'ru' ? 'Автобекап ожидает подключения к Google Drive.' : 'Automatic backup is waiting for a Google Drive connection.')
			: (locale === 'ru' ? 'Автобекап повторит попытку после ошибки.' : 'Automatic backup will retry after the error.')}</p>
	{/if}
</section>

<style>
	.compact { display:grid; gap:2px; font-size:12px; }
	.compact p { display:flex; gap:8px; align-items:center; margin:0; min-width:0; }
	.compact p span { overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }
	.compact progress { flex:none; width:90px; }
</style>
