/**
 * Bank email formats Dinero learned from the user's own mail, and the built-in
 * ones that have been checked against it (plan F5): each one's status and
 * evidence, and a way to retire it.
 */
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Mail } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { useToast } from '@/hooks/use-toast';
import { API, type LearnedTemplate } from '@/lib/ipc';
import { getErrorToast } from '@/lib/errorMapping';

const KEY = ['learnedTemplates'] as const;

/** What a template's status means for the user. */
export function templateStatusText(t: LearnedTemplate): string {
  switch (t.status) {
    case 'shadow':
      return `Learning: checked against ${t.agreements} of 3 emails so far, not used yet`;
    case 'active':
    case 'trusted':
      return `In use: agreed on ${t.agreements} emails`;
    case 'flagged':
      return 'Stopped: it disagreed with a confirmed result';
    case 'retired':
      return 'Retired';
  }
}

export default function LearnedTemplates() {
  const queryClient = useQueryClient();
  const { toast } = useToast();
  const { data: templates = [] } = useQuery({ queryKey: KEY, queryFn: API.learnedTemplates.list });
  const shown = templates.filter((t) => t.status !== 'retired');
  if (shown.length === 0) return null;

  const retire = (id: string) =>
    API.learnedTemplates
      .retire(id)
      .then(() => {
        queryClient.invalidateQueries({ queryKey: KEY });
        toast({
          title: 'Format retired',
          description: 'Already-saved transactions are unchanged.',
        });
      })
      .catch((err) => toast({ variant: 'destructive', ...getErrorToast(err) }));

  return (
    <div className="mt-8" aria-label="Learned email formats">
      <p className="mb-2 flex items-center gap-1.5 text-[12px] font-medium text-emerald-ink/85">
        <Mail className="h-3.5 w-3.5" aria-hidden="true" /> Learned email formats
      </p>
      <ul className="divide-y divide-emerald-ink/10 rounded-xl border border-emerald-ink/10">
        {shown.map((t) => (
          <li key={t.id} className="flex items-center gap-2 p-3 text-[13px] text-emerald-ink">
            <span className="flex-1">
              <strong className="font-semibold">{t.bank_name}</strong>
              {t.origin === 'seed' ? ' (built-in format)' : ''} · {templateStatusText(t)}
            </span>
            <Button size="sm" variant="ghost" onClick={() => retire(t.id)}>
              Retire
            </Button>
          </li>
        ))}
      </ul>
    </div>
  );
}
