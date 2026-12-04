import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { BlockedSummary } from './BlockedSummary';

describe('BlockedSummary', () => {
  it('distinguishes a root cause from affected dependents and external waits', () => {
    render(<BlockedSummary breakdown={{ roots: 1, external_waits: 1, dependents: 5 }} />);
    expect(screen.getByTestId('blocked-breakdown')).toHaveTextContent('1 root block(s), 1 external wait(s), 5 dependent task(s)');
    expect(screen.queryByText(/failure/i)).not.toBeInTheDocument();
  });
});
