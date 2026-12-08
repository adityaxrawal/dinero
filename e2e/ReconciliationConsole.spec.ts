import { test, expect } from './fixtures/tauriMock';

// U-26: the console is now the Review Inbox: two tabs (possible duplicates,
// needs details) and an inspector beside the queue instead of a detail page.
test.describe('Review Inbox - Rigorous Verification', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/#/reconciliation');
  });

  test('should render both queues with pending clusters and entries needing details', async ({
    page,
  }) => {
    await expect(page.locator('h1:has-text("Review Inbox")')).toBeVisible();
    await expect(page.getByRole('tab', { name: 'Possible duplicates 2' })).toBeVisible();
    await expect(page.getByRole('button', { name: /Amazon.in/ })).toBeVisible();

    await page.getByRole('tab', { name: 'Needs details 1' }).click();
    await expect(page.getByText('Unknown card or bank')).toBeVisible();
  });

  test('the cluster inspector compares side by side and resolves via confirm_match', async ({
    page,
  }) => {
    await page.getByRole('button', { name: /Amazon.in/ }).click();
    const inspector = page.getByRole('complementary', { name: 'Cluster detail' });
    // No fabricated confidence badge (TASK-FE-013).
    await expect(inspector.getByText(/Confidence:/i)).toHaveCount(0);
    await expect(inspector.getByText('New Evidence')).toBeVisible();
    await expect(inspector.getByText('Invalid Date')).toHaveCount(0);

    const confirmBtn = inspector.getByRole('button', { name: 'Confirm Selected Match' });
    await expect(confirmBtn).toBeDisabled();
    await inspector.getByRole('button', { name: /^Existing Match A/ }).click();
    await expect(confirmBtn).toBeEnabled();
    await confirmBtn.click();

    await expect(page.getByText('Matched to existing').first()).toBeVisible();
  });

  test('resolution failure keeps the cluster open with an error toast', async ({ page }) => {
    await page.evaluate(() => {
      window.__MOCK_STATE__.resolve_failure = true;
    });
    await page.getByRole('button', { name: /Amazon.in/ }).click();
    const inspector = page.getByRole('complementary', { name: 'Cluster detail' });
    await inspector.getByRole('button', { name: /^Existing Match A/ }).click();
    await inspector.getByRole('button', { name: 'Confirm Selected Match' }).click();

    await expect(page.getByText('Connection problem').first()).toBeVisible();
    await expect(inspector).toBeVisible();
  });

  test('empty state shows a positive "All Caught Up" confirmation, not a blank page', async ({
    page,
  }) => {
    await page.addInitScript(() => {
      window.__MOCK_STATE__.no_clusters = true;
      window.__MOCK_STATE__.unassigned_transactions = [];
    });
    await page.reload();
    await expect(page.getByText(/All Caught Up/i)).toBeVisible();
  });
});
