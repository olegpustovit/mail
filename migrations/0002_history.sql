-- mote:rollback-safe
-- History pages walk a mailbox newest first across all folders.
CREATE INDEX mail_messages_history ON mail_messages (owner, account, date DESC, key);
