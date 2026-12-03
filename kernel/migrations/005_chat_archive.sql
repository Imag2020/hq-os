-- CEO can archive old chat messages (hidden from the WUI conversation, kept in the DB)
ALTER TABLE messages ADD COLUMN archived_at TEXT;
