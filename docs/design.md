# nix3code: design

nix3code is a coding-agent environment: a Rust server runs agent CLIs on your machines, and
thin native clients (SwiftUI on macOS and iOS, Iced on Linux) talk to those servers over your
tailnet. This document describes the **target design** — the shape the repository moves toward.
Where the code falls short of it is tracked in [status.md](status.md); settled implementation
choices live in [decisions.md](decisions.md).

## Core principles

1. **One source of truth per server.** Every state change is an event appended to the server's
   SQLite log. Projections and client folds are pure functions of that log.
2. **One trust model.** Every request is allowed by one narrowing chain of proofs — Tailscale
   peer → hardware device key (Secure Enclave / TPM) → attenuable Biscuit token — checked by
   one policy engine (`nc-trust`). No second auth mechanism, no bearer secrets.
3. **Thin native clients.** Orchestration, multi-host aggregation, markdown parsing, diff
   parsing, and view-model assembly live in Rust (`nc-server` and `nc-client`). SwiftUI and
   Iced render immutable view records and forward user input.
4. **Hermetic, protocol-tested CLIs.** Nix pins every dependency and every agent CLI (`claude`,
   `agy`, `codex`). Servers invoke pinned store paths directly (never `$PATH`), and machines
   deploy the exact same admitted CLI bundle onto interactive shells.
5. **Fast feedback loops.** Small crates, zero Node/TypeScript at build or run time, pure
   UI previews driven by static view data, and evidence-gated CI via `provable`.

## System topology & crate boundaries

```mermaid
flowchart LR
  subgraph clients["Native Clients (thin)"]
    Mac["macOS / iOS (SwiftUI)"]
    Linux["Linux (Iced)"]
  end

  subgraph core["Shared Client Core (Rust)"]
    FFI["nc-ffi (UniFFI)"]
    Client["nc-client (multi-host store, view models, markdown, diff)"]
  end

  subgraph server["Per-Machine Server (nc-server)"]
    WS["listener (WebSocket + nc-trust)"]
    Engine["engine (turns, queues, worktrees, checkpoints, PTY, MCP)"]
    Store["nc-store (SQLite log + projections)"]
    Providers["nc-agent (Provider / AgentSession)"]
  end

  subgraph backends["Agent Adapters"]
    Claude["nc-claude"]
    ACP["nc-acp (Antigravity / ACP)"]
    Codex["nc-codex (Codex app-server)"]
    Other["future: barz"]
  end

  Mac --> FFI --> Client
  Linux --> Client
  Client <-- "signed WS over tailnet" --> WS
  WS --> Engine
  Engine --> Store
  Engine --> Providers
  Providers --> Claude & ACP & Codex & Other
```

- **`nc-protocol`**: Wire frames, commands, domain events, and the pure client fold
  (`Shell::apply`, `ThreadDetail::apply`).
- **`nc-trust`**: Biscuit root authority, token attenuation, request-proof signing/verification,
  revocation checks, and the single Datalog authorization policy.
- **`nc-store`**: Append-only SQLite event log, SQLite read projections, and device/enrollment
  tables. Tested for exact parity against `nc-protocol`'s fold.
- **`nc-agent`**: The provider-agnostic `Provider` and `AgentSession` traits, normalized
  streaming events, permission/interaction decisions, model catalog, and OAuth login handles.
- **`nc-claude` / `nc-acp` / `nc-codex` / future adapters**: Self-contained protocol drivers that
  isolate per-account credentials in server-owned directories (never `~/.claude`, `~/.gemini`, or
  `~/.codex`), route every approval explicitly to the user (for Codex, forcing
  `approvalsReviewer: "user"` and fail-closed `untrusted` policy by default), and translate each
  CLI's wire format into `nc-agent` events.
- **`nc-server`**: Axum WebSocket listener, Tailscale whois, domain credential isolation,
  orchestration engine, git worktrees/checkpoints/rollback, PTY terminals, workspace file search,
  and the agent-facing MCP server.
- **`nc-client`**: Multi-host connection supervisor, event folding, view-model builder,
  markdown & diff parsers — shared directly by Iced and wrapped thinly by `nc-ffi` (UniFFI)
  for SwiftUI.

## Trust, domains & agent isolation

- **Device enrollment & per-request proof.** Unenrolled devices on the owner's tailnet may
  only run `enroll.start` / `enroll.poll`; the owner approves a short code locally on the
  server (`nix3code devices approve <code>`) to mint a device-bound Biscuit token. Every
  WebSocket upgrade and command carries a fresh signature from the device's hardware key.
- **Authorization domains.** Each host groups directories, provider logins, and
  `provable-trust` authorities (SSH, Git, GitHub, AWS, GCP, Kubernetes, Docker) into named
  domains (e.g., `oss`, `employer`). A login runs only inside its own domain's directories,
  and child agents receive only that domain's authorities — never ambient shell credentials.
- **Attenuated agent tokens.** When an agent needs server capabilities (launching a child
  thread, reading sibling threads, requesting a secret from the user), the server mints a
  short-lived Biscuit token attenuated to the specific run/thread and exposes an authenticated
  local MCP endpoint.

## Durability, worktrees & turn checkpoints

- **Event-sourced turns.** Every user message, streamed item, tool call/result, approval,
  queue mutation, canonical session binding (`SessionBound`), and checkpoint is logged.
- **Restart recovery.** On server start, turns left running are closed as interrupted and
  automatically continued on the resumed provider session (capped at 3 crash continuations
  within 5 minutes; graceful shutdowns do not count toward the cap).
- **Worktrees, diffs & rollback.** Threads may run in isolated git worktrees on their own
  `nix3code/<slug>` branch. Before and after each turn, the server snapshots the working tree
  into hidden `refs/nix3code/checkpoints/<thread>/<turn>/{before,after}` refs (never touching
  the user's git index), serving per-turn file diffs and exact checkpoint rollback.

## Daily-driver capabilities

- **Multi-provider accounts & turns.** Multiple named logins per provider (`Claude (work)`,
  `Antigravity (personal)`), interactive browser-code sign-in from any client, per-provider
  model selection, permission/interaction modes, structured questions (`AskUserQuestion`),
  live turn steering, editable/reorderable message queues, and attachments.
- **Thread lifecycle.** Pinning, renaming, archiving, and deleting threads (with clean
  worktree and checkpoint-ref garbage collection).
- **Workspace tools.** Interactive PTY terminals per thread/project, fast workspace file
  search/read for `@`-mentions and inspection, and `/` slash commands.
- **Agent orchestration & MCP.** Local MCP server over attenuated Biscuit tokens (same
  authorization domain, permission mode never widening) providing durable cross-thread
  messaging (`thread_send` with `auto`/`queue`/`steer` delivery and `client_request_id`
  idempotency), linked child delegation (`delegate_task` with `parent_thread_id`, optional
  cross-provider/model selection, reactive completion wakeup, `task_status`, and
  `task_cancel`), compact `thread_read` / `thread_list` / `thread_search`, `thread_set_title`,
  in-memory `request_secret`, previews, scheduled tasks, and usage reporting. Every message
  records explicit sender provenance (`User` vs. `Agent { thread_id, title }`) in the event
  log so clients render peer relays distinctly and agents never treat peer messages as user
  approvals.
- **Declarative fleets & evidence panels.** A declarative fleet spec (`~/.nix3code/fleets/*.json`,
  optionally generated by `nixos-home`) defines named persistent threads across repos/hosts and
  their allowed MCP peer edges (enforced by `nc-trust`). `nc-client` exposes a live Fleet
  Overview (agent states, unified approval bar, inter-agent message feed) and data-driven
  Evidence Panels (`PanelView`: status matrix, stage graph, metrics, verdict detail) fed by
  read-only JSON producers such as `provable show {board,change,evidence} --json`, rendered
  natively by SwiftUI and Iced without tool-specific UI code.

## Native UI & testing

- **Pure, value-driven views.** SwiftUI (macOS & iOS) and Iced (Linux) views take plain
  immutable view structs so every screen, state, and thread layout renders offline in previews
  and fixture tests without a live server.
- **Fast, layered verification.** Unit tests, recorded wire replays, property-based tests on
  core state machines (event fold/store parity, Biscuit policy, diff/markdown parsers, ACP &
  Claude wire assemblers), in-memory multi-provider engine tests, and headless UI walkthroughs
  gated by `provable`.

## Packaging & delivery

- `nix3code` is the single source of truth for its own server/apps and for pinned agent CLIs.
- `provable admit main` gates every commit on Rust checks, tests, Mac/iOS builds, and
  cross-system Linux builds, then signs and ML-DSA-65 co-signs `refs/provable/channel/main`
  with four per-artifact offers: `app` (macOS), `ios` (iPhone), `server` (macOS + Linux), and
  `clis` (combined pinned `claude`, `agy`, `codex` bundle for macOS + Linux).
- Machines deploy each offer directly via `provable.deploy`, so unchanged artifacts never
  transition and server updates wait until no agent turn is running.
