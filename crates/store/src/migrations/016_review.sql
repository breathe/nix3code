-- A review follows one queued message, then its exact turn and continuations.
-- NULL means ordinary send, empty means retired. Receipts survive projection rebuilds.
ALTER TABLE mcp_send_receipts ADD COLUMN review_binding TEXT;
CREATE UNIQUE INDEX pending_reviews ON mcp_send_receipts(review_binding)
    WHERE review_binding IS NOT NULL AND review_binding <> '';
