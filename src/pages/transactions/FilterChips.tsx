/**
 * Active filter chips, each individually removable.
 */
import { SlidersHorizontal } from 'lucide-react';
import { cn } from '@/lib/utils';
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select';
import { ALL } from './useTransactionFilters';
import { PAID_TO_OPTIONS } from '@/lib/counterparty';

const CHIP =
  'h-6 text-[11px] font-semibold border-0 rounded-full px-2.5 min-w-[85px] max-w-[125px] cursor-pointer shadow-2xs';
const CHIP_ACTIVE = 'bg-emerald-ink text-champagne';
const CHIP_IDLE = 'bg-emerald-ink/5 text-emerald-ink hover:bg-emerald-ink/10';

/** Dropdown backing one filter chip. */
function ChipSelect({
  value,
  onChange,
  placeholder,
  allLabel,
  options,
}: {
  value: string | undefined;
  onChange: (value: string | undefined) => void;
  placeholder: string;
  allLabel: string;
  options: { id: string; label: string }[];
}) {
  return (
    <Select value={value ?? ALL} onValueChange={(val) => onChange(val === ALL ? undefined : val)}>
      <SelectTrigger aria-label={placeholder} className={cn(CHIP, value ? CHIP_ACTIVE : CHIP_IDLE)}>
        <SelectValue placeholder={placeholder} />
      </SelectTrigger>
      <SelectContent>
        <SelectItem value={ALL}>{allLabel}</SelectItem>
        {options.map((o) => (
          <SelectItem key={o.id} value={o.id}>
            {o.label}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}

/** Active filter chips, each individually removable. */
export default function FilterChips({
  instrumentId,
  onInstrumentChange,
  categoryId,
  onCategoryChange,
  paidTo,
  onPaidToChange,
  instruments,
  categories,
  activeFilterCount,
  onReset,
}: {
  instrumentId: string | undefined;
  onInstrumentChange: (id: string | undefined) => void;
  categoryId: string | undefined;
  onCategoryChange: (id: string | undefined) => void;
  paidTo: string | undefined;
  onPaidToChange: (group: string | undefined) => void;
  instruments: { id: string; issuer_name: string }[];
  categories: { id: string; name: string }[];
  activeFilterCount: number;
  onReset: () => void;
}) {
  return (
    <div className="flex items-center gap-1.5 px-3.5 py-2 flex-shrink-0 border-b border-emerald-ink/10 bg-emerald-ink/[0.02]">
      <SlidersHorizontal
        className="w-3 h-3 flex-shrink-0 opacity-40 mx-0.5 text-emerald-ink"
        aria-hidden="true"
      />

      <ChipSelect
        value={instrumentId}
        onChange={onInstrumentChange}
        placeholder="Accounts"
        allLabel="All Accounts"
        options={instruments.map((i) => ({ id: i.id, label: i.issuer_name }))}
      />

      <ChipSelect
        value={categoryId}
        onChange={onCategoryChange}
        placeholder="Categories"
        allLabel="All Categories"
        options={categories.map((c) => ({ id: c.id, label: c.name }))}
      />

      <ChipSelect
        value={paidTo}
        onChange={onPaidToChange}
        placeholder="Paid to"
        allLabel="Paid to: All"
        options={PAID_TO_OPTIONS}
      />

      {activeFilterCount > 0 && (
        <button
          type="button"
          className="filter-chip text-[11px] font-bold py-0.5 px-2 rounded-full border text-red-600 border-red-500/20 hover:bg-red-500/10 cursor-pointer ml-auto"
          onClick={onReset}
          aria-label="Clear all filters"
        >
          Reset
        </button>
      )}
    </div>
  );
}
