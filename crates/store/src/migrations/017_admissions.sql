-- Operational records survive projection rebuilds, like send receipts.
CREATE TABLE admissions (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    cwd TEXT NOT NULL,
    target TEXT NOT NULL,
    rev TEXT NOT NULL,
    owner TEXT NOT NULL,
    started INTEGER NOT NULL,
    state TEXT NOT NULL,
    result TEXT
);
CREATE UNIQUE INDEX open_admission ON admissions(project,target) WHERE result IS NULL;
CREATE TABLE admission_requests (
    thread TEXT NOT NULL,
    request TEXT NOT NULL,
    attempt TEXT NOT NULL REFERENCES admissions(id),
    PRIMARY KEY(thread,request)
);
CREATE INDEX admission_watchers ON admission_requests(attempt,thread);
