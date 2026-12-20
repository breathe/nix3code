-- Thread lifecycle (pinning, archiving) and turn checkpoint rollback.
ALTER TABLE threads ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
ALTER TABLE threads ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
ALTER TABLE turns ADD COLUMN rolled_back INTEGER NOT NULL DEFAULT 0;
