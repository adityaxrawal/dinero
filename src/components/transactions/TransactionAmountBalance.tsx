/**
 * Amount and running-balance display for a transaction.
 */
import React from 'react';
import { Landmark } from 'lucide-react';
import { InfoRow } from '@/components/ui/InfoRow';
import { formatMoney, toMinor } from '@/lib/formatMoney';

export interface TransactionAmountBalanceFields {
  balance_after_transaction: number | null;
  currency: string | null;
  original_amount_minor: number | null;
  original_currency: string | null;
  exchange_rate: number | null;
}

/** Amount and running balance for a transaction. */
export function TransactionAmountBalance({
  tx,
  isForeignCurrency,
}: {
  tx: TransactionAmountBalanceFields;
  isForeignCurrency: boolean;
}) {
  // Charged in another currency with no INR amount printed (plan F8): it is
  // left out of totals until the statement gives the INR amount.
  const awaitingInr = (tx.currency ?? 'INR') !== 'INR' && !isForeignCurrency;
  if (tx.balance_after_transaction === null && !isForeignCurrency && !awaitingInr) return null;

  return (
    <>
      <InfoRow label="Currency">{tx.currency ?? 'INR'}</InfoRow>
      {awaitingInr && <InfoRow label="INR amount">On statement · not in totals yet</InfoRow>}
      {isForeignCurrency && (
        <>
          <InfoRow label="Original Amount">
            {formatMoney(tx.original_amount_minor, tx.original_currency)}
          </InfoRow>
          {tx.exchange_rate !== null && (
            <InfoRow label="Exchange Rate">{tx.exchange_rate?.toFixed(4)}</InfoRow>
          )}
        </>
      )}
      {tx.balance_after_transaction !== null && (
        <InfoRow icon={<Landmark className="w-3.5 h-3.5" />} label="Balance After">
          {formatMoney(toMinor(tx.balance_after_transaction), tx.currency)}
        </InfoRow>
      )}
    </>
  );
}
