-- Microsoft 365 shared mailboxes: separate account rows that authenticate
-- IMAP with the shared address and the parent account's OAuth tokens.

ALTER TABLE accounts ADD COLUMN oauth_parent_id INTEGER REFERENCES accounts(id) ON DELETE CASCADE;

CREATE INDEX idx_accounts_oauth_parent ON accounts(oauth_parent_id);