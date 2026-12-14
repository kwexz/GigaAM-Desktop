<script lang="ts">
	let { label, done, total, locale, bytes, current = false, progressLabel }: {
		label: string; done: number; total: number; locale: string;
		bytes?: [number, number]; current?: boolean; progressLabel?: string;
	} = $props();
	const percent = $derived(total ? Math.floor(Math.min(done, total) / total * 100) : 100);
	const unit = $derived(bytes && bytes[1] >= 1024 ** 3 ? 1024 ** 3 : 1024 ** 2);
	const format = $derived(new Intl.NumberFormat(locale, { maximumFractionDigits: 2 }));
</script>

<div class="backup-progress-row" class:current title={label}>
	<span>{label}</span>
	<progress aria-label={progressLabel ?? label} max={Math.max(1, total)} value={total ? done : 1}></progress>
	<span class="amount">{percent}%{#if bytes}{' · '}{format.format(bytes[0] / unit)} / {format.format(bytes[1] / unit)} {unit === 1024 ** 3 ? (locale === 'ru' ? 'ГиБ' : 'GiB') : (locale === 'ru' ? 'МиБ' : 'MiB')}{/if}</span>
</div>

<style>
	.backup-progress-row { display: grid; grid-template-columns: minmax(0, 1fr) minmax(32px, 30%) auto; gap: 8px; align-items: center; font-size: 12px; }
	.backup-progress-row span:first-child { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
	.current { font-weight: 700; }
	progress { width: 100%; }
	.amount { font-variant-numeric: tabular-nums; white-space: nowrap; }
</style>
