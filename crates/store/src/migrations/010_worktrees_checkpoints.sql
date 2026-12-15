-- A thread's own git worktree, and what each turn changed (both as JSON).
ALTER TABLE threads ADD COLUMN worktree TEXT;
ALTER TABLE turns ADD COLUMN checkpoint TEXT;
