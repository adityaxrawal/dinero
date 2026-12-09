/**
 * Aggregates instrument balances into portfolio totals.
 *
 * Credit and debit instruments are summed differently: a credit card balance is
 * money owed, not money held, so treating them alike would misstate net worth.
 */
import type { InstrumentRecord } from '@/lib/ipc';
import { instrumentFigure } from '@/components/instruments/instrumentFigure';

export interface PortfolioMetrics {
  /** Sum of reported balances only; see `banksWithoutBalance`. */
  totalBankBalance: number;
  /** Bank accounts and wallets with no reported balance, left out of the total. */
  banksWithoutBalance: number;
  totalCreditSpent: number;
  totalCreditLimit: number;
  count: number;
}

/**
 * Aggregates instrument balances into portfolio totals.
 *
 * Credit and debit instruments are summed differently: a credit card balance is
 * money owed, not money held, so treating them alike would misstate net worth.
 */
export function portfolioMetrics(instruments: InstrumentRecord[]): PortfolioMetrics {
  let totalBankBalance = 0;
  let banksWithoutBalance = 0;
  let totalCreditSpent = 0;
  let totalCreditLimit = 0;

  for (const inst of instruments) {
    const figure = instrumentFigure(inst);
    if (inst.instrument_type === 'credit_card') {
      // A reported outstanding may be stored signed, so its size is what counts;
      // a net of imported payments/refunds is never negative spend.
      totalCreditSpent +=
        figure.kind === 'reported' ? Math.abs(figure.amount ?? 0) : Math.max(0, figure.amount ?? 0);
      if (inst.credit_limit) {
        totalCreditLimit += inst.credit_limit;
      }
    } else if (inst.instrument_type === 'bank_account' || inst.instrument_type === 'wallet') {
      if (figure.amount == null) banksWithoutBalance += 1;
      else totalBankBalance += figure.amount;
    }
  }

  return {
    totalBankBalance,
    banksWithoutBalance,
    totalCreditSpent,
    totalCreditLimit,
    count: instruments.length,
  };
}
