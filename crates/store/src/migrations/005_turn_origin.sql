-- What prompted a turn the agent started itself (a background command finishing).
ALTER TABLE turns ADD COLUMN origin TEXT;
