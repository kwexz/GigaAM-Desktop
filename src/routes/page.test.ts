import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import Page from './+page.svelte';
import { listen } from '@tauri-apps/api/event';
import * as browserStorage from '../lib/browser-storage';

const { invoke, open, save, revealItemInDir, openUrl, onDragDropEvent } = vi.hoisted(() => ({
	invoke: vi.fn(),
	open: vi.fn(),
	save: vi.fn(),
	revealItemInDir: vi.fn(),
	openUrl: vi.fn(),
	onDragDropEvent: vi.fn().mockResolvedValue(() => {})
}));

vi.mock('@tauri-apps/api/core', () => ({
	invoke,
	convertFileSrc: (path: string) => `asset://${path}`
}));
vi.mock('@tauri-apps/api/webview', () => ({
	getCurrentWebview: () => ({ onDragDropEvent })
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn().mockResolvedValue(() => {}) }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ open, save }));
vi.mock('@tauri-apps/plugin-opener', () => ({ revealItemInDir, openUrl }));
vi.mock('@toast-ui/editor', () => ({ default: class {
	input: HTMLTextAreaElement;
	constructor({ el, initialValue }: { el: HTMLElement; initialValue: string }) {
		this.input = document.createElement('textarea');
		this.input.setAttribute('aria-label', 'Note editor');
		this.input.value = initialValue;
		el.append(this.input);
	}
	on(_event: string, listener: () => void) { this.input.addEventListener('input', listener); }
	getMarkdown() { return this.input.value; }
	destroy() { this.input.remove(); }
} }));

type Item = {
	id: string;
	kind: 'file' | 'live';
	source_filename: string;
	source_path: string;
	created_ms: number;
	status: 'completed';
	completed_chunks: number;
};

const historyItem: Item = {
	id: 'tx-1',
	kind: 'file',
	source_filename: 'meeting.wav',
	source_path: 'C:\\audio\\meeting.wav',
	created_ms: 1_700_000_000_000,
	status: 'completed',
	completed_chunks: 1
};

function mockBackend(options: { installed?: boolean; items?: Item[] } = {}) {
	const installed = options.installed ?? true;
	const items = options.items ?? [];
	invoke.mockImplementation(async (command: string) => {
		switch (command) {
			case 'list_history': return items;
			case 'load_organization': return [];
			case 'list_queue': return [];
			case 'v4_model_status':
			case 'model_status': return { installed, downloading: false, downloaded_bytes: 0, total_bytes: 227_222_878, error: null };
			case 'list_microphones': return ['Test microphone'];
			case 'live_status': return null;
			case 'get_segments': return [{ id: 'tx-1:0', index: 0, start_seconds: 1.25, end_seconds: 2.5, text: 'Проверочный текст', source_track: 'file' }];
			case 'session_audio_files': return [];
			default: return undefined;
		}
	});
}

describe('GigaAM page', () => {
	beforeEach(() => {
		vi.useFakeTimers({ shouldAdvanceTime: true });
		localStorage.clear();
		Object.defineProperty(window, '__TAURI_INTERNALS__', { configurable: true, value: {} });
		mockBackend();
	});
	afterEach(() => { cleanup(); });
	it('defaults to v4 and streaming and remembers explicit overrides', async () => {
		const view = render(Page);
		const open = async () => fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await open();
		const model = () => screen.getByRole('combobox', { name: 'Модель распознавания' });
		const draft = () => screen.getByRole('checkbox', { name: 'Потоковый черновик' });
		expect(model()).toHaveValue('v4');
		expect(draft()).toBeChecked();
		await fireEvent.change(model(), { target: { value: 'v3' } });
		await fireEvent.click(draft());
		view.unmount();
		render(Page);
		await open();
		expect(model()).toHaveValue('v3');
		expect(draft()).not.toBeChecked();
	});
	it('shows the current draft inside the transcript without editing controls', async () => {
		mockBackend({ items: [historyItem] });
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => {
			if (command === 'start_live') return { id: historyItem.id, started_ms: Date.now() };
			if (command === 'live_status') return { model_ready: true };
			if (command === 'stream_model_installed') return true;
			return backend(command, ...args);
		});
		render(Page);
		await waitFor(() => expect(screen.queryByText('Требуется модель распознавания')).not.toBeInTheDocument());
		await fireEvent.click(screen.getByRole('button', { name: 'Записать' }));
		await fireEvent.click(screen.getByRole('button', { name: '●Запись' }));
		await screen.findByText('Проверочный текст');
		const handler = vi.mocked(listen).mock.calls.filter(([name]) => name === 'live-stream-draft').at(-1)?.[1];
		expect(handler).toBeDefined();
		handler?.({ event: 'live-stream-draft', id: 1, payload: [historyItem.id, ['Текущая фраза', '']] });
		const row = (await screen.findByText('Текущая фраза')).closest('.segment')!;
		const pane = row.closest<HTMLElement>('.transcript')!;
		expect(pane).toBeTruthy();
		expect(row.querySelector('.seg-pencil, textarea, input')).toBeNull();
		expect(row.querySelector('.seg-play')).toBeDisabled();
		expect(row.querySelector('.speaker-meta .speaker-name')).toHaveTextContent('Микрофон');
		let height = 500;
		let top = 100;
		Object.defineProperties(pane, {
			clientHeight: { value: 100 },
			scrollHeight: { get: () => height },
			scrollTop: { get: () => top, set: (value: number) => { top = Math.min(value, height - 100); } }
		});
		await fireEvent.scroll(pane);
		handler?.({ event: 'live-stream-draft', id: 1, payload: [historyItem.id, ['Продолжение фразы', '']] });
		await screen.findByText('Продолжение фразы');
		expect(pane.scrollTop).toBe(100);
		pane.scrollTop = 400;
		await fireEvent.scroll(pane);
		height = 600;
		handler?.({ event: 'live-stream-draft', id: 1, payload: [historyItem.id, ['Новый текст', '']] });
		await screen.findByText('Новый текст');
		expect(pane.scrollTop).toBe(500);
		handler?.({ event: 'live-stream-draft', id: 1, payload: [historyItem.id, ['', '']] });
		await waitFor(() => expect(screen.queryByText('Новый текст')).not.toBeInTheDocument());
	});
	it('selects Yandex in the backup header and routes save to that provider', async () => {
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) =>
			command === 'yandex_disk_connected' ? true : command === 'library_backup_status' ? { automatic: true, yandex_automatic: false, running: false } : backend(command, ...args));
		render(Page);
		expect(screen.queryByRole('button', { name: 'Яндекс.Диск' })).not.toBeInTheDocument();
		await fireEvent.click(await screen.findByRole('button', { name: 'Резервные копии' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Яндекс.Диск' }));
		await fireEvent.click(within(screen.getByRole('group', { name: 'Резервные копии' })).getByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Сохранить сейчас' }));
		expect(invoke).toHaveBeenCalledWith('library_backup_save_now', { yandex: true });
		const automatic = screen.getByRole('checkbox', { name: 'Автоматический бекап' });
		await waitFor(() => expect(automatic).toBeEnabled());
		expect(automatic).not.toBeChecked();
		await fireEvent.click(automatic);
		expect(invoke).toHaveBeenCalledWith('library_backup_set_automatic', { enabled: true, yandex: true });
	});
	it('closes settings and Drive when a catalog recording is selected', async () => {
		mockBackend({ items: [historyItem] });
		render(Page);
		const item = await screen.findByText('meeting.wav');
		const settings = screen.getByRole('button', { name: 'Настройки' });
		const drive = screen.getByRole('button', { name: 'Резервные копии' });
		await fireEvent.click(settings);
		expect(settings).toHaveAttribute('aria-pressed', 'true');
		await fireEvent.click(item);
		expect(settings).toHaveAttribute('aria-pressed', 'false');
		await fireEvent.click(drive);
		expect(drive).toHaveAttribute('aria-pressed', 'true');
		await fireEvent.click(screen.getByTestId('recording-item'));
		expect(drive).toHaveAttribute('aria-pressed', 'false');
	});
	it('loads comments independently when switching recordings', async () => {
		const other = { ...historyItem, id: 'tx-2', source_filename: 'other.wav' };
		mockBackend({ items: [historyItem, other] });
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation((command: string, ...args: unknown[]) => {
			if (command === 'load_comments') return Promise.resolve((args[0] as { id: string }).id === 'tx-1' ? 'First note' : 'Second note');
			return backend(command, ...args);
		});
		render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		await fireEvent.click(screen.getByRole('button', { name: 'Комментарии' }));
		expect(await screen.findByRole('textbox', { name: 'Note editor' })).toHaveValue('First note');
		await fireEvent.click(await screen.findByText('other.wav'));
		expect(await screen.findByRole('textbox', { name: 'Note editor' })).toHaveValue('Second note');
	});
	it('autosaves the latest comment after a pause without leaving the editor', async () => {
		mockBackend({ items: [historyItem] });
		render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		await fireEvent.click(screen.getByRole('button', { name: 'Комментарии' }));
		const editor = await screen.findByRole('textbox', { name: 'Note editor' });
		await fireEvent.input(editor, { target: { value: 'First' } });
		await fireEvent.input(editor, { target: { value: 'Latest' } });
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('save_comments', { id: historyItem.id, text: 'Latest' }), { timeout: 2000 });
		expect(invoke).not.toHaveBeenCalledWith('save_comments', { id: historyItem.id, text: 'First' });
		expect(screen.getByRole('textbox', { name: 'Note editor' })).toBe(editor);
	});
	it('persists the accessible speaker column width across remounts', async () => {
		localStorage.removeItem('gigaam-speaker-width');
		mockBackend({ items: [historyItem] });
		const view = render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		const range = await screen.findByRole('separator', { name: 'Изменить ширину колонки говорящего' });
		await fireEvent.keyDown(range, { key: 'ArrowRight' });
		expect(localStorage.getItem('gigaam-speaker-width')).toBe('130');
		view.unmount();
		render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		expect(await screen.findByRole('separator', { name: 'Изменить ширину колонки говорящего' })).toHaveAttribute('aria-valuenow', '130');
		localStorage.removeItem('gigaam-speaker-width');
	});
	it('keeps the window interactive while mixed audio is prepared', async () => {
		mockBackend({ items: [{ ...historyItem, kind: 'live' }] });
		const backend = invoke.getMockImplementation()!;
		let finish!: (path: string) => void;
		invoke.mockImplementation((command: string, ...args: unknown[]) => {
			if (command === 'session_audio_files') return Promise.resolve(['mic.wav', 'system.wav']);
			if (command === 'prepare_mixed_session_audio') return new Promise<string>((resolve) => { finish = resolve; });
			return backend(command, ...args);
		});
		render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('prepare_mixed_session_audio', { id: historyItem.id }));
		await fireEvent.click(screen.getByRole('button', { name: 'Комментарии' }));
		expect(await screen.findByRole('textbox', { name: 'Note editor' })).toBeTruthy();
		finish('mixed.wav');
	});
	it('Escape closes phrase editing without deselecting the recording', async () => {
		mockBackend({ items: [historyItem] }); render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		await fireEvent.click(await screen.findByText('Проверочный текст'));
		expect(screen.queryByRole('textbox', { name: 'Редактировать строку' })).toBeNull();
		await fireEvent.click(screen.getByRole('button', { name: 'Редактировать строку' }));
		const editor = screen.getByRole('textbox', { name: 'Редактировать строку' });
		await fireEvent.input(editor, { target: { value: 'Отменённая правка' } });
		await fireEvent.keyDown(editor, { key: 'Escape' });
		expect(screen.getByText('Проверочный текст')).toBeTruthy();
		expect(invoke).not.toHaveBeenCalledWith('update_segment_group', expect.anything());
		expect(screen.getByRole('button', { name: 'meeting.wav' })).toBeTruthy();
	});
	it('resumes a paused segment without seeking back to its start', async () => {
		mockBackend({ items: [historyItem] }); render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		const button = await screen.findByRole('button', { name: 'Слушать / пауза' });
		const audio = document.querySelector('audio')!;
		Object.defineProperty(audio, 'currentTime', { value: 1.8, writable: true, configurable: true });
		let paused = false;
		Object.defineProperty(audio, 'paused', { get: () => paused, configurable: true });
		vi.spyOn(audio, 'pause').mockImplementation(() => { paused = true; });
		const play = vi.spyOn(audio, 'play').mockResolvedValue();
		await fireEvent.click(button);
		await fireEvent.click(button);
		expect(audio.currentTime).toBe(1.8); expect(play).toHaveBeenCalled();
	});
	it('imports an opus extension from native drag and drop', async () => {
		mockBackend(); render(Page); await waitFor(() => expect(onDragDropEvent).toHaveBeenCalled());
		Object.defineProperty(document, 'elementFromPoint', { configurable: true, value: () => null });
		onDragDropEvent.mock.calls.at(-1)![0]({ payload: { type: 'drop', paths: ['C:\\audio\\sample.opus'], position: { x: 1, y: 1 } } });
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('enqueue_files', { paths: ['C:\\audio\\sample.opus'], useV4: true }));
	});
	it('highlights a grouped transcript while its audio is playing', async () => {
		mockBackend({ items: [historyItem] });
		render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		const text = await screen.findByText('Проверочный текст');
		const audio = document.querySelector('audio')!;
		Object.defineProperty(audio, 'currentTime', { value: 1.5, configurable: true });
		await fireEvent.timeUpdate(audio);
		expect(text.closest('.segment')).toHaveClass('playing');
	});
	it('opens model settings when transcription with diarization has no model', async () => {
		mockBackend({ items: [historyItem] });
		render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		await fireEvent.click(screen.getByText('Распознать с диаризацией', { selector: 'button' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Продолжить' }));
		expect(await screen.findByText('Разметка говорящих')).toBeVisible();
		expect(invoke).not.toHaveBeenCalledWith('retry_transcription', expect.anything());
	});
	it('passes a chosen speaker count without retranscribing a completed recording', async () => {
		mockBackend({ items: [historyItem] }); const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'installed_diarization_model' ? 'model.onnx' : backend(command, ...args));
		render(Page); await fireEvent.click(await screen.findByText('meeting.wav'));
		await screen.findByText('Проверочный текст');
		await fireEvent.click(screen.getByText('Распознать с диаризацией', { selector: 'button' }));
		await fireEvent.click(document.querySelector('summary[aria-label="Количество говорящих"]')!);
		await fireEvent.click(screen.getByRole('button', { name: '4', hidden: true }));
		await fireEvent.click(screen.getByRole('button', { name: 'Продолжить' }));
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('diarize_recording', { id: historyItem.id, modelPath: 'model.onnx', speakerCount: 4 }));
		expect(invoke).not.toHaveBeenCalledWith('retry_transcription', expect.anything());
	});
	it('keeps microphone and system labels alongside speaker labels', async () => {
		mockBackend({ items: [historyItem] });
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'get_segments' ? [
			{ id: 'm', index: 0, start_seconds: 0, end_seconds: 1, text: 'Привет.', source_track: 'microphone', speaker_id: 'Speaker 1' },
			{ id: 's', index: 1, start_seconds: 1, end_seconds: 2, text: 'Здравствуйте.', source_track: 'system', speaker_id: 'Speaker 2' }
		] : backend(command, ...args));
		render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		expect(await screen.findByText('Speaker 1')).toBeTruthy();
		expect(screen.getByText('Speaker 2')).toBeTruthy();
	});
	it('shows speaker labels on imported files', async () => {
		mockBackend({ items: [historyItem] });
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'get_segments' ? [
			{ id: 'a', index: 0, start_seconds: 0, end_seconds: 1, text: 'Привет.', source_track: 'file', speaker_id: 'Speaker 1' }
		] : backend(command, ...args));
		render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		expect(await screen.findByText('Speaker 1')).toBeTruthy();
	});
	it('groups phrase fragments without changing their editable segments', async () => {
		mockBackend({ items: [historyItem] });
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'get_segments' ? [
			{ id: 'a', index: 0, start_seconds: 1, end_seconds: 2, text: 'Начало фразы', source_track: 'file' },
			{ id: 'b', index: 1, start_seconds: 2, end_seconds: 3, text: 'её окончание.', source_track: 'file' },
			{ id: 'c', index: 2, start_seconds: 3, end_seconds: 4, text: 'Другая фраза.', source_track: 'file' }
		] : backend(command, ...args));
		render(Page);
		await fireEvent.click(await screen.findByText('meeting.wav'));
		await fireEvent.click(await screen.findByRole('button', { name: 'Редактировать строку' }));
		const editor = screen.getByRole('textbox', { name: 'Редактировать строку' });
		expect(editor).toHaveValue('Начало фразы её окончание. Другая фраза.');
		await fireEvent.input(editor, { target: { value: 'Исправленная фраза.' } });
		await fireEvent.blur(editor);
		await screen.findByText('Исправленная фраза.');
	});
	it('does not show one recording’s summary duration on another recording', async () => {
		const second = { ...historyItem, id: 'tx-2', source_filename: 'second.wav' };
		mockBackend({ items: [historyItem, second] }); const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => {
			if (command === 'summarize_ollama') return 'Summary';
			if (command === 'load_summary') return '';
			return backend(command, ...args);
		});
		render(Page); await fireEvent.click(await screen.findByText('meeting.wav'));
		await fireEvent.click(await screen.findByRole('button', { name: 'Саммари' }));
		await fireEvent.click(await screen.findByRole('button', { name: 'Суммаризовать' }));
		expect(await screen.findByText(/Время суммаризации/)).toBeTruthy();
		await fireEvent.click(await screen.findByText('second.wav'));
		await waitFor(() => expect(screen.queryByText(/Время суммаризации/)).toBeNull());
	});
	it('persists the prompt and sends it to the selected summary runtime', async () => {
		localStorage.removeItem('gigaam-summary-prompt');
		mockBackend({ items: [historyItem] }); const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'summarize_ollama' ? 'Summary' : backend(command, ...args));
		const first = render(Page); await fireEvent.click(await screen.findByText('meeting.wav'));
		await fireEvent.click(await screen.findByRole('button', { name: 'Саммари' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Промпт' }));
		await fireEvent.input(screen.getByLabelText('Промпт суммаризации'), { target: { value: 'Составь план' } });
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризовать' }));
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('summarize_ollama', expect.objectContaining({ prompt: 'Составь план' })));
		first.unmount(); render(Page); await fireEvent.click(await screen.findByText('meeting.wav'));
		await fireEvent.click(await screen.findByRole('button', { name: 'Саммари' })); await fireEvent.click(screen.getByRole('button', { name: 'Промпт' }));
		expect((screen.getByLabelText('Промпт суммаризации') as HTMLTextAreaElement).value).toBe('Составь план');
		localStorage.removeItem('gigaam-summary-prompt');
	});
	it('stops the summary belonging to the active recording', async () => {
		mockBackend({ items: [historyItem] }); const backend = invoke.getMockImplementation()!;
		let rejectSummary!: (error: Error) => void;
		invoke.mockImplementation((command: string, ...args: unknown[]) => {
			if (command === 'summarize_ollama') return new Promise((_resolve, reject) => { rejectSummary = reject; });
			if (command === 'cancel_summary') { rejectSummary(new Error('cancelled')); return Promise.resolve(); }
			return backend(command, ...args);
		});
		render(Page); await fireEvent.click(await screen.findByText('meeting.wav')); await fireEvent.click(await screen.findByRole('button', { name: 'Саммари' }));
		await fireEvent.click(await screen.findByRole('button', { name: 'Суммаризовать' }));
		await fireEvent.click(await screen.findByRole('button', { name: 'Стоп' }));
		expect(invoke).toHaveBeenCalledWith('cancel_summary', { id: historyItem.id });
		await waitFor(() => expect(screen.queryByRole('button', { name: 'Стоп' })).toBeNull());
	});
	it('saves cleared summary on focus loss without closing the editor', async () => {
		mockBackend({ items: [historyItem] }); const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'load_summary' ? 'Existing summary' : backend(command, ...args));
		render(Page); await fireEvent.click(await screen.findByText('meeting.wav'));
		await fireEvent.click(await screen.findByRole('button', { name: 'Саммари' }));
		const editor = await screen.findByRole('textbox', { name: 'Note editor' });
		expect(editor).toHaveValue('Existing summary');
		await fireEvent.input(editor, { target: { value: '' } });
		await fireEvent.focusOut(editor);
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('save_summary', { id: historyItem.id, text: '' }));
		expect(invoke).not.toHaveBeenCalledWith('clear_transcript', expect.anything());
		expect(screen.getByRole('textbox', { name: 'Note editor' })).toBe(editor);
	});
	it('restores a saved Ollama model without replacing it when the list loads', async () => {
		localStorage.setItem('gigaam-summary-settings', JSON.stringify({ source: 'ollama', endpoint: 'https://example.invalid/v1', model: '', ollama: 'custom:latest', gguf: '' }));
		mockBackend();
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'list_summary_models' ? ['other:latest', 'custom:latest'] : backend(command, ...args));
		render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		const picker = screen.getByLabelText('Модель Ollama');
		expect(picker.textContent).toContain('custom:latest');
		await fireEvent.click(screen.getByRole('button', { name: 'Обновить' }));
		await waitFor(() => expect(screen.getByText('other:latest')).toBeTruthy());
		expect(picker.textContent).toContain('custom:latest');
		await fireEvent.input(screen.getByPlaceholderText('Поиск модели'), { target: { value: 'other' } });
		expect(picker.textContent).toContain('custom:latest');
		localStorage.removeItem('gigaam-summary-settings');
	});
	it('saves the selected Ollama model and restores it after remount', async () => {
		localStorage.removeItem('gigaam-summary-settings');
		mockBackend(); const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'list_summary_models' ? ['model-one', 'model-two'] : backend(command, ...args));
		const first = render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Обновить' }));
		await waitFor(() => expect(screen.getByText('model-two')).toBeTruthy());
		await fireEvent.click(screen.getByLabelText('Модель Ollama'));
		const picker = within(screen.getByLabelText('Модель Ollama').closest('details')!);
		await fireEvent.input(picker.getByRole('searchbox'), { target: { value: 'two' } });
		expect(picker.queryByRole('button', { name: 'model-one' })).not.toBeInTheDocument();
		await fireEvent.click(picker.getByRole('button', { name: 'model-two' }));
		expect(JSON.parse(localStorage.getItem('gigaam-summary-settings')!).ollama).toBe('model-two');
		first.unmount(); render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		expect(screen.getByLabelText('Модель Ollama').textContent).toContain('model-two');
		localStorage.removeItem('gigaam-summary-settings');
	});
	it('preserves the saved Ollama model if refresh returns no models', async () => {
		localStorage.setItem('gigaam-summary-settings', JSON.stringify({ source: 'ollama', endpoint: 'https://example.invalid/v1', model: '', ollama: 'saved:latest', gguf: '' }));
		mockBackend(); const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'list_summary_models' ? [] : backend(command, ...args));
		render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Обновить' }));
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('list_summary_models'));
		expect(screen.getByLabelText('Модель Ollama').textContent).toContain('saved:latest');
	});
	it('autosaves API settings without storing an uncommitted secret', async () => {
		localStorage.setItem('gigaam-summary-settings', JSON.stringify({ source: 'api', endpoint: 'https://example.invalid/v1', model: 'saved-model', ollama: 'local-model', gguf: 'local.gguf' }));
		mockBackend(); render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		const endpoint = screen.getByLabelText('API URL') as HTMLInputElement;
		expect(endpoint.value).toBe('https://example.invalid/v1');
		await fireEvent.change(endpoint, { target: { value: 'https://changed.invalid/v1' } });
		await fireEvent.input(screen.getByLabelText('API key'), { target: { value: 'example-secret-value' } });
		await fireEvent.click(screen.getByRole('button', { name: 'Настройки' }));
		expect(localStorage.getItem('gigaam-summary-settings')).not.toContain('example-secret-value');
		await fireEvent.click(screen.getByRole('button', { name: 'Настройки' }));
		expect((screen.getByLabelText('API URL') as HTMLInputElement).value).toBe('https://changed.invalid/v1');
		localStorage.removeItem('gigaam-summary-settings');
	});
	it('saves a selected GGUF path and restores it after remount', async () => {
		mockBackend(); open.mockResolvedValueOnce('C:\\models\\example.gguf');
		const first = render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		await fireEvent.click(screen.getByLabelText('Источник суммаризации')); await fireEvent.click(screen.getByText('GGUF · local'));
		await fireEvent.click(screen.getByRole('button', { name: 'Выбрать' }));
		await waitFor(() => expect((screen.getByLabelText('Файл модели') as HTMLInputElement).value).toBe('C:\\models\\example.gguf'));
		first.unmount(); render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		expect((screen.getByLabelText('Файл модели') as HTMLInputElement).value).toBe('C:\\models\\example.gguf');
	});
	it('keeps the new GGUF model when settings are closed', async () => {
		localStorage.setItem('gigaam-summary-settings', JSON.stringify({ source: 'gguf', endpoint: 'https://example.invalid/v1', model: '', ollama: 'local-model', gguf: 'C:\\models\\original.gguf' }));
		mockBackend(); open.mockResolvedValueOnce('C:\\models\\replacement.gguf'); render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Выбрать' }));
		await waitFor(() => expect((screen.getByLabelText('Файл модели') as HTMLInputElement).value).toBe('C:\\models\\replacement.gguf'));
		await fireEvent.click(screen.getByRole('button', { name: 'Настройки' }));
		expect(JSON.parse(localStorage.getItem('gigaam-summary-settings')!).gguf).toBe('C:\\models\\replacement.gguf');
		await fireEvent.click(screen.getByRole('button', { name: 'Настройки' }));
		expect((screen.getByLabelText('Файл модели') as HTMLInputElement).value).toBe('C:\\models\\replacement.gguf');
	});
	it('keeps the settings dialog open when credential storage fails', async () => {
		localStorage.setItem('gigaam-summary-settings', JSON.stringify({ source: 'api', endpoint: 'https://example.invalid/v1', model: 'saved-model', ollama: 'local', gguf: '' }));
		mockBackend(); const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => { if (command === 'set_summary_api_key') throw new Error('store unavailable'); return backend(command, ...args); });
		render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		await fireEvent.change(screen.getByLabelText('API key'), { target: { value: 'test-key' } });
		await waitFor(() => expect(screen.getByText('Не удалось сохранить настройки')).toBeTruthy());
		expect(screen.getByLabelText('API key')).toBeTruthy();
		expect(localStorage.getItem('gigaam-summary-settings')).not.toContain('test-key');
	});
	it('saves an API model without persisting its key in browser storage', async () => {
		mockBackend();
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'list_summary_api_models' ? ['demo-model'] : backend(command, ...args));
		const first = render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		await fireEvent.click(screen.getByLabelText('Источник суммаризации')); await fireEvent.click(screen.getByText('OpenAI-compatible API'));
		await fireEvent.change(screen.getByLabelText('API URL'), { target: { value: 'https://example.invalid/v1' } });
		await fireEvent.change(screen.getByLabelText('API key'), { target: { value: 'test-secret' } });
		await fireEvent.click(screen.getByRole('button', { name: 'Проверить подключение и получить модели' }));
		await waitFor(() => expect(screen.getByText('demo-model')).toBeTruthy());
		await fireEvent.click(screen.getByLabelText('Модель API')); await fireEvent.click(screen.getByRole('button', { name: 'demo-model', hidden: true }));
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('set_summary_api_key', { key: 'test-secret', endpoint: 'https://example.invalid/v1' }));
		expect(localStorage.getItem('gigaam-summary-settings')).not.toContain('test-secret');
		first.unmount(); render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		expect((screen.getByLabelText('API URL') as HTMLInputElement).value).toBe('https://example.invalid/v1');
		expect(screen.getByLabelText('Модель API').textContent).toContain('demo-model');
	});
	it('filters API models without changing the selected model', async () => {
		localStorage.setItem('gigaam-summary-settings', JSON.stringify({ source: 'api', endpoint: 'https://example.invalid/v1', model: 'model-a', ollama: 'local', gguf: '' }));
		mockBackend();
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'list_summary_api_models' ? ['model-a', 'model-b'] : backend(command, ...args));
		render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Проверить подключение и получить модели' }));
		await waitFor(() => expect(screen.getByText('model-b')).toBeTruthy());
		await fireEvent.input(screen.getByPlaceholderText('Поиск модели'), { target: { value: 'model-b' } });
		expect(screen.getByLabelText('Модель API').textContent).toContain('model-a');
	});
	it('does not replace a saved API model missing from a refreshed list', async () => {
		localStorage.setItem('gigaam-summary-settings', JSON.stringify({ source: 'api', endpoint: 'https://example.invalid/v1', model: 'previous-model', ollama: 'local', gguf: '' }));
		mockBackend(); const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'list_summary_api_models' ? ['another-model'] : backend(command, ...args));
		render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Проверить подключение и получить модели' }));
		await waitFor(() => expect(screen.getByText('another-model')).toBeTruthy());
		expect(screen.getByLabelText('Модель API').textContent).toContain('previous-model');
	});
	it('ignores a late API model response after settings are cancelled', async () => {
		localStorage.setItem('gigaam-summary-settings', JSON.stringify({ source: 'api', endpoint: 'https://example.invalid/v1', model: 'saved-model', ollama: 'local', gguf: '' }));
		mockBackend(); const backend = invoke.getMockImplementation()!;
		let resolveModels!: (models: string[]) => void;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => command === 'list_summary_api_models' ? new Promise<string[]>((resolve) => { resolveModels = resolve; }) : backend(command, ...args));
		render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Настройки' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Суммаризация' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Проверить подключение и получить модели' }));
		await fireEvent.click(screen.getByRole('button', { name: 'Настройки' }));
		resolveModels(['late-model']);
		await fireEvent.click(screen.getByRole('button', { name: 'Настройки' }));
		expect(screen.queryByText('late-model')).toBeNull();
		expect(screen.getByLabelText('Модель API').textContent).toContain('saved-model');
	});
	it('shows library backup progress next to the existing recording tree', async () => {
		mockBackend({ items: [historyItem] });
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation(async (command: string, ...args: unknown[]) => {
			if (command === 'google_drive_connected') return true;
			if (command === 'library_backup_status') return {
				automatic: true, running: true, last_success_ms: null, error: null,
				progress: { operation: 'upload', current: 'imports/tx-1.wav', total: 4194306, done: 2097152, files: { 'imports/tx-1.wav': [2097152, 4194305] } }
			};
			return backend(command, ...args);
		});
		render(Page);
		const tree = await screen.findByRole('tree');
		await fireEvent.click(screen.getByRole('button', { name: 'Резервные копии' }));
		const file = await screen.findByRole('progressbar', { name: 'meeting.wav · tx-1.wav' });
		expect(tree).toContainElement(file);
		expect(file).toHaveAttribute('value', '2097152');
		expect(file.parentElement).toHaveTextContent('49% · 2 / 4 МиБ');
		expect(screen.getByRole('progressbar', { name: 'Общий прогресс' }).parentElement).toHaveTextContent('49% · 2 / 4 МиБ');
		expect(invoke).not.toHaveBeenCalledWith('google_drive_tree');
		const driveTabs = within(screen.getByRole('group', { name: 'Резервные копии' }));
		await fireEvent.click(driveTabs.getByRole('button', { name: 'Настройки' }));
		expect(screen.getByRole('button', { name: 'Сохранить сейчас' })).toBeVisible();
		expect(screen.queryByRole('progressbar')).toBeNull();
		await fireEvent.click(driveTabs.getByRole('button', { name: 'Прогресс' }));
		expect(screen.queryByRole('button', { name: 'Сохранить сейчас' })).toBeNull();
		expect(screen.getByRole('tree')).toBe(tree);
		await fireEvent.click(screen.getByRole('button', { name: 'Резервные копии' }));
		expect(screen.getByRole('tree')).toBe(tree);
	});

	it('shows the first-run model download and invokes the downloader', async () => {
		mockBackend({ installed: false });
		render(Page);

		const download = await screen.findByRole('button', { name: 'Загрузить' });
		expect(screen.getByText('Требуется модель распознавания')).toBeInTheDocument();
		await waitFor(() => expect(screen.getByText('GigaAM v4 · 217 MiB')).toBeInTheDocument());
		await fireEvent.click(download);
		expect(invoke).toHaveBeenCalledWith('download_v4_model');
	});

	it('switches the visible UI language', async () => {
		render(Page);
		await screen.findByPlaceholderText('Поиск');

		await fireEvent.click(screen.getByLabelText('Язык'));
		await fireEvent.click(screen.getByRole('button', { name: 'EN English' }));
		expect(screen.getByRole('tree', { name: 'Recordings and folders' })).toBeInTheDocument();
		expect(screen.getByPlaceholderText('Search')).toBeInTheDocument();
	});

	it('creates a folder through the desktop organization contract', async () => {
		render(Page);
		await screen.findByPlaceholderText('Поиск');
		await fireEvent.click(screen.getByRole('button', { name: 'Создать папку' }));
		await fireEvent.input(screen.getByRole('textbox', { name: 'Название папки' }), { target: { value: 'Folder' } });
		await fireEvent.click(screen.getByRole('button', { name: /^Создать$/ }));
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('save_organization', {
			nodes: [expect.objectContaining({ kind: 'folder', name: 'Folder', parent_id: null })], previous: []
		}));
		expect(await screen.findByRole('button', { name: '📁 Folder' })).toBeInTheDocument();
		await fireEvent.click(screen.getByRole('button', { name: 'Создать папку' }));
		await fireEvent.input(screen.getByRole('textbox', { name: 'Название папки' }), { target: { value: 'New folder' } });
		await fireEvent.click(screen.getByRole('button', { name: /^Создать$/ }));
		await screen.findByRole('button', { name: '📁 New folder' });
		expect(screen.getAllByRole('treeitem')[0]).toHaveTextContent('New folder');
	});

	it('browser shell loads history without invoking Desktop IPC', async () => {
		Reflect.deleteProperty(window, '__TAURI_INTERNALS__');
		const metadata = vi.spyOn(browserStorage, 'listBrowserMetadata').mockResolvedValue([]);
		const organization = vi.spyOn(browserStorage, 'loadBrowserOrganization').mockResolvedValue([]);
		try {
			render(Page);
			await screen.findByTestId('web-mode-banner');
			await waitFor(() => expect(metadata).toHaveBeenCalled());
			expect(invoke).not.toHaveBeenCalled();
		} finally { cleanup(); metadata.mockRestore(); organization.mockRestore(); }
	});

	it('renders history and loads a selected transcript', async () => {
		mockBackend({ items: [historyItem] });
		render(Page);

		await fireEvent.click(await screen.findByText('meeting.wav'));
		expect(await screen.findByText('Проверочный текст')).toBeInTheDocument();
		expect(invoke).toHaveBeenCalledWith('get_segments', { id: 'tx-1' });
	});

	it('renames a recording by double click in the tree', async () => {
		mockBackend({ items: [historyItem] });
		render(Page);
		await screen.findByText('meeting.wav');
		await fireEvent.dblClick(screen.getByTestId('recording-item'));
		await waitFor(() => expect(document.querySelector('input[data-place="list"]')).not.toBeNull());
	});

	it('passes explicitly selected Ogg format to native recording', async () => {
		mockBackend({ installed: true });
		render(Page);
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('model_status'));
		await fireEvent.click(await screen.findByRole('button', { name: /^Записать$/ }));
		await fireEvent.click(screen.getByLabelText('Формат записи')); await fireEvent.click(screen.getByRole('button', { name: 'Ogg/Opus · 48 kbit/s', hidden: true }));
		await fireEvent.click(screen.getByRole('button', { name: /●\s*Запись/ }));
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('start_live', expect.objectContaining({ archiveFormat: 'ogg' })));
	});

	it('keeps a saved lossless preference instead of replacing it with compact default', async () => {
		localStorage.setItem('gigaam.archive-format', 'flac');
		mockBackend({ installed: true });
		try {
			render(Page);
			await fireEvent.click(await screen.findByRole('button', { name: /^Записать$/ }));
			expect(screen.getByLabelText('Формат записи').textContent).toContain('FLAC');
		} finally { localStorage.removeItem('gigaam.archive-format'); }
	});

	it('exports the selected transcript using the extension chosen in the save dialog', async () => {
		mockBackend({ items: [historyItem] });
		save.mockResolvedValue('C:\\exports\\meeting.srt');
		render(Page);

		await fireEvent.click(await screen.findByText('meeting.wav'));
		await screen.findByText('Проверочный текст');
		await fireEvent.click(screen.getByText('Экспорт', { selector: 'summary' }));
        await fireEvent.click(screen.getByRole('button', { name: 'В файл' }));
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('save_export', {
			id: 'tx-1',
			format: 'srt',
			path: 'C:\\exports\\meeting.srt'
		}));
	});

	it('imports selected media through the Tauri commands', async () => {
		open.mockResolvedValue('C:\\audio\\sample.wav');
		render(Page);
		const add = await screen.findByRole('button', { name: 'Открыть', hidden: false });
		await waitFor(() => expect(add).toBeEnabled());

		await fireEvent.click(add);
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('enqueue_files', { paths: ['C:\\audio\\sample.wav'], useV4: true }));
		expect(open).toHaveBeenCalledWith(expect.objectContaining({ multiple: true, directory: false }));
	});
	it('accepts a native dropped media file even when the model is not installed', async () => {
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation((command: string, ...args: unknown[]) => command === 'v4_model_status' ? Promise.resolve({ installed: false, downloading: false, downloaded_bytes: 0, total_bytes: 0 }) : backend(command, ...args));
		render(Page);
		await waitFor(() => expect(onDragDropEvent).toHaveBeenCalled());
		const handler = onDragDropEvent.mock.calls.at(-1)![0];
		Object.defineProperty(document, 'elementFromPoint', { configurable: true, value: () => null });
		handler({ payload: { type: 'drop', paths: ['C:\\audio\\sample.wav'], position: { x: 1, y: 1 } } });
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('enqueue_files', { paths: ['C:\\audio\\sample.wav'], useV4: true }));
	});

	it('starts live recording with the chosen source and archive format', async () => {
		render(Page);
		await waitFor(() => expect(screen.queryByText('Требуется модель распознавания')).not.toBeInTheDocument());
		await fireEvent.click(await screen.findByRole('button', { name: 'Записать' }));
		await screen.findByText('Тип источника');

		await fireEvent.click(screen.getByRole('button', { name: '●Запись' }));
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('start_live', expect.objectContaining({
			source: 'system_and_microphone',
			microphone: 'Test microphone',
			archiveFormat: 'ogg',
			micGain: 1
		})));
	});
	it('updates microphone gain while recording', async () => {
		render(Page);
		await fireEvent.click(await screen.findByRole('button', { name: 'Записать' }));
		await fireEvent.click(await screen.findByRole('button', { name: '●Запись' }));
		const gain = screen.getByRole('slider', { name: 'Усиление микрофона' });
		await fireEvent.input(gain, { target: { value: '2' } });
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('set_mic_gain', { micGain: 2 }));
	});

	it('keeps the UI responsive while stop acknowledgement is pending', async () => {
		let resolveStop!: () => void;
		let stopping = false;
		const backend = invoke.getMockImplementation()!;
		invoke.mockImplementation((command: string, ...args: unknown[]) => {
			if (command === 'start_live') return Promise.resolve({ started_ms: Date.now() });
			if (command === 'live_status') return Promise.resolve({ microphone_level: 0, system_level: 0, model_ready: true, paused: false });
			if (command === 'stop_live') { stopping = true; return new Promise<void>((resolve) => { resolveStop = resolve; }); }
			if (command === 'live_finalizing') return Promise.resolve(stopping);
			return backend(command, ...args);
		});
		render(Page);
		await waitFor(() => expect(screen.queryByText('Требуется модель распознавания')).not.toBeInTheDocument());
		await fireEvent.click(await screen.findByRole('button', { name: 'Записать' }));
		await fireEvent.click(screen.getByRole('button', { name: '●Запись' }));
		const stop = await screen.findByRole('button', { name: /Стоп/ });
		await waitFor(() => expect(stop).toBeEnabled());
		await fireEvent.click(stop);
		await waitFor(() => expect(invoke).toHaveBeenCalledWith('stop_live'));
		expect(stop).toBeDisabled();
		// A pending native acknowledgement must not freeze unrelated UI controls.
		await fireEvent.click(screen.getByLabelText('Язык'));
		await fireEvent.click(screen.getByRole('button', { name: 'EN English' }));
		expect(screen.getByLabelText('Language').textContent).toBe('EN');
		resolveStop();
	});
});
