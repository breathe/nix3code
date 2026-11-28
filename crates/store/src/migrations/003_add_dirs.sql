-- Extra directories a thread's agent may work in, beside its project (a JSON array of paths).
ALTER TABLE threads ADD COLUMN add_dirs TEXT NOT NULL DEFAULT '[]';
