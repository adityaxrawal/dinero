// Gap F7: while the mailbox is still being listed the total is a running
// count, so it must not be shown as "processed / total".
import { describe, it, expect } from 'vitest';
import { render, screen } from '@testing-library/react';
import ScanStatusLine from '@/pages/settings/ScanStatusLine';
import type { ScanProgressPayload } from '@/lib/ipc';

const progress = (over: Partial<ScanProgressPayload>): ScanProgressPayload => ({
  account_id: 'a',
  processed: 0,
  total: 0,
  transactions_found: 0,
  statements_found: 0,
  mandate_events_found: 0,
  non_financial: 0,
  errors: 0,
  pending_enrichment: 0,
  sent_to_review: 0,
  ...over,
});

describe('ScanStatusLine', () => {
  it('says emails are still being found while the mailbox is listed', () => {
    render(
      <ScanStatusLine
        scanStatus="running"
        scanProgress={progress({ total: 396, searching: true })}
      />
    );
    expect(screen.getByText(/Finding emails… 396 so far/)).toBeInTheDocument();
    expect(screen.queryByText(/0 \/ 396/)).toBeNull();
  });

  it('shows processed of total once the list is fixed', () => {
    render(
      <ScanStatusLine
        scanStatus="running"
        scanProgress={progress({ processed: 12, total: 723, searching: false })}
      />
    );
    expect(screen.getByText(/\(12 \/ 723\)/)).toBeInTheDocument();
  });
});
