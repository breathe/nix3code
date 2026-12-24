# External agent connector

Use a dedicated thread for a review. The connector can read conversation history in
that thread and ask its provider to do work with the thread's existing permissions.
Choose Plan mode for read-only reviews. Text can contain sensitive data. Approval
of a connector never authorizes it to approve a tool call.

1. Start `nix3code-agent HOST:7341 THREAD_UUID` on an owner node on the tailnet.
   Keep the process alive. Its first JSON line gives the thread ID and a temporary
   public key. The private key and Biscuit stay in memory.
2. On the server host, the owner verifies the destination and key and runs
   `nix3code grants external THREAD_UUID PUBLIC_KEY_HEX`. Save the printed grant ID.
   Only approve a key from the intended connector. Never grant it an owner device.
3. Send JSON lines to that process. Each reply contains `ok` or `error`.

```json
{"op":"connect"}
{"op":"send","request_id":"review-1","text":"Read the diff and report two concrete risks."}
{"op":"read","after":0}
```

A false `connected` means no matching grant is active. Repeat `connect` after approval
or a network interruption. A send returns a durable queue receipt. Reuse the same
request ID only for retries of that message. Reads return up to 20 visible items
after an ordinal. Advance past finalized items only. Text is capped at 8192 characters
with a truncation indicator. Tools expose names and error flags only. No tool arguments,
tool output, hidden reasoning, credentials API, approval details or event subscription
are available. Messages have a server-assigned external agent identity.

Use `nix3code grants list` to inspect grants and `nix3code grants revoke GRANT_ID`
to stop future requests, including on an open socket. Previously queued messages
remain accepted. A grant lasts 30 minutes. It only works while the thread is active
and its project, domain and permission mode match the grant. Restarting the connector
generates a new key and requires new approval. The owner approval command must stay
outside the external agent's authority.
