<script lang="ts">
	import { onMount } from 'svelte';
	import '@toast-ui/editor/dist/toastui-editor.css';
	import '@toast-ui/editor/dist/theme/toastui-editor-dark.css';
	let { value = $bindable(''), onchange }: { value: string; onchange?: (value: string) => void } = $props();
	function update(text: string) { value = text; onchange?.(text); }
	let root: HTMLDivElement;
	let unavailable = $state(false);
	onMount(() => {
		let editor: import('@toast-ui/editor').default | undefined;
		let disposed = false;
		void import('@toast-ui/editor').then(({ default: Editor }) => {
			if (disposed) return;
			const dark = document.body.dataset.theme === 'dark' || (!document.body.dataset.theme && window.matchMedia('(prefers-color-scheme: dark)').matches);
			editor = new Editor({ el: root, initialValue: value, initialEditType: 'wysiwyg', previewStyle: 'tab', height: '100%', usageStatistics: false, hideModeSwitch: false, theme: dark ? 'dark' : undefined, toolbarItems: [['heading', 'bold', 'italic'], ['ul', 'ol'], ['quote', 'code'], ['image']], hooks: { addImageBlobHook(blob, callback) {
				if (!['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(blob.type) || blob.size > 10 * 1024 * 1024) { window.alert('Unsupported image type or image exceeds 10 MB.'); return; }
				const reader = new FileReader();
				reader.onload = () => { if (typeof reader.result === 'string') callback(reader.result, 'image'); };
				reader.onerror = () => window.alert('Could not read image.');
				reader.readAsDataURL(blob);
			} } });
			editor.on('change', () => update(editor!.getMarkdown()));
		}).catch(() => { if (!disposed) unavailable = true; });
		return () => { disposed = true; editor?.destroy(); };
	});
</script>
<div class="markdown-editor" bind:this={root}></div>
{#if unavailable}<textarea aria-label="Markdown" {value} oninput={(event) => update(event.currentTarget.value)} rows="16"></textarea>{/if}
<style>
	.markdown-editor { flex:1; min-height:0; height:100%; }
	:global(.markdown-editor .toastui-editor-defaultUI) { min-height:0; }
	:global(.toastui-editor-md-mode .toastui-editor-ww-container),
	:global(.toastui-editor-ww-mode .toastui-editor-md-container) { display:none !important; }
	:global(.toastui-editor-md-mode .toastui-editor-md-container),
	:global(.toastui-editor-ww-mode .toastui-editor-ww-container) { display:block; }
</style>
