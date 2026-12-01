import { describe, it, expect } from 'vitest';
import {
  counterpartyHeading,
  counterpartyRowTag,
  COUNTERPARTY_KIND_OPTIONS,
  PAID_TO_OPTIONS,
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
