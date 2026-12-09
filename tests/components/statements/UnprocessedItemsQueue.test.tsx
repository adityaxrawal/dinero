import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, act } from '@testing-library/react';
import UnprocessedItemsQueue from '@/components/statements/UnprocessedItemsQueue';

const toast = vi.fn();
const reparseMutate = vi.fn();
const retryMutate = vi.fn();
const discardMutate = vi.fn();
const openReviewModal = vi.fn();
const openInstrumentModal = vi.fn();
let groups: Record<string, unknown[]> | undefined;

vi.mock('@/hooks/use-toast', () => ({ useToast: () => ({ toast }) }));
vi.mock('@/lib/GlobalStateContext', () => ({
  useGlobalState: () => ({ openReviewModal, openInstrumentModal }),
}));
let emitProgress: ((p: unknown) => void) | undefined;
vi.mock('@/hooks/useIpcListen', () => ({
  useIpcListen: (_event: string, handler: (p: unknown) => void) => {
    emitProgress = handler;
  },
}));
vi.mock('@/hooks/queries/useUnprocessedStatements', () => ({
  useUnprocessedStatements: () => ({ data: groups }),
}));
vi.mock('@/hooks/mutations/useRetryUnprocessedStatement', () => ({
  useRetryUnprocessedStatement: () => ({ mutate: retryMutate, isPending: false }),
}));
vi.mock('@/hooks/mutations/useDiscardUnprocessedStatement', () => ({
  useDiscardUnprocessedStatement: () => ({ mutate: discardMutate, isPending: false }),
}));
vi.mock('@/hooks/mutations/useReparseAllStatements', () => ({
  useReparseAllStatements: () => ({ mutate: reparseMutate, isPending: false }),
}));

const entry = (over = {}) => ({
  statement_id: 's1',
  display_name: 'HDFCBANKXXXX1234JUN2026',
  filename: 'statement.pdf',
  failure_reason: null,
  ...over,
});

const renderQueue = () => render(<UnprocessedItemsQueue onEnterPassword={vi.fn()} />);

beforeEach(() => {
  vi.clearAllMocks();
  groups = { awaiting_password: [entry()], pending_retry: [], failed: [] };
});

describe('UnprocessedItemsQueue', () => {
  // Statements parked at the Instrument Gate were unreachable once their
  // one-off dialog was gone (audit F8-1); the queue now lists them.
  it('lists statements needing account details and opens the gate from the row', () => {
    groups = {
      awaiting_instrument: [
        entry({
          statement_id: 's9',
          display_name: null,
          filename: 'slice Credit Card Statement - November 2026.pdf',
          failure_reason: 'The bank (issuer) could not be read from this statement.',
          issuer_hint: null,
        }),
      ],
      awaiting_password: [],
      pending_retry: [],
      failed: [],
    };
    renderQueue();
    expect(screen.getByLabelText('Needs account details')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /Confirm account/ }));
    expect(openInstrumentModal).toHaveBeenCalledWith(
      's9',
      'slice Credit Card Statement - November 2026.pdf',
      '',
      'The bank (issuer) could not be read from this statement.'
    );
  });

  // F23: a password the user entered is tried on the other locked statements;
  // the bar says so, and the result is reported once it is done.
  it('shows the password batch and reports how many it opened', () => {
    renderQueue();
    act(() => emitProgress?.({ processed: 1, total: 4, done: false, source: 'password' }));
    expect(
      screen.getByRole('progressbar', { name: 'Trying your password on locked statements' })
    ).toBeInTheDocument();
    expect(screen.getByText('Trying your password: 1 of 4 locked statements')).toBeInTheDocument();

    act(() =>
      emitProgress?.({ processed: 4, total: 4, parsed: 3, done: true, source: 'password' })
    );
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument();
    expect(toast).toHaveBeenCalledWith(
      expect.objectContaining({ title: 'That password opened 3 more statements' })
    );
  });

  // Each group is a labelled section, so the aria-label is the stable handle.
  it('groups an item under its status section', () => {
    renderQueue();
    expect(screen.getByLabelText('Needs a password')).toBeInTheDocument();
    expect(screen.getByText('HDFC Bank ••1234 · Jun 2026')).toBeInTheDocument();
  });

  it('hides groups that have no items', () => {
    renderQueue();
    expect(screen.queryByLabelText('Waiting to retry')).toBeNull();
    expect(screen.queryByLabelText("Couldn't be read")).toBeNull();
  });

  it('prefers the derived name and shows the filename underneath', () => {
    renderQueue();
    expect(screen.getByText('HDFC Bank ••1234 · Jun 2026')).toBeInTheDocument();
    expect(screen.getByText('statement.pdf')).toBeInTheDocument();
  });

  it('falls back to the filename when the issuer could not be identified', () => {
    groups = { awaiting_password: [entry({ display_name: null })], pending_retry: [], failed: [] };
    renderQueue();
    expect(screen.getByText('statement.pdf')).toBeInTheDocument();
  });

  it('falls back again when there is no filename either', () => {
    groups = {
      awaiting_password: [entry({ display_name: null, filename: null })],
      pending_retry: [],
      failed: [],
    };
    renderQueue();
    expect(screen.getByText('Unknown file')).toBeInTheDocument();
  });

  it('shows the failure reason when one was recorded', () => {
    groups = {
      awaiting_password: [],
      pending_retry: [],
      failed: [entry({ failure_reason: 'no text layer' })],
    };
    renderQueue();
    expect(screen.getByText(/no text layer/)).toBeInTheDocument();
  });

  describe('re-parse all', () => {
    const runReparse = () => {
      renderQueue();
      fireEvent.click(screen.getByRole('button', { name: /Re-?parse/i }));
      return reparseMutate.mock.calls[0][1];
    };

    it('summarises a fully cleared queue', () => {
      const handlers = runReparse();
      handlers.onSuccess({ parsed: 3, total: 3, still_locked: 0, failed: 0 });
      expect(toast).toHaveBeenCalledWith({
        title: '3 of 3 parsed',
        description: 'The queue is clear.',
      });
    });

    it('counts locked and failed files as still needing attention', () => {
      const handlers = runReparse();
      handlers.onSuccess({ parsed: 1, total: 3, still_locked: 1, failed: 1 });
      expect(toast).toHaveBeenCalledWith(
        expect.objectContaining({
          title: '1 of 3 parsed',
          description: expect.stringContaining('2 still need attention'),
        })
      );
    });

    it('treats absent counters as zero', () => {
      const handlers = runReparse();
      handlers.onSuccess({ total: 2 });
      expect(toast).toHaveBeenCalledWith({
        title: '0 of 2 parsed',
        description: 'The queue is clear.',
      });
    });

    it('reports a re-parse failure destructively', () => {
      const handlers = runReparse();
      handlers.onError(new Error('sidecar crashed'));
      expect(toast).toHaveBeenCalledWith(
        expect.objectContaining({ variant: 'destructive', description: 'sidecar crashed' })
      );
    });
  });
});
