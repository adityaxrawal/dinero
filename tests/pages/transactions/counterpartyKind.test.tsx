import { describe, it, expect, vi } from 'vitest';
import { render, screen } from '@testing-library/react';
import TransactionRow from '@/pages/transactions/TransactionRow';
import FilterChips from '@/pages/transactions/FilterChips';

const base = {
  id: 't1',
  merchant: 'PRIYA SHARMA',
  amount: 350,
  direction: 'debit',
  currency: 'INR',
};

function row(extra: Record<string, unknown>) {
  return render(
    <TransactionRow
      tx={{ ...base, ...extra }}
      isSelected={false}
      categoryName="Transfers"
      instrumentName="HDFC 7788"
      onSelect={() => {}}
    />
  );
}

describe('counterparty kind in the feed (plan F3)', () => {
  it('tags a payment to a person', () => {
    row({ counterparty_kind: 'person' });
    expect(screen.getByText(/Transfers • Person • HDFC 7788/)).toBeInTheDocument();
  });

  it('marks an own-account move as an internal transfer, new and legacy rows alike', () => {
    row({ counterparty_kind: 'own_account', channel: 'imps' });
    expect(screen.getByText('INTERNAL TRANSFER')).toBeInTheDocument();
  });

  it('still marks a legacy internal_transfer channel', () => {
    row({ channel: 'internal_transfer' });
    expect(screen.getByText('INTERNAL TRANSFER')).toBeInTheDocument();
  });

  it('offers a "Paid to" filter chip (D12)', () => {
    render(
      <FilterChips
        instrumentId={undefined}
        onInstrumentChange={vi.fn()}
        categoryId={undefined}
        onCategoryChange={vi.fn()}
        paidTo="person"
        onPaidToChange={vi.fn()}
        instruments={[]}
        categories={[]}
        activeFilterCount={1}
        onReset={vi.fn()}
      />
    );
    expect(screen.getByRole('combobox', { name: 'Paid to' })).toHaveTextContent('People');
  });
});
