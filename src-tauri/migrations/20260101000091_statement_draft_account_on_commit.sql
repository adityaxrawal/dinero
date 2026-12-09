-- Statement parser audit 2026-12-09, P-3: a statement's account is created when
-- the draft is committed, not when it is staged. Until then the draft holds
-- what the new account needs: the card network and the PDF password
-- (AES-GCM ciphertext, as in pdf_passwords).
ALTER TABLE statement_drafts ADD COLUMN network TEXT;
ALTER TABLE statement_drafts ADD COLUMN password_ciphertext BLOB;
