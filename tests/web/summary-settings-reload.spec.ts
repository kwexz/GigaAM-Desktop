import { expect, test } from '@playwright/test';

test('settings replace the details pane and persist edits without a save button', async ({ page }) => {
	await page.goto('/');
	const settings = page.getByRole('button', { name: 'Настройки' });
	await settings.click();
	await expect(settings).toHaveAttribute('aria-pressed', 'true');
	const pane = page.getByRole('main', { name: 'Настройки' });
	const phrases = pane.getByRole('checkbox', { name: 'Объединять фрагменты фраз' });
	await phrases.uncheck();
	await settings.click();
	await expect(pane).toHaveCount(0);
	await expect(settings).toHaveAttribute('aria-pressed', 'false');
	await page.reload();
	await settings.click();
	await expect(phrases).not.toBeChecked();
});

test('saved summary settings survive an actual page reload', async ({ page }) => {
	await page.goto('/');
	await page.evaluate(() => localStorage.setItem('gigaam-summary-settings', JSON.stringify({
		source: 'ollama', endpoint: 'https://example.invalid/v1', model: 'api-model', ollama: 'saved-local-model', gguf: 'example.gguf'
	})));
	await page.reload();
	await page.getByRole('button', { name: /Настройки|Settings/ }).click();
	await page.getByRole('button', { name: /Суммаризация|Summarization/ }).click();
	await expect(page.locator('summary[aria-label="Модель Ollama"]')).toContainText('saved-local-model');
	await page.reload();
	await page.getByRole('button', { name: /Настройки|Settings/ }).click();
	await page.getByRole('button', { name: /Суммаризация|Summarization/ }).click();
	await expect(page.locator('summary[aria-label="Модель Ollama"]')).toContainText('saved-local-model');
});

test('API selection survives reload and does not require a stored browser key', async ({ page }) => {
	await page.goto('/');
	await page.evaluate(() => localStorage.setItem('gigaam-summary-settings', JSON.stringify({ source: 'api', endpoint: 'https://example.invalid/v1', model: 'saved-api-model', ollama: 'local', gguf: 'example.gguf' })));
	await page.reload();
	await page.getByRole('button', { name: /Настройки|Settings/ }).click();
	await page.getByRole('button', { name: /Суммаризация|Summarization/ }).click();
	await expect(page.getByLabel('API URL')).toHaveValue('https://example.invalid/v1');
	await expect(page.locator('summary[aria-label="Модель API"]')).toContainText('saved-api-model');
	await expect(page.getByLabel('API key')).toHaveValue('');
});

test('GGUF selection survives a page reload', async ({ page }) => {
	await page.goto('/');
	await page.evaluate(() => localStorage.setItem('gigaam-summary-settings', JSON.stringify({ source: 'gguf', endpoint: 'https://example.invalid/v1', model: '', ollama: 'local', gguf: 'example.gguf' })));
	await page.reload();
	await page.getByRole('button', { name: /Настройки|Settings/ }).click();
	await page.getByRole('button', { name: /Суммаризация|Summarization/ }).click();
	await expect(page.getByLabel(/Файл модели|Model file/)).toHaveValue('example.gguf');
});
