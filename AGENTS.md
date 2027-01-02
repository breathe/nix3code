# nix3code

Before changing documentation, run `provable guide docs` and follow it.

A coding-agent environment: a Rust server that runs agent CLIs (Claude Code, Codex, ACP agents)
on your machines, and native clients (SwiftUI on macOS and iOS, Iced on Linux) that talk to it
over the tailnet.

Minimal, solid, opinionated. Do not add machinery the current phase doesn't need.

## Rules

- **No Node, no TypeScript** at build or run time. If a JS runtime is truly unavoidable, it is Bun,
  and it needs an argument in the PR.
- **Nix provides every dependency** (`nix develop`). Xcode is the only host install.
- **Antigravity:** Run project tools from the repo root. The workspace hook wraps project
  commands in the cached Provable shell, checking tracked changes on each invocation.
  If the hook is unavailable, use `provable shell -- cargo test -p nc-acp` or
  `provable shell -- sh -c '…'` for pipelines. Keep Git and Nix repair commands separate.
  Use exactly `provable shell -- provable admit --wait 300 main` for admission.
- **One trust model.** Every request is allowed by a chain of proofs (federated identity →
  Tailscale peer → device key → attenuable Biscuit token); each link only narrows. Do not add a
  second auth mechanism.
- **Thin apps.** Behaviour lives in the server and the Rust core; Swift and Iced render and send
  input.
- **Fast dev cycles.** Keep crates small, keep Swift free of logic, keep builds incremental.
- **Xcode project** uses the JSON `.xcproj` format with synchronized folders. No fastlane.
- **Runs beside T3 Code.** Never read or write `~/.t3`; nix3code's state lives in its own home.

## Reference

The previous system is the T3 Code fork at `../t3code`. Its tests and `docs/internals/` are the
behaviour spec; its `docs/fork/` holds the decisions and phasing plan for this repo. Read it,
never import from it.

## Layout

- `docs/design.md` — target design of the system (timeless overview).
- `docs/status.md` — gaps between the code and `docs/design.md` (retire items as they close).
- `docs/decisions.md` — settled choices; read before designing anything.
- `spikes/` — phase 0 experiments. Each is a standalone project with a README stating the
  question and the answer. They are thrown away, not grown into the real crates.
