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
  thread, reading sibling threads, requesting a secret from the user, or invoking typed
  workspace/Provable boundary tools), the server mints a short-lived Biscuit token attenuated
  to the specific run/thread and exposes an authenticated local MCP endpoint.
- **Declarative shell observation, confinement & capability grants.** Rather than fighting
  each provider CLI's separate sandbox and hook format (where macOS Seatbelt cannot nest
  Provable's confinement and vendor sandboxes may block `/nix/store`, the Nix daemon, or
  `.git` writes), `nc-server` splits execution into two tiers and governs both through the
  same trust model:
  - *Declarative devShell outside the sandbox:* For flakes with a `devShell`, `nc-server`
    realizes the environment on the host via `provable shell-env` (refusing shells with a
    `shellHook`). Because Provable caches evaluation against tracked files, overhead is
    milliseconds on unchanged turns and paid only when tracked Nix declarations change.
  - *Inner dev loop (confined, Nix-aware):* Routine workspace commands (`cargo`, `rustc`,
    `rustfmt`, `nixfmt`, local scripts) run with that resolved environment inside a
    Nix-aware OS sandbox (macOS Seatbelt / Linux namespaces: read-only `/nix/store`,
    writable workspace/scratch/target, no Nix daemon socket, no host home/credentials, no
    network), exposed via a typed `dev_run` MCP tool (or inside a provider's native sandbox
    where it permits read-only `/nix/store`).
  - *Boundary operations (typed MCP tools, never nested):* Actions that legitimately need
    host confinement, the Nix daemon, `.git` writes, or domain credentials — `provable_prove`,
    `provable_admit`, and scoped `git_stage` / `git_commit` / `git_merge` — are exposed as
    typed MCP tools with structured arguments (exact worktree, check names, or target name;
    no raw shell strings or flag smuggling such as `--force` or hook overrides). Provable
    runs on the host under its own full confinement rather than nested inside an agent
    sandbox.
  - *Scoped Biscuit capability grants:* Users can grant time- and scope-bounded Biscuit
    capabilities (for example, `provable.prove`, `provable.admit(target="main")`, and
    `git.commit` on repository `nix3code` for a session or hours) via a user-signed command,
    never from repo-committed hooks or agent-writable files. `nc-trust` checks each typed
    MCP call against the grant and skips prompting across all providers and restarts while
    work stays within scope. Anything outside the grant fails closed to an exact-action
    approval, and a grant never confers domain credentials or releases Provable's own
    key-signed holds or root approvals.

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
  authorization domain, bounded by target reach and a defined cross-provider permission order —
  incomparable modes fail closed) providing durable cross-thread messaging (`thread_send` with
  `auto`/`queue`/`steer` delivery and `client_request_id` idempotency), linked child delegation
  (`delegate_task` with `parent_thread_id`, optional cross-provider/model selection, hop- and
  budget-limited reactive completion wakeup, `task_status`, and `task_cancel`), compact
  `thread_read` / `thread_list` / `thread_search`, `thread_set_title`, in-memory
  `request_secret`, previews, scheduled tasks, and usage reporting. The server stamps sender
  provenance (`User` vs. `Agent { thread_id, title }`) onto every turn event — never trusted
  from message content — so clients render peer relays distinctly and peer messages never carry
  user approval.
- **Evidence panels & declarative fleets.** `nc-client` exposes data-driven Evidence Panels
  (`PanelView`: status matrix, stage graph, metrics, judgement detail) rendered natively by
  SwiftUI and Iced. Host overviews watch Provable's local `status.json` (`provable.status.v4`)
  with zero polling or remote fetches, pausing on-demand `show change` / `show evidence`
  expansions while a machine holds an exclusive lock (such as a power/CPU quiet window). Panels
  validate `schema` versions strictly, distinguish all five states (`done`, `waiting`, `held`,
  `not_seen`, `unread`), show `said` as prose without parsing it, and display evidence
  timestamps. A unified pending-approval bar surfaces items across repos without bulk approval
  (each approval stays bound to its exact action, host, and thread, and Provable's own
  key-signed holds are display-only). Declarative fleet specs split repo/host inventory
  (emitted by `nixos-home`) from thread topology (owned by `nix3code`), with peer edges — since
  edges are authority — sourced only from agent-unwritable or user-signed configuration.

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
