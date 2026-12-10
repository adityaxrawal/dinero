/**
 * Whether a statement draft proves itself (statement parser audit P-21):
 * its rows add up from the opening figure to the closing one, every row is
 * proved, and nothing was left unread. Mirrors `row_extractor::reconcile`.
 */
import type { DraftRow } from '@/lib/ipc';

export interface DraftVerificationInput {
  instrumentType: string;
  rows: DraftRow[];
  /** Opening balance; a card's previous balance. */
  opening: number | null | undefined;
  /** Closing balance; a card's total due. */
  closing: number | null | undefined;
  missingPages: number;
  missedLines: number;
}

export function verifyDraft({
  instrumentType,
  rows,
  opening,
  closing,
  missingPages,
  missedLines,
}: DraftVerificationInput) {
  // A bank balance rises with credits; a card's amount due rises with debits.
  const creditsRaise = instrumentType !== 'credit_card';
  const moved = rows.reduce(
    (sum, r) =>
      sum + ((r.direction === 'credit') === creditsRaise ? r.amount_minor : -r.amount_minor),
    0
  );
  // Closing minus what the rows make it: positive means the rows fall short.
  const gap = opening == null || closing == null ? null : closing - (opening + moved);
  const unproven = rows.filter((r) => r.proof === 'unproven').length;
  return {
    gap,
    unproven,
    byBalance: rows.filter((r) => r.proof === 'balance').length,
    verified: gap === 0 && unproven === 0 && missingPages === 0 && missedLines === 0,
  };
}
