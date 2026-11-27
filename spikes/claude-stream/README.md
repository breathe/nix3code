# Spike: drive Claude Code from Rust over stream-json

## Question

Can a Rust process drive Claude Code directly, with no Node or TypeScript SDK? It has to send
prompts, stream output, answer permission requests, interrupt a turn, and resume a session.

## Answer

**Yes.** The TypeScript Agent SDK is a thin wrapper. It spawns the `claude` binary and speaks
newline-delimited JSON over stdin and stdout. `src/main.rs` (about 600 lines, using tokio and
serde_json) does the same against `claude` 2.1.331. Every requirement worked on the first real
run:

| Capability | Result |
| --- | --- |
| Initialize handshake | `control_request{initialize}` returned `success` |
| Prompt and streaming | `stream_event` text deltas, `assistant`, and `result` were all received |
| Allow a tool | `can_use_tool` (Write) was allowed, and `a.txt` was created containing `hi` |
| Deny a tool | `can_use_tool` (Write) was denied. The tool result was `is_error: true`, `b.txt` does not exist, and `result.permission_denials` lists the call |
| Interrupt mid-turn | Sent after the first text delta. Acknowledged in about 3 ms, and the turn ended `error_during_execution` |
| Turn after the interrupt | The same process ran another turn normally |
| Hook callback | A `PreToolUse` hook registered in `initialize` was called back before each Write permission check |
| In-process MCP server | An SDK-type MCP server answered `initialize`, `tools/list` and `tools/call` over `mcp_message`. The model called `mcp__spike__echo` and got the result |
| `set_permission_mode` and `set_model` | Both returned `success`. `set_model: "haiku"` resolved to `claude-haiku-5-5` |
| Resume | A second `claude --resume <id>` process kept the same `session_id`, and the model remembered both earlier Write calls |

Cost: 8 model requests and about $0.007 on Haiku. An earlier attempt failed at TLS before
reaching the API (see "Pitfalls"), so it used no model requests.

## Running it

```sh
cd nix-code
SCR=$(mktemp -d "$TMPDIR/claude-stream.XXXXXX")
nix develop -c cargo run --manifest-path spikes/claude-stream/Cargo.toml -- "$SCR" spikes/claude-stream/transcripts
```

This writes `transcripts/phase1.ndjson` (one process with 4 turns) and
`transcripts/phase2-resume.ndjson` (a second process that resumes). Each line has the form
`{"ts": <unix ms>, "dir": "send"|"recv"|"stderr", "msg": <the JSON line>}`.

When writing transcripts, the client redacts or rewrites:

- the account, email, org and user fields, and `credential_expires_at`;
- email-shaped strings;
- `$HOME`, which becomes `~`;
- the scratch dir, which becomes `$SCRATCH`;
- the user's own `agents`, `commands`, `skills` and `slash_commands` lists, which become
  `[N items elided]`. These come from `~/.claude`.

The committed transcripts were checked for tokens, keys and emails, and none are present.
`apiKeySource` is `"none"`, because auth comes from the keychain. The thinking `signature`
values are opaque model output, not credentials.

## Flags

These match what the TypeScript SDK's `ProcessTransport.initialize()` builds:

```
claude --output-format stream-json --verbose --input-format stream-json
       --model haiku
       --permission-prompt-tool stdio      # can_use_tool comes to us over the control channel
       --permission-mode default
       --include-partial-messages          # stream_event deltas
       --setting-sources project           # keep the user's settings, hooks and rules out
       --strict-mcp-config --mcp-config '{"mcpServers":{"spike":{"type":"sdk","name":"spike"}}}'
       --tools Write                       # restrict built-in tools (spike only)
       --max-turns 4
       [--resume <session-id>]
```

Other SDK flags we may need later:

- `--allowedTools` and `--disallowedTools`
- `--resume-session-at <uuid>` and `--fork-session`
- `--session-id <uuid>` (choose the id up front)
- `--no-session-persistence`
- `--effort`, `--thinking=adaptive|disabled`, `--max-thinking-tokens`
- `--fallback-model`, `--add-dir`, `--include-hook-events`
- `--settings <json>`, passed through `extraArgs`

The SDK also sets `CLAUDE_CODE_ENTRYPOINT=sdk-ts` and deletes `NODE_OPTIONS`. The spike leaves
`CLAUDE_CODE_ENTRYPOINT` unset, and nothing seemed to depend on it.

## Message types seen

All messages are one JSON object per line. `type` is always present.

### CLI to client (stdout)

- **`control_request`** carries `{type, request_id: <uuid>, request: {subtype, ...}}`. We saw:
  - `can_use_tool`:
    `{"subtype":"can_use_tool","tool_name":"Write","display_name":"Write","description":"a.txt","input":{"content":"hi","file_path":"$SCRATCH/a.txt"},"tool_use_id":"toolu_…","permission_suggestions":[{"type":"setMode","mode":"acceptEdits","destination":"session"}]}`
  - `hook_callback`:
    `{"subtype":"hook_callback","callback_id":"hook_0","tool_use_id":"toolu_…","input":{"hook_event_name":"PreToolUse","tool_name":"Write","tool_input":{…},"session_id":"…","transcript_path":"~/.claude/projects/…/<id>.jsonl","cwd":"…","permission_mode":"default","effort":{"level":"medium"},"prompt_id":"…"}}`
  - `mcp_message`:
    `{"subtype":"mcp_message","server_name":"spike","message":{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25",…}}}`.
    It was followed by `notifications/initialized` (no id), then `tools/list`, then `tools/call`.
- **`control_response`** replies to our requests:
  `{"type":"control_response","response":{"subtype":"success","request_id":"rs_2","response":{"mode":"default"}}}`.
  The `initialize` reply also carries `pending_permission_requests: []` and
  `pending_user_dialog_requests: []`, which the CLI uses to redeliver prompts on reconnect.
- **`system`** subtypes:
  - `init`, emitted at the start of **every** turn, not once per process. It includes
    `session_id`, `model`, `cwd`, `tools`, `mcp_servers[{name,status}]`, `permissionMode`,
    `apiKeySource`, `claude_code_version`, and a `capabilities` list such as
    `interrupt_receipt_v1`, `interrupt_cancel_queued_v1` and `msg_lifecycle_v1`.
  - `status`, for example `{"status":"requesting"}`.
  - `thinking_tokens`, which reports `{estimated_tokens, estimated_tokens_delta}`.
- **`stream_event`** wraps a raw Messages API stream event in `event`. It also carries
  `api_message_id`, `parent_tool_use_id`, `session_id`, `uuid`, and sometimes `ttft_ms`. We saw
  these event types:
  - `message_start`, `content_block_start` (`text`, `tool_use` or `thinking`), and
    `content_block_delta`. The delta types were `text_delta`, `input_json_delta`,
    `thinking_delta` (with an extra `estimated_tokens`) and `signature_delta`.
  - `content_block_stop`, `message_delta` (with `stop_reason` and usage), and `message_stop`.
    After an abort, `message_stop` carries `abandoned_blocks`.
- **`assistant`** is the complete assistant message:
  `{message:{id, model, role, content:[…], usage}, parent_tool_use_id, request_id, session_id, timestamp, uuid}`.
  It arrives with `aborted: true` when interrupted.
- **`user`** carries tool results and synthetic messages, for example
  `{message:{role:"user",content:[{type:"tool_result",tool_use_id,content,is_error?}]}, tool_use_result:{type:"create",filePath,content,…}, tool_result_meta:[{id, permission_decision:{decision:"accept",source:"user_temporary"}}]}`.
  After an interrupt it carries `content:[{type:"text",text:"[Request interrupted by user]"}]`.
- **`result`** is the end-of-turn summary: `{subtype, is_error, result, session_id, num_turns,
  total_cost_usd, usage, modelUsage, permission_denials:[{tool_name,tool_use_id,tool_input}],
  terminal_reason, stop_reason, duration_ms, …}`. Interrupted turns have
  `subtype:"error_during_execution"`, `is_error:true`, `terminal_reason:"aborted_streaming"` and
  `errors:["[ede_diagnostic] …"]`.
- **`rate_limit_event`** reports `{rate_limit_info:{status, rateLimitType:"seven_day", resetsAt, utilization, overageStatus,…}}`.

The SDK also handles these, but the spike never saw them:

- `control_cancel_request`, `keep_alive`, `transcript_mirror`;
- `system` subtypes `commands_changed`, `post_turn_summary`, `task_summary` and
  `session_metadata`;
- `active_goal` and `autocompact_state`.

### Client to CLI (stdin)

- **`user`**:
  `{"type":"user","session_id":"","message":{"role":"user","content":[{"type":"text","text":"…"}]},"parent_tool_use_id":null}`.
  The empty `session_id` is fine. A message can be written whenever we like, before the
  `initialize` reply arrives or between turns.
- **`control_request`**:
  `{"type":"control_request","request_id":"rs_1","request":{"subtype":…}}`. We choose the
  request ids. We sent `initialize`, `set_permission_mode`, `set_model` and `interrupt`.
- **`control_response`** answers the CLI's requests:
  `{"type":"control_response","response":{"subtype":"success","request_id":<theirs>,"response":{…}}}`,
  or `{"subtype":"error","request_id":…,"error":"…"}`.

## Control protocol as observed

1. **Handshake.** Send `initialize` first:
   `{"subtype":"initialize","hooks":{"PreToolUse":[{"matcher":"Write","hookCallbackIds":["hook_0"]}]},"sdkMcpServers":["spike"]}`.
   The SDK can also send `systemPrompt`, `appendSystemPrompt`, `agents`, `jsonSchema` and other
   fields. Before it replies, the CLI calls our SDK MCP server (`mcp_message initialize`). **The
   client must service incoming control requests while it waits for any response**, or it
   deadlocks. The `initialize` reply contains `account`, `models` (14 entries), `commands`,
   `agents`, `capabilities`, `current_permission_mode`, `session_state:"idle"`, `pid`,
   `hooks_applied:true`, and other fields. `account` holds the user's identity, so redact it.
2. **Permissions.** For each tool call the order was: `assistant` tool_use, then the
   `PreToolUse` `hook_callback`, then `can_use_tool`, then the tool runs, then `user`
   tool_result. Answers:
   - allow: `{"behavior":"allow","updatedInput":<input>,"toolUseID":…}`;
   - deny: `{"behavior":"deny","message":"…","toolUseID":…}`.

   `deny` can also take `interrupt: true`, and `allow` can take `updatedPermissions`, for example
   to apply a `permission_suggestions` entry. The deny `message` reaches the model as the tool
   result text. MCP tools go through `can_use_tool` too (`tool_name: "mcp__spike__echo"`).
3. **Hook callback.** We replied `{"continue":true}`, and the hook output schema is the same as
   for shell hooks. The SDK numbers callback ids `hook_N` and keeps the id-to-closure map on the
   client side.
4. **SDK MCP.** The reply is `{"mcp_response": <JSON-RPC response>}`. For notifications the SDK
   replies `{"mcp_response":{"jsonrpc":"2.0","result":{},"id":0}}`. This is how nix-code could
   expose its own tools to Claude with no extra process.
5. **`set_permission_mode`** and **`set_model`** return the applied value, as
   `{mode}` or `{model: <resolved id>}`.

## Interrupt

We sent `{"subtype":"interrupt"}` right after the first `text_delta` ("The"). Within 3 ms the CLI
sent:

1. a `control_response` success with `{"still_queued":[]}`;
2. an `assistant` message with `aborted: true` and the partial text;
3. a synthetic `user` message, "[Request interrupted by user]";
4. `content_block_stop`, `message_delta` and `message_stop` (with `abandoned_blocks`);
5. a `result` with `error_during_execution` and `terminal_reason: "aborted_streaming"`.

The process stayed alive, and the next prompt ran normally. `cancel_queued: true` also cancels
queued prompts. The `interrupt_cancel_queued_v1` capability advertises it, but the spike did not
exercise it.

## Resume

When stdin is closed, the CLI exits with status 0. Starting a new process with
`--resume <session_id>` in the **same cwd** works: `system/init` reports the same `session_id`.
The CLI does **not** replay history on stdout; the client only sees new turns. The model still
had the full context. It answered "a.txt was requested and created. b.txt was requested, but the
write was denied, so it was not created."

Sessions are stored at `~/.claude/projects/<cwd with / replaced by ->/<id>.jsonl`, as seen in
`transcript_path`. So resume is tied to the cwd. We inferred this from the path; we did not test
resuming from a different cwd. T3 Code's adapter has dedicated handling for a resume whose
session file is gone.

## Pitfalls hit

- **The child's environment matters.** The first run stripped every `CLAUDE*` variable inherited
  from the parent Claude Code session. That removed `CLAUDE_CODE_CERT_STORE=bundled,system`, so
  every API call failed with "SSL certificate verification failed (UNABLE_TO_GET_ISSUER_CERT_LOCALLY)".
  The failure arrived as an assistant message plus `result` with `subtype:"success"` and
  `is_error:true`. It did not come as a process failure. Strip only per-session variables such as
  `CLAUDECODE`, `CLAUDE_CODE_SESSION_ID` and `CLAUDE_CODE_ENTRYPOINT`, and pass the rest
  through.
- **Errors can hide behind `subtype:"success"`.** Check `is_error`, not only `subtype`.
- **`--setting-sources project` does not isolate everything.** Built-in plugins and the user's
  `~/.claude` agents and skills still loaded, and they show up in `init` and in the `initialize`
  reply. Full isolation needs a separate `CLAUDE_CONFIG_DIR`, but that also moves where the auth
  is looked up. That tradeoff needs a decision.

## Not verified

- `control_cancel_request`, where the CLI withdraws a pending `can_use_tool`. We did not interrupt
  while a permission prompt was open.
- `elicitation`, `request_user_dialog`, `AskUserQuestion` and plan-mode exit.
- `updatedPermissions` and "always allow".
- Hook decisions that block or modify a call.
- Interrupting during tool execution.
- `--resume-session-at`, `--fork-session`, and resuming after the session file is deleted.
- Image and document input.
- Subagent events (`parent_tool_use_id` not null).
- `keep_alive`.
- Auto-compaction.
- Sending a prompt while a turn is still running. The SDK queues such prompts, and the `priority`
  field exists for this.

We did not read Anthropic's Python SDK. The TypeScript bundle was enough to get everything
working.

## Protocol drift risk

The protocol is undocumented outside the SDKs, and it changes with every CLI release. The
evidence:

- `initialize` and `init` carry dozens of fields and capability flags with version suffixes, such
  as `interrupt_receipt_v1`, `withdrawn_files_note_v2` and `silent_resend_files_v1`.
- The SDK's `SDKControlRequestInner` union has more than 40 request subtypes.
- New top-level types keep appearing, such as `rate_limit_event` and `autocompact_state`.

Specific risks:

- **Additive fields and types.** These are the most likely changes, and they are harmless if
  parsing tolerates them. The spike's `#[serde(other)]` plus `#[serde(default)]` handled
  `rate_limit_event` with no code change.
- **Renamed or reshaped fields.** For example `permission_suggestions`, the `PermissionResult`
  keys, or the `result` error fields. These break silently.
- **Behaviour changes with no wire change.** For example when `system/init` is emitted, or resume
  semantics. Only recorded scenarios catch these.
- **Capability-gated features.** Features like `cancel_queued` should be used only when `init`
  advertises the capability, as the SDK does.

## Recommendation for the production adapter

1. **Write a native Rust adapter.** Use one `claude` child process per live session, talking
   stream-json, with no Node or Bun. Model the protocol as serde enums for the frames we act on:
   `control_request` by subtype, `control_response`, `stream_event` deltas, `assistant`, `user`,
   `result`, and `system/init`. Use `Other(Value)` catch-alls everywhere and log unknown types
   once. Run a single reader task that routes `control_response` by `request_id` to oneshot
   channels, and answers `control_request`s concurrently. The client must never block the read
   loop while it waits for a response; see "Control protocol as observed".
2. **Pin the CLI.** Pin it through Nix, in the flake, as a fixed `claude` derivation. Record the
   version in the adapter: if `system/init.claude_code_version` differs from the pinned version,
   log a warning. Gate optional behaviour on `init.capabilities`, never on version comparisons.
3. **Re-record when the CLI changes.** Promote this spike's flow into a `record` binary that:
   - runs a fixed script of cheap Haiku scenarios in a temp dir: allow, deny, interrupt,
     MCP tool, resume, and later permission-cancel and subagent;
   - writes redacted NDJSON fixtures.

   Tests then replay the fixtures against the adapter, using a fake child that serves the
   recorded `recv` lines in response to `send` lines. On a CLI bump:
   1. Run `record`.
   2. Diff the fixtures. The diff shows protocol drift.
   3. Fix the adapter.
   4. Commit the new pin and the fixtures together.

   The current run cost under one cent.
4. **Build the child environment explicitly.** Pass the user's environment through, minus the
   per-session Claude variables. Decide `CLAUDE_CONFIG_DIR` and setting-sources policy as one
   decision.
5. **Use SDK-type MCP servers.** Expose nix-code's own tools (the equivalents of T3's MCP tools)
   to Claude this way, with no sidecar process and no port. The spike proved the full
   `initialize`, `tools/list` and `tools/call` loop.
