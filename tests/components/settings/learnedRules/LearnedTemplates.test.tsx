// Plan F5.5: learned templates are listed with their status and can be retired.
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import LearnedTemplates, {
  templateStatusText,
} from '@/components/settings/learnedRules/LearnedTemplates';
import { API, type LearnedTemplate } from '@/lib/ipc';

vi.mock('@/lib/ipc', () => ({
  API: { learnedTemplates: { list: vi.fn(), retire: vi.fn() } },
}));
vi.mock('@/hooks/use-toast', () => ({ useToast: () => ({ toast: vi.fn() }) }));

const asMock = (fn: unknown) => fn as ReturnType<typeof vi.fn>;
const t = (over: Partial<LearnedTemplate>): LearnedTemplate => ({
  id: 'a',
  bank_name: 'HDFC',
  status: 'active',
  origin: 'learned',
  agreements: 5,
  disagreements: 0,
  examples: 3,
  last_matched_at: null,
  created_at: '2026-12-05 10:00:00',
  ...over,
});

beforeEach(() => vi.clearAllMocks());

describe('LearnedTemplates', () => {
  it('explains each status', () => {
    expect(templateStatusText(t({ status: 'shadow', agreements: 1 }))).toMatch(/1 of 3/);
    expect(templateStatusText(t({}))).toBe('In use: agreed on 5 emails');
    expect(templateStatusText(t({ status: 'flagged' }))).toMatch(/Stopped/);
  });

  it('lists live templates and retires one', async () => {
    asMock(API.learnedTemplates.list).mockResolvedValue([
      t({}),
      t({ id: 'b', status: 'retired', bank_name: 'Slice' }),
      t({ id: 'c', origin: 'seed', bank_name: 'Axis', status: 'flagged' }),
    ]);
    asMock(API.learnedTemplates.retire).mockResolvedValue(undefined);
    render(
      <QueryClientProvider client={new QueryClient()}>
        <LearnedTemplates />
      </QueryClientProvider>
    );
    await waitFor(() => expect(screen.getByText('HDFC')).toBeInTheDocument());
    expect(screen.queryByText('Slice')).not.toBeInTheDocument();
    expect(screen.getByText(/built-in format/)).toBeInTheDocument();
    fireEvent.click(screen.getAllByRole('button', { name: 'Retire' })[0]);
    await waitFor(() => expect(API.learnedTemplates.retire).toHaveBeenCalledWith('a'));
  });
});
