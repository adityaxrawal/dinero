/**
 * Says whether the statement proves itself, or names exactly what doesn't
 * (statement parser audit § Design 3). Recomputed as the user edits, so fixing
 * a row shows straight away whether the gap closes. Saving is allowed either
 * way; the label tells the truth.
 */
import { formatMoney } from '@/lib/formatMoney';
import { verifyDraft, type DraftVerificationInput } from './verifyDraft';

const plural = (n: number, one: string, many: string) => `${n} ${n === 1 ? one : many}`;

export default function VerificationSummary(props: DraftVerificationInput) {
  const { gap, unproven, byBalance, verified } = verifyDraft(props);
  const card = props.instrumentType === 'credit_card';
  const closingName = card ? 'total due' : 'closing balance';
  const proved =
    byBalance > 0
      ? `${byBalance} of ${props.rows.length} rows proved by the running balance`
      : null;

  if (verified) {
    return (
      <section
        aria-label="Statement check"
        className="rounded-md border border-emerald-300 bg-emerald-50 p-3 text-[12px] text-emerald-900"
      >
        <p className="font-medium">Verified: adds up to the {closingName}</p>
        {proved && <p className="mt-0.5">{proved}</p>}
      </section>
    );
  }

  const gaps: string[] = [];
  if (gap == null) {
    gaps.push(
      props.opening == null
        ? `The ${card ? 'previous' : 'opening'} balance wasn't found, so the total can't be checked.`
        : `Enter the ${closingName} to check the total.`
    );
  } else if (gap !== 0) {
    gaps.push(
      `${formatMoney(Math.abs(gap), 'INR')} ${gap > 0 ? 'short of' : 'over'} the ${closingName}`
    );
  }
  if (unproven > 0) {
    gaps.push(`${plural(unproven, 'row', 'rows')} unproven: check the direction against the PDF`);
  }
  if (props.missingPages > 0) {
    gaps.push(`${plural(props.missingPages, 'page', 'pages')} couldn't be read`);
  }
  if (props.missedLines > 0) {
    gaps.push(
      props.missedLines === 1 ? "1 line wasn't read" : `${props.missedLines} lines weren't read`
    );
  }

  return (
    <section
      aria-label="Statement check"
      className="rounded-md border border-amber-300 bg-amber-50 p-3 text-[12px] text-amber-900"
    >
      <p className="font-medium">Needs a look</p>
      <ul className="mt-1 list-disc pl-4 space-y-0.5">
        {gaps.map((g) => (
          <li key={g}>{g}</li>
        ))}
      </ul>
      {proved && <p className="mt-1">{proved}</p>}
    </section>
  );
}
