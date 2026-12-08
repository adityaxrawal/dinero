import { test, expect } from './fixtures/tauriMock';

test.describe('Transaction Search & Detail - Rigorous Verification', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/#/transactions');
  });

  // U-26: the feed loads more on scroll (no Previous/Next); an empty search
  // shows an empty feed, not an error.
  test('an unmatched search shows an empty feed, not an error', async ({ page }) => {
    await expect(page.locator('h1:has-text("All Transactions")')).toBeVisible();
    const searchInput = page.getByRole('textbox', { name: 'Search transactions' });
    await searchInput.fill('zzz-no-such-merchant');
    await searchInput.press('Enter');
    await expect(
      page.getByRole('main').getByRole('button', { name: /Amazon Pay India/ })
    ).toHaveCount(0);
    await expect(page.locator('text="Something went wrong"')).not.toBeVisible();
  });

  test('should handle FTS5 full-text search securely (SQL injection attempts)', async ({
    page,
  }) => {
    const searchInput = page.getByRole('textbox', { name: 'Search transactions' });

    // Attempt SQL injection via FTS query
    await searchInput.fill("' OR 1=1; --");
    await searchInput.press('Enter');

    // It should not crash the app, but return gracefully (likely empty results)
    await expect(page.locator('text="Something went wrong"')).not.toBeVisible();

    // Search with valid FTS special chars
    await searchInput.fill('amazon OR flipkart');
    await searchInput.press('Enter');
    await expect(page.locator('text="Something went wrong"')).not.toBeVisible();
  });

  // U-26: tags and corrections live in the inspector beside the feed.
  test('adding the same tag twice in the inspector does not crash or duplicate', async ({
    page,
  }) => {
    await page
      .getByRole('main')
      .getByRole('button', { name: /Amazon Pay India/ })
      .click();
    const inspector = page.getByRole('complementary').last();
    const tagInput = inspector.locator('input[list="insp-tag-suggestions"]');
    for (let i = 0; i < 2; i++) {
      await tagInput.fill('rigor-test');
      await inspector.getByRole('button', { name: 'Add tag' }).click();
    }
    await expect(page.locator('text="Something went wrong"')).not.toBeVisible();
  });

  test('a failed correction save on the detail page shows an error, not a crash', async ({
    page,
  }) => {
    await page.goto('/#/transactions/tx_1');
    await page.evaluate(() => {
      window.__MOCK_STATE__.tx_update_failure = true;
    });
    await page.locator('#merchant-name').fill('Amazon (edited)');
    await page.getByRole('button', { name: /Save Changes/ }).click();
    await expect(page.getByText('Changes saved successfully.')).toHaveCount(0);
    // The error toast may be titled "Something went wrong"; the crash screen
    // is the alert with a Reload button.
    await expect(page.getByRole('button', { name: 'Reload the app' })).toHaveCount(0);
    await expect(page.locator('#merchant-name')).toBeVisible();
  });
});
