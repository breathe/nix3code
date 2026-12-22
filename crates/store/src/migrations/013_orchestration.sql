-- Agent orchestration: linked child threads and server-stamped sender provenance.
ALTER TABLE threads ADD COLUMN parent_thread_id TEXT;
ALTER TABLE turns ADD COLUMN sender TEXT;
ALTER TABLE items ADD COLUMN sender TEXT;
ALTER TABLE queued ADD COLUMN sender TEXT;
