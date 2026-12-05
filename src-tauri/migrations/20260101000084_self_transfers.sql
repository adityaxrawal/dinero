-- Plan F4 (U-06, U-07): the two legs of a transfer between the user's own
-- accounts share a transfer_group_id. holder_names (owner decision D1) holds
-- the account-holder name(s) as banks print them, comma-separated, kept only
-- in this local database: supporting evidence for a self-transfer.
ALTER TABLE transactions ADD COLUMN transfer_group_id TEXT;
CREATE INDEX IF NOT EXISTS idx_transactions_transfer_group
    ON transactions(transfer_group_id) WHERE transfer_group_id IS NOT NULL;
ALTER TABLE local_profile ADD COLUMN holder_names TEXT;
