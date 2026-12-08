import { test, expect } from './fixtures/tauriMock';

test.describe('Onboarding Flow - Rigorous Verification', () => {
  test.beforeEach(async ({ page }) => {
    // Clear the mock onboarded flag for these specific tests
    await page.addInitScript(() => window.localStorage.removeItem('dinero_onboarded'));
    await page.goto('/#/onboarding');
  });

  test('should enforce timezone, boundary limits, and strictly gate completion', async ({
    page,
  }) => {
    // TASK-FE-004: WelcomeScreen and NetworkDisclosureScreen now gate entry
    // into the rest of onboarding, each requiring its own explicit click —
    // never a timed auto-advance.
    await expect(page.locator('text="Welcome to Dinero"')).toBeVisible();
    await page.click('button:has-text("Get Started")');

    await expect(page.locator('text="How Dinero Uses the Network"')).toBeVisible();
    await expect(page.locator('text="Gmail API"')).toBeVisible();
    await expect(page.locator('text="Licensing Backend"')).toBeVisible();
    await page.click('button:has-text("Continue")');

    await expect(page.locator('text="Set Up Your Preferences"')).toBeVisible();

    // Timezone confirmation
    await expect(page.locator('label:has-text("Timezone")')).toBeVisible();

    // Limit boundary tests
    const limitInput = page.locator('input#limit');
    await expect(limitInput).toBeVisible();

    // Test negative/invalid limit (should be disabled or show error)
    await limitInput.fill('-500');
    await page.click('button:has-text("Continue")');
    // We expect the form to either not submit or show a validation error.
    // "Must be > 0" is the real limitError text (Onboarding.tsx); the
    // "Set Up Your Preferences" fallback confirms we're still on this step
    // (title renamed from "Welcome to Dinero" by TASK-FE-004's WelcomeScreen
    // extraction) rather than having incorrectly advanced.
    await expect(
      page.locator('text="Must be > 0"').or(page.locator('text="Set Up Your Preferences"')).first()
    ).toBeVisible();

    await limitInput.fill('60000');

    // Statement preference & LLM config
    await expect(page.locator('label:has-text("Statement Preference")')).toBeVisible();
    await expect(page.locator('label:has-text("Local LLM Model")')).toBeVisible();

    await page.click('button:has-text("Continue")');

    // TASK-FE-006: step 2 is now Gmail consent directly (the months-count
    // dropdown that used to sit here moved to HistoricalScanScreen, after
    // Gmail connects, as a real date-range picker that actually triggers a
    // scan instead of just saving an unused preference).
    // Step 2: Gmail connect screen
    await expect(page.locator('text="Connect your Gmail"')).toBeVisible();
    await expect(
      page.locator('text="We require read-only access to parse financial emails."')
    ).toBeVisible();
    await expect(
      page.locator('text="https://www.googleapis.com/auth/gmail.readonly"')
    ).toBeVisible();

    // Try to finish without connecting
    const finishBtn = page.locator('button:has-text("I Understand, Continue to Google")');
    // Ensure button is disabled or gates completion until token is actually stored

    // We mock the failure of token storage
    await page.evaluate(() => {
      (
        window as unknown as { __MOCK_STATE__: Record<string, boolean> }
      ).__MOCK_STATE__.gmail_failure = true;
    });

    await finishBtn.click();
    // It should show an error and NOT redirect
    await expect(
      page
        .locator('text="Failed to store token"')
        .or(page.locator('text="Authentication failed"'))
        .first()
    ).toBeVisible();
    await expect(page).not.toHaveURL(/.*\/dashboard/);

    // Mock success
    await page.evaluate(() => {
      (
        window as unknown as { __MOCK_STATE__: Record<string, boolean> }
      ).__MOCK_STATE__.gmail_failure = false;
    });

    await finishBtn.click();

    // TASK-FE-006: a successful Gmail connect now advances to the
    // historical-scan step (it needs a real connected account_id to scan)
    // instead of finishing onboarding immediately.
    // U-26: the scan step is a preset + start/end date range picker.
    await expect(page.getByRole('button', { name: 'Select start date' })).toBeVisible();
    await page.click('button:has-text("Skip for now")');

    // TASK-FE-007: the trial-confirmation screen is the real final step now.
    await expect(page.locator('text="Your 14-day free trial has started"')).toBeVisible();
    await page.click('button:has-text("Continue to Dashboard")');

    await page.waitForURL(/.*\/|\/dashboard/);
    await expect(page.getByRole('region', { name: 'Key metrics' })).toBeVisible();
  });
});
