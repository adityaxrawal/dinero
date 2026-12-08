import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import NetworkActivity from '@/components/NetworkActivity';
import { API } from '@/lib/ipc';

vi.mock('@/lib/ipc', () => ({ API: { network: { getActivityList: vi.fn() } } }));

const asMock = (fn: unknown) => fn as ReturnType<typeof vi.fn>;
const getActivityList = () => asMock(API.network.getActivityList);

// The backend's NetworkActivityEntry (commands/network.rs): occurred_at is a
// naive UTC timestamp.
const entry = (over = {}) => ({
  id: 'log1',
  channel: 'gmail_api',
  destination: 'gmail.googleapis.com',
  bytes_transferred: 4608,
  occurred_at: '2026-01-15T10:00:00',
  ...over,
});

beforeEach(() => {
  vi.clearAllMocks();
  getActivityList().mockResolvedValue([]);
});

describe('NetworkActivity', () => {
  it('always shows the outbound-channel disclosure', async () => {
    render(<NetworkActivity />);
    expect(screen.getByText(/Outbound Channels Disclosure/)).toBeTruthy();
  });

  it('loads the activity list on mount', async () => {
    render(<NetworkActivity />);
    await waitFor(() => expect(getActivityList()).toHaveBeenCalledTimes(1));
  });

  it('shows a loading state before the first response lands', () => {
    getActivityList().mockReturnValue(new Promise(() => {}));
    render(<NetworkActivity />);
    expect(screen.getByText(/Loading network activity/)).toBeTruthy();
  });

  it('reports an empty log rather than an empty table', async () => {
    render(<NetworkActivity />);
    expect(await screen.findByText(/No outbound requests recorded yet/)).toBeTruthy();
  });

  it('renders one row per recorded request, with the disclosed channel name', async () => {
    getActivityList().mockResolvedValue([
      entry(),
      entry({ id: 'log2', channel: 'google_oauth', destination: 'oauth2.googleapis.com' }),
    ]);
    render(<NetworkActivity />);
    expect(await screen.findByText('Gmail API')).toBeTruthy();
    expect(screen.getByText('Google OAuth')).toBeTruthy();
    expect(screen.getByText('oauth2.googleapis.com')).toBeTruthy();
    expect(screen.getAllByText('4608')).toHaveLength(2);
  });

  it('shows a readable time, never "Invalid Date"', async () => {
    getActivityList().mockResolvedValue([entry(), entry({ id: 'log2', occurred_at: null })]);
    render(<NetworkActivity />);
    await screen.findAllByText('Gmail API');
    expect(screen.queryByText('Invalid Date')).toBeNull();
    expect(screen.getByText('-')).toBeTruthy();
  });

  it('renders a zero byte count rather than a dash', async () => {
    getActivityList().mockResolvedValue([entry({ bytes_transferred: 0 })]);
    render(<NetworkActivity />);
    expect(await screen.findByText('0')).toBeTruthy();
  });

  it('surfaces the failure message', async () => {
    getActivityList().mockRejectedValue(new Error('ipc unavailable'));
    render(<NetworkActivity />);
    expect(await screen.findByText('ipc unavailable')).toBeTruthy();
  });

  it('falls back to generic copy for a non-Error rejection', async () => {
    getActivityList().mockRejectedValue('kaboom');
    render(<NetworkActivity />);
    expect(await screen.findByText(/Failed to fetch network activity/)).toBeTruthy();
  });

  it('refetches when Refresh is pressed', async () => {
    render(<NetworkActivity />);
    await waitFor(() => expect(getActivityList()).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByRole('button', { name: /refresh/i }));
    await waitFor(() => expect(getActivityList()).toHaveBeenCalledTimes(2));
  });

  it('clears a previous error on a successful refresh', async () => {
    getActivityList().mockRejectedValueOnce(new Error('ipc unavailable'));
    render(<NetworkActivity />);
    expect(await screen.findByText('ipc unavailable')).toBeTruthy();
    getActivityList().mockResolvedValue([entry()]);
    fireEvent.click(screen.getByRole('button', { name: /refresh/i }));
    await waitFor(() => expect(screen.queryByText('ipc unavailable')).toBeNull());
  });

  it('disables Refresh while a fetch is in flight', async () => {
    getActivityList().mockReturnValue(new Promise(() => {}));
    render(<NetworkActivity />);
    expect(screen.getByRole('button', { name: /refresh/i })).toHaveProperty('disabled', true);
  });
});
