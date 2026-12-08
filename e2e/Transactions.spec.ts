import { test, expect } from './fixtures/tauriMock';

// U-26: the list is a date-grouped feed with an inspector beside it; the
// full detail page is one click away ("Open full page").
test.describe('Transactions List & Detail', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/#/transactions');
  });

  const row = (page: import('@playwright/test').Page, merchant: string) =>
    page.getByRole('main').getByRole('button', { name: new RegExp(merchant) });

  test('should render the transactions feed and search input', async ({ page }) => {
    await expect(page.locator('h1:has-text("All Transactions")')).toBeVisible();
    await expect(page.getByRole('textbox', { name: 'Search transactions' })).toBeVisible();
    await expect(row(page, 'Amazon Pay India')).toBeVisible();
    await expect(row(page, 'Amazon Pay India')).toContainText('DEBIT');
  });

  test('a row opens the inspector, which opens the full page, and Back returns', async ({
    page,
  }) => {
    await row(page, 'Amazon Pay India').click();
    await page.getByRole('button', { name: 'Open full page' }).click();
    await expect(page).toHaveURL(/\/transactions\/.+/);

    await page.getByRole('button', { name: 'Back to transactions' }).click();
    await expect(page).toHaveURL(/\/transactions$/);
    await expect(page.locator('h1:has-text("All Transactions")')).toBeVisible();
  });

  test('detail page: editing the merchant and saving confirms the save', async ({ page }) => {
    await page.goto('/#/transactions/tx_1');
    const merchantInput = page.locator('#merchant-name');
    await expect(merchantInput).toBeVisible();
    await merchantInput.fill('Amazon Pay India (corrected)');

    await page.getByRole('button', { name: /Save Changes/ }).click();
    await expect(page.getByText('Changes saved successfully.')).toBeVisible();
  });

  test('detail page: renders source evidence and view-source dialog', async ({ page }) => {
    await page.goto('/#/transactions/tx_1');
    await expect(page.getByText('Source Evidence').first()).toBeVisible();
    await page.getByRole('button', { name: /View Raw Source/ }).click();
    await expect(page.getByText('Transaction Source Data')).toBeVisible();
  });

  test('should filter transactions based on search query', async ({ page }) => {
    const searchInput = page.getByRole('textbox', { name: 'Search transactions' });
    await searchInput.fill('amazon');
    await searchInput.press('Enter');
    await expect(row(page, 'Amazon Pay India')).toBeVisible();
    await expect(row(page, 'Swiggy')).toHaveCount(0);
  });

  test('the header shows the total count', async ({ page }) => {
    const header = page.locator('h1:has-text("All Transactions")').locator('..');
    await expect(header).toContainText('3');
  });
});
