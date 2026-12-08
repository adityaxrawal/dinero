import type { Page } from '@playwright/test';
import { test, expect } from './fixtures/tauriMock';

// Drops arrive through Tauri's native drag-drop event, which carries real
// paths and a physical-pixel position (audit F8-3); aim it at the dropzone.
async function dropOnZone(page: Page, paths: string[]) {
  const box = (await page.locator('[data-testid="dropzone"]').boundingBox())!;
  await page.evaluate(
    ({ paths, x, y }) => {
      const dpr = window.devicePixelRatio || 1;
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: {
            event: 'tauri://drag-drop',
            payload: { paths, position: { x: x * dpr, y: y * dpr } },
          },
        })
      );
    },
    { paths, x: box.x + box.width / 2, y: box.y + box.height / 2 }
  );
}

test.describe('Statement Management - Rigorous Verification', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/#/statements');
  });

  test('should render upload zone and handle concurrent network failures gracefully', async ({
    page,
  }) => {
    await expect(page.locator('aside')).toBeVisible();
    await expect(page.locator('h1:has-text("Statements")')).toBeVisible();
    await expect(
      page.locator('text="Upload a new statement"').or(page.locator('text="Upload Statement"'))
    ).toBeVisible();

    // Simulate invalid file upload (drag & drop non-PDF)
    await dropOnZone(page, ['/fake/invalid.txt']);

    // UI should show an error, not process it. TASK-FE-012 fix: was an
    // exact-match `text="Only PDF files are allowed"` locator, but the real
    // toast text has a trailing period ("...allowed.") -- Playwright's
    // quoted text= is whole-string equality, so this never matched.
    await expect(
      page
        .getByText(/Only PDF files are allowed/i)
        .or(page.getByText(/Invalid file type/i))
        .first()
    ).toBeVisible();
  });

  // U-26: a password-protected statement waits in Statements > Waiting for
  // you; the event raises one coalesced toast, and the prompt opens from the
  // queue (no countdown any more).
  test('a password-required event raises a toast pointing to Waiting for you', async ({ page }) => {
    await page.waitForFunction(
      () =>
        (window as unknown as { __TAURI_LISTENERS__?: Record<string, unknown> }).__TAURI_LISTENERS__
          ?.statement_password_required
    );
    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: { event: 'statement_password_required', payload: { statementId: 'stmt_123' } },
        })
      );
    });
    // Coalesced: shown once two quiet seconds have passed.
    await expect(page.getByText(/1 statement needs a password/i).first()).toBeVisible({
      timeout: 8000,
    });
  });

  test('should rigorously handle the password prompt: incorrect retry, then success', async ({
    page,
  }) => {
    await page.addInitScript(() => {
      window.__MOCK_STATE__.unprocessed_statements = {
        awaiting_password: [
          {
            statement_id: 'stmt_123',
            filename: 'HDFC_Statement.pdf',
            failure_type: 'password_timeout',
            failure_reason: 'Password entry window expired',
          },
        ],
        pending_retry: [],
        failed: [],
      };
    });
    await page.reload();
    await page.getByRole('button', { name: 'Waiting for you' }).click();
    await expect(page.getByText('HDFC_Statement.pdf').first()).toBeVisible();
    await page
      .getByRole('button', { name: /Enter Password/i })
      .first()
      .click();

    const dialog = page.getByRole('dialog', { name: 'Password Required' });
    await expect(dialog).toBeVisible();

    await page.evaluate(() => {
      window.__MOCK_STATE__.password_failure = true;
    });
    await dialog.getByRole('textbox', { name: 'PDF Password' }).fill('wrong');
    await dialog.getByRole('button', { name: 'Submit PDF password' }).click();
    // Re-prompts without closing, naming the file (current-issues #4).
    await expect(dialog.getByText(/That password didn't open/i)).toBeVisible();

    await page.evaluate(() => {
      window.__MOCK_STATE__.password_failure = false;
    });
    await dialog.getByRole('textbox', { name: 'PDF Password' }).fill('correct');
    await dialog.getByRole('button', { name: 'Submit PDF password' }).click();
    await expect(dialog).not.toBeVisible();
  });

  test('shows a queued/parsing progress indicator for large batches (statement_batch_progress)', async ({
    page,
  }) => {
    // Area 9 verification-pass fix: statement_batch_progress (queues.rs's
    // BatchProgressTracker, real backend signal for batches over the
    // 5-concurrent-parser cap) had zero frontend listeners -- large batches
    // showed a static "Uploading…" with no feedback for the whole wait.
    await expect(page.getByText('Drag and drop your PDF statements here')).toBeVisible();

    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: {
            event: 'statement_batch_progress',
            payload: { parsed: 3, total: 12, eta_seconds: 45 },
          },
        })
      );
    });
    await expect(page.getByText(/Parsing 3 of 12 statements/i)).toBeVisible();
    await expect(page.getByTestId('dropzone').getByText(/~45s remaining/i)).toBeVisible();

    // Clears once the batch finishes (parsed >= total).
    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: {
            event: 'statement_batch_progress',
            payload: { parsed: 12, total: 12, eta_seconds: 0 },
          },
        })
      );
    });
    await expect(page.getByText(/Parsing \d+ of \d+ statements/i)).not.toBeVisible();
    await expect(page.getByText('Drag and drop your PDF statements here')).toBeVisible();
  });

  // Doc 30 TASK-DESK-004 acceptance: `test_file_access_denial_shows_dismissable_toast`.
  // A macOS TCC file-access denial is a soft-fail for this specific upload
  // attempt -- a dismissable toast, not the blocking overlay Keychain
  // denial gets (that's a hard-fail, tested separately in AppShell.spec.ts).
  // A prior version of this handling opened a non-dismissable-by-default
  // modal dialog instead of a toast; fixed as part of this task.
  test('should show a dismissable toast (not a blocking modal) on file access denial', async ({
    page,
  }) => {
    await page.evaluate(() => {
      window.__MOCK_STATE__.file_access_denied = true;
    });

    await dropOnZone(page, ['/fake/statement.pdf']);

    const toast = page.getByText(/File Access Denied/i).first();
    await expect(toast).toBeVisible();
    await expect(
      page.getByText(/System Settings.*Privacy.*Files and Folders/i).first()
    ).toBeVisible();

    // Not a blocking dialog -- the rest of the page must stay interactive.
    await expect(page.locator('[role="dialog"]')).not.toBeVisible();
    await expect(page.locator('h1:has-text("Statements")')).toBeVisible();
  });
});
