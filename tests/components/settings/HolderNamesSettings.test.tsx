// Plan F4 / D1: the holder names load from and save to the local profile.
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/react';
import HolderNamesSettings from '@/components/settings/HolderNamesSettings';
import { API } from '@/lib/ipc';

vi.mock('@/lib/ipc', () => ({
  API: { holderNames: { get: vi.fn(), set: vi.fn() } },
}));
vi.mock('@/hooks/use-toast', () => ({ toast: vi.fn() }));

const asMock = (fn: unknown) => fn as ReturnType<typeof vi.fn>;

beforeEach(() => {
  vi.clearAllMocks();
  asMock(API.holderNames.get).mockResolvedValue('Priya Sharma');
  asMock(API.holderNames.set).mockResolvedValue(undefined);
});

describe('HolderNamesSettings', () => {
  it('shows the saved names and saves an edit', async () => {
    render(<HolderNamesSettings />);
    const input = screen.getByLabelText(/Account-holder name/);
    await waitFor(() => expect(input).toHaveValue('Priya Sharma'));
    const save = screen.getByRole('button', { name: 'Save' });
    expect(save).toBeDisabled();

    fireEvent.change(input, { target: { value: 'Priya Sharma, P Sharma' } });
    fireEvent.click(save);
    await waitFor(() => expect(API.holderNames.set).toHaveBeenCalledWith('Priya Sharma, P Sharma'));
    await waitFor(() => expect(save).toBeDisabled());
  });
});
