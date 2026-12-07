// Plan F7: the scan health report copies as markdown for a bug report.
import { describe, it, expect } from 'vitest';
import { scanHealthMarkdown } from '@/pages/debug/ScanHealthSection';

describe('scanHealthMarkdown', () => {
  it('lists counts, checks and new cards, with masked digits only', () => {
    const md = scanHealthMarkdown({
      since: '2026-12-01 10:00:00',
      last_scan: 'Scan completed: 233 emails checked',
      skipped: [{ label: 'content: gate2_reject_Otp', count: 2 }],
      review_reasons: [],
      duplicate_references: 2,
      unpaired_transfers: 1,
      new_instruments: [
        { issuer_name: 'HDFC', instrument_type: 'bank_account', masked_identifier: '6969' },
      ],
      flagged_templates: [{ label: 'HDFC Bank (built-in)', count: 1 }],
    });
    expect(md).toContain('Since: 2026-12-01 10:00:00');
    expect(md).toContain('- content: gate2_reject_Otp: 2');
    expect(md).toContain('## New review entries\n- none');
    expect(md).toContain('- Transactions sharing a reference: 2');
    expect(md).toContain('- Templates stopped by a disagreement: 1');
    expect(md).toContain('- HDFC bank account 6969');
  });
});
