/**
 * Display text for a transaction's counterparty kind (plan F3).
 */
import type { CounterpartyKind, TransferOtherLeg } from '@/lib/ipc';

/** Choices for the inspector's "Type" dropdown (D10). */
export const COUNTERPARTY_KIND_OPTIONS: { id: CounterpartyKind; label: string }[] = [
  { id: 'merchant', label: 'Merchant' },
  { id: 'person', label: 'Person' },
  { id: 'own_account', label: 'Your own account' },
  { id: 'bank', label: 'Bank (fees, interest)' },
  { id: 'government', label: 'Government (tax)' },
  { id: 'employer', label: 'Employer (salary)' },
  { id: 'unknown', label: 'Unknown' },
];

/** Groups for the "Paid to" filter chip (D12). */
export const PAID_TO_OPTIONS: { id: string; label: string }[] = [
  { id: 'merchant', label: 'Merchants' },
  { id: 'person', label: 'People' },
  { id: 'own_account', label: 'My accounts' },
  { id: 'bank_tax', label: 'Bank & tax' },
  { id: 'employer', label: 'Salary' },
  { id: 'unknown', label: 'Unknown' },
];

/**
 * Heading for the counterparty field: "Paid to" / "Received from" for a
 * person, "Merchant" for a business, and so on.
 */
export function counterpartyHeading(
  kind: string | null | undefined,
  direction: string | null | undefined
): string {
  const credit = direction === 'credit';
  switch (kind) {
    case 'person':
      return credit ? 'Received from' : 'Paid to';
    case 'merchant':
      return 'Merchant';
    case 'own_account':
      return 'Transfer between your accounts';
    case 'bank':
      return 'Bank';
    case 'government':
      return 'Government';
    case 'employer':
      return 'Employer';
    default:
      return credit ? 'From' : 'To';
  }
}

/** Short tag for a feed row, or null where the row already says enough. */
export function counterpartyRowTag(kind: string | null | undefined): string | null {
  switch (kind) {
    case 'person':
      return 'Person';
    case 'bank':
      return 'Bank';
    case 'government':
      return 'Tax';
    case 'employer':
      return 'Salary';
    default:
      return null;
  }
}

/**
 * Where a transfer between the user's accounts went or came from (plan F4),
 * or that its other side has not been booked yet. Null for anything else.
 */
export function transferNote(
  kind: string | null | undefined,
  direction: string | null | undefined,
  otherLeg: TransferOtherLeg | null | undefined
): string | null {
  if (kind !== 'own_account') return null;
  if (!otherLeg) return 'Other side not found yet';
  const label = otherLeg.instrument_label || 'another of your accounts';
  return direction === 'credit' ? `Came from your ${label}` : `Went to your ${label}`;
}
