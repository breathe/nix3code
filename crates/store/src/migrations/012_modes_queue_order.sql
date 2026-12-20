-- Per-thread permission/interaction mode and explicit queue ordering.
ALTER TABLE threads ADD COLUMN permission_mode TEXT NOT NULL DEFAULT 'default';
ALTER TABLE queued ADD COLUMN position INTEGER NOT NULL DEFAULT 0;
