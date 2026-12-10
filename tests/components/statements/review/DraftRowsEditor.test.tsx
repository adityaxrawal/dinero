// A row whose direction nothing on the statement proved is flagged (parser audit P-12).
import { describe, it, expect } from 'vitest';
import { render, screen } from '@testing-library/react';
import DraftRowsEditor from '@/components/statements/review/DraftRowsEditor';
import type { DraftRow } from '@/lib/ipc';

const row = (proof: NonNullable<DraftRow['proof']>): DraftRow => ({
  transaction_date: '2026-09-01',
  merchant_raw: 'SWIGGY',
  amount_minor: 45_000,
  currency: 'INR',
  direction: 'debit',
  reference_id: null,
  row_index: 0,
  llm_extracted: false,
  proof,
});

describe('DraftRowsEditor', () => {
  it('flags only the rows whose direction is unproven', () => {
    render(
      <DraftRowsEditor
        rows={[row('unproven'), row('balance')]}
        onUpdateRow={() => {}}
        onAddRow={() => {}}
        onRemoveRow={() => {}}
      />
    );
    expect(
      screen.getByRole('combobox', {
        name: 'Row 1 direction, unproven: check against the PDF',
      })
    ).toBeInTheDocument();
    expect(screen.getByRole('combobox', { name: 'Row 2 direction' })).toBeInTheDocument();
  });
});
