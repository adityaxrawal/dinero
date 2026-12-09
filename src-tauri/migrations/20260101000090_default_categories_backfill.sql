-- UI-backend audit 2026-12-09: transactions whose counterparty already says
-- what they are start categorized (see reconciliation::canonical::
-- default_category). Backfill the ones booked before that rule; a category
-- someone already set is never touched.
UPDATE transactions SET category_id = 'cat_transfers'
 WHERE category_id IS NULL
   AND (counterparty_kind = 'own_account' OR channel = 'internal_transfer')
   AND EXISTS (SELECT 1 FROM categories WHERE id = 'cat_transfers' AND is_deleted = 0);

UPDATE transactions SET category_id = 'cat_income_salary'
 WHERE category_id IS NULL AND counterparty_kind = 'employer' AND direction = 'credit'
   AND EXISTS (SELECT 1 FROM categories WHERE id = 'cat_income_salary' AND is_deleted = 0);
