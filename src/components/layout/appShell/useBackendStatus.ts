/**
 * Polls backend health and exposes the recovery actions for a corrupted database.
 */
import { useState, useEffect, useCallback } from 'react';
import { useNavigate } from 'react-router-dom';
import { API } from '@/lib/ipc';
import { isTauriRuntime } from '@/lib/tauriRuntime';
import { useLicenseStore } from '@/stores/useLicenseStore';
import { toast } from '@/hooks/use-toast';
import { releaseListener } from '@/hooks/useIpcListen';
import { getErrorToast } from '@/lib/errorMapping';

const CORRUPTION_EVENT = 'db_corrupted';

const START_FRESH_WARNING =
  'Start fresh? This permanently deletes all local data (transactions, statements, settings) and returns you to onboarding. This cannot be undone.';

/** Confirms a destructive recovery choice before acting. */
async function askConfirm(warning: string): Promise<boolean> {
  try {
    const { ask } = await import('@tauri-apps/plugin-dialog');
    return await ask(warning, { title: 'Start Fresh', kind: 'warning' });
  } catch {
    return confirm(warning);
  }
}

/** Polls backend health and exposes the corrupted-database recovery actions. */
export function useBackendStatus() {
  const navigate = useNavigate();
  const [backendStatus, setBackendStatus] = useState<'healthy' | 'offline' | 'corrupted'>(
    'healthy'
  );
  const [isRestoring, setIsRestoring] = useState(false);
  const [isStartingFresh, setIsStartingFresh] = useState(false);
  const hydrateLicenseStore = useLicenseStore((s) => s.hydrate);

  const handleRestoreBackup = useCallback(async () => {
    setIsRestoring(true);
    try {
      await API.db.restoreBackup();
      setBackendStatus('healthy');
    } catch (err) {
      console.error('Restore backup failed:', err);
      toast({ variant: 'destructive', ...getErrorToast(err, 'Could not restore the backup.') });
    } finally {
      setIsRestoring(false);
    }
  }, []);

  const handleStartFresh = useCallback(async () => {
    if (!(await askConfirm(START_FRESH_WARNING))) return;

    setIsStartingFresh(true);
    try {
      await API.db.deleteAccount();
      window.location.reload();
    } catch (err) {
      console.error('Start fresh failed:', err);
      toast({ variant: 'destructive', ...getErrorToast(err, 'Could not reset the app data.') });
      setIsStartingFresh(false);
    }
  }, []);

  useEffect(() => {
    // Onboarding state lives in the database, so a reset database also means
    // onboarding again. An install onboarded before the network disclosure
    // existed is shown just that screen (review P4).
    if (isTauriRuntime()) {
      API.onboarding
        .status()
        .then((s) => {
          if (!s.onboarded) navigate('/onboarding', { replace: true });
          else if (!s.network_consent)
            navigate('/onboarding', { replace: true, state: { consentOnly: true } });
        })
        .catch((err) => console.error('Failed to read onboarding status:', err));
    }

    /** Runs an action only while the database is usable. */
    const ifNotCorrupted = (next: 'healthy' | 'offline') => (prev: typeof backendStatus) =>
      prev === 'healthy' || prev === 'offline' ? next : prev;

    API.status
      .check()
      .then((result) => setBackendStatus(ifNotCorrupted(result.status as 'healthy')))
      .catch(() => setBackendStatus(ifNotCorrupted('offline')));

    hydrateLicenseStore();

    const unlisteners: (() => void)[] = [];
    let cancelled = false;

    /** Starts the health poll. */
    const setup = async () => {
      let listen;
      try {
        const m = await import('@tauri-apps/api/event');
        listen = m.listen;
      } catch {
        return;
      }
      if (!listen) return;

      const unlisten = await listen(CORRUPTION_EVENT, () => setBackendStatus('corrupted'));
      // Released at once if the effect was cleaned up while subscribing.
      if (cancelled) releaseListener(unlisten);
      else unlisteners.push(unlisten);
    };

    setup().catch(console.error);
    return () => {
      cancelled = true;
      unlisteners.forEach(releaseListener);
    };
  }, [navigate, hydrateLicenseStore]);

  return {
    backendStatus,
    isRestoring,
    isStartingFresh,
    handleRestoreBackup,
    handleStartFresh,
  };
}
