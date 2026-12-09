// Tag edits show at once in the transaction's tag list (the only place tags
// render) and roll back if the backend refuses (gap audit: list rows never
// carried tags, so the old optimistic patch edited nothing visible).
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { renderHook, act, waitFor } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import type { ReactNode } from 'react';
import { useAddTransactionTag } from '@/hooks/mutations/useAddTransactionTag';
import { useRemoveTransactionTag } from '@/hooks/mutations/useRemoveTransactionTag';
import { queryKeys } from '@/lib/queryKeys';

const addTag = vi.fn();
const removeTag = vi.fn();
vi.mock('@/lib/ipc', () => ({
  API: {
    tags: {
      list: () => Promise.resolve([{ id: 'tag_food', name: 'food' }]),
      create: (name: string) => Promise.resolve({ id: `tag_${name}`, name }),
    },
    transactions: {
      addTag: (...a: unknown[]) => addTag(...a),
      removeTag: (...a: unknown[]) => removeTag(...a),
      getTags: () => new Promise(() => {}),
    },
  },
}));

const key = queryKeys.transactions.tags('t1');
let client: QueryClient;
const wrapper = ({ children }: { children: ReactNode }) => (
  <QueryClientProvider client={client}>{children}</QueryClientProvider>
);

beforeEach(() => {
  vi.clearAllMocks();
  client = new QueryClient({ defaultOptions: { mutations: { retry: false } } });
  client.setQueryData(key, ['food']);
});

describe('tag mutations', () => {
  it('adds a tag to the list at once, without a duplicate', async () => {
    addTag.mockReturnValue(new Promise(() => {}));
    const { result } = renderHook(() => useAddTransactionTag(), { wrapper });
    act(() => result.current.mutate({ transactionId: 't1', tagName: ' travel ' }));
    await waitFor(() => expect(client.getQueryData(key)).toEqual(['food', 'travel']));

    act(() => result.current.mutate({ transactionId: 't1', tagName: 'FOOD' }));
    await waitFor(() => expect(client.getQueryData(key)).toEqual(['food', 'travel']));
  });

  it('puts the list back when the backend refuses', async () => {
    removeTag.mockRejectedValue(new Error('refused'));
    const { result } = renderHook(() => useRemoveTransactionTag(), { wrapper });
    act(() => result.current.mutate({ transactionId: 't1', tagName: 'Food' }));
    await waitFor(() => expect(result.current.isError).toBe(true));
    expect(client.getQueryData(key)).toEqual(['food']);
  });
});
