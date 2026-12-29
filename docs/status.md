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
  (with separate explicit `bypassPermissions`, fail-closed unavailability fallback to
  `default`, Codex `item/autoApprovalReview/completed` + denial surfacing, and explicit human
  override via `thread/approveGuardianDeniedAction`).
- **Background admissions.** `provable_admit` requires a stable `client_request_id` and
  returns a task receipt. SwiftUI and Iced show up to three watched admissions in
  the open thread, active first. The signed `thread.admissions` command returns
  durable status and cached run observations. Live details refresh in the background.
  The summaries cover local runs. They do not report remote worker progress.
  Use `provable_admission_status` with that key or the task ID.
  Only the initiating thread with cancellation authority can signal a live owned child.
  Restart restores observation only. An unresolved attempt blocks another launch for
  that project and target until reconciled. An unsupported attempt schema pauses
  recovery until a compatible server restarts. With Provable v2 attempt output, status
  lists live runs and their steps. Pass a linked `run` alone for up to 64 step
  summaries, failed and uncertain first. Requires Provable `show run` with a
  matching attempt. An unavailable reader leaves the admission result intact.
  When present, `result.unmet` gives requirement names and known refusal
  reasons. A blocked step may name its producer. Tree usage covers the
  command and its children. Optional `machine_activity` reports CPU coverage
  during the command and machine-wide memory, disk and sampled GPU activity
  where available. Optional `machine_activity.processors` counts online logical
  CPUs on the source host at step end, independent of task quotas. Missing
  counts stay unknown. MCP omits the host program inventory. Missing supervision says
  nothing about cleanup. Pass a linked `run`, a step name as `check`, and
  optionally `after` from the last `sample.next_after` for up to 64 event summaries.
  V1 attempts expose run IDs at completion only. Standalone proving remains synchronous.
- **Server-managed Nix devShell, confinement & high-authority MCP grants.** Part 1 (cached
  host-side `provable shell-env` resolution, automatic re-observation across turns and PTYs,
  protected-key/domain-isolation ordering), Part 2a (host-side git hook/fsmonitor hardening,
  flake `host`/`network`/`borrows` declaration-diff checks against the last admitted commit,
  commit-pinned `provable_admit` and `provable_prove` MCP boundary tools with clean host env,
  and live-checked SQLite revocable scoped grants + `nix3code grants` CLI), and Part 2b
  (zero-`unsafe` OS process confinement via macOS Seatbelt `sandbox-exec` and Linux
  `bubblewrap` keeping `.provable/`, `~/.cache/provable`, `~/.config/provable`, `.git/config`,
  `.git/hooks`, and server state out of agent write reach while preserving full Unix tools and
  isolated per-project `CARGO_TARGET_DIR`) are live.

- **Mid-turn shell refresh.** New Bash and Zsh commands that read the session
  startup file [refresh through the signed bridge](daily-driver-review.md#external-review-and-shell-recovery).
  Live macOS trials with Claude, Codex and Antigravity verified refresh, repeated
  repair with `# nc-last` and recovery on the next ordinary command. Recheck
  these paths after CLI upgrades. We recognize Claude's snapshot wrapper and
  disable Codex snapshots for managed shells. Direct execution and shells that
  skip startup files can bypass refresh.

- **Credential isolation still needed.** Separate provider login storage from tool
  subprocesses, limit same-user reads of host credentials, and prefer scoped
  server operations over delivering long-lived credentials through domain files or
  `request_secret`. The server home mask does not cover the rest of the user's home.

## Daily-driver capabilities

- **Composer extras.** `@`-mention file search, `/` slash commands, and composer file/image
  attachments (private per-thread storage outside SQLite, Iced & SwiftUI pickers) are live;
  persistent "Always allow" rule suggestions await Part 2b OS confinement / grant semantics.
- **Agent orchestration & MCP.** Stage 1 is live on `POST /v1/mcp`: server-stamped
  `User | Agent` sender provenance across protocol/store/UI (Iced & SwiftUI), `thread_list`,
  `thread_search`, compact `thread_read` (`messages` / `activity` / `raw`), `thread_send`
  (`auto` / `queue` / `steer`, `client_request_id` idempotency, domain/reach subset +
  fail-closed cross-provider mode bounds, hop/budget caps), `review_cancel` (plus owner
  `thread.review.cancel` WS command to cancel an active return notice without interrupting the
  reviewer's turn), linked cross-provider `delegate_task` with durable completion wakeup,
  `task_status`, `task_cancel`, `thread_set_title`, domain-scoped `usage_summary` (plus
  `usage.summary` WS command and `nix3code usage` CLI), durable thread-scoped scheduled tasks
  (`schedule_task` / `schedule_list` / `schedule_cancel`, WS `schedule.list` / `schedule.cancel`,
  and `nix3code schedules` CLI, surviving restarts without catch-up bursts and auto-cancelling on
  thread archival, deletion, or authorization domain change), and in-memory `request_secret`.
  Per-session MCP bridge credentials rotate automatically before expiry (and synchronously on
  reused turns after host sleep) within a per-run read-only directory, revoking superseded
  tokens and failing closed when thread authority is archived or changes domain. Still missing:
  HTML/browser previews.
  The server commits send receipts with intake, removes a queued message when its turn
  commits, and queues an eligible parent notice when the child finishes. Provider
  execution can still be interrupted after intake. Cancellation suppression and wakeup
  hop/budget accounting persist atomically in SQLite across restarts (queued agent
  messages retain their own intake hop across intervening human turns, cancelled child
  turns do not auto-continue on recovery, and terminal human-approved admission reports
  stay exempt from wakeup caps without resetting thread hop depth). One-shot replies from existing reviewers are live
  through MCP. The native sidebars link both participants while a review is
  queued, running, waiting for approval or interrupted. Withdrawing a queued
  request or calling `review_cancel` / `thread.review.cancel` after the turn starts cancels the
  return notice without interrupting the reviewer. See the [daily driver review](daily-driver-review.md)
  for the persistent reviewer and recovery scenarios.
- **Evidence panels & declarative fleets.** Single-host read-only Evidence panels are live
  across `nc-protocol`, `nc-server`, `nc-client`, `nc-ffi`, Iced, and SwiftUI (cached local
  `provable.status.v4` host overview with zero network, on-demand `provable.change.v2` and
  `provable.evidence.v1` row expansion respecting `machine.held` locks, strict schema checks,
  five distinct states, verbatim `said` prose, and channel `signed_by` judgements). Still
  missing (Stage 3): declarative fleet specs (inventory from `nixos-home`, topology in
  `nix3code`, peer edges only from agent-unwritable or user-signed config) with a non-bulk
  fleet approval bar.

## Packaging & delivery

- **Upstream CLI update automation.** `nix/agents/{claude,antigravity,codex}/update` are run
  manually today; automated upstream takes await scripted-take support in `provable`.
