/**
 * The one money figure shown for an instrument, and what it actually is.
 *
 * The backend keeps a balance the bank reported (`current_balance`) apart from
 * the net of the transactions imported so far (`activity_net`). They must not
 * be shown under the same label: a 90-day net inflow into a bank account is
 * not its balance. So a bank account without a reported balance shows none,
 * and a card without a reported outstanding shows its net imported spend,
 * labelled as such.
 */
import type { InstrumentRecord } from '@/lib/ipc';

export interface InstrumentFigure {
  /** Rupees; null when there is nothing honest to show. */
  amount: number | null;
  label: string;
  kind: 'reported' | 'activity' | 'none';
}

/** The figure to show for an instrument, with its label. */
export function instrumentFigure(inst: InstrumentRecord): InstrumentFigure {
  const isCard = inst.instrument_type === 'credit_card';
  if (inst.current_balance != null) {
    return {
      amount: inst.current_balance,
      label: isCard ? 'Outstanding' : 'Balance',
      kind: 'reported',
    };
  }
  if (isCard) {
    return { amount: inst.activity_net ?? 0, label: 'Net spend (imported)', kind: 'activity' };
  }
  return { amount: null, label: 'Balance not reported', kind: 'none' };
}
