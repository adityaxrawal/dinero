import { describe, it, expect } from 'vitest';
import {
  counterpartyHeading,
  counterpartyRowTag,
  COUNTERPARTY_KIND_OPTIONS,
  PAID_TO_OPTIONS,
  transferNote,
} from '@/lib/counterparty';

describe('counterparty labels (plan F3)', () => {
  it('names a person by direction and a business as a merchant', () => {
    expect(counterpartyHeading('person', 'debit')).toBe('Paid to');
    expect(counterpartyHeading('person', 'credit')).toBe('Received from');
    expect(counterpartyHeading('merchant', 'debit')).toBe('Merchant');
    expect(counterpartyHeading('own_account', 'debit')).toBe('Transfer between your accounts');
    expect(counterpartyHeading(null, 'credit')).toBe('From');
    expect(counterpartyHeading('unknown', 'debit')).toBe('To');
  });

  it('tags only rows whose kind is not obvious from the merchant name', () => {
    expect(counterpartyRowTag('person')).toBe('Person');
    expect(counterpartyRowTag('merchant')).toBeNull();
    expect(counterpartyRowTag(undefined)).toBeNull();
  });

  it('offers every backend kind and every filter group', () => {
    expect(COUNTERPARTY_KIND_OPTIONS.map((o) => o.id)).toEqual([
      'merchant',
      'person',
      'own_account',
      'bank',
      'government',
      'employer',
      'unknown',
    ]);
    expect(PAID_TO_OPTIONS.map((o) => o.id)).toEqual([
      'merchant',
      'person',
      'own_account',
      'bank_tax',
      'employer',
      'unknown',
    ]);
  });
});

describe('transfer note (plan F4)', () => {
  const leg = { transaction_id: 't2', instrument_label: 'Slice 5544' };
  it('names the account on the other side of a linked transfer', () => {
    expect(transferNote('own_account', 'debit', leg)).toBe('Went to your Slice 5544');
    expect(transferNote('own_account', 'credit', leg)).toBe('Came from your Slice 5544');
  });
  it('says when the other side has not arrived yet', () => {
    expect(transferNote('own_account', 'debit', null)).toBe('Other side not found yet');
  });
  it('says nothing for other kinds', () => {
    expect(transferNote('person', 'debit', leg)).toBeNull();
  });
});
