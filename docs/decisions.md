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
- Open: whether the child uses the user's own `~/.claude` config (agents, skills, plugins load)
  or an isolated config directory (cleaner, but auth moves).
