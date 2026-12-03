-- A domain no longer chooses between the machine's credentials and its own: its agents get
-- the authorities it names (a JSON array of name and family) and nothing else.
ALTER TABLE domains ADD COLUMN authorities TEXT NOT NULL DEFAULT '[]';
ALTER TABLE domains DROP COLUMN ambient;
