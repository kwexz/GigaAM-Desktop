import { fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import LibraryBackupPanel from './LibraryBackupPanel.svelte';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

it('requires separate confirmation before applying a verified restore', async () => {
	const ipc = vi.mocked(invoke);
	ipc.mockImplementation(async (command) => {
		if (command === 'library_backup_status') return { automatic: false, running: false, last_success_ms: null, error: null };
		if (command === 'library_backup_prepare_restore') return 'staging-id';
	});
	render(LibraryBackupPanel, { connected: true, locale: 'en' });
	await fireEvent.click(screen.getByRole('button', { name: 'Prepare restore' }));
	const confirm = await screen.findByRole('button', { name: 'Restore everything' });
	expect(ipc).not.toHaveBeenCalledWith('library_backup_apply_restore', expect.anything());
	await waitFor(() => expect(confirm.hasAttribute('disabled')).toBe(false));
	await fireEvent.click(confirm);
	expect(ipc).toHaveBeenCalledWith('library_backup_apply_restore', { id: 'staging-id' });
});
