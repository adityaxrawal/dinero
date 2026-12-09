/**
 * Editable statement metadata within the review dialog.
 */
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { DatePicker } from '@/components/ui/date-picker';
import type { DraftMetadataInput } from '@/lib/ipc';

type DateField = 'dueDate' | 'statementDate' | 'billingPeriodStart' | 'billingPeriodEnd';
type MoneyField = 'currentBalance' | 'minimumDue';

interface FieldSpec<F> {
  id: string;
  label: string;
  field: F;
}

/**
 * The fields a statement of this kind actually has. A bank account has no due
 * date or minimum due, and its period isn't a billing cycle (gap F13: the form
 * showed card fields for an HDFC savings statement).
 */
function fieldsFor(instrumentType: string) {
  const isCard = instrumentType === 'credit_card';
  const dates: FieldSpec<DateField>[] = isCard
    ? [
        { id: 'rm-due', label: 'Due date', field: 'dueDate' },
        { id: 'rm-billing-date', label: 'Statement date', field: 'statementDate' },
        { id: 'rm-period-start', label: 'Billing cycle start', field: 'billingPeriodStart' },
        { id: 'rm-period-end', label: 'Billing cycle end', field: 'billingPeriodEnd' },
      ]
    : [
        { id: 'rm-period-start', label: 'Period from', field: 'billingPeriodStart' },
        { id: 'rm-period-end', label: 'Period to', field: 'billingPeriodEnd' },
      ];
  const money: FieldSpec<MoneyField>[] = isCard
    ? [
        { id: 'rm-balance', label: 'Outstanding (₹)', field: 'currentBalance' },
        { id: 'rm-min-due', label: 'Minimum due (₹)', field: 'minimumDue' },
      ]
    : [{ id: 'rm-balance', label: 'Closing balance (₹)', field: 'currentBalance' }];
  return { isCard, dates, money };
}

/** Editable statement metadata within the review dialog. */
export default function DraftMetadataForm({
  metadata,
  onChange,
  newAccount = false,
}: {
  metadata: DraftMetadataInput;
  onChange: (next: DraftMetadataInput) => void;
  /** No account matched the statement: saving creates one. */
  newAccount?: boolean;
}) {
  const { isCard, dates, money } = fieldsFor(metadata.instrumentType);
  return (
    <div className="grid grid-cols-2 gap-3">
      <div>
        <Label htmlFor="rm-bank">Bank name</Label>
        <Input
          id="rm-bank"
          value={metadata.issuerName}
          onChange={(e) => onChange({ ...metadata, issuerName: e.target.value })}
        />
      </div>
      <div>
        <Label htmlFor="rm-card">
          {isCard ? 'Card number (last 4)' : 'Account number (last 4)'}
        </Label>
        <Input
          id="rm-card"
          value={metadata.maskedIdentifier}
          onChange={(e) => onChange({ ...metadata, maskedIdentifier: e.target.value })}
        />
      </div>
      {newAccount && (
        <p className="col-span-2 text-xs text-emerald-ink/85">
          This isn't one of your accounts yet. Saving the statement adds it, so check the bank and
          number first.
        </p>
      )}

      {dates.map(({ id, label, field }) => (
        <div key={id}>
          <Label htmlFor={id}>{label}</Label>
          <DatePicker
            id={id}
            value={metadata[field] ?? ''}
            onChange={(val) => onChange({ ...metadata, [field]: val || null })}
            clearable
          />
        </div>
      ))}

      {money.map(({ id, label, field }) => (
        <div key={id}>
          <Label htmlFor={id}>{label}</Label>
          <Input
            id={id}
            type="number"
            value={metadata[field] != null ? metadata[field]! / 100 : ''}
            onChange={(e) =>
              onChange({
                ...metadata,
                [field]: e.target.value ? Math.round(parseFloat(e.target.value) * 100) : null,
              })
            }
          />
        </div>
      ))}
    </div>
  );
}
