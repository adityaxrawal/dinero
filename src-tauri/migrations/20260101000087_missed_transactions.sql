-- "I missed this" (plan F2 loop): emails the user marked as a transaction from
-- Skipped emails. The row is the private fixture (kept in the encrypted
-- database, never a plaintext file) and makes the next scan read the email
-- as a transaction instead of skipping it again.
CREATE TABLE IF NOT EXISTS missed_transactions (
    message_id TEXT PRIMARY KEY,
    sender_domain TEXT,
    gate TEXT,
    reason TEXT NOT NULL,
    subject TEXT,
    snippet TEXT,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);
