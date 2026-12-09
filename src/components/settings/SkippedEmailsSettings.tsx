/**
 * Every email the pipeline skipped in the last 30 days, with the reason, so a
 * wrongly rejected bank sender can be spotted and trusted (owner decision Q-8,
 * audit F5-3). Trusted senders are review-only: their mail is pre-filled in the
 * Review Inbox, never booked automatically.
 */
import { useState } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { MailX } from 'lucide-react';
import SectionHeading from '@/components/settings/SectionHeading';
import { Button } from '@/components/ui/button';
import { useToast } from '@/hooks/use-toast';
import { formatMoney } from '@/lib/formatMoney';
import { API } from '@/lib/ipc';
import { queryKeys } from '@/lib/queryKeys';
import { getErrorToast } from '@/lib/errorMapping';
import LoadError from '@/components/common/LoadError';

const SKIPPED_KEY = ['skippedEmails'] as const;

/** Plain-language reason for a skip code. */
function reasonLabel(reason: string): string {
  if (reason.startsWith('Unlisted subdomain')) return 'Unlisted address for a known bank';
  if (reason.startsWith('Suspicious domain')) return 'Look-alike of a bank address';
  if (reason.startsWith('Mismatched display name')) return "Name doesn't match the sender address";
  if (reason.startsWith('Typo-squatted')) return 'Look-alike of a bank address';
  if (reason === 'Unknown sender domain') return 'Sender not on the bank list';
  if (reason === 'gate1_verified_noise') return "This sender doesn't send transactions";
  if (reason === 'not_a_transaction') return 'Local AI: not a transaction';
  const kind = reason.match(/^gate2a?_reject_(\w+)$/)?.[1];
  const KINDS: Record<string, string> = {
    Otp: 'One-time password',
    Marketing: 'Marketing',
    Reminder: 'Payment reminder',
    Kyc: 'KYC / account notice',
    Noise: 'Not a transaction',
    Unknown: 'Not a transaction',
    BalanceUpdate: 'Balance update',
    ServiceNotice: 'Account service notice',
  };
  return (kind && KINDS[kind]) || reason;
}

export default function SkippedEmailsSettings() {
  const queryClient = useQueryClient();
  const { toast } = useToast();
  const {
    data: skipped = [],
    isError,
    refetch,
  } = useQuery({
    queryKey: SKIPPED_KEY,
    queryFn: API.skippedEmails.list,
  });
  const [trusting, setTrusting] = useState<string | null>(null);

  const trust = (domain: string) => {
    setTrusting(domain);
    API.skippedEmails
      .trustSender(domain)
      .then((n) => {
        queryClient.invalidateQueries({ queryKey: SKIPPED_KEY });
        toast({
          title: `Trusted ${domain}`,
          description: `${n} email${n === 1 ? '' : 's'} will be read on the next scan and sent to the Review Inbox for you to check.`,
        });
      })
      .catch((err) => toast({ variant: 'destructive', ...getErrorToast(err) }))
      .finally(() => setTrusting(null));
  };

  // An email the local AI dismissed was already read: it goes straight back
  // to the Review Inbox. A gate skip is read again on the next scan.
  const markMissed = (messageId: string, gate: string | null) =>
    API.skippedEmails
      .markTransaction(messageId)
      .then(() => {
        queryClient.invalidateQueries({ queryKey: SKIPPED_KEY });
        if (gate === 'ai') {
          queryClient.invalidateQueries({ queryKey: queryKeys.reconciliation.unassigned() });
        }
        toast({
          title: 'Marked as a transaction',
          description:
            gate === 'ai'
              ? 'It is back in the Review Inbox for you to check and save.'
              : 'The next scan reads it again as a transaction. If it still cannot be read, it goes to the Review Inbox.',
        });
      })
      .catch((err) => toast({ variant: 'destructive', ...getErrorToast(err) }));

  // Redacted here, on this Mac; the user decides where to paste it.
  const copyReport = () =>
    API.skippedEmails
      .missedReport()
      .then((report) => {
        if (!report) {
          toast({ title: 'Nothing marked yet', description: 'Mark a skipped email first.' });
          return;
        }
        return navigator.clipboard.writeText(report).then(() =>
          toast({
            title: 'Redacted report copied',
            description:
              'Amounts, dates, card and account numbers, UPI IDs and names are replaced. Check it before you share it.',
          })
        );
      })
      .catch((err) => toast({ variant: 'destructive', ...getErrorToast(err) }));

  const trustedOffered = new Set<string>();

  return (
    <section className="mt-10" aria-label="Skipped emails">
      <SectionHeading
        icon={MailX}
        title="Skipped emails"
        description="Emails from the last 30 days that weren't treated as transactions, and why. If a real bank email was rejected by the sender check, trust the sender."
      />
      {isError ? (
        <LoadError what="skipped emails" onRetry={() => refetch()} />
      ) : skipped.length === 0 ? (
        <p className="text-[12px] text-emerald-ink/85">Nothing skipped in the last 30 days.</p>
      ) : (
        <ul className="max-h-[420px] overflow-y-auto divide-y divide-emerald-ink/10 rounded-xl border border-emerald-ink/10">
          {skipped.map((e) => {
            const domain = e.sender_domain ?? '';
            const offerTrust = e.gate === 'sender' && domain && !trustedOffered.has(domain);
            if (offerTrust) trustedOffered.add(domain);
            return (
              <li
                key={e.message_id}
                className="flex items-start gap-3 p-3 text-[12px] text-emerald-ink"
              >
                <div className="min-w-0 flex-1">
                  <p className="truncate font-medium">{e.subject || '(no subject)'}</p>
                  <p className="truncate text-emerald-ink/85">
                    {domain || e.bank_name || 'Unknown sender'} · {reasonLabel(e.reason)}
                  </p>
                  {e.preview && (
                    <p className="mt-0.5 font-medium">
                      Looks like a {formatMoney(e.preview.amount_minor, e.preview.currency)}{' '}
                      {e.preview.direction}. Is this your bank?
                    </p>
                  )}
                </div>
                <Button
                  size="sm"
                  variant="ghost"
                  className="shrink-0 h-7 text-[11px]"
                  onClick={() => markMissed(e.message_id, e.gate)}
                >
                  This was a transaction
                </Button>
                {offerTrust && (
                  <Button
                    size="sm"
                    variant="outline"
                    className="shrink-0 h-7 text-[11px]"
                    disabled={trusting === domain}
                    onClick={() => trust(domain)}
                  >
                    Trust this sender
                  </Button>
                )}
              </li>
            );
          })}
        </ul>
      )}
      <Button size="sm" variant="ghost" className="mt-2 h-7 text-[11px]" onClick={copyReport}>
        Copy redacted report of emails you marked
      </Button>
    </section>
  );
}
