// Skipped emails with reasons, and trusting a rejected bank sender (Q-8).
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import SkippedEmailsSettings from '@/components/settings/SkippedEmailsSettings';

const trustSender = vi.fn();
const markTransaction = vi.fn();
vi.mock('@/hooks/use-toast', () => ({ useToast: () => ({ toast: vi.fn() }) }));
vi.mock('@/lib/ipc', () => ({
  API: {
    skippedEmails: {
      list: () =>
        Promise.resolve([
          {
            message_id: 'a',
            sender_domain: 'mail.hsbc.bank.in',
            bank_name: null,
            subject: 'Transaction Limits',
            reason: 'Unlisted subdomain of hsbc.bank.in',
            gate: 'sender',
            skipped_at: null,
            preview: { amount_minor: 58900, currency: 'INR', direction: 'debit' },
          },
          {
            message_id: 'b',
            sender_domain: 'mail.hsbc.bank.in',
            bank_name: null,
            subject: 'Log on',
            reason: 'Unlisted subdomain of hsbc.bank.in',
            gate: 'sender',
            skipped_at: null,
            preview: null,
          },
          {
            message_id: 'c',
            sender_domain: 'sbicard.com',
            bank_name: 'SBI Card',
            subject: 'OTP for Zomato',
            reason: 'gate2a_reject_Otp',
            gate: 'content',
            skipped_at: null,
            preview: null,
          },
          {
            message_id: 'd',
            sender_domain: 'jupiter.money',
            bank_name: 'Jupiter',
            subject: 'Your statement is ready',
            reason: 'not_a_transaction',
            gate: 'ai',
            skipped_at: null,
            preview: null,
          },
        ]),
      trustSender: (...a: unknown[]) => trustSender(...a),
      markTransaction: (...a: unknown[]) => markTransaction(...a),
      missedReport: () => Promise.resolve(''),
    },
  },
}));

const renderIt = () =>
  render(
    <QueryClientProvider client={new QueryClient()}>
      <SkippedEmailsSettings />
    </QueryClientProvider>
  );

beforeEach(() => {
  trustSender.mockResolvedValue(2);
  markTransaction.mockResolvedValue(true);
});

describe('SkippedEmailsSettings', () => {
  it('explains each skip and offers trust once per rejected sender', async () => {
    renderIt();
    expect(await screen.findByText('Transaction Limits')).toBeInTheDocument();
    expect(screen.getAllByText(/Unlisted address for a known bank/)).toHaveLength(2);
    expect(screen.getByText(/One-time password/)).toBeInTheDocument();
    // F6.2: what a rejected sender's email seems to record, once.
    expect(screen.getAllByText(/Looks like a ₹589\.00 debit\. Is this your bank\?/)).toHaveLength(
      1
    );
    const buttons = screen.getAllByRole('button', { name: 'Trust this sender' });
    expect(buttons).toHaveLength(1);
    fireEvent.click(buttons[0]);
    await waitFor(() => expect(trustSender).toHaveBeenCalledWith('mail.hsbc.bank.in'));
  });

  it('lets any skipped email be marked as a transaction (I missed this)', async () => {
    renderIt();
    await screen.findByText('OTP for Zomato');
    const marks = screen.getAllByRole('button', { name: 'This was a transaction' });
    expect(marks).toHaveLength(4);
    fireEvent.click(marks[2]);
    await waitFor(() => expect(markTransaction).toHaveBeenCalledWith('c'));
  });

  it('lists emails the local AI dismissed, without offering to trust the sender (F9)', async () => {
    renderIt();
    expect(await screen.findByText('Your statement is ready')).toBeInTheDocument();
    expect(screen.getByText(/Local AI: not a transaction/)).toBeInTheDocument();
    expect(screen.getAllByRole('button', { name: 'Trust this sender' })).toHaveLength(1);
  });
});
