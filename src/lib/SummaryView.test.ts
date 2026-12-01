import { render, screen } from '@testing-library/svelte';
import { describe, expect, it } from 'vitest';
import SummaryView from './SummaryView.svelte';

describe('summary view', () => {
	it('renders persisted raster data images without exposing base64 as text', () => {
		render(SummaryView, { text: 'Before\n![diagram](data:image/png;base64,AA==)\nAfter' });
		expect(screen.getByRole('img', { name: 'diagram' }).getAttribute('src')).toBe('data:image/png;base64,AA==');
		expect(document.body.textContent).not.toContain('base64');
	});
	it('does not execute embedded HTML or render SVG data as an image', () => {
		const { container } = render(SummaryView, { text: '<img src=x onerror=alert(1)>\n![bad](data:image/svg+xml;base64,PHN2Zz4=)' });
		expect(container.querySelector('img')).toBeNull();
		expect(container.textContent).toContain('<img src=x onerror=alert(1)>');
	});
	it('renders images embedded in a paragraph or list without base64 text', () => {
		const { container } = render(SummaryView, { text: 'Before ![one](data:image/png;base64,AA==) after\n- ![two](data:image/jpeg;base64,AA==) caption' });
		expect(container.querySelectorAll('img')).toHaveLength(2);
		expect(container.textContent).not.toContain('base64');
	});
});
