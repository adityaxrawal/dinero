/**
 * The post-scan health report (plan F7, U-20): what the manual audit of
 * 2026-12-01 checked by hand. Copies as markdown for a bug report; it holds
 * counts and masked card digits only.
 */
import { useQuery } from '@tanstack/react-query';
import { ClipboardCopy, HeartPulse } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { API, type ScanHealth } from '@/lib/ipc';

type Counts = { label: string; count: number }[];

/** The report as markdown. */
export function scanHealthMarkdown(h: ScanHealth): string {
  const list = (rows: Counts) =>
    rows.length ? rows.map((r) => `- ${r.label}: ${r.count}`).join('\n') : '- none';
  return [
    '# Dinero scan health',
    `Since: ${h.since ?? 'the first scan'}`,
    h.last_scan ? `Last scan: ${h.last_scan}` : '',
    '',
    '## Skipped emails',
    list(h.skipped),
    '',
    '## New review entries',
    list(h.review_reasons),
    '',
    '## Checks',
    `- Transactions sharing a reference: ${h.duplicate_references}`,
    `- Own-account transfers with no other side: ${h.unpaired_transfers}`,
    `- Templates stopped by a disagreement: ${h.flagged_templates.reduce((n, r) => n + r.count, 0)}`,
    '',
    '## New cards and accounts',
    h.new_instruments.length
      ? h.new_instruments
          .map(
            (i) =>
              `- ${i.issuer_name} ${i.instrument_type.replace('_', ' ')} ${i.masked_identifier}`
          )
          .join('\n')
      : '- none',
  ]
    .filter((line, i, all) => line !== '' || all[i - 1] !== '')
    .join('\n');
}

function CountList({ title, rows }: { title: string; rows: Counts }) {
  return (
    <div>
      <h4 className="text-[13px] font-semibold mb-1">{title}</h4>
      {rows.length === 0 ? (
        <p className="text-[12px] text-emerald-ink/85">None</p>
      ) : (
        <ul className="text-[12px] space-y-0.5">
          {rows.map((r) => (
            <li key={r.label} className="flex justify-between gap-4">
              <span className="font-mono truncate">{r.label}</span>
              <span className="tabular-nums">{r.count}</span>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

export default function ScanHealthSection() {
  const { data: h, error } = useQuery({ queryKey: ['scanHealth'], queryFn: API.debug.scanHealth });
  if (error) return <p className="text-[13px] text-red-800">Could not build the report.</p>;
  if (!h) return null;
  return (
    <section className="flex flex-col gap-5" aria-label="Scan health">
      <div className="flex items-center justify-between">
        <h3 className="font-semibold flex items-center gap-2 text-[14px]">
          <HeartPulse size={18} aria-hidden="true" /> Scan health
        </h3>
        <Button
          size="sm"
          variant="outline"
          onClick={() => void navigator.clipboard.writeText(scanHealthMarkdown(h))}
        >
          <ClipboardCopy className="w-3.5 h-3.5 mr-1" aria-hidden="true" /> Copy as markdown
        </Button>
      </div>
      <p className="text-[12px] text-emerald-ink/85">
        Since {h.since ?? 'the first scan'}. {h.last_scan}
      </p>
      <div className="grid gap-6 md:grid-cols-2">
        <CountList title="Skipped emails" rows={h.skipped} />
        <CountList title="New review entries" rows={h.review_reasons} />
        <CountList
          title="Checks"
          rows={[
            { label: 'Transactions sharing a reference', count: h.duplicate_references },
            { label: 'Own-account transfers with no other side', count: h.unpaired_transfers },
          ]}
        />
        <CountList title="Templates stopped by a disagreement" rows={h.flagged_templates} />
        <CountList
          title="New cards and accounts"
          rows={h.new_instruments.map((i) => ({
            label: `${i.issuer_name} ${i.instrument_type.replace('_', ' ')} ${i.masked_identifier}`,
            count: 1,
          }))}
        />
      </div>
    </section>
  );
}
