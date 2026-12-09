-- Gap F20/F21 (UI-backend audit 2026-12-09).
-- instruments.balance_as_of: when the reported current_balance was true
-- (alert time or statement date, ISO-8601). A balance is only replaced by one
-- that is at least as new, so a historical scan that reads an old alert after
-- a newer one no longer rolls the balance back.
ALTER TABLE instruments ADD COLUMN balance_as_of TEXT;
