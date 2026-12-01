/**
 * Statements associated with this instrument.
 */
import { useNavigate } from 'react-router-dom';
import { FileText, Upload } from 'lucide-react';
import { cn } from '@/lib/utils';
import { formatCustomDate } from '@/lib/formatCustomDate';
import type { useInstrumentForm } from '../useInstrumentForm';

type Statements = ReturnType<typeof useInstrumentForm>['instrumentStatements'];

/** One statement for this instrument. */
function StatementCard({
  statement,
  onView,
}: {
  statement: Statements[number];
  onView: () => void;
}) {
  return (
    <div className="p-4 rounded-2xl bg-champagne/70 border border-emerald-ink/10 space-y-2 shadow-xs">
      <div className="flex items-start justify-between gap-2">
        <span
          className="text-[13px] font-bold text-emerald-ink truncate"
          title={statement.file_name}
        >
          {statement.file_name}
        </span>
        <span
          className={cn(
            'text-[11px] font-extrabold px-2.5 py-0.5 rounded-full uppercase tracking-wider shrink-0',
            statement.status === 'PROCESSED'
              ? 'bg-emerald-500/15 text-emerald-800 border border-emerald-500/20'
              : 'bg-amber-500/15 text-amber-900 border border-amber-500/20'
          )}
        >
          {statement.status}
        </span>
      </div>
      <div className="flex items-center justify-between text-[11px] text-emerald-ink/85 font-medium pt-1 border-t border-emerald-ink/10">
        <span>Uploaded {formatCustomDate(statement.date)}</span>
        <button
          type="button"
          onClick={onView}
          className="font-bold text-emerald-ink hover:underline"
        >
          View details →
        </button>
      </div>
    </div>
  );
}

/** Statements associated with this instrument. */
export default function StatementsTab({ statements }: { statements: Statements }) {
  const navigate = useNavigate();
  /** Navigates to the statements screen. */
  const goToStatements = () => navigate('/statements');

  return (
    <div className="space-y-4 animate-in fade-in-50 duration-200">
      <div className="flex items-center justify-between">
        <span className="text-xs font-bold uppercase tracking-wider text-emerald-ink/85 flex items-center gap-1.5">
          <FileText className="w-3.5 h-3.5" /> Uploaded Statements ({statements.length})
        </span>
        <button
          type="button"
          onClick={goToStatements}
          className="text-xs font-bold px-3 py-1.5 rounded-xl bg-emerald-ink text-champagne flex items-center gap-1.5 hover:bg-emerald-ink/90 cursor-pointer shadow-xs"
        >
          <Upload className="w-3.5 h-3.5" /> Upload Statement
        </button>
      </div>

      {statements.length === 0 ? (
        <div className="text-center py-12 bg-champagne/40 rounded-2xl border border-emerald-ink/10 space-y-3">
          <FileText className="w-8 h-8 text-emerald-ink/80 mx-auto" />
          <p className="text-xs text-emerald-ink/85 italic">
            No statements uploaded yet for this account.
          </p>
          <button
            type="button"
            onClick={goToStatements}
            className="text-xs font-bold text-emerald-ink underline cursor-pointer"
          >
            Go to Statements Center to import PDFs
          </button>
        </div>
      ) : (
        <div className="space-y-2.5">
          {statements.map((s) => (
            <StatementCard key={s.id} statement={s} onView={goToStatements} />
          ))}
        </div>
      )}
    </div>
  );
}
