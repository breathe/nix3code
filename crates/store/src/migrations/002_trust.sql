-- Trust state: plain tables, not events. `nix3code devices …` writes them directly, beside a
-- running server, as the local half of enrolment.

CREATE TABLE enrolments (
  id          TEXT PRIMARY KEY,
  code        TEXT NOT NULL,           -- shown by the app, typed into `nix3code devices approve`
  device_key  BLOB NOT NULL,           -- SEC1 P-256
  user        TEXT NOT NULL,           -- the Tailscale login it came from
  label       TEXT NOT NULL,
  created_at  INTEGER NOT NULL,
  approved_at INTEGER,
  token       TEXT                     -- issued once approved
);
CREATE INDEX enrolments_by_code ON enrolments (code);

CREATE TABLE devices (
  key           BLOB PRIMARY KEY,
  user          TEXT NOT NULL,
  label         TEXT NOT NULL,
  revocation_id BLOB NOT NULL,         -- the token's authority block: revoking it kills the device
  enrolled_at   INTEGER NOT NULL,
  revoked_at    INTEGER
);
