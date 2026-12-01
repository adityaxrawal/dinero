-- Plan F3 (U-05): who the money went to. Nullable; existing rows read as
-- unknown. counterparty_vpa / counterparty_account hold only spans the email
-- printed, never the user's own account.
ALTER TABLE transaction_observations ADD COLUMN counterparty_kind TEXT;
ALTER TABLE transaction_observations ADD COLUMN counterparty_vpa TEXT;
ALTER TABLE transaction_observations ADD COLUMN counterparty_account TEXT;
ALTER TABLE transactions ADD COLUMN counterparty_kind TEXT;
ALTER TABLE transactions ADD COLUMN counterparty_vpa TEXT;
ALTER TABLE transactions ADD COLUMN counterparty_account TEXT;
