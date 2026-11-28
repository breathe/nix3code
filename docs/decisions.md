# Decisions

Settled choices and their reasons. The direction and phasing plan are in the T3 Code fork:
`../t3code/docs/fork/rewrite-direction.md` and `phasing.md`. Phase 0 evidence is in each
`spikes/*/README.md`.

## Toolchain

- Rust comes from fenix (stable) on every system, so the iOS std targets are available. The
  Rust build runs outside Xcode (`nix develop -c <build script>`); Xcode only links a prebuilt
  XCFramework, so a Swift edit never rebuilds Rust. Generated Swift bindings are not committed.
- The XCFramework is recreated only when headers change; otherwise only the `.a` files are
  replaced, so Swift doesn't recompile everything.
- No Swift hot-reload tool for now: a Swift-only rebuild takes about 1.5 s.

## FFI

- Event streams cross the FFI as pull objects with `async next()`. Foreign (Swift-implemented)
  traits are only for platform services Rust calls, such as the Secure Enclave signer.
- The core owns its own tokio runtime.

## Trust

- Root and block keys are Ed25519; device keys are P-256 (the only curve the Secure Enclave
  supports). Verifiers accept high-S signatures, which the Secure Enclave produces.
- The server-issued block names the user, the device key and the rights. Narrower tokens only add
  checks. Each request signature covers the last block's revocation id, so a signature made
  under a narrow token can't be replayed with a wider one.
- Tailscale peer identity comes from the system daemon's LocalAPI `whois`; on macOS the server
  runs as the user, outside the App Sandbox, as a launchd user agent. Authorize tagged nodes by
  node stable ID and tags, user-owned nodes by login.
- Tagged nodes get their own service tokens; they can't present a user's token.
- Tokens are not bound to a Tailscale node (it breaks on re-registration); the device key is
  the binding.
- Agents running on the server get tokens bound to a key the server holds, narrowed to their
  run and tools.
- On Apple, the Secure Enclave key is stored as its `dataRepresentation` blob in the app's data
  directory (after-first-unlock) until the app is team-signed and can use the keychain.
- Over WebSocket, the upgrade and each client→server command are signed, not streamed frames.

## Claude Code

- The adapter speaks the `claude` CLI's stream-json control protocol directly: one process per
  session, tolerant parsing, `is_error` checked on every `result`.
- nix-code's tools reach Claude as an SDK-type MCP server over the control channel; no extra
  process.
- The `claude` version is pinned in Nix; a version mismatch warns. Fixtures are re-recorded with
  cheap Haiku scenarios on every bump. The spike transcripts are the first fixtures.

## Provider accounts

- nix-code owns every provider login and never uses the global one (`~/.claude`, `~/.codex`,
  …). A **provider account** is a record (id, provider, label) with its own config directory
  under nix-code's home, passed to the child (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, or the ACP
  agent's equivalent). Credentials, sessions and settings for that login live only there.
- A thread is bound to one account when it starts. Resuming a provider session needs the same
  account (sessions are stored in its config directory), so moving a thread to another account
  is a provider switch with context handoff, not a resume.
- Sign-in runs the provider's own login inside that account's directory, with the URL or device
  code shown in whichever client started it.
- The account directory starts empty: none of the user's global agents, skills, plugins or hooks
  load. Anything shared is opted into per account.
- Accounts are a resource in the trust model: tokens carry the accounts they may use, and an
  agent run's token is narrowed to its thread's account.
- Claude Code on macOS (verified with 2.1.331): with `CLAUDE_CONFIG_DIR` set, credentials are a
  login-keychain item per directory, service `Claude Code-credentials-<first 8 hex of
  sha256(dir)>`, account `$USER`; a `.credentials.json` in the directory is the plaintext
  fallback leg. The hash is over the exact string: `/tmp/x`, `/private/tmp/x` and `/private/tmp/x/`
  are three different logins. So nix-code passes one canonical absolute path per account, always
  the same, and removing an account runs `claude auth logout` in it before deleting the
  directory. Sessions live in `<dir>/projects`. A fresh directory reports `loggedIn: false` even
  when the global login exists. On Linux the file is read (verified on `max-framework`).
- Still to verify: each ACP agent's override (phase 2).
