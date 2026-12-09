/**
 * Lists all payment instruments with portfolio-level totals.
 */
import LoadError from '@/components/common/LoadError';
import { useState, useMemo, useEffect } from 'react';
import { Loader2, Landmark } from 'lucide-react';
import { useInstrumentsList } from '@/hooks/queries/useInstrumentsList';
import { INSTRUMENT_TYPES } from '@/components/instruments/instrumentTypes';
import AddInstrumentModal from '@/components/instruments/AddInstrumentModal';
import InstrumentInspector from '@/components/instruments/InstrumentInspector';
import { Button } from '@/components/ui/button';
import { portfolioMetrics } from './instruments/portfolioMetrics';
import InstrumentListItem from './instruments/InstrumentListItem';
import InstrumentsSidebarHeader, {
  type CategoryFilter,
} from './instruments/InstrumentsSidebarHeader';

/** Lists instruments with portfolio-level totals. */
export default function Instruments() {
  const { data: instruments = [], isLoading, isError, refetch } = useInstrumentsList();
  const [addModalOpen, setAddModalOpen] = useState(false);
  const [selectedInstId, setSelectedInstId] = useState<string | null>(null);
  const [searchQuery, setSearchQuery] = useState('');
  const [selectedFilter, setSelectedFilter] = useState<CategoryFilter>('all');

  useEffect(() => {
    if (!selectedInstId && instruments.length > 0) {
      setSelectedInstId(instruments[0].id);
    }
  }, [instruments, selectedInstId]);

  const metrics = useMemo(() => portfolioMetrics(instruments), [instruments]);

  const filteredInstruments = useMemo(() => {
    return instruments.filter((i) => {
      if (selectedFilter !== 'all' && i.instrument_type !== selectedFilter) {
        return false;
      }

      if (searchQuery.trim()) {
        const q = searchQuery.toLowerCase().trim();
        const matchesName = i.issuer_name.toLowerCase().includes(q);
        const matchesMask = i.masked_identifier && i.masked_identifier.toLowerCase().includes(q);
        const matchesType = i.instrument_type.toLowerCase().includes(q);
        return matchesName || matchesMask || matchesType;
      }

      return true;
    });
  }, [instruments, searchQuery, selectedFilter]);

  const groups = useMemo(() => {
    const known = new Set<string>(INSTRUMENT_TYPES.map((t) => t.value));
    // Anything of a type this list doesn't know still shows, under "Other".
    const other = filteredInstruments.filter((i) => !known.has(i.instrument_type));
    return [
      ...INSTRUMENT_TYPES.map((t) => ({
        value: t.value as string,
        label: t.label as string,
        items: filteredInstruments.filter((i) => i.instrument_type === t.value),
      })),
      { value: 'other', label: 'Other', items: other },
    ].filter((g) => g.items.length > 0);
  }, [filteredInstruments]);

  const selectedInst = useMemo(
    () => instruments.find((i) => i.id === selectedInstId),
    [instruments, selectedInstId]
  );

  return (
    <div className="flex h-full w-full overflow-hidden">
      <div
        className="flex-shrink-0 flex flex-col h-full border-r border-emerald-ink/20 shadow-xs"
        style={{ width: '340px', backgroundColor: 'var(--bg-canvas)' }}
      >
        <InstrumentsSidebarHeader
          instruments={instruments}
          metrics={metrics}
          searchQuery={searchQuery}
          setSearchQuery={setSearchQuery}
          selectedFilter={selectedFilter}
          setSelectedFilter={setSelectedFilter}
          onAdd={() => setAddModalOpen(true)}
        />

        <div className="flex-1 overflow-y-auto">
          {isLoading ? (
            <div className="flex flex-col items-center justify-center h-40 gap-2">
              <Loader2 className="w-4 h-4 animate-spin text-emerald-ink/80" />
              <span className="text-xs text-emerald-ink/80">Loading accounts...</span>
            </div>
          ) : isError && instruments.length === 0 ? (
            // A failed load used to read as "No instruments yet" (Phase 2 2.3).
            <LoadError what="your accounts" onRetry={() => refetch()} />
          ) : groups.length === 0 ? (
            <div className="text-center py-10 px-4 space-y-2">
              <p className="text-xs text-emerald-ink/80">
                No instruments yet or none match your criteria.
              </p>
              <Button
                variant="link"
                className="text-xs h-auto p-0 text-emerald-ink font-bold"
                onClick={() => {
                  setSearchQuery('');
                  setSelectedFilter('all');
                  setAddModalOpen(true);
                }}
              >
                + Add a new account
              </Button>
            </div>
          ) : (
            <nav className="flex flex-col gap-4 py-3">
              {groups.map((group) => (
                <div key={group.value} className="flex flex-col gap-1">
                  <div className="flex items-center justify-between px-4 mb-1">
                    <h2 className="text-[11px] font-extrabold uppercase tracking-wider text-emerald-ink/85">
                      {group.label}s
                    </h2>
                    <span className="text-[11px] font-bold px-1.5 py-0.2 rounded-full bg-emerald-ink/10 text-emerald-ink">
                      {group.items.length}
                    </span>
                  </div>

                  {group.items.map((inst) => (
                    <InstrumentListItem
                      key={inst.id}
                      inst={inst}
                      isSelected={selectedInstId === inst.id}
                      onSelect={() => setSelectedInstId(inst.id)}
                    />
                  ))}
                </div>
              ))}
            </nav>
          )}
        </div>
      </div>

      <div className="flex-1 h-full bg-champagne relative overflow-hidden flex flex-col justify-center">
        {selectedInstId ? (
          <div className="w-full h-full flex flex-col">
            <InstrumentInspector
              instrument={selectedInst}
              onClose={() => setSelectedInstId(null)}
              inline={true}
            />
          </div>
        ) : (
          <div className="flex-1 flex flex-col items-center justify-center h-full [&_svg]:opacity-40 space-y-3">
            <div className="w-14 h-14 border-2 border-emerald-ink rounded-2xl border-dashed flex items-center justify-center bg-emerald-ink/5">
              <Landmark className="w-7 h-7 text-emerald-ink" />
            </div>
            <p className="text-emerald-ink font-bold text-sm">Select an account to view details</p>
          </div>
        )}
      </div>

      <AddInstrumentModal open={addModalOpen} onOpenChange={setAddModalOpen} />
    </div>
  );
}
