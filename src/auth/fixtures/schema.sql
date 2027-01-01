
CREATE TABLE IF NOT EXISTS auth (
	id text PRIMARY KEY, subject text NOT NULL DEFAULT '', kind text NOT NULL DEFAULT '', email text NOT NULL DEFAULT '',
	expires timestamptz, data text NOT NULL DEFAULT '', client_id text NOT NULL DEFAULT '', redirect text NOT NULL DEFAULT '',
	challenge text NOT NULL DEFAULT '', resource text NOT NULL DEFAULT '', family text NOT NULL DEFAULT '',
	created timestamptz, last_used timestamptz);
CREATE INDEX IF NOT EXISTS auth_expires ON auth (expires);
CREATE INDEX IF NOT EXISTS auth_email_kind ON auth (email, kind);
CREATE INDEX IF NOT EXISTS auth_family ON auth (family) WHERE family <> '';
CREATE TABLE IF NOT EXISTS accounts (email text PRIMARY KEY, icloud_email text NOT NULL DEFAULT '', secret bytea);
ALTER TABLE accounts ADD COLUMN IF NOT EXISTS mailbox_id text NOT NULL DEFAULT '';
CREATE TABLE IF NOT EXISTS linked_mailboxes (
	owner text NOT NULL, address text NOT NULL, provider text NOT NULL CHECK (provider IN ('icloud', 'gmail')),
	scope text NOT NULL UNIQUE, secret bytea NOT NULL, PRIMARY KEY (owner, address));
CREATE TABLE IF NOT EXISTS identities (subject text PRIMARY KEY, email text NOT NULL UNIQUE, created timestamptz NOT NULL);