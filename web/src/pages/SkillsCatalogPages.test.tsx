import { fireEvent, render, screen } from '@testing-library/react';
import { http, HttpResponse } from 'msw';
import { setupServer } from 'msw/node';
import { afterAll, beforeAll, expect, it } from 'vitest';
import Skills from './config/Skills';
import SkillsCatalog from './ops/SkillsCatalog';

function entry(id: string, tools?: string[]) {
  return {
    id, name: id, description: '', tags: [],
    selector: { subpath: id },
    source: { kind: 'local', url: '.', ref: '', checksum: null },
    ...(tools && { tools }),
  };
}

const server = setupServer(
  http.get('*/api/v1/config', () => HttpResponse.json({ selectedSkills: [] })),
  http.get('*/api/v1/catalog/mcp/available', () => HttpResponse.json({ mcp: [] })),
  http.get('*/api/v1/catalog/skills/status', () => HttpResponse.json({ skills: [], warnings: [] })),
  http.get('*/api/v1/catalog/skills/installed', () => HttpResponse.json({ skills: [], version: 1 })),
  http.get('*/api/v1/catalog/skills/available', () => HttpResponse.json({ skills: [
    entry('project-skill'), entry('any-tool', []), entry('only-a', ['tool-a']), entry('only-b', ['tool-b']),
  ] })),
);

beforeAll(() => server.listen({ onUnhandledRequest: 'error' }));
afterAll(() => server.close());

it.each([['Configuration', Skills], ['Operations', SkillsCatalog]] as const)('%s renders unrestricted skills and preserves tool restrictions', async (_name, Page) => {
  render(<Page />);
  const filter = await screen.findByRole('combobox', { name: 'Filter by tool' });
  fireEvent.change(filter, { target: { value: 'tool-a' } });
  for (const id of ['project-skill', 'any-tool', 'only-a']) {
    expect(screen.getAllByText(id).length).toBeGreaterThan(0);
  }
  expect(screen.queryByText('only-b')).not.toBeInTheDocument();
});
