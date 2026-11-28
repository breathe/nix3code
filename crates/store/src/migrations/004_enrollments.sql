-- American spelling throughout.
ALTER TABLE enrolments RENAME TO enrollments;
DROP INDEX enrolments_by_code;
CREATE INDEX enrollments_by_code ON enrollments (code);
