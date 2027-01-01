-- mote:rollback-safe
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

CREATE TABLE IF NOT EXISTS mail_messages (
	key text PRIMARY KEY, owner text NOT NULL, account text NOT NULL,
	folder text NOT NULL, uid text NOT NULL, uidvalidity bigint NOT NULL, flags text[], date timestamptz NOT NULL,
	thread_id text NOT NULL, message_id text NOT NULL, subject_key text NOT NULL,
	body_cached boolean NOT NULL DEFAULT false, data jsonb NOT NULL
);
CREATE INDEX IF NOT EXISTS mail_messages_folder ON mail_messages (owner, account, folder, date DESC);
CREATE INDEX IF NOT EXISTS mail_messages_thread ON mail_messages (owner, account, thread_id);
CREATE INDEX IF NOT EXISTS mail_messages_message_id ON mail_messages (owner, account, message_id);
CREATE INDEX IF NOT EXISTS mail_messages_subject ON mail_messages (owner, account, subject_key, date DESC);
CREATE TABLE IF NOT EXISTS mail_folders (
	id text PRIMARY KEY, owner text NOT NULL, account text NOT NULL, name text NOT NULL, data jsonb NOT NULL
);
CREATE INDEX IF NOT EXISTS mail_folders_name ON mail_folders (owner, account, name);
CREATE TABLE IF NOT EXISTS mail_sync_status (
	owner text PRIMARY KEY, account text NOT NULL, at timestamptz NOT NULL, data jsonb NOT NULL
);
CREATE TABLE IF NOT EXISTS mail_sync_counters (owner text PRIMARY KEY, value bigint NOT NULL);
CREATE TABLE IF NOT EXISTS mail_thread_nodes (
	id text PRIMARY KEY, owner text NOT NULL, account text NOT NULL, identifier text NOT NULL, thread text NOT NULL
);
CREATE INDEX IF NOT EXISTS mail_thread_nodes_thread ON mail_thread_nodes (owner, account, thread);
CREATE TABLE IF NOT EXISTS mail_changelog (
	id text PRIMARY KEY, owner text NOT NULL, account text NOT NULL, seq bigint NOT NULL,
	entity text NOT NULL, op text NOT NULL, key text NOT NULL, move_transaction text NOT NULL DEFAULT '',
	actor text NOT NULL DEFAULT '', tx_id text NOT NULL DEFAULT '', at timestamptz NOT NULL,
	committed boolean NOT NULL DEFAULT false, status_phase text NOT NULL DEFAULT '', data jsonb NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS mail_changelog_seq ON mail_changelog (owner, account, seq);
CREATE INDEX IF NOT EXISTS mail_changelog_at ON mail_changelog (at) WHERE committed;
CREATE INDEX IF NOT EXISTS mail_changelog_uncommitted ON mail_changelog (owner, seq) WHERE NOT committed;
CREATE INDEX IF NOT EXISTS mail_changelog_status ON mail_changelog (entity, status_phase, at);

CREATE TABLE IF NOT EXISTS mail_moves (
	id text PRIMARY KEY, owner text NOT NULL, account text NOT NULL, actor text NOT NULL DEFAULT '',
	transaction text NOT NULL, kind text NOT NULL,
	from_folder text NOT NULL, from_uid text NOT NULL, from_validity bigint NOT NULL,
	target text NOT NULL,
	cur_folder text NOT NULL DEFAULT '', cur_uid text NOT NULL DEFAULT '', cur_validity bigint NOT NULL DEFAULT 0,
	marker text NOT NULL, until timestamptz, state text NOT NULL, return_target text NOT NULL DEFAULT '',
	undo boolean NOT NULL DEFAULT false, cleanup boolean NOT NULL DEFAULT false,
	next_attempt timestamptz, error text NOT NULL DEFAULT '', created timestamptz NOT NULL, expires timestamptz
);
CREATE UNIQUE INDEX IF NOT EXISTS mail_moves_tx ON mail_moves (owner, account, transaction);
CREATE INDEX IF NOT EXISTS mail_moves_due ON mail_moves (state, next_attempt);
CREATE INDEX IF NOT EXISTS mail_moves_current ON mail_moves (owner, account, cur_folder, cur_validity, cur_uid);
CREATE INDEX IF NOT EXISTS mail_moves_marker ON mail_moves (owner, account, marker);
CREATE INDEX IF NOT EXISTS mail_moves_expires ON mail_moves (expires) WHERE expires IS NOT NULL;

CREATE TABLE IF NOT EXISTS mail_folder_ops (
	id text PRIMARY KEY, owner text NOT NULL, account text NOT NULL, actor text NOT NULL DEFAULT '',
	transaction text NOT NULL, from_name text NOT NULL, to_name text NOT NULL, delimiter text NOT NULL DEFAULT '',
	generations jsonb NOT NULL DEFAULT '{}', validity bigint NOT NULL DEFAULT 0, state text NOT NULL,
	next_attempt timestamptz NOT NULL, created timestamptz NOT NULL, expires timestamptz,
	references_updated boolean NOT NULL DEFAULT false, error text NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS mail_folder_ops_scope ON mail_folder_ops (owner, account, state);
CREATE INDEX IF NOT EXISTS mail_folder_ops_due ON mail_folder_ops (state, next_attempt);
CREATE INDEX IF NOT EXISTS mail_folder_ops_expires ON mail_folder_ops (expires) WHERE expires IS NOT NULL;

CREATE TABLE IF NOT EXISTS mail_rule_jobs (
	id text PRIMARY KEY, owner text NOT NULL, account text NOT NULL,
	source_folder text NOT NULL, source_uid text NOT NULL, source_validity bigint NOT NULL, source_key text NOT NULL,
	subject text NOT NULL DEFAULT '', actions jsonb NOT NULL DEFAULT '[]', step int NOT NULL DEFAULT 0,
	state text NOT NULL, created timestamptz NOT NULL, next_attempt timestamptz NOT NULL,
	attempts int NOT NULL DEFAULT 0, error text NOT NULL DEFAULT '', expires timestamptz
);
CREATE INDEX IF NOT EXISTS mail_rule_jobs_due ON mail_rule_jobs (state, next_attempt, created);
CREATE INDEX IF NOT EXISTS mail_rule_jobs_scope ON mail_rule_jobs (owner, account, state);
CREATE INDEX IF NOT EXISTS mail_rule_jobs_expires ON mail_rule_jobs (expires) WHERE expires IS NOT NULL;

CREATE TABLE IF NOT EXISTS mail_rule_applications (
	id text PRIMARY KEY, owner text NOT NULL, account text NOT NULL, rules jsonb,
	folder text NOT NULL, validity bigint NOT NULL, max_uid bigint NOT NULL, after text NOT NULL DEFAULT '',
	scanned int NOT NULL DEFAULT 0, matched int NOT NULL DEFAULT 0, state text NOT NULL,
	error text NOT NULL DEFAULT '', created timestamptz NOT NULL, next_attempt timestamptz, expires timestamptz
);
CREATE INDEX IF NOT EXISTS mail_rule_applications_due ON mail_rule_applications (state, created);
CREATE INDEX IF NOT EXISTS mail_rule_applications_scope ON mail_rule_applications (owner, account);
CREATE INDEX IF NOT EXISTS mail_rule_applications_expires ON mail_rule_applications (expires) WHERE expires IS NOT NULL;

CREATE TABLE IF NOT EXISTS mail_outbox (
	id text PRIMARY KEY,
	owner text NOT NULL,
	account text NOT NULL,
	payload bytea,
	send_at timestamptz NOT NULL,
	created timestamptz NOT NULL,
	status text NOT NULL,
	retry_at timestamptz NOT NULL DEFAULT 'epoch',
	error text NOT NULL DEFAULT '',
	actor text NOT NULL DEFAULT '',
	payload_expires timestamptz
);
CREATE INDEX IF NOT EXISTS mail_outbox_owner_created ON mail_outbox (owner, created DESC);
CREATE INDEX IF NOT EXISTS mail_outbox_status_send ON mail_outbox (status, send_at);
CREATE INDEX IF NOT EXISTS mail_outbox_payload_expires ON mail_outbox (payload_expires) WHERE payload_expires IS NOT NULL;
CREATE TABLE IF NOT EXISTS mail_push_devices (
	id text PRIMARY KEY,
	owner text NOT NULL,
	account text NOT NULL,
	session text NOT NULL,
	name text NOT NULL,
	zone text NOT NULL,
	payload bytea NOT NULL,
	"cursor" bigint NOT NULL,
	next_attempt timestamptz NOT NULL,
	error text NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS mail_push_devices_owner_account ON mail_push_devices (owner, account);
CREATE INDEX IF NOT EXISTS mail_push_devices_next_attempt ON mail_push_devices (next_attempt);
CREATE TABLE IF NOT EXISTS mail_push_keys (
	id text PRIMARY KEY,
	public text NOT NULL,
	private bytea NOT NULL
);
CREATE TABLE IF NOT EXISTS mail_preferences (
	id text PRIMARY KEY,
	data jsonb NOT NULL
);
