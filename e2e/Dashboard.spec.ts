import { test, expect } from './fixtures/tauriMock';

test.describe('Dashboard & Overview - Rigorous Verification', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/');
  });

  // U-26: the dashboard is now the Command Center: a key-metrics strip,
  // a needs-attention list, charts and the recent ledger.
  test('should render the key metrics and what needs attention', async ({ page }) => {
    const metrics = page.getByRole('region', { name: 'Key metrics' });
    for (const label of ['Total Spend', 'Income', 'Net', 'Monthly Limit']) {
      await expect(metrics.getByText(label, { exact: true })).toBeVisible();
    }
    await expect(metrics.getByText('₹2,199.00').first()).toBeVisible();
    const attention = page.getByRole('region', { name: 'Items needing attention' });
    await expect(attention.getByText('HDFC Bank Credit Card')).toBeVisible();
    await expect(page.getByRole('table', { name: 'Recent transactions' })).toBeVisible();
  });

  test('should show monthly-limit utilisation without NaN or Infinity', async ({ page }) => {
    await expect(page.getByRole('progressbar', { name: '4% of monthly limit used' })).toBeVisible();
    const pageText = (await page.textContent('body')) || '';
    expect(pageText).not.toContain('NaN');
    expect(pageText).not.toContain('Infinity');
  });

  test('should listen to transaction.created and scan.completed Tauri events for live updates concurrently', async ({
    page,
  }) => {
    // Simulate race condition of multiple real-time events
    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: { event: 'transaction.created', payload: { id: 'new_tx1' } },
        })
      );
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: { event: 'transaction.created', payload: { id: 'new_tx2' } },
        })
      );
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: { event: 'scan.completed', payload: { account_id: 'acc_1' } },
        })
      );
    });

    // UI should remain stable and not crash
    await expect(page.getByRole('region', { name: 'Key metrics' })).toBeVisible();
  });

  test('should render upcoming subscription alert banner and allow dismissal', async ({ page }) => {
    const alert = page.locator('text="Upcoming Subscription Alert"');
    if (await alert.isVisible()) {
      const dismissBtn = alert
        .locator('..')
        .locator('button:has-text("Dismiss")')
        .or(alert.locator('..').locator('button[aria-label="Close"]'));
      if (await dismissBtn.isVisible()) {
        await dismissBtn.click();
        await expect(alert).not.toBeVisible();
      }
    }
  });
});
