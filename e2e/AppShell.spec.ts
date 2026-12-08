import { test, expect } from './fixtures/tauriMock';

test.describe('AppShell & Navigation - Rigorous Verification', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/');
  });

  test('should render the sidebar and core navigation items correctly', async ({ page }) => {
    const sidebar = page.locator('aside');
    await expect(sidebar).toBeVisible();
    await expect(page.locator('text=Dinero').first()).toBeVisible();

    // U-26: the sidebar was regrouped (Workspace / Ledger) and renamed.
    const navItems = [
      'Command Center',
      'Review Inbox',
      'Statements',
      'All Transactions',
      'Accounts',
      'Spending limits',
      'Settings',
    ];
    for (const item of navItems) {
      const navLink = page.locator('aside').getByRole('link', { name: new RegExp(`^${item}`) });
      await expect(navLink).toBeVisible();
      expect(await navLink.getAttribute('href')).not.toBeNull();
    }
  });

  test('should highlight the active navigation item and navigate correctly', async ({ page }) => {
    // U-26: the active item is marked with aria-current="page".
    const transactionsLink = page.locator('aside').getByRole('link', { name: 'All Transactions' });
    await transactionsLink.click();
    await expect(page).toHaveURL(/.*\/transactions/);
    await expect(transactionsLink.locator('[aria-current="page"]')).toHaveCount(1);

    const settingsLink = page.locator('aside').getByRole('link', { name: 'Settings' });
    await settingsLink.click();
    await expect(page).toHaveURL(/.*\/settings/);
    await expect(settingsLink.locator('[aria-current="page"]')).toHaveCount(1);
    await expect(transactionsLink.locator('[aria-current="page"]')).toHaveCount(0);
  });

  // G16 fix: a fresh page load (rather than chaining off the Transactions
  // navigation above) — Settings makes several concurrent data fetches on
  // mount, and this keeps the assertion isolated from unrelated flakiness
  // elsewhere in the app shell.
  // U-26: Spending limits is a sidebar item; it opens Settings > Budgets.
  test('the Spending limits nav item opens the Budgets settings', async ({ page }) => {
    await page.locator('aside').getByRole('link', { name: 'Spending limits' }).click();
    await expect(page).toHaveURL(/.*\/settings\?section=budgets/);
  });

  test('should display healthy core engine status', async ({ page }) => {
    // U-26: the status line reads "Engine Online" in the sidebar footer.
    await expect(page.getByText('Engine Online')).toBeVisible();
  });

  // TASK-FE-018 fix (found while adjacent, same bug class already fixed
  // repeatedly this session): AppLayout's real listener is registered
  // under the actual snake_case event name (db_corrupted,
  // AppEvent::DbCorrupted in events.rs), not the illustrative dotted name
  // this test used to dispatch -- the wait/dispatch never matched anything
  // real, even though the recovery UI itself was already correctly wired.
  test('should display CorruptedDatabaseRecovery UI on db_corrupted event', async ({ page }) => {
    await expect(page.locator('aside')).toBeVisible();

    // Wait for AppLayout to dynamically load @tauri-apps/api/event and register the listener
    await page.waitForFunction(
      () =>
        (window as unknown as { __TAURI_LISTENERS__: Record<string, unknown> })
          .__TAURI_LISTENERS__ &&
        (window as unknown as { __TAURI_LISTENERS__: Record<string, unknown> }).__TAURI_LISTENERS__[
          'db_corrupted'
        ]
    );

    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: { event: 'db_corrupted', payload: {} },
        })
      );
    });

    await expect(page.locator('text="Database Corrupted"')).toBeVisible();
    await expect(page.getByText(/The SQLite integrity check failed\./)).toBeVisible();

    // Recovery button should be present
    const recoveryBtn = page.locator('button:has-text("Restore from Backup")').first();
    await expect(recoveryBtn).toBeVisible();

    // Ensure it overlays the app entirely
    await expect(page.locator('aside')).not.toBeInViewport();
  });

  // TASK-FE-016 fix: this test previously dispatched an illustrative
  // dotted event name ('license.clock_skew') that AppLayout never actually
  // listened for -- the real backend event of that name
  // (AppEvent::LicenseClockSkew -> "license_clock_skew") is defined but
  // never emitted anywhere in the crate (grepped); the ad-hoc listener this
  // test was built against was 100% dead code, unreachable in production
  // regardless of the real lock cause (grace expiry, invalid JWT, etc, not
  // just clock skew). The real, reactive channel is useLicenseStore
  // mirroring the `license_state_changed` broadcast (Doc 30's own explicit
  // spec for this task), which is what LicenseLockOverlay now subscribes
  // to. Also: the old assertion that the sidebar leaves the viewport
  // directly contradicted Doc 30's own task text ("blocking write
  // interactions but explicitly still allowing navigation to read-only
  // views ... and to the reactivation flow") -- corrected to assert the
  // opposite, that navigation stays reachable.
  //
  // Area 9 verification-pass fix: the first fix above stopped short --
  // it only proved the sidebar stayed clickable, not that a destination
  // route's actual content became visible. The overlay was still an
  // opaque `absolute inset-0` scrim over the whole content pane on every
  // route, so "read-only navigation" changed the URL behind an invisible
  // wall. Now a non-dismissable banner instead of a scrim -- this test
  // additionally navigates to Transactions while locked and asserts its
  // real content (not just the URL) is visible.
  test("should display License Locked banner on license_state_changed(LOCKED), prevent dismissal, and leave every route's content visible", async ({
    page,
  }) => {
    await expect(page.locator('aside')).toBeVisible();

    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: {
            event: 'license_state_changed',
            payload: {
              state: 'LOCKED',
              is_active: false,
              license_key_masked: null,
              plan_id: null,
              billing_interval: null,
              expiry_date: null,
              days_remaining: null,
            },
          },
        })
      );
    });

    await expect(page.getByText('License Locked.')).toBeVisible();

    // Should NOT have a close/dismiss button of any kind.
    await expect(page.locator('button:has-text("Close")')).toHaveCount(0);
    await expect(page.locator('button:has-text("Dismiss")')).toHaveCount(0);

    // Per spec: read-only navigation and the reactivation flow both stay
    // reachable, and the destination page's real content is visible, not
    // hidden behind the lock banner.
    await expect(page.locator('aside')).toBeInViewport();
    await page.locator('a[href="#/transactions"]').click();
    await expect(page).toHaveURL(/.*\/transactions/);
    await expect(page.locator('h1:has-text("All Transactions")')).toBeVisible();
    await expect(page.getByText('License Locked.')).toBeVisible();

    await page.locator('button:has-text("Reactivate")').click();
    await expect(page).toHaveURL(/.*\/settings/);
  });

  test('License Locked overlay dismisses reactively when a background revalidation restores ACTIVE', async ({
    page,
  }) => {
    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: {
            event: 'license_state_changed',
            payload: {
              state: 'LOCKED',
              is_active: false,
              license_key_masked: null,
              plan_id: null,
              billing_interval: null,
              expiry_date: null,
              days_remaining: null,
            },
          },
        })
      );
    });
    await expect(page.getByText('License Locked.')).toBeVisible();

    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: {
            event: 'license_state_changed',
            payload: {
              state: 'ACTIVE',
              is_active: true,
              license_key_masked: null,
              plan_id: 'pro',
              billing_interval: 'monthly',
              expiry_date: null,
              days_remaining: null,
            },
          },
        })
      );
    });
    await expect(page.getByText('License Locked.')).not.toBeVisible();
  });

  test('Grace Period banner shows days remaining and a working Retry validation action', async ({
    page,
  }) => {
    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: {
            event: 'license_state_changed',
            payload: {
              state: 'GRACE',
              is_active: true,
              license_key_masked: null,
              plan_id: 'pro',
              billing_interval: 'monthly',
              expiry_date: null,
              days_remaining: 4,
            },
          },
        })
      );
    });

    await expect(page.getByText(/grace period/i)).toBeVisible();
    await expect(page.getByText(/4 days left/i)).toBeVisible();

    await page.locator('button:has-text("Retry validation now")').click();
    // A successful refresh resolves ACTIVE via the mock; the banner should
    // clear reactively, same as the overlay.
    await expect(page.getByText(/grace period/i)).not.toBeVisible();
  });

  // TASK-DESK-003: the real event is `background_task_progress` (Document
  // 19 §15's authoritative event catalog) -- a single event whose `status`
  // field distinguishes running from finished, not the separate
  // `task_started`/`task_completed` names an earlier fix used, which don't
  // appear anywhere in Document 19's 10-event catalog.
  test('should display global background task indicator without blocking UI', async ({ page }) => {
    await expect(page.locator('aside')).toBeVisible();

    // Wait for listener
    await page.waitForFunction(
      () =>
        (window as unknown as { __TAURI_LISTENERS__: Record<string, unknown> })
          .__TAURI_LISTENERS__ &&
        (window as unknown as { __TAURI_LISTENERS__: Record<string, unknown> }).__TAURI_LISTENERS__[
          'background_task_progress'
        ]
    );

    // Trigger start (a single running task)
    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: {
            event: 'background_task_progress',
            payload: {
              task_id: 'task_1',
              task_type: 'statement_parse',
              label: 'Syncing with remote vault...',
              current: 10,
              total: 100,
              eta_seconds: 30,
              status: 'running',
              progress_pct: 10,
              status_message: 'Syncing with remote vault...',
            },
          },
        })
      );
    });

    // U-26: tasks show in the sidebar notification centre (the single owner
    // of background-task status); historical scans have their own stream.
    const indicator = page.getByTestId('sidebar-notification-center');
    await expect(indicator).toBeVisible();
    await expect(indicator).toContainText('Syncing with remote vault...');

    // UI should STILL be interactive (not blocked)
    await page.locator('aside').getByRole('link', { name: 'Settings' }).click();
    await expect(page).toHaveURL(/.*\/settings/);

    // Trigger completion
    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: {
            event: 'background_task_progress',
            payload: {
              task_id: 'task_1',
              task_type: 'statement_parse',
              label: 'Syncing with remote vault...',
              current: 100,
              total: 100,
              eta_seconds: null,
              status: 'completed',
              progress_pct: 100,
              status_message: 'Done',
            },
          },
        })
      );
    });

    // No task is running any more.
    await expect(indicator).not.toContainText('1 Active Process');
  });

  test('should aggregate multiple concurrent background tasks with expandable detail', async ({
    page,
  }) => {
    await expect(page.locator('aside')).toBeVisible();
    await page.waitForFunction(
      () =>
        (window as unknown as { __TAURI_LISTENERS__: Record<string, unknown> })
          .__TAURI_LISTENERS__ &&
        (window as unknown as { __TAURI_LISTENERS__: Record<string, unknown> }).__TAURI_LISTENERS__[
          'background_task_progress'
        ]
    );

    const dispatchProgress = (taskId: string, label: string) =>
      page.evaluate(
        ([id, lbl]) => {
          window.dispatchEvent(
            new CustomEvent('test-tauri-event', {
              detail: {
                event: 'background_task_progress',
                payload: {
                  task_id: id,
                  task_type: 'statement_parse',
                  label: lbl,
                  current: 1,
                  total: 10,
                  eta_seconds: 5,
                  status: 'running',
                  progress_pct: 10,
                  status_message: lbl,
                },
              },
            })
          );
        },
        [taskId, label]
      );

    await dispatchProgress('task_a', 'Scanning account A');
    await dispatchProgress('task_b', 'Scanning account B');

    const indicator = page.getByTestId('sidebar-notification-center');
    await expect(indicator).toBeVisible();
    await expect(indicator).toContainText('2 Active Processes');

    await indicator.getByRole('button', { name: 'Expand notifications' }).click();
    await expect(indicator).toContainText('Scanning account A');
    await expect(indicator).toContainText('Scanning account B');
  });

  // Doc 30 TASK-DESK-004 acceptance: `test_keychain_denial_shows_blocking_overlay`.
  // A denied Keychain is a hard-fail: a persistent, full-screen,
  // non-dismissable overlay with a direct System Settings link -- distinct
  // from the dismissable toast the file-access soft-fail case gets
  // (StatementUpload.spec.ts).
  test('should show a persistent, non-dismissable blocking overlay on Keychain denial', async ({
    page,
  }) => {
    await expect(page.locator('aside')).toBeVisible();
    await page.waitForFunction(
      () =>
        (window as unknown as { __TAURI_LISTENERS__: Record<string, unknown> })
          .__TAURI_LISTENERS__ &&
        (window as unknown as { __TAURI_LISTENERS__: Record<string, unknown> }).__TAURI_LISTENERS__[
          'system_warning'
        ]
    );

    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: {
            event: 'system_warning',
            payload: {
              warning_type: 'keychain_denied',
              message:
                'Dinero cannot access the macOS Keychain, which is required to encrypt your data.',
              severity: 'hard_fail',
            },
          },
        })
      );
    });

    const overlay = page.getByTestId('permission-denied-overlay');
    await expect(overlay).toBeVisible();
    await expect(overlay).toHaveAttribute('aria-modal', 'true');
    await expect(overlay.getByRole('button', { name: /Open System Settings/i })).toBeVisible();

    // Non-dismissable: there is no close/dismiss control at all.
    await expect(overlay.getByRole('button', { name: /dismiss/i })).toHaveCount(0);
    await expect(overlay.locator('[aria-label*="Close" i], [aria-label*="Dismiss" i]')).toHaveCount(
      0
    );
  });
});
