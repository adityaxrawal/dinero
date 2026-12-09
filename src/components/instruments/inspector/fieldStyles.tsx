/**
 * Shared field styling for the inspector cards, so every card aligns identically.
 */
import type { LucideIcon } from 'lucide-react';
import { cn } from '@/lib/utils';
import { Label } from '@/components/ui/label';

export const FIELD_INPUT =
  'h-9 text-[13px] font-semibold bg-[#F3EBDD]/80 border-emerald-ink/15 text-emerald-ink focus-visible:ring-1 focus-visible:ring-emerald-ink/30 rounded-xl';
export const FIELD_SELECT =
  'h-9 text-[13px] font-bold bg-[#F3EBDD]/80 border-emerald-ink/15 text-emerald-ink focus:ring-1 focus:ring-emerald-ink/30 rounded-xl data-[placeholder]:text-emerald-ink/85';
const FIELD_LABEL = 'text-[11px] font-bold uppercase tracking-wider text-emerald-ink/85';

/** Card wrapper for a group of instrument fields. */
export function SpecCard({
  icon: Icon,
  title,
  hint,
  children,
  bodyClassName = 'space-y-3',
}: {
  icon: LucideIcon;
  title: string;
  hint: string;
  children: React.ReactNode;
  bodyClassName?: string;
}) {
  return (
    <div className="bg-champagne/60 rounded-2xl p-4 border border-emerald-ink/10 space-y-3.5 shadow-xs">
      <h4 className="text-[11px] font-bold uppercase tracking-wider text-emerald-ink/85 border-b border-emerald-ink/10 pb-2 flex items-center justify-between">
        <span className="flex items-center gap-1.5">
          <Icon className="w-3.5 h-3.5 text-emerald-ink" /> {title}
        </span>
        <span className="text-[11px] font-mono text-emerald-ink/80">{hint}</span>
      </h4>
      <div className={bodyClassName}>{children}</div>
    </div>
  );
}

/** Label-and-input pair, aligned consistently across cards. */
export function LabeledField({
  htmlFor,
  label,
  labelClassName,
  children,
}: {
  htmlFor?: string;
  label: string;
  labelClassName?: string;
  children: React.ReactNode;
}) {
  return (
    <div className="space-y-1">
      <Label htmlFor={htmlFor} className={cn(FIELD_LABEL, labelClassName)}>
        {label}
      </Label>
      {children}
    </div>
  );
}
