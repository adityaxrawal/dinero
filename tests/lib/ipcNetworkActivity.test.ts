// Audit L2: settings_get_network_activity requires `page` and `pageSize`;
// calling it bare failed every time the privacy screen opened.
import { describe, it, expect, vi } from 'vitest';

const invoke = vi.fn().mockResolvedValue({ entries: [{ id: 'a' }] });
vi.mock('@tauri-apps/api/core', () => ({ invoke: (...args: unknown[]) => invoke(...args) }));

import { API } from '@/lib/ipc';

describe('API.network.getActivityList', () => {
  it('passes a 1-based page and a page size within the backend limit', async () => {
    const rows = await API.network.getActivityList();
    expect(rows).toEqual([{ id: 'a' }]);
    const [command, args] = invoke.mock.calls[0];
    expect(command).toBe('settings_get_network_activity');
    expect(args).toEqual({ page: 1, pageSize: 200 });
  });
});
