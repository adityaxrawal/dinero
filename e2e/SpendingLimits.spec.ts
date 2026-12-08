import { test, expect } from './fixtures/tauriMock';

test.describe('Spending Limits - Rigorous Verification', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/#/spending-limits');
    await page.waitForSelector('h1', { timeout: 10000 }).catch(() => {});
    await page.waitForTimeout(300);
  });

  test('should validate input bounds and prevent saving invalid state', async ({ page }) => {
    // U-26: /spending-limits opens Settings > Budgets.
    const input = page.locator('input#global-limit');
    await expect(input).toBeVisible();

    // Fill negative number
    await input.fill('-1000');

    const saveBtn = page.getByRole('button', { name: /Save Changes/ });
    await saveBtn.click();
    await expect(page.getByText('Invalid limit').first()).toBeVisible();

    // Overflow is refused too.
    await input.fill('99999999999999999');
    await saveBtn.click();
    await expect(page.getByText('Too large').first()).toBeVisible();
  });

  test('should correctly reflect boolean state for threshold toggles', async ({ page }) => {
    // A toggle button; aria-pressed carries its state.
    const btn80 = page.getByRole('button', { name: /^80%/ });
    await expect(btn80).toBeVisible();
    const initialState = await btn80.getAttribute('aria-pressed');
    await btn80.click();
    await expect(btn80).toHaveAttribute('aria-pressed', initialState === 'true' ? 'false' : 'true');
  });

  test('should display in-app notification on alert_threshold_crossed Tauri event dynamically', async ({
    page,
  }) => {
    // Wait for AppLayout to dynamically load @tauri-apps/api/event and register the listener
    await page.waitForFunction(
      () =>
        (window as unknown as { __TAURI_LISTENERS__: Record<string, unknown> })
          .__TAURI_LISTENERS__ &&
        (window as unknown as { __TAURI_LISTENERS__: Record<string, unknown> }).__TAURI_LISTENERS__[
          'alert_threshold_crossed'
        ]
    );

    await page.evaluate(() => {
      window.dispatchEvent(
        new CustomEvent('test-tauri-event', {
          detail: {
            event: 'alert_threshold_crossed',
            // U-26: the real AlertThresholdPayload shape.
            payload: {
              transaction_id: 'tx_1',
              alert_type: 'category_budget_FOOD_90',
              message: 'FOOD exceeded 90% of budget',
            },
          },
        })
      );
    });
    // Assuming a toast or banner appears specifically checking for dynamic message
    await expect(page.getByText('Spending Alert').first()).toBeVisible();
    await expect(page.getByText('FOOD exceeded 90% of budget').first()).toBeVisible();
  });
});
