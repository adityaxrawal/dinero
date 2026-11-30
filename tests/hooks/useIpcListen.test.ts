// Audit L1: Tauri's unlisten throws when a listener is released twice or after
// the webview dropped it. The hook must release each subscription at most once
// and never let that error escape.
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { renderHook } from '@testing-library/react';
import { useIpcListen } from '@/hooks/useIpcListen';

const listen = vi.fn();
vi.mock('@tauri-apps/api/event', () => ({ listen: (...args: unknown[]) => listen(...args) }));

/** An unlisten that behaves like Tauri's: a second call throws. */
function strictUnlisten() {
  let called = false;
  return vi.fn(() => {
    if (called)
      throw new TypeError("undefined is not an object (evaluating 'listeners[eventId].handlerId')");
    called = true;
  });
}

beforeEach(() => listen.mockReset());

describe('useIpcListen', () => {
  it('releases a subscription that resolves after unmount exactly once', async () => {
    const unlisten = strictUnlisten();
    let resolveListen!: (fn: () => void) => void;
    listen.mockReturnValue(new Promise((r) => (resolveListen = r)));
    const { unmount } = renderHook(() => useIpcListen('evt', () => {}));
    unmount(); // StrictMode-style teardown before listen() resolves
    resolveListen(unlisten);
    await vi.waitFor(() => expect(unlisten).toHaveBeenCalledTimes(1));
  });

  it('does not throw when the webview already dropped the listener', async () => {
    const unlisten = vi.fn(() => {
      throw new TypeError('listeners[eventId].handlerId');
    });
    listen.mockResolvedValue(unlisten);
    const { unmount } = renderHook(() => useIpcListen('evt', () => {}));
    await vi.waitFor(() => expect(listen).toHaveBeenCalled());
    await Promise.resolve();
    expect(() => unmount()).not.toThrow();
  });
});
