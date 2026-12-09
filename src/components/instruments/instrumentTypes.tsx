/**
 * Instrument type definitions and their icons.
 *
 * Mirrors the types the backend actually creates (`instruments.type`): the
 * scanner books Jupiter Pots and similar as `wallet`. A type missing here used
 * to make those accounts vanish from the Accounts list (gap F15); lists now
 * also fall back to an "Other" group for anything unknown.
 */
import { CreditCard, Landmark, Smartphone, Wallet } from 'lucide-react';

export const INSTRUMENT_TYPES = [
  { value: 'credit_card', label: 'Credit Card' },
  { value: 'debit_card', label: 'Debit Card' },
  { value: 'bank_account', label: 'Bank Account' },
  { value: 'upi_vpa', label: 'UPI VPA' },
  { value: 'wallet', label: 'Wallet' },
] as const;

/** Display label for an instrument type. */
export function instrumentTypeLabel(type: string): string {
  return INSTRUMENT_TYPES.find((t) => t.value === type)?.label ?? type;
}

/** Icon for an instrument type. */
export function instrumentIcon(type: string, size = 20) {
  switch (type) {
    case 'credit_card':
    case 'debit_card':
      return <CreditCard size={size} aria-hidden="true" />;
    case 'bank_account':
      return <Landmark size={size} aria-hidden="true" />;
    case 'upi_vpa':
      return <Smartphone size={size} aria-hidden="true" />;
    case 'wallet':
      return <Wallet size={size} aria-hidden="true" />;
    default:
      return <CreditCard size={size} aria-hidden="true" />;
  }
}
