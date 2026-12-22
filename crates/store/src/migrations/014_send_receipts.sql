-- Persistent idempotency receipts for MCP `thread_send` (`client_request_id`).
-- Survives server restarts and rebuilds; keyed by (caller, target, client_request_id).
CREATE TABLE mcp_send_receipts (
  caller_thread_id  TEXT NOT NULL,
  target_thread_id  TEXT NOT NULL,
  client_request_id TEXT NOT NULL,
  delivery_id       TEXT NOT NULL,
  delivery          TEXT NOT NULL,
  created_at        INTEGER NOT NULL,
  PRIMARY KEY (caller_thread_id, target_thread_id, client_request_id)
);
