// Whether a statement draft proves itself (statement parser audit P-12/P-14/P-21).
import { describe, it, expect } from 'vitest';
import { render, screen } from '@testing-library/react';
import VerificationSummary from '@/components/statements/review/VerificationSummary';
import { verifyDraft } from '@/components/statements/review/verifyDraft';
import type { DraftRow } from '@/lib/ipc';

function row(
  amount_minor: number,
  direction: 'debit' | 'credit',
  proof: NonNullable<DraftRow['proof']> = 'balance'
): DraftRow {
  return {
    transaction_date: '2026-09-01',
    merchant_raw: 'X',
    amount_minor,
    currency: 'INR',
    direction,
    reference_id: null,
    row_index: 0,
    llm_extracted: false,
    proof,
  };
}

const base = {
  instrumentType: 'bank_account',
  opening: 1_000_000,
  closing: 1_050_000,
  missingPages: 0,
  missedLines: 0,
};

describe('verifyDraft', () => {
  it('is verified when the rows add up and every row is proved', () => {
    const v = verifyDraft({
      ...base,
      rows: [row(50_000, 'debit'), row(100_000, 'credit')],
    });
    expect(v.gap).toBe(0);
    expect(v.verified).toBe(true);
    expect(v.byBalance).toBe(2);
  });

  it('reconciles a card against its total due: previous + debits − credits', () => {
    const v = verifyDraft({
      ...base,
      instrumentType: 'credit_card',
      opening: 100_000,
      closing: 130_000,
      rows: [row(50_000, 'debit', 'marker'), row(20_000, 'credit', 'marker')],
    });
    expect(v.gap).toBe(0);
    expect(v.verified).toBe(true);
  });

  it('is not verified with an unproven row, even when it adds up', () => {
    const v = verifyDraft({
      ...base,
      rows: [row(50_000, 'debit', 'unproven'), row(100_000, 'credit')],
    });
    expect(v.gap).toBe(0);
    expect(v.unproven).toBe(1);
    expect(v.verified).toBe(false);
  });

  it('has no gap without an opening or closing figure', () => {
    expect(verifyDraft({ ...base, opening: null, rows: [] }).gap).toBeNull();
    expect(verifyDraft({ ...base, closing: null, rows: [] }).gap).toBeNull();
  });
});

describe('VerificationSummary', () => {
  it('says a statement that proves itself is verified, with the row count', () => {
    render(<VerificationSummary {...base} rows={[row(50_000, 'debit'), row(100_000, 'credit')]} />);
    expect(screen.getByText('Verified: adds up to the closing balance')).toBeInTheDocument();
    expect(screen.getByText('2 of 2 rows proved by the running balance')).toBeInTheDocument();
  });

  it('names each gap when the statement needs a look', () => {
    render(
      <VerificationSummary
        {...base}
        closing={1_052_192}
        missingPages={1}
        missedLines={2}
        rows={[row(50_000, 'debit', 'unproven'), row(100_000, 'credit')]}
      />
    );
    expect(screen.getByText('Needs a look')).toBeInTheDocument();
    expect(screen.getByText(/₹21\.92 short of the closing balance/)).toBeInTheDocument();
    expect(screen.getByText(/1 row unproven/)).toBeInTheDocument();
    expect(screen.getByText(/1 page couldn't be read/)).toBeInTheDocument();
    expect(screen.getByText(/2 lines weren't read/)).toBeInTheDocument();
  });

  it('says when the total cannot be checked', () => {
    render(<VerificationSummary {...base} opening={null} rows={[row(50_000, 'debit')]} />);
    expect(screen.getByText(/opening balance wasn't found/)).toBeInTheDocument();
  });

  it('uses card wording for a card statement', () => {
    render(
      <VerificationSummary
        {...base}
        instrumentType="credit_card"
        opening={100_000}
        closing={140_000}
        rows={[row(50_000, 'debit', 'marker')]}
      />
    );
    expect(screen.getByText(/₹100\.00 over the total due/)).toBeInTheDocument();
  });
});
