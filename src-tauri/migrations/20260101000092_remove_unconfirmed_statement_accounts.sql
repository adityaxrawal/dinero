-- Statement parser audit 2026-12-09, P-3 (owner decision: remove in a
-- migration). Staging a statement used to create its account before anyone
-- reviewed it, so a statement that was misread (a Slice statement read as
-- "HDFC ••6969", 0 rows) left an account behind. Staging no longer creates
-- accounts; this removes the ones it left.
--
-- An account is removed only when it was created while a draft that was
-- never committed was being staged (within 30 minutes before the draft), no
-- draft referencing it was committed, and nothing else references it: no
-- transaction, observation, statement, rule or recurring payment. A manually
-- added account is never referenced by a draft before it has data, except
-- when a statement for it is pending, and then it predates the draft.
CREATE TEMP TABLE unconfirmed_accounts AS
SELECT i.id AS id, i.network AS network
  FROM instruments i
 WHERE EXISTS (SELECT 1 FROM statement_drafts d
                WHERE d.instrument_id = i.id AND d.status != 'committed'
                  AND i.created_at >= datetime(d.created_at, '-30 minutes')
                  AND i.created_at <= d.created_at)
   AND NOT EXISTS (SELECT 1 FROM statement_drafts d
                    WHERE d.instrument_id = i.id AND d.status = 'committed')
   AND NOT EXISTS (SELECT 1 FROM transactions t WHERE t.instrument_id = i.id)
   AND NOT EXISTS (SELECT 1 FROM transaction_observations o WHERE o.instrument_id = i.id)
   AND NOT EXISTS (SELECT 1 FROM statements s WHERE s.instrument_id = i.id)
   AND NOT EXISTS (SELECT 1 FROM instrument_rules r WHERE r.instrument_id = i.id)
   AND NOT EXISTS (SELECT 1 FROM recurring_payments r WHERE r.instrument_id = i.id);

-- A draft still waiting for review keeps what the account held: committing it
-- creates the account again, from what the user confirms.
UPDATE statement_drafts
   SET network = COALESCE(network,
                          (SELECT u.network FROM unconfirmed_accounts u
                            WHERE u.id = statement_drafts.instrument_id)),
       password_ciphertext = COALESCE(password_ciphertext,
                          (SELECT p.password_ciphertext FROM pdf_passwords p
                            WHERE p.instrument_id = statement_drafts.instrument_id
                            ORDER BY p.created_at DESC LIMIT 1))
 WHERE instrument_id IN (SELECT id FROM unconfirmed_accounts)
   AND status = 'pending_review';

UPDATE statement_drafts SET instrument_id = NULL
 WHERE instrument_id IN (SELECT id FROM unconfirmed_accounts);

DELETE FROM pdf_passwords WHERE instrument_id IN (SELECT id FROM unconfirmed_accounts);
DELETE FROM instruments WHERE id IN (SELECT id FROM unconfirmed_accounts);

DROP TABLE unconfirmed_accounts;
