// The "Ready to review" section of the unprocessed-items queue. The
// actionable-groups half is already exercised via UnprocessedItemsQueue;
// this section and its per-item review hand-off are not.
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/react';
import { ReviewableSection } from '@/components/statements/queue/QueueSections';
import { useGlobalState } from '@/lib/GlobalStateContext';

const openReviewModal = vi.fn();
vi.mock('@/lib/GlobalStateContext', () => ({ useGlobalState: vi.fn() }));

const asMock = (fn: unknown) => fn as ReturnType<typeof vi.fn>;

const item = (over = {}) => ({
  draft_id: 'draft_1',
  issuer_name: 'HDFC Bank',
  masked_identifier: '4321',
  ...over,
});

type Items = Parameters<typeof ReviewableSection>[0]['items'];
const renderSection = (items: unknown[]) => render(<ReviewableSection items={items as Items} />);

beforeEach(() => {
  vi.clearAllMocks();
  asMock(useGlobalState).mockReturnValue({ openReviewModal });
});

describe('ReviewableSection', () => {
  it('labels the section and counts what is waiting', () => {
    renderSection([item(), item({ draft_id: 'draft_2' })]);

    expect(screen.getByRole('region', { name: 'Ready to review' })).toBeInTheDocument();
    expect(screen.getByRole('heading', { level: 3 })).toHaveTextContent('Ready to review (2)');
    expect(screen.getAllByRole('button', { name: /^Review/ })).toHaveLength(2);
  });

  it('identifies each draft by issuer and masked account', () => {
    renderSection([item()]);

    expect(screen.getByText('HDFC Bank •••4321')).toBeInTheDocument();
  });

  it('falls back to placeholder digits when the account is unknown', () => {
    renderSection([item({ masked_identifier: null })]);

    expect(screen.getByText('HDFC Bank •••????')).toBeInTheDocument();
  });

  it('falls back to generic copy when the issuer could not be read', () => {
    renderSection([item({ issuer_name: null })]);

    expect(screen.getByText('Statement ready for review')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Review statement' })).toBeInTheDocument();
  });

  it('opens the review modal for the draft that was clicked', () => {
    renderSection([item(), item({ draft_id: 'draft_2', issuer_name: 'ICICI' })]);

    fireEvent.click(screen.getByRole('button', { name: 'Review ICICI' }));

    expect(openReviewModal).toHaveBeenCalledTimes(1);
    expect(openReviewModal).toHaveBeenCalledWith('draft_2');
  });

  it('renders an empty section rather than disappearing', () => {
    // The heading stays so the queue layout does not jump as items drain.
    renderSection([]);

    expect(screen.getByRole('region', { name: 'Ready to review' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Review/ })).not.toBeInTheDocument();
  });
});

describe('queue labels (gap F5)', () => {
  it('reads the backend statement code out for people', async () => {
    const { readableStatementName } = await import('@/components/statements/queue/queueGroups');
    expect(readableStatementName('IDFCFIRSTBANKXXXX7556NOV2026')).toBe(
      'IDFCFIRST Bank ••7556 · Nov 2026'
    );
    expect(readableStatementName('HDFCBANKJUN2026')).toBe('HDFC Bank · Jun 2026');
    expect(readableStatementName('statement.pdf')).toBe('statement.pdf');
  });

  it('drops a badge the group heading already says and words the rest', async () => {
    const { failureBadge } = await import('@/components/statements/queue/queueGroups');
    expect(failureBadge('password_required', 'awaiting_password')).toBeNull();
    expect(failureBadge('parse_failed', 'failed')).toBe('Could not be read');
    expect(failureBadge('some_new_kind', 'failed')).toBe('some new kind');
  });
});

describe('locked statements by bank (gap F23)', () => {
  it('groups by the bank in the statement code, else the sender, in first-seen order', async () => {
    const { byIssuer } = await import('@/components/statements/queue/queueGroups');
    const entry = (id: string, display_name: string | null, sender?: string) => ({
      statement_id: id,
      filename: `${id}.pdf`,
      display_name,
      failure_type: 'password_required',
      failure_reason: null,
      ...(sender ? { sender } : {}),
    });
    const groups = byIssuer([
      entry('a', 'HDFCBANKXXXX4691SEP2026'),
      entry('b', null, '"SBI Card" <statements@sbicard.com>'),
      entry('c', 'HDFCBANKOCT2026'),
      entry('d', null),
    ]);
    expect(groups.map(([bank, items]) => [bank, items.map((i) => i.statement_id)])).toEqual([
      ['HDFC Bank', ['a', 'c']],
      ['SBI Card', ['b']],
      ['Other', ['d']],
    ]);
  });
});
