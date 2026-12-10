-- Statement parser audit 2026-12-09, P-21: the opening balance (a card's
-- previous balance) the statement prints, in minor units, so the review can
-- show whether the rows add up to the closing balance.
ALTER TABLE statement_drafts ADD COLUMN opening_balance INTEGER;
