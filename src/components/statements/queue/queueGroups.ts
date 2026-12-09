/**
 * Classifies unprocessed statements by what action they need.
 *
 * Separating "needs a password" from "failed to parse" matters because they call
 * for entirely different user actions.
 */
import { CreditCard, FileWarning, Lock, RotateCw } from 'lucide-react';
import type { UnprocessedStatementEntry } from '@/lib/ipc';

export type GroupKey = 'awaiting_instrument' | 'awaiting_password' | 'pending_retry' | 'failed';

export const GROUPS: {
  key: GroupKey;
  label: string;
  hint: string;
  icon: typeof Lock;
  action: string;
}[] = [
  {
    key: 'awaiting_instrument',
    label: 'Needs account details',
    hint: "The bank or card/account number couldn't be read. Confirm them and the statement imports.",
    icon: CreditCard,
    action: 'Confirm account',
  },
  {
    key: 'awaiting_password',
    label: 'Needs a password',
    hint: 'A bank usually locks all its statements the same way: enter the password once and Dinero tries it on the rest.',
    icon: Lock,
    action: 'Enter Password',
  },
  {
    key: 'pending_retry',
    label: 'Waiting to retry',
    hint: 'Interrupted part-way through. Re-parsing usually clears these.',
    icon: RotateCw,
    action: 'Retry',
  },
  {
    key: 'failed',
    label: "Couldn't be read",
    hint: 'The pipeline could not extract anything usable from these files.',
    icon: FileWarning,
    action: 'Retry',
  },
];

const MONTHS: Record<string, string> = {
  JAN: 'Jan',
  FEB: 'Feb',
  MAR: 'Mar',
  APR: 'Apr',
  MAY: 'May',
  JUN: 'Jun',
  JUL: 'Jul',
  AUG: 'Aug',
  SEP: 'Sep',
  OCT: 'Oct',
  NOV: 'Nov',
  DEC: 'Dec',
};

/**
 * The backend's statement code ("IDFCFIRSTBANKXXXX7556NOV2026", a format its
 * spec fixes) read out for people: "IDFCFIRST Bank ••7556 · Nov 2026" (gap F5).
 * Anything not in that shape is returned unchanged.
 */
export function readableStatementName(code: string): string {
  const m =
    /^([A-Z0-9]+?)BANK(?:X{4}(\d+))?(JAN|FEB|MAR|APR|MAY|JUN|JUL|AUG|SEP|OCT|NOV|DEC)(\d{4})$/.exec(
      code
    );
  if (!m) return code;
  const [, bank, last4, month, year] = m;
  const account = last4 ? ` ••${last4}` : '';
  return `${bank} Bank${account} · ${MONTHS[month]} ${year}`;
}

/** Readable label for a queue entry. */
export function entryLabel(item: UnprocessedStatementEntry): string {
  if (item.display_name) return readableStatementName(item.display_name);
  return item.filename || 'Unknown file';
}

const FAILURE_LABELS: Record<string, string> = {
  password_required: 'Password needed',
  instrument_unresolved: 'Account not identified',
  parse_failed: 'Could not be read',
  staged_review: 'Ready to review',
};

/**
 * A failure type as words, or null when the group heading already says it
 * (a "Needs a password" row doesn't need a "password_required" badge).
 */
export function failureBadge(failureType: string | null, group: GroupKey): string | null {
  if (!failureType) return null;
  if (group === 'awaiting_password' && failureType === 'password_required') return null;
  if (group === 'awaiting_instrument' && failureType === 'instrument_unresolved') return null;
  return FAILURE_LABELS[failureType] ?? failureType.replace(/_/g, ' ');
}

/**
 * The bank a locked statement came from, for grouping the "Needs a password"
 * list (gap F23): read from the statement code, else the sender's name.
 */
export function issuerOf(item: UnprocessedStatementEntry): string {
  const bank = item.display_name ? /^([A-Z0-9]+?)BANK/.exec(item.display_name)?.[1] : undefined;
  if (bank) return `${bank} Bank`;
  const sender = item.sender?.split('<')[0].replace(/"/g, '').trim();
  return sender || 'Other';
}

/** Entries grouped by `issuerOf`, in the order each bank first appears. */
export function byIssuer(
  items: UnprocessedStatementEntry[]
): [string, UnprocessedStatementEntry[]][] {
  const groups = new Map<string, UnprocessedStatementEntry[]>();
  for (const item of items) {
    const key = issuerOf(item);
    groups.set(key, [...(groups.get(key) ?? []), item]);
  }
  return [...groups];
}
