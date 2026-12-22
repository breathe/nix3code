# nix3code: status

[design.md](design.md) is the target design. This page lists only the gaps between it and the
code, grouped by section. Remove an item once the code catches up; this file is meant to
shrink to nothing.

## System topology & crate boundaries

- **Additional providers.** `claude` (`nc-claude`), `antigravity` (`nc-acp`), and `codex`
  (`nc-codex`) are wired; a future local `barz` adapter is not built yet.

## Trust, domains & agent isolation

- **Linux TPM device key.** `nc-linux` persists a `0600` software P-256 device key under
  `~/.nix3code/linux-client/device.key` today; TPM-backed hardware signing on Linux is not
  wired yet.
- **First-class native `auto` permission mode.** Wired across `nc-protocol`, `nc-agent`,
  `nc-claude`, `nc-codex`, `nc-acp`, `nc-server`, `nc-client`, `nc-ffi`, Iced, and SwiftUI
  (with separate explicit `bypassPermissions`, honest unavailability fallback to `default`,
  and Codex `item/autoApprovalReview/completed` + denial surfacing). Still missing: a UI
  action to explicitly invoke Codex's `thread/approveGuardianDeniedAction` when the human
  chooses to override a guardian denial.
- **Server-managed Nix devShell, confinement & high-authority MCP grants.** Part 1 is live:
  host-side `provable shell-env --flake <dir> --format posix` resolution (pinned binary),
  cached by flake declaration fingerprint with automatic session restart/resume when
  `flake.nix`/`flake.lock`/`*.nix` changes, injected into agent sessions and PTY terminals
  before domain credential isolation (with protected server/account vars blocked). Still
  missing (Part 2): OS confinement around the Nix-aware shell (`.provable/` and `.git/config`
  isolation), flake `host`/`network`/`borrows` declaration-diff checks, commit-pinned
  `provable_admit`, and revocable, time- and resource-scoped Biscuit capability grants.

## Daily-driver capabilities

- **Composer extras.** "Always allow" rule suggestions and composer file/image attachments
  are not built yet (`@`-mention file search and `/` slash commands are live).
- **Agent orchestration & MCP.** Stage 1 is live on `POST /v1/mcp`: server-stamped
  `User | Agent` sender provenance across protocol/store/UI (Iced & SwiftUI), `thread_list`,
  `thread_search`, compact `thread_read` (`messages` / `activity` / `raw`), `thread_send`
  (`auto` / `queue` / `steer`, `client_request_id` idempotency, domain/reach subset +
  fail-closed cross-provider mode bounds, hop/budget caps), linked cross-provider
  `delegate_task` with reactive completion wakeup, `task_status`, `task_cancel`,
  `thread_set_title`, and in-memory `request_secret`. Still missing: HTML/browser previews,
  scheduled tasks, and usage meters.
- **Evidence panels & declarative fleets.** Ordered after MCP orchestration: (1) read-only
  single-host overview watching `provable` `status.json` (`provable.status.v4`), (2) on-demand
  row expansion via `show change` (`provable.change.v2`) and `show evidence`
  (`provable.evidence.v1`) respecting machine holds and displaying judgements/timestamps, and
  (3) declarative fleet specs (inventory from `nixos-home`, topology in `nix3code`, peer edges
  only from agent-unwritable or user-signed config) with a non-bulk fleet approval bar.

## Packaging & delivery

- **Upstream CLI update automation.** `nix/agents/{claude,antigravity,codex}/update` are run
  manually today; automated upstream takes await scripted-take support in `provable`.
